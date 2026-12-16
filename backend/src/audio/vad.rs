//! Voice activity detection: Silero VAD (bundled ONNX) with energy fallback
//! and a hysteresis state machine (speech confirm frames + hangover frames).

use std::path::Path;

use anyhow::Result;
use ort::session::Session;
use ort::value::Tensor;

use crate::wav::pcm16_samples;

const SAMPLE_RATE: i64 = 16000;
const WINDOW: usize = 512;
const CONTEXT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadState {
    Speech,
    Silence,
    Hangover,
    Pending,
}

/// Stateful VAD used by the recording pipeline (mockable in tests).
pub trait Vad: Send {
    fn detect_with_hysteresis(&mut self, audio: &[u8]) -> VadState;
    fn reset_state(&mut self);
    fn is_degraded(&self) -> bool;
    /// Load failure description when degraded.
    fn error_message(&self) -> Option<String> {
        None
    }
    fn configure(&mut self, threshold: f64, min_consecutive_speech: u32, hangover_frames: u32);
}

/// Silero VAD ONNX model, mirroring the official `OnnxWrapper` (context + recurrent state).
pub struct SileroModel {
    session: Session,
    state: Vec<f32>,
    context: Vec<f32>,
}

impl SileroModel {
    pub fn load(path: &Path) -> Result<Self> {
        let session = crate::onnx::load_session(path)?;
        Ok(Self { session, state: vec![0.0; 2 * 128], context: vec![0.0; CONTEXT] })
    }

    /// Speech probability for exactly 512 samples @16 kHz.
    pub fn prob(&mut self, window: &[f32]) -> Result<f32> {
        let mut input = Vec::with_capacity(CONTEXT + WINDOW);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(window);
        let n = input.len();
        let outputs = self.session.run(ort::inputs![
            "input" => Tensor::from_array(([1usize, n], input.clone()))?,
            "state" => Tensor::from_array(([2usize, 1, 128], self.state.clone()))?,
            "sr" => Tensor::from_array((Vec::<usize>::new(), vec![SAMPLE_RATE]))?,
        ])?;
        let (_, prob) = outputs["output"].try_extract_tensor::<f32>()?;
        let (_, state) = outputs["stateN"].try_extract_tensor::<f32>()?;
        let p = prob.first().copied().unwrap_or(0.0);
        self.state = state.to_vec();
        self.context = input[n - CONTEXT..].to_vec();
        Ok(p)
    }
}

pub struct VoiceActivityDetector {
    pub threshold: f64,
    pub min_consecutive_speech: u32,
    pub hangover_frames: u32,
    model: Option<SileroModel>,
    degraded: bool,
    last_error: String,
    consecutive_speech: u32,
    consecutive_silence: u32,
    in_speech: bool,
}

impl Default for VoiceActivityDetector {
    fn default() -> Self {
        Self::new(0.6, 3, 3)
    }
}

impl VoiceActivityDetector {
    pub fn new(threshold: f64, min_consecutive_speech: u32, hangover_frames: u32) -> Self {
        Self {
            threshold,
            min_consecutive_speech,
            hangover_frames,
            model: None,
            degraded: false,
            last_error: String::new(),
            consecutive_speech: 0,
            consecutive_silence: 0,
            in_speech: false,
        }
    }

    /// Attach a loaded model, or mark degraded with the load error.
    pub fn set_model(&mut self, model: Result<SileroModel>) {
        match model {
            Ok(m) => {
                self.model = Some(m);
                self.degraded = false;
                tracing::info!("Silero VAD model loaded (ONNX)");
            }
            Err(e) => {
                self.degraded = true;
                self.last_error = format!("{e:#}");
                tracing::warn!(
                    "Failed to load Silero VAD: {}, falling back to energy-based VAD (less accurate)",
                    self.last_error
                );
            }
        }
    }

    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    pub fn energy_based(audio: &[u8]) -> bool {
        let n = audio.len() / 2;
        if n == 0 {
            return false;
        }
        let sum: f64 = pcm16_samples(audio).map(|s| (s as f64) * (s as f64)).sum();
        (sum / n as f64).sqrt() > 500.0
    }

    /// Raw per-chunk decision: max Silero probability over 512-sample windows.
    pub fn detect(&mut self, audio: &[u8]) -> bool {
        if audio.len() < 320 {
            return false;
        }
        if let Some(model) = self.model.as_mut() {
            let samples: Vec<f32> = pcm16_samples(audio).map(|s| s as f32 / 32768.0).collect();
            let mut max_prob = 0.0f32;
            let mut ok = true;
            for chunk in samples.chunks(WINDOW) {
                let mut w = chunk.to_vec();
                w.resize(WINDOW, 0.0);
                match model.prob(&w) {
                    Ok(p) => max_prob = max_prob.max(p),
                    Err(e) => {
                        tracing::warn!("Silero VAD failed, falling back to energy-based: {}", e);
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return max_prob as f64 > self.threshold;
            }
        }
        Self::energy_based(audio)
    }

    /// Apply hysteresis to a raw decision.
    pub fn step(&mut self, raw_is_speech: bool) -> VadState {
        if raw_is_speech {
            self.consecutive_silence = 0;
            self.consecutive_speech += 1;
            if self.in_speech {
                VadState::Speech
            } else if self.consecutive_speech >= self.min_consecutive_speech {
                self.in_speech = true;
                VadState::Speech
            } else {
                VadState::Pending
            }
        } else {
            self.consecutive_speech = 0;
            if !self.in_speech {
                return VadState::Silence;
            }
            self.consecutive_silence += 1;
            if self.consecutive_silence <= self.hangover_frames {
                VadState::Hangover
            } else {
                self.in_speech = false;
                self.consecutive_silence = 0;
                VadState::Silence
            }
        }
    }
}

impl Vad for VoiceActivityDetector {
    fn detect_with_hysteresis(&mut self, audio: &[u8]) -> VadState {
        let raw = self.detect(audio);
        self.step(raw)
    }

    fn reset_state(&mut self) {
        self.consecutive_speech = 0;
        self.consecutive_silence = 0;
        self.in_speech = false;
    }

    fn is_degraded(&self) -> bool {
        self.degraded
    }

    fn error_message(&self) -> Option<String> {
        (!self.last_error.is_empty()).then(|| self.last_error.clone())
    }

    fn configure(&mut self, threshold: f64, min_consecutive_speech: u32, hangover_frames: u32) {
        self.threshold = threshold;
        self.min_consecutive_speech = min_consecutive_speech;
        self.hangover_frames = hangover_frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_confirms_after_consecutive_frames_and_hangs_over() {
        let mut v = VoiceActivityDetector::new(0.6, 3, 2);
        assert_eq!(v.step(true), VadState::Pending);
        assert_eq!(v.step(true), VadState::Pending);
        assert_eq!(v.step(true), VadState::Speech);
        assert_eq!(v.step(false), VadState::Hangover);
        assert_eq!(v.step(false), VadState::Hangover);
        assert_eq!(v.step(false), VadState::Silence);
        assert_eq!(v.step(false), VadState::Silence);
    }

    #[test]
    fn energy_fallback_threshold() {
        let loud: Vec<u8> = std::iter::repeat_n(2000i16, 1600).flat_map(|s| s.to_le_bytes()).collect();
        let quiet: Vec<u8> = std::iter::repeat_n(100i16, 1600).flat_map(|s| s.to_le_bytes()).collect();
        assert!(VoiceActivityDetector::energy_based(&loud));
        assert!(!VoiceActivityDetector::energy_based(&quiet));
    }

    #[test]
    fn short_chunk_is_not_speech() {
        let mut v = VoiceActivityDetector::default();
        assert!(!v.detect(&[0u8; 100]));
    }
}
