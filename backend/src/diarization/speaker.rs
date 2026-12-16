//! Online speaker diarization: d-vector embeddings + incremental clustering.
//!
//! Matching (dual threshold): best ≥ match_threshold and (best − second) ≥ margin → existing
//! speaker (EMA centroid update); otherwise create a new speaker until the limit, then force
//! the nearest cluster without updating it. Engine unavailable → `None` (caller falls back to
//! sequential labels).

use std::sync::Mutex;

use super::embedding::SharedEmbedder;

pub const MAX_SPEAKERS: usize = 6;
pub const MATCH_THRESHOLD: f32 = 0.70;
pub const MARGIN: f32 = 0.10;
pub const EMA_ALPHA: f32 = 0.20;

struct DiarState {
    centroids: Vec<(String, Vec<f32>)>,
    next_speaker_id: usize,
    max_speakers: usize,
    match_threshold: f32,
    margin: f32,
    enabled: bool,
}

pub struct SpeakerDiarizer {
    pub engine: SharedEmbedder,
    state: Mutex<DiarState>,
}

pub fn speaker_label(idx: usize) -> String {
    format!("Speaker {}", (b'A' + (idx % 26) as u8) as char)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

impl SpeakerDiarizer {
    pub fn new(engine: SharedEmbedder) -> Self {
        Self {
            engine,
            state: Mutex::new(DiarState {
                centroids: vec![],
                next_speaker_id: 0,
                max_speakers: MAX_SPEAKERS,
                match_threshold: MATCH_THRESHOLD,
                margin: MARGIN,
                enabled: true,
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }

    /// Enabled and the engine is not known to be broken.
    pub fn worth_try(&self) -> bool {
        self.enabled() && (self.engine.available() || self.engine.load_error().is_none())
    }

    pub fn configure(
        &self,
        match_threshold: Option<f64>,
        margin: Option<f64>,
        max_speakers: Option<i64>,
        enabled: Option<bool>,
    ) {
        let mut s = self.state.lock().unwrap();
        if let Some(t) = match_threshold.filter(|t| *t > 0.0) {
            s.match_threshold = t as f32;
        }
        if let Some(m) = margin.filter(|m| *m >= 0.0) {
            s.margin = m as f32;
        }
        if let Some(n) = max_speakers.filter(|n| *n >= 1) {
            s.max_speakers = n as usize;
        }
        if let Some(e) = enabled {
            s.enabled = e;
        }
    }

    /// Identify the speaker of a PCM16 segment; `None` when the engine cannot embed it.
    pub async fn identify(&self, pcm16: Vec<u8>) -> Option<String> {
        if !self.worth_try() {
            return None;
        }
        let engine = self.engine.clone();
        let embed = tokio::task::spawn_blocking(move || engine.embed(&pcm16)).await.ok().flatten()?;
        Some(self.assign(&embed))
    }

    pub fn assign(&self, embed: &[f32]) -> String {
        let mut s = self.state.lock().unwrap();
        if s.centroids.is_empty() {
            return Self::create(&mut s, embed);
        }
        let mut sims: Vec<(usize, f32)> =
            s.centroids.iter().enumerate().map(|(i, (_, c))| (i, dot(c, embed))).collect();
        sims.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (best_idx, best) = sims[0];
        let second = sims.get(1).map(|x| x.1).unwrap_or(-1.0);
        if best >= s.match_threshold && best - second >= s.margin {
            let centroid = &mut s.centroids[best_idx].1;
            for (c, e) in centroid.iter_mut().zip(embed) {
                *c = *c * (1.0 - EMA_ALPHA) + e * EMA_ALPHA;
            }
            return s.centroids[best_idx].0.clone();
        }
        if s.centroids.len() >= s.max_speakers {
            return s.centroids[best_idx].0.clone();
        }
        Self::create(&mut s, embed)
    }

    fn create(s: &mut DiarState, embed: &[f32]) -> String {
        s.next_speaker_id += 1;
        let sid = speaker_label(s.next_speaker_id - 1);
        s.centroids.push((sid.clone(), embed.to_vec()));
        sid
    }

    pub fn speaker_count(&self) -> usize {
        self.state.lock().unwrap().centroids.len()
    }

    pub fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        s.centroids.clear();
        s.next_speaker_id = 0;
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::diarization::embedding::Embedder;
    use std::sync::Arc;

    /// Test embedder returning a fixed vector (or nothing).
    pub struct FakeEmbedder {
        pub available: bool,
        pub error: Option<String>,
        pub vector: Option<Vec<f32>>,
    }

    impl Embedder for FakeEmbedder {
        fn load(&self) -> bool {
            self.available
        }
        fn available(&self) -> bool {
            self.available
        }
        fn load_error(&self) -> Option<String> {
            self.error.clone()
        }
        fn embed(&self, _pcm16: &[u8]) -> Option<Vec<f32>> {
            self.vector.clone()
        }
        fn embed_batch(&self, _w: &[Vec<f32>]) -> Option<(Vec<Vec<f32>>, Vec<usize>)> {
            None
        }
    }

    fn unit(v: &[f32]) -> Vec<f32> {
        let mut v = v.to_vec();
        crate::diarization::embedding::l2_normalize(&mut v);
        v
    }

    fn diarizer(vector: Option<Vec<f32>>, available: bool) -> SpeakerDiarizer {
        SpeakerDiarizer::new(Arc::new(FakeEmbedder {
            available,
            error: (!available).then(|| "missing".to_string()),
            vector,
        }))
    }

    #[test]
    fn assign_creates_then_hits_existing() {
        let d = diarizer(None, true);
        assert_eq!(d.assign(&unit(&[1.0, 0.0])), "Speaker A");
        assert_eq!(d.assign(&unit(&[0.99, 0.05])), "Speaker A");
        assert_eq!(d.assign(&unit(&[0.0, 1.0])), "Speaker B");
    }

    #[test]
    fn assign_margin_insufficient_creates_new() {
        let d = diarizer(None, true);
        d.assign(&unit(&[1.0, 0.0, 0.0]));
        d.assign(&unit(&[0.0, 1.0, 0.0]));
        assert_eq!(d.assign(&unit(&[1.0, 1.0, 0.0])), "Speaker C");
    }

    #[test]
    fn assign_over_limit_forces_nearest() {
        let d = diarizer(None, true);
        d.configure(None, None, Some(2), None);
        d.assign(&unit(&[1.0, 0.0, 0.0]));
        d.assign(&unit(&[0.0, 1.0, 0.0]));
        assert_eq!(d.assign(&unit(&[0.6, 0.1, 1.0])), "Speaker A");
        assert_eq!(d.speaker_count(), 2);
    }

    #[tokio::test]
    async fn identify_paths() {
        let d = diarizer(Some(unit(&[1.0, 0.0])), true);
        assert_eq!(d.identify(vec![0; 10]).await.as_deref(), Some("Speaker A"));
        assert_eq!(diarizer(None, true).identify(vec![0; 10]).await, None);
        assert_eq!(diarizer(Some(vec![1.0]), false).identify(vec![0; 10]).await, None);
        let off = diarizer(Some(vec![1.0]), true);
        off.configure(None, None, None, Some(false));
        assert_eq!(off.identify(vec![0; 10]).await, None);
    }

    #[test]
    fn reset_clears_state() {
        let d = diarizer(None, true);
        d.assign(&unit(&[1.0, 0.0]));
        d.reset();
        assert_eq!(d.speaker_count(), 0);
        assert_eq!(d.assign(&unit(&[0.0, 1.0])), "Speaker A");
    }
}
