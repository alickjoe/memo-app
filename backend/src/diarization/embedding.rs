//! Voiceprint embedding engine: Resemblyzer GE2E d-vector via bundled ONNX.
//! PCM16 mono 16 kHz → 256-dim L2-normalised embedding.
//! The audio preprocessing replicates the legacy Python engine (librosa-equivalent mel).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ort::session::Session;
use ort::value::Tensor;
use realfft::RealFftPlanner;

pub const SAMPLING_RATE: usize = 16000;
pub const MEL_N_CHANNELS: usize = 40;
pub const N_FFT: usize = 400; // 25 ms
pub const HOP: usize = 160; // 10 ms
pub const PARTIALS_N_FRAMES: usize = 160;
pub const EMBED_DIM: usize = 256;
const AUDIO_NORM_TARGET_DBFS: f64 = -30.0;
const MIN_EMBED_SECONDS: f64 = 1.0;
const INT16_MAX: f32 = 32767.0;

/// Embedding backend used by the diarizer (mockable in tests).
pub trait Embedder: Send + Sync {
    fn load(&self) -> bool;
    fn available(&self) -> bool;
    fn load_error(&self) -> Option<String>;
    fn embed(&self, pcm16: &[u8]) -> Option<Vec<f32>>;
    /// Batch embed float windows: (embeddings, indices of windows that were long enough).
    fn embed_batch(&self, windows: &[Vec<f32>]) -> Option<(Vec<Vec<f32>>, Vec<usize>)>;
}

pub struct VoiceprintEngine {
    model_path: PathBuf,
    session: Mutex<Option<Session>>,
    load_error: Mutex<Option<String>>,
    fbanks: Vec<f32>,
}

impl VoiceprintEngine {
    pub fn new(model_path: PathBuf) -> Self {
        Self { model_path, session: Mutex::new(None), load_error: Mutex::new(None), fbanks: mel_fbanks() }
    }

    /// Run the encoder on stacked partial mels (n, 160, 40) → (n, 256) (each row L2-normalised by the model).
    fn forward(&self, mels: Vec<f32>, n: usize) -> Result<Vec<f32>> {
        let mut guard = self.session.lock().unwrap();
        let session = guard.as_mut().context("voiceprint model not loaded")?;
        let outputs =
            session.run(ort::inputs!["mels" => Tensor::from_array(([n, PARTIALS_N_FRAMES, MEL_N_CHANNELS], mels))?])?;
        let (_, data) = outputs["embeds"].try_extract_tensor::<f32>()?;
        Ok(data.to_vec())
    }

    /// Embed one preprocessed (trimmed + normalised) waveform: mean of partial embeddings.
    fn embed_partials(&self, wav: &[f32]) -> Result<(Vec<f32>, usize)> {
        let (wav_slices, mel_slices) = compute_partial_slices(wav.len(), 1.3, 0.75);
        let max_len = wav_slices.last().map(|s| s.1).unwrap_or(0);
        let mut padded = wav.to_vec();
        if max_len >= padded.len() {
            padded.resize(max_len, 0.0);
        }
        let mel = wav_to_mel(&padded, &self.fbanks);
        let mut stacked = Vec::with_capacity(mel_slices.len() * PARTIALS_N_FRAMES * MEL_N_CHANNELS);
        for (s, e) in &mel_slices {
            for frame in *s..*e {
                let row = mel.get(frame * MEL_N_CHANNELS..(frame + 1) * MEL_N_CHANNELS);
                match row {
                    Some(r) => stacked.extend_from_slice(r),
                    None => stacked.extend(std::iter::repeat_n(0.0, MEL_N_CHANNELS)),
                }
            }
        }
        Ok((stacked, mel_slices.len()))
    }

    fn mean_normalized(partials: &[f32]) -> Vec<f32> {
        let n = partials.len() / EMBED_DIM;
        let mut mean = vec![0.0f32; EMBED_DIM];
        for row in partials.as_chunks::<EMBED_DIM>().0 {
            for (m, v) in mean.iter_mut().zip(row) {
                *m += v / n as f32;
            }
        }
        l2_normalize(&mut mean);
        mean
    }
}

impl Embedder for VoiceprintEngine {
    fn load(&self) -> bool {
        if self.session.lock().unwrap().is_some() {
            return true;
        }
        if self.load_error.lock().unwrap().is_some() {
            return false;
        }
        match crate::onnx::load_session(&self.model_path) {
            Ok(s) => {
                *self.session.lock().unwrap() = Some(s);
                tracing::info!("Voiceprint engine loaded (GE2E d-vector, ONNX cpu)");
                true
            }
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!("Voiceprint engine unavailable: {}", msg);
                *self.load_error.lock().unwrap() = Some(msg);
                false
            }
        }
    }

    fn available(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    fn embed(&self, pcm16: &[u8]) -> Option<Vec<f32>> {
        if !self.available() && !self.load() {
            return None;
        }
        let min = (SAMPLING_RATE as f64 * MIN_EMBED_SECONDS) as usize;
        let wav = pcm16_to_float(pcm16);
        if wav.len() < min {
            return None;
        }
        let wav = trim_silence(&wav);
        if wav.len() < min {
            return None;
        }
        let wav = normalize_volume(wav);
        let run = || -> Result<Vec<f32>> {
            let (mels, n) = self.embed_partials(&wav)?;
            Ok(Self::mean_normalized(&self.forward(mels, n)?))
        };
        run().map_err(|e| tracing::warn!("Voiceprint embed failed: {}", e)).ok()
    }

    fn embed_batch(&self, windows: &[Vec<f32>]) -> Option<(Vec<Vec<f32>>, Vec<usize>)> {
        if windows.is_empty() || (!self.available() && !self.load()) {
            return None;
        }
        let min = (SAMPLING_RATE as f64 * MIN_EMBED_SECONDS) as usize;
        let mut valid_idx = vec![];
        let mut all_mels = vec![];
        let mut counts = vec![];
        for (i, w) in windows.iter().enumerate() {
            let trimmed = trim_silence(w);
            if trimmed.len() < min {
                continue;
            }
            match self.embed_partials(&normalize_volume(trimmed)) {
                Ok((mels, n)) => {
                    all_mels.push(mels);
                    counts.push(n);
                    valid_idx.push(i);
                }
                Err(e) => {
                    tracing::warn!("Voiceprint embed_batch failed: {}", e);
                    return None;
                }
            }
        }
        if valid_idx.is_empty() {
            return None;
        }
        let flat: Vec<f32> = all_mels.concat();
        let per = PARTIALS_N_FRAMES * MEL_N_CHANNELS;
        let total = flat.len() / per;
        let mut partials = Vec::with_capacity(total * EMBED_DIM);
        for start in (0..total).step_by(128) {
            let end = (start + 128).min(total);
            match self.forward(flat[start * per..end * per].to_vec(), end - start) {
                Ok(p) => partials.extend(p),
                Err(e) => {
                    tracing::warn!("Voiceprint embed_batch failed: {}", e);
                    return None;
                }
            }
        }
        let mut result = vec![];
        let mut offset = 0;
        for n in counts {
            result.push(Self::mean_normalized(&partials[offset * EMBED_DIM..(offset + n) * EMBED_DIM]));
            offset += n;
        }
        Some((result, valid_idx))
    }
}

pub type SharedEmbedder = Arc<dyn Embedder>;

pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

pub fn pcm16_to_float(pcm16: &[u8]) -> Vec<f32> {
    crate::wav::pcm16_samples(pcm16).map(|s| s as f32 / INT16_MAX).collect()
}

/// Energy-based trim of leading/trailing silence (keeps inner pauses).
pub fn trim_silence(wav: &[f32]) -> Vec<f32> {
    let win = SAMPLING_RATE * 30 / 1000;
    if wav.len() <= win {
        return wav.to_vec();
    }
    let n = wav.len() - win + 1;
    let mut rms = Vec::with_capacity(n);
    let mut acc: f64 = wav[..win].iter().map(|x| (*x as f64).powi(2)).sum();
    rms.push((acc / win as f64).max(0.0).sqrt());
    for i in 1..n {
        acc += (wav[i + win - 1] as f64).powi(2) - (wav[i - 1] as f64).powi(2);
        rms.push((acc / win as f64).max(0.0).sqrt());
    }
    let peak = rms.iter().cloned().fold(0.0, f64::max);
    let thr = (peak * 10f64.powf(-40.0 / 20.0)).max(1e-4);
    let first = rms.iter().position(|&r| r > thr);
    let last = rms.iter().rposition(|&r| r > thr);
    let (Some(first), Some(last)) = (first, last) else {
        return wav.to_vec();
    };
    let pad = SAMPLING_RATE * 100 / 1000;
    let start = first.saturating_sub(pad);
    let end = (last + pad + win).min(rms.len());
    wav[start..end].to_vec()
}

/// Volume normalisation to -30 dBFS, increase only.
pub fn normalize_volume(wav: Vec<f32>) -> Vec<f32> {
    if wav.is_empty() {
        return wav;
    }
    let mean_sq: f64 = wav.iter().map(|x| ((*x * INT16_MAX) as f64).powi(2)).sum::<f64>() / wav.len() as f64;
    let rms = mean_sq.sqrt();
    if rms == 0.0 {
        return wav;
    }
    let change = AUDIO_NORM_TARGET_DBFS - 20.0 * (rms / INT16_MAX as f64).log10();
    if change < 0.0 {
        return wav;
    }
    let gain = 10f64.powf(change / 20.0) as f32;
    wav.into_iter().map(|x| x * gain).collect()
}

/// Resemblyzer `compute_partial_slices`: (wav ranges, mel ranges) as half-open (start, end).
#[allow(clippy::type_complexity)]
pub fn compute_partial_slices(
    n_samples: usize,
    rate: f64,
    min_coverage: f64,
) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    let samples_per_frame = HOP;
    let n_frames = ((n_samples + 1) as f64 / samples_per_frame as f64).ceil() as usize;
    let frame_step = ((SAMPLING_RATE as f64 / rate) / samples_per_frame as f64).round() as usize;
    let steps = (n_frames + frame_step + 1).saturating_sub(PARTIALS_N_FRAMES).max(1);
    let mut wav_slices = vec![];
    let mut mel_slices = vec![];
    for i in (0..steps).step_by(frame_step) {
        mel_slices.push((i, i + PARTIALS_N_FRAMES));
        wav_slices.push((i * samples_per_frame, (i + PARTIALS_N_FRAMES) * samples_per_frame));
    }
    let last = *wav_slices.last().unwrap();
    let coverage = (n_samples as f64 - last.0 as f64) / (last.1 - last.0) as f64;
    if coverage < min_coverage && mel_slices.len() > 1 {
        mel_slices.pop();
        wav_slices.pop();
    }
    (wav_slices, mel_slices)
}

fn hz_to_mel(f: f64) -> f64 {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    if f >= min_log_hz {
        min_log_mel + (f / min_log_hz).ln() / logstep
    } else {
        f / f_sp
    }
}

fn mel_to_hz(m: f64) -> f64 {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    if m >= min_log_mel {
        min_log_hz * (logstep * (m - min_log_mel)).exp()
    } else {
        f_sp * m
    }
}

/// Slaney-normalised mel filterbank (torchaudio `melscale_fbanks`, slaney/slaney), row-major (n_freqs, n_mels).
pub fn mel_fbanks() -> Vec<f32> {
    let n_freqs = N_FFT / 2 + 1;
    let f_max = SAMPLING_RATE as f64 / 2.0;
    let all_freqs: Vec<f64> = (0..n_freqs).map(|i| f_max * i as f64 / (n_freqs - 1) as f64).collect();
    let (m_min, m_max) = (hz_to_mel(0.0), hz_to_mel(f_max));
    let f_pts: Vec<f64> = (0..MEL_N_CHANNELS + 2)
        .map(|i| mel_to_hz(m_min + (m_max - m_min) * i as f64 / (MEL_N_CHANNELS + 1) as f64))
        .collect();
    let mut fb = vec![0.0f32; n_freqs * MEL_N_CHANNELS];
    for (fi, &f) in all_freqs.iter().enumerate() {
        for m in 0..MEL_N_CHANNELS {
            let down = (f - f_pts[m]) / (f_pts[m + 1] - f_pts[m]);
            let up = (f_pts[m + 2] - f) / (f_pts[m + 2] - f_pts[m + 1]);
            let enorm = 2.0 / (f_pts[m + 2] - f_pts[m]);
            fb[fi * MEL_N_CHANNELS + m] = (down.min(up).max(0.0) * enorm) as f32;
        }
    }
    fb
}

/// Power mel spectrogram (librosa defaults: center=True, periodic Hann) → row-major (frames, 40).
pub fn wav_to_mel(wav: &[f32], fbanks: &[f32]) -> Vec<f32> {
    let half = N_FFT / 2;
    let mut padded = vec![0.0f32; half];
    padded.extend_from_slice(wav);
    padded.extend(std::iter::repeat_n(0.0, half));
    if padded.len() < N_FFT {
        return vec![];
    }
    let n_frames = (padded.len() - N_FFT) / HOP + 1;
    let window: Vec<f32> =
        (0..N_FFT).map(|k| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / N_FFT as f64).cos()) as f32).collect();
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(N_FFT);
    let mut input = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let n_freqs = N_FFT / 2 + 1;
    let mut mel = vec![0.0f32; n_frames * MEL_N_CHANNELS];
    let mut power = vec![0.0f64; n_freqs];
    for t in 0..n_frames {
        let frame = &padded[t * HOP..t * HOP + N_FFT];
        for (i, (x, w)) in frame.iter().zip(&window).enumerate() {
            input[i] = (x * w) as f64;
        }
        fft.process(&mut input, &mut spectrum).expect("fft");
        for (p, c) in power.iter_mut().zip(&spectrum) {
            *p = c.norm_sqr();
        }
        for m in 0..MEL_N_CHANNELS {
            let mut acc = 0.0f64;
            for (f, p) in power.iter().enumerate() {
                acc += p * fbanks[f * MEL_N_CHANNELS + m] as f64;
            }
            mel[t * MEL_N_CHANNELS + m] = acc as f32;
        }
    }
    mel
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/voiceprint_reference.json");
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    fn fixture_pcm() -> Vec<u8> {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/voiceprint_reference.wav");
        crate::wav::read_wav(std::path::Path::new(p)).unwrap().frames
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-4 * b.abs().max(1e-3)
    }

    #[test]
    fn fbanks_match_torchaudio() {
        let fx = fixture();
        let fb = mel_fbanks();
        for (f, v) in fx["fbanks_col5"].as_array().unwrap().iter().enumerate() {
            assert!(close(fb[f * MEL_N_CHANNELS + 5] as f64, v.as_f64().unwrap()), "freq {f}");
        }
    }

    #[test]
    fn mel_matches_python_reference() {
        let fx = fixture();
        let mel = wav_to_mel(&pcm16_to_float(&fixture_pcm()), &mel_fbanks());
        assert_eq!(mel.len() / MEL_N_CHANNELS, fx["mel_frames"].as_u64().unwrap() as usize);
        for (m, v) in fx["mel_frame10"].as_array().unwrap().iter().enumerate() {
            assert!(close(mel[10 * MEL_N_CHANNELS + m] as f64, v.as_f64().unwrap()), "mel {m}");
        }
    }

    #[test]
    fn embedding_matches_python_reference() {
        let path = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/models/voice_encoder.onnx"));
        let engine = VoiceprintEngine::new(path);
        let emb = engine.embed(&fixture_pcm()).expect("embedding");
        let reference: Vec<f32> =
            fixture()["embedding"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect();
        let cos: f32 = emb.iter().zip(&reference).map(|(a, b)| a * b).sum();
        assert!(cos > 0.9999, "cosine to python reference = {cos}");
    }

    #[test]
    fn partial_slices_drop_low_coverage_tail() {
        let (wav, mel) = compute_partial_slices(32000, 1.3, 0.75);
        assert_eq!(wav.len(), mel.len());
        assert_eq!(mel[0], (0, 160));
        assert_eq!(mel.get(1).map(|m| m.0), Some(77));
    }

    #[test]
    fn short_or_missing_model_degrades() {
        let engine = VoiceprintEngine::new(PathBuf::from("/nonexistent/voice_encoder.onnx"));
        assert!(engine.embed(&vec![0u8; 64000]).is_none());
        assert!(!engine.available());
        assert!(engine.load_error().is_some());
    }
}
