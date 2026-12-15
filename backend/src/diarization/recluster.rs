//! Post-meeting global speaker re-clustering.
//!
//! 1. Load the 16 kHz mono recording, find speech regions (energy, -38 dB of peak, smoothed)
//! 2. Cut 2 s windows (1 s step, adaptive for long audio) and batch-embed them
//! 3. Average-linkage AHC (Lance-Williams); small clusters (<3 windows) join a big one by
//!    margin rule or abstain
//! 4. Rename clusters Speaker A/B/... by first appearance and rewrite the latest transcript
//!    version by overlap-weighted majority vote. Failures degrade silently.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::embedding::{Embedder, SAMPLING_RATE};
use super::speaker::speaker_label;
use crate::db::{as_f64, as_i64, py_str, Db};

pub const WINDOW_SEC: f64 = 2.0;
pub const STEP_SEC: f64 = 1.0;
pub const MIN_REGION_SEC: f64 = 1.2;
pub const MIN_WINDOW_SEC: f64 = 1.2;
pub const MAX_WINDOWS: f64 = 3000.0;
pub const MERGE_SIM: f32 = 0.66;
pub const ASSIGN_SIM: f32 = 0.70;
pub const SMALL_MARGIN: f32 = 0.08;
pub const MIN_CLUSTER_WINDOWS: usize = 3;

pub fn recordings_path(meeting_id: &str) -> PathBuf {
    crate::db::recordings_dir().join(format!("{meeting_id}.wav"))
}

/// Recluster a meeting; returns the final speaker labels (empty when skipped/failed).
pub async fn recluster_meeting(
    meeting_id: &str,
    db: &Db,
    engine: std::sync::Arc<dyn Embedder>,
    audio_path: Option<&Path>,
) -> Vec<String> {
    if !engine.available() {
        tracing::info!("Recluster skipped: voiceprint engine unavailable (meeting {})", meeting_id);
        return vec![];
    }
    let path = audio_path.map(Path::to_path_buf).unwrap_or_else(|| recordings_path(meeting_id));
    if !path.exists() {
        tracing::info!("Recluster skipped: recording not found at {} (meeting {})", path.display(), meeting_id);
        return vec![];
    }
    let result = tokio::task::spawn_blocking(move || {
        let (windows, embeddings) = extract_embeddings(engine.as_ref(), &path);
        if windows.is_empty() {
            return None;
        }
        let labels = cluster_windows(&embeddings);
        Some((windows, labels))
    })
    .await;
    let Ok(Some((windows, labels))) = result else {
        tracing::info!("Recluster skipped: no embeddings produced (meeting {})", meeting_id);
        return vec![];
    };
    match apply_to_db(meeting_id, db, &windows, &labels) {
        Ok(speakers) => {
            tracing::info!(
                "Recluster done (meeting {}): windows={}, speakers={:?}",
                meeting_id,
                windows.len(),
                speakers
            );
            speakers
        }
        Err(e) => {
            tracing::warn!("Recluster failed (meeting {}): {}", meeting_id, e);
            vec![]
        }
    }
}

pub fn extract_embeddings(engine: &dyn Embedder, path: &Path) -> (Vec<(f64, f64)>, Vec<Vec<f32>>) {
    let Some(wav) = load_wav(path) else { return (vec![], vec![]) };
    let regions = speech_regions(&wav);
    if regions.is_empty() {
        return (vec![], vec![]);
    }
    let sr = SAMPLING_RATE as f64;
    let win_size = (WINDOW_SEC * sr) as usize;
    let total_speech = regions.iter().map(|(s, e)| e - s).sum::<usize>() as f64 / sr;
    let step_size = ((STEP_SEC.max(total_speech / MAX_WINDOWS)) * sr) as usize;
    let mut windows = vec![];
    let mut wavs = vec![];
    for &(rs, re) in &regions {
        let region = &wav[rs..re.min(wav.len())];
        if region.len() < (MIN_REGION_SEC * sr) as usize {
            continue;
        }
        let t0 = rs as f64 / sr;
        let mut offset = 0;
        while offset < region.len() {
            let chunk = &region[offset..(offset + win_size).min(region.len())];
            if chunk.len() >= (MIN_WINDOW_SEC * sr) as usize {
                let ws = t0 + offset as f64 / sr;
                windows.push((ws, ws + chunk.len() as f64 / sr));
                wavs.push(chunk.to_vec());
            }
            offset += step_size.max(1);
        }
    }
    if wavs.is_empty() {
        return (vec![], vec![]);
    }
    match engine.embed_batch(&wavs) {
        Some((emb, idx)) if !idx.is_empty() => (idx.iter().map(|&i| windows[i]).collect(), emb),
        _ => (vec![], vec![]),
    }
}

fn load_wav(path: &Path) -> Option<Vec<f32>> {
    let data = match crate::wav::read_wav(path) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("Recluster: cannot read WAV {}: {}", path.display(), e);
            return None;
        }
    };
    if data.sample_rate as usize != SAMPLING_RATE || data.channels != 1 {
        tracing::warn!("Recluster: unexpected WAV format (rate={}, ch={})", data.sample_rate, data.channels);
    }
    if data.frames.len() / 2 < (MIN_REGION_SEC * SAMPLING_RATE as f64) as usize {
        return None;
    }
    Some(crate::wav::pcm16_samples(&data.frames).map(|s| s as f32 / 32768.0).collect())
}

/// Energy-based speech regions as sample index ranges.
pub fn speech_regions(wav: &[f32]) -> Vec<(usize, usize)> {
    let win = (0.03 * SAMPLING_RATE as f64) as usize;
    let n_frames = wav.len() / win;
    if n_frames == 0 {
        return vec![];
    }
    let rms: Vec<f32> = (0..n_frames)
        .map(|i| (wav[i * win..(i + 1) * win].iter().map(|x| x * x).sum::<f32>() / win as f32).sqrt())
        .collect();
    let peak = rms.iter().cloned().fold(0.0f32, f32::max);
    if peak < 1e-4 {
        return vec![];
    }
    let thr = peak * 10f32.powf(-38.0 / 20.0);
    let flags: Vec<u8> = rms.iter().map(|&r| (r > thr) as u8).collect();
    // 9-frame centred moving average >= 0.5  ⇔  at least 5 voiced frames in the window
    let voiced: Vec<bool> = (0..n_frames)
        .map(|i| {
            let lo = i.saturating_sub(4);
            let hi = (i + 5).min(n_frames);
            flags[lo..hi].iter().map(|&f| f as u32).sum::<u32>() >= 5
        })
        .collect();
    let mut regions = vec![];
    let mut start = None;
    for (i, &v) in voiced.iter().enumerate() {
        match (v, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                regions.push((s * win, i * win));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        regions.push((s * win, wav.len()));
    }
    regions
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Average-linkage AHC + small-cluster assignment. Returns per-window labels ("c0".. or "" = abstain).
pub fn cluster_windows(embeddings: &[Vec<f32>]) -> Vec<String> {
    let n = embeddings.len();
    if n == 0 {
        return vec![];
    }
    let mut u = vec![0.0f32; n * n];
    for i in 0..n {
        for j in i..n {
            let s = if i == j { -2.0 } else { dot(&embeddings[i], &embeddings[j]) };
            u[i * n + j] = s;
            u[j * n + i] = s;
        }
    }
    let mut sizes = vec![1.0f32; n];
    let mut members: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    let mut alive: Vec<usize> = (0..n).collect();
    while alive.len() >= 2 {
        let (mut bi, mut bj, mut best) = (0, 0, f32::NEG_INFINITY);
        for (a, &i) in alive.iter().enumerate() {
            for &j in &alive[a + 1..] {
                let v = u[i * n + j];
                if v > best {
                    best = v;
                    bi = i;
                    bj = j;
                }
            }
        }
        if best < MERGE_SIM {
            break;
        }
        let (si, sj) = (sizes[bi], sizes[bj]);
        for &k in &alive {
            let v = (si * u[bi * n + k] + sj * u[bj * n + k]) / (si + sj);
            u[bi * n + k] = v;
            u[k * n + bi] = v;
        }
        u[bi * n + bi] = -2.0;
        sizes[bi] += sj;
        let moved = std::mem::take(&mut members[bj]);
        members[bi].extend(moved);
        alive.retain(|&x| x != bj);
    }
    // Clusters keep the index order of their surviving member slot (same as the Python list)
    let mut by_index: Vec<(usize, &Vec<usize>)> = members.iter().enumerate().filter(|(_, m)| !m.is_empty()).collect();
    by_index.sort_by_key(|(i, _)| *i);
    let big: Vec<&Vec<usize>> =
        by_index.iter().filter(|(_, m)| m.len() >= MIN_CLUSTER_WINDOWS).map(|(_, m)| *m).collect();
    let small: Vec<&Vec<usize>> =
        by_index.iter().filter(|(_, m)| m.len() < MIN_CLUSTER_WINDOWS).map(|(_, m)| *m).collect();

    let mut labels = vec![String::new(); n];
    for (cid, m) in big.iter().enumerate() {
        for &i in m.iter() {
            labels[i] = format!("c{cid}");
        }
    }
    if !big.is_empty() && !small.is_empty() {
        let dim = embeddings[0].len();
        let cents: Vec<Vec<f32>> = big
            .iter()
            .map(|m| {
                let mut c = vec![0.0f32; dim];
                for &i in m.iter() {
                    for (x, e) in c.iter_mut().zip(&embeddings[i]) {
                        *x += e / m.len() as f32;
                    }
                }
                let norm = c.iter().map(|x| x * x).sum::<f32>().sqrt() + 1e-9;
                c.iter_mut().for_each(|x| *x /= norm);
                c
            })
            .collect();
        for m in &small {
            for &i in m.iter() {
                let mut sims: Vec<(usize, f32)> =
                    cents.iter().enumerate().map(|(k, c)| (k, dot(c, &embeddings[i]))).collect();
                sims.sort_by(|a, b| b.1.total_cmp(&a.1));
                let best = sims[0].1;
                let second = sims.get(1).map(|s| s.1).unwrap_or(-1.0);
                if best >= ASSIGN_SIM && best - second >= SMALL_MARGIN {
                    labels[i] = format!("c{}", sims[0].0);
                }
            }
        }
    } else if !small.is_empty() {
        for &i in small[0].iter() {
            labels[i] = "c0".into();
        }
    }
    labels
}

/// Map window labels onto the latest transcript version by overlap-weighted vote.
pub fn apply_to_db(meeting_id: &str, db: &Db, windows: &[(f64, f64)], labels: &[String]) -> Result<Vec<String>> {
    let max_version = db
        .query_one("SELECT MAX(version) FROM transcript_segments WHERE meeting_id = ?1", [meeting_id])?
        .and_then(|r| as_i64(&r[0]))
        .unwrap_or(1);
    let rows = db.query_rows(
        "SELECT id, speaker, start_time, end_time FROM transcript_segments WHERE meeting_id = ?1 AND version = ?2 ORDER BY start_time",
        rusqlite::params![meeting_id, max_version],
    )?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let mut first_time: HashMap<&str, f64> = HashMap::new();
    for (w, l) in windows.iter().zip(labels) {
        if !l.is_empty() {
            let e = first_time.entry(l.as_str()).or_insert(f64::INFINITY);
            *e = e.min(w.0);
        }
    }
    let mut cluster_ids: Vec<&str> =
        labels.iter().filter(|l| !l.is_empty()).map(String::as_str).collect::<BTreeSet<_>>().into_iter().collect();
    cluster_ids.sort_by(|a, b| first_time[a].total_cmp(&first_time[b]));
    let rename: HashMap<&str, String> = cluster_ids.iter().enumerate().map(|(k, c)| (*c, speaker_label(k))).collect();

    let mut changed = 0;
    for row in &rows {
        let (Some(seg_id), Some(s), Some(e)) = (as_i64(&row[0]), as_f64(&row[2]), as_f64(&row[3])) else {
            continue;
        };
        let mut votes: Vec<(&str, f64)> = vec![];
        for ((ws, we), l) in windows.iter().zip(labels) {
            if l.is_empty() {
                continue;
            }
            let overlap = e.min(*we) - s.max(*ws);
            if overlap > 0.0 {
                match votes.iter_mut().find(|(k, _)| *k == l.as_str()) {
                    Some(v) => v.1 += overlap,
                    None => votes.push((l.as_str(), overlap)),
                }
            }
        }
        let Some(winner) = votes.iter().fold(None::<(&str, f64)>, |acc, &(k, v)| match acc {
            Some((_, best)) if best >= v => acc,
            _ => Some((k, v)),
        }) else {
            continue;
        };
        let new_label = &rename[winner.0];
        let old = match &row[1] {
            Value::Null => None,
            v => Some(py_str(v)),
        };
        if old.as_deref() != Some(new_label.as_str()) {
            db.execute(
                "UPDATE transcript_segments SET speaker = ?1 WHERE id = ?2",
                rusqlite::params![new_label, seg_id],
            )?;
            changed += 1;
        }
    }
    tracing::info!("Recluster: rewrote {}/{} segments (meeting {})", changed, rows.len(), meeting_id);
    Ok(cluster_ids.iter().map(|c| rename[c].clone()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(v: Vec<f32>) -> Vec<f32> {
        let mut v = v;
        crate::diarization::embedding::l2_normalize(&mut v);
        v
    }

    #[test]
    fn cluster_windows_separates_two_voices() {
        let mut emb = vec![];
        for i in 0..6 {
            emb.push(unit(vec![1.0, 0.05 * i as f32, 0.0]));
        }
        for i in 0..6 {
            emb.push(unit(vec![0.0, 0.05 * i as f32, 1.0]));
        }
        let labels = cluster_windows(&emb);
        assert!(labels[..6].iter().all(|l| l == &labels[0]));
        assert!(labels[6..].iter().all(|l| l == &labels[6]));
        assert_ne!(labels[0], labels[6]);
        assert!(!labels[0].is_empty());
    }

    #[test]
    fn single_small_cluster_is_kept() {
        let labels = cluster_windows(&[unit(vec![1.0, 0.0])]);
        assert_eq!(labels, vec!["c0"]);
    }

    #[test]
    fn speech_regions_two_regions() {
        let sr = SAMPLING_RATE;
        let mut wav = vec![0.0f32; sr * 4];
        for (i, x) in wav.iter_mut().enumerate() {
            let t = i as f32 / sr as f32;
            if (0.5..1.5).contains(&t) || (2.5..3.5).contains(&t) {
                *x = 0.3 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            }
        }
        let regions = speech_regions(&wav);
        assert_eq!(regions.len(), 2);
        assert!((regions[0].0 as f64 / sr as f64 - 0.5).abs() < 0.1);
        assert!((regions[1].0 as f64 / sr as f64 - 2.5).abs() < 0.1);
    }

    #[test]
    fn apply_to_db_rewrites_and_renames_by_time() {
        let db = Db::open_in_memory().unwrap();
        db.execute("INSERT INTO meetings (id) VALUES ('m')", []).unwrap();
        for (s, e, v) in [(0.0, 2.0, 1), (2.0, 4.0, 1), (0.0, 2.0, 2), (2.0, 4.0, 2)] {
            db.execute(
                "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text, version) VALUES ('m', 'Speaker A', ?1, ?2, 't', ?3)",
                rusqlite::params![s, e, v],
            )
            .unwrap();
        }
        let windows = vec![(0.0, 2.0), (2.0, 4.0)];
        let labels = vec!["c1".to_string(), "c0".to_string()];
        let speakers = apply_to_db("m", &db, &windows, &labels).unwrap();
        assert_eq!(speakers, vec!["Speaker A", "Speaker B"]);
        let rows =
            db.query_rows("SELECT speaker, version FROM transcript_segments ORDER BY version, start_time", []).unwrap();
        let got: Vec<String> = rows.iter().map(|r| py_str(&r[0])).collect();
        assert_eq!(got, vec!["Speaker A", "Speaker A", "Speaker A", "Speaker B"]);
    }

    #[tokio::test]
    async fn recluster_skips_without_engine_or_file() {
        use crate::diarization::speaker::tests::FakeEmbedder;
        let db = Db::open_in_memory().unwrap();
        let off = std::sync::Arc::new(FakeEmbedder { available: false, error: None, vector: None });
        assert!(recluster_meeting("m", &db, off, None).await.is_empty());
        let on = std::sync::Arc::new(FakeEmbedder { available: true, error: None, vector: None });
        assert!(recluster_meeting("m", &db, on, Some(Path::new("/nonexistent.wav"))).await.is_empty());
    }
}
