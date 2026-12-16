//! Dual-channel capture (system loopback + microphone) with per-channel device fallback,
//! manual device switching during recording, mixing, WAV persistence and a PCM16 buffer
//! consumed by the pipeline.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};

use super::device::{DeviceBackend, DeviceInfo, Recorder};
use crate::wav::WavWriter;

pub const SIGNAL_THRESHOLD_RMS: f64 = 0.001;
const LOOPBACK_QUEUE_MAX: usize = 10;

/// `(device_type, old_name, new_name)`
pub type SwitchCallback = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DeviceSignalInfo {
    pub device_id: String,
    pub device_name: String,
    pub has_signal: bool,
    pub rms_level: f64,
    pub is_loopback: bool,
}

/// Capture interface used by routes and the pipeline (mockable in tests).
#[async_trait]
pub trait AudioSource: Send + Sync {
    fn list_devices(&self) -> Vec<Value>;
    fn scan_devices_for_signal(&self, device_type: &str, duration: f64) -> Vec<DeviceSignalInfo>;
    fn signal_stats(&self) -> Value;
    fn set_device_switch_callback(&self, cb: Option<SwitchCallback>);
    fn start(&self, meeting_id: &str) -> Result<()>;
    fn stop(&self);
    fn pause(&self);
    fn resume(&self);
    fn is_active(&self) -> bool;
    async fn read_chunk(&self, timeout: Duration) -> Option<Vec<u8>>;
    fn switch_device(&self, device_type: &str, device_id: &str) -> bool;
    fn loopback_device_name(&self) -> String;
    fn input_device_name(&self) -> String;
}

struct Inner {
    backend: Arc<dyn DeviceBackend>,
    recordings_dir: std::path::PathBuf,
    sample_rate: u32,
    chunk_size: usize,
    active: AtomicBool,
    paused: AtomicBool,
    restart: AtomicBool,
    generation: AtomicU64,
    loopback_dev: Mutex<Option<DeviceInfo>>,
    input_dev: Mutex<Option<DeviceInfo>>,
    buffer: Mutex<Vec<u8>>,
    wave: Mutex<Option<WavWriter>>,
    rms: Mutex<(f64, f64)>,
    callback: Mutex<Option<SwitchCallback>>,
    last_notified: Mutex<HashMap<String, String>>,
}

pub struct AudioCapture {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn rms(data: &[f32]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    (data.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / data.len() as f64).sqrt()
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

fn name_of(d: &Option<DeviceInfo>) -> String {
    d.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "none".into())
}

impl AudioCapture {
    pub fn new(backend: Arc<dyn DeviceBackend>, recordings_dir: std::path::PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                recordings_dir,
                sample_rate: 16000,
                chunk_size: 1600,
                active: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                restart: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                loopback_dev: Mutex::new(None),
                input_dev: Mutex::new(None),
                buffer: Mutex::new(Vec::new()),
                wave: Mutex::new(None),
                rms: Mutex::new((0.0, 0.0)),
                callback: Mutex::new(None),
                last_notified: Mutex::new(HashMap::new()),
            }),
            thread: Mutex::new(None),
        }
    }

    fn test_device_signal(&self, dev: &DeviceInfo, duration: f64, speaker_ids: &[String]) -> DeviceSignalInfo {
        let frames = (self.inner.sample_rate as f64 * duration) as usize;
        let level = self
            .inner
            .backend
            .open(dev, self.inner.sample_rate)
            .and_then(|mut rec| rec.read(frames, Duration::from_secs_f64(duration + 1.0)))
            .map(|d| d.map(|d| rms(&d)).unwrap_or(0.0))
            .unwrap_or_else(|e| {
                tracing::debug!("Test device {} failed: {}", dev.name, e);
                0.0
            });
        DeviceSignalInfo {
            device_id: dev.id.clone(),
            device_name: dev.name.clone(),
            has_signal: level > SIGNAL_THRESHOLD_RMS,
            rms_level: round6(level),
            is_loopback: speaker_ids.contains(&dev.id),
        }
    }
}

impl Inner {
    fn loopback_devices(&self) -> Result<Vec<DeviceInfo>> {
        let speaker_ids: Vec<String> = self.backend.speakers()?.into_iter().map(|s| s.id).collect();
        Ok(self.backend.microphones(true)?.into_iter().filter(|m| speaker_ids.contains(&m.id)).collect())
    }

    /// Default system-audio source: default speaker's loopback, else the first loopback.
    fn default_loopback(&self) -> Option<DeviceInfo> {
        let devices = self.loopback_devices().ok()?;
        if let Ok(Some(def)) = self.backend.default_speaker() {
            if let Some(d) = devices.iter().find(|d| d.id == def.id) {
                return Some(d.clone());
            }
        }
        devices.into_iter().next()
    }

    /// Candidates in priority order: current selection first, then every other device.
    fn device_candidates(&self, device_type: &str) -> Vec<DeviceInfo> {
        let mut candidates = vec![];
        let current = if device_type == "loopback" {
            self.loopback_dev.lock().unwrap().clone()
        } else {
            self.input_dev.lock().unwrap().clone()
        };
        if let Some(c) = current {
            candidates.push(c);
        }
        let devices = if device_type == "loopback" { self.loopback_devices() } else { self.backend.microphones(false) };
        match devices {
            Ok(list) => {
                for d in list {
                    if candidates.iter().all(|c| c.id != d.id) {
                        candidates.push(d);
                    }
                }
            }
            Err(e) => tracing::warn!("List {} device candidates failed: {}", device_type, e),
        }
        candidates
    }

    fn open_first(&self, device_type: &str, candidates: &[DeviceInfo]) -> Option<(Box<dyn Recorder>, DeviceInfo)> {
        for dev in candidates {
            match self.backend.open(dev, self.sample_rate) {
                Ok(rec) => return Some((rec, dev.clone())),
                Err(e) => tracing::error!("Open {} device '{}' failed: {}", device_type, dev.name, e),
            }
        }
        None
    }

    fn fire_device_switched(&self, device_type: &str, old: &str, new: &str, only_on_change: bool) {
        {
            let mut last = self.last_notified.lock().unwrap();
            if only_on_change && last.get(device_type).map(String::as_str) == Some(new) {
                return;
            }
            last.insert(device_type.to_string(), new.to_string());
        }
        if let Some(cb) = self.callback.lock().unwrap().clone() {
            cb(device_type, old, new);
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        self.active.load(Ordering::SeqCst) && self.generation.load(Ordering::SeqCst) == generation
    }

    fn capture_loop(self: Arc<Self>, generation: u64) {
        let mut chunk_count: u64 = 0;
        let mut loopback_timeouts: u64 = 0;
        let mut restart_errors = 0u32;
        while self.is_current(generation) {
            // Loopback is opened on its own reader thread (blocking reads when nothing plays)
            let queue: Arc<Mutex<VecDeque<Vec<f32>>>> = Arc::new(Mutex::new(VecDeque::new()));
            let reader_active = Arc::new(AtomicBool::new(true));
            let (opened_tx, opened_rx) = std::sync::mpsc::sync_channel::<Option<DeviceInfo>>(1);
            let reader = {
                let me = self.clone();
                let queue = queue.clone();
                let reader_active = reader_active.clone();
                let candidates = self.device_candidates("loopback");
                std::thread::spawn(move || {
                    let Some((mut rec, dev)) = me.open_first("loopback", &candidates) else {
                        let _ = opened_tx.send(None);
                        return;
                    };
                    let _ = opened_tx.send(Some(dev));
                    while reader_active.load(Ordering::SeqCst) {
                        match rec.read(me.chunk_size, Duration::from_millis(200)) {
                            Ok(Some(data)) => {
                                let mut q = queue.lock().unwrap();
                                if q.len() >= LOOPBACK_QUEUE_MAX {
                                    q.pop_front();
                                }
                                q.push_back(data);
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                })
            };
            let loopback_dev = opened_rx.recv().ok().flatten();
            let input_candidates = self.device_candidates("input");
            let input = self.open_first("input", &input_candidates);

            if loopback_dev.is_none() && input.is_none() {
                let _ = reader.join();
                restart_errors += 1;
                tracing::error!(
                    "Capture loop restart error (#{}): no audio device could be opened (loopback & input both failed)",
                    restart_errors
                );
                std::thread::sleep(Duration::from_secs_f64(if restart_errors <= 3 { 0.5 } else { 5.0 }));
                continue;
            }

            let old_loopback = name_of(&self.loopback_dev.lock().unwrap());
            let old_input = name_of(&self.input_dev.lock().unwrap());
            match &loopback_dev {
                Some(dev) => {
                    let changed = self.loopback_dev.lock().unwrap().as_ref().map(|d| d.id != dev.id).unwrap_or(true);
                    if changed {
                        tracing::info!("Loopback device auto-fallback: {} -> {}", old_loopback, dev.name);
                        self.fire_device_switched("loopback", &old_loopback, &dev.name, true);
                    }
                    *self.loopback_dev.lock().unwrap() = Some(dev.clone());
                }
                None => {
                    tracing::warn!("Capture degraded: no loopback device available, capturing microphone only");
                    self.fire_device_switched("loopback", &old_loopback, "none", true);
                }
            }
            let (mut input_rec, input_dev) = match input {
                Some((r, d)) => (Some(r), Some(d)),
                None => (None, None),
            };
            match &input_dev {
                Some(dev) => {
                    let changed = self.input_dev.lock().unwrap().as_ref().map(|d| d.id != dev.id).unwrap_or(true);
                    if changed {
                        tracing::info!("Input device auto-fallback: {} -> {}", old_input, dev.name);
                        self.fire_device_switched("input", &old_input, &dev.name, true);
                    }
                    *self.input_dev.lock().unwrap() = Some(dev.clone());
                }
                None => {
                    tracing::warn!("Capture degraded: no input device available, capturing loopback only");
                    self.fire_device_switched("input", &old_input, "none", true);
                }
            }
            restart_errors = 0;
            tracing::info!("Capture loop started, loopback={}, input={}", name_of(&loopback_dev), name_of(&input_dev));

            while self.is_current(generation) {
                if self.paused.load(Ordering::SeqCst) {
                    if let Some(r) = input_rec.as_mut() {
                        r.flush();
                    }
                    queue.lock().unwrap().clear();
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let mic_data = match input_rec.as_mut() {
                    Some(r) => match r.read(self.chunk_size, Duration::from_secs(1)) {
                        Ok(Some(d)) => d,
                        Ok(None) => continue,
                        Err(e) => {
                            tracing::error!("Capture error: {}", e);
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    },
                    None => {
                        // Loopback only: pace on the loopback queue so silence keeps real time
                        let deadline = std::time::Instant::now() + Duration::from_millis(100);
                        while queue.lock().unwrap().is_empty()
                            && std::time::Instant::now() < deadline
                            && self.is_current(generation)
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        vec![0.0; self.chunk_size]
                    }
                };
                let loopback_data = queue.lock().unwrap().pop_front();
                let loopback_has_data = loopback_data.as_ref().is_some_and(|d| d.iter().any(|x| *x != 0.0));
                if !loopback_has_data {
                    loopback_timeouts += 1;
                }
                let mixed: Vec<f32> = match (&loopback_data, loopback_has_data, input_rec.is_some()) {
                    (Some(lb), true, true) => {
                        let n = lb.len().min(mic_data.len());
                        (0..n).map(|i| lb[i] * 0.6 + mic_data[i] * 0.4).collect()
                    }
                    (Some(lb), true, false) => lb.clone(),
                    _ => mic_data.clone(),
                };
                let mic_rms = rms(&mic_data);
                if chunk_count.is_multiple_of(100) {
                    tracing::info!(
                        "Signal level: mic_rms={:.4} mixed_rms={:.4}, loopback={}",
                        mic_rms,
                        rms(&mixed),
                        if loopback_has_data { "yes" } else { "timeout" }
                    );
                }
                *self.rms.lock().unwrap() =
                    (if loopback_has_data { rms(loopback_data.as_deref().unwrap_or(&[])) } else { 0.0 }, mic_rms);

                if self.restart.swap(false, Ordering::SeqCst) {
                    tracing::info!("Recorder restart triggered by manual device switch");
                    break;
                }

                let pcm: Vec<u8> =
                    mixed.iter().flat_map(|x| ((x.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect();
                self.buffer.lock().unwrap().extend_from_slice(&pcm);
                if let Some(w) = self.wave.lock().unwrap().as_mut() {
                    if let Err(e) = w.write_pcm(&pcm) {
                        tracing::error!("Capture error: {}", e);
                    }
                }
                chunk_count += 1;
                if chunk_count % 50 == 1 {
                    tracing::info!(
                        "Capture chunk #{}, buffer_size={} bytes",
                        chunk_count,
                        self.buffer.lock().unwrap().len()
                    );
                }
            }
            reader_active.store(false, Ordering::SeqCst);
            drop(input_rec);
            let _ = reader.join();
        }
        tracing::info!("Capture loop finished: {} chunks, {} loopback timeouts", chunk_count, loopback_timeouts);
    }
}

#[async_trait]
impl AudioSource for AudioCapture {
    fn list_devices(&self) -> Vec<Value> {
        let result = (|| -> Result<Vec<Value>> {
            let speaker_ids: Vec<String> = self.inner.backend.speakers()?.into_iter().map(|s| s.id).collect();
            Ok(self
                .inner
                .backend
                .microphones(true)?
                .into_iter()
                .map(|m| json!({"id": m.id, "name": m.name, "channels": m.channels, "is_loopback": speaker_ids.contains(&m.id)}))
                .collect())
        })();
        result.unwrap_or_else(|e| {
            tracing::warn!("Failed to list devices: {}", e);
            vec![]
        })
    }

    fn scan_devices_for_signal(&self, device_type: &str, duration: f64) -> Vec<DeviceSignalInfo> {
        let mut results = vec![];
        let speaker_ids: Vec<String> =
            self.inner.backend.speakers().map(|s| s.into_iter().map(|d| d.id).collect()).unwrap_or_default();
        if matches!(device_type, "loopback" | "all") {
            for d in self.inner.loopback_devices().unwrap_or_default() {
                results.push(self.test_device_signal(&d, duration, &speaker_ids));
            }
        }
        if matches!(device_type, "input" | "all") {
            for d in self.inner.backend.microphones(false).unwrap_or_default() {
                results.push(self.test_device_signal(&d, duration, &speaker_ids));
            }
        }
        results.sort_by(|a, b| b.rms_level.total_cmp(&a.rms_level));
        results
    }

    fn signal_stats(&self) -> Value {
        let (lb, mic) = *self.inner.rms.lock().unwrap();
        json!({"loopback_rms": round6(lb), "mic_rms": round6(mic)})
    }

    fn set_device_switch_callback(&self, cb: Option<SwitchCallback>) {
        *self.inner.callback.lock().unwrap() = cb;
        self.inner.last_notified.lock().unwrap().clear();
    }

    fn start(&self, meeting_id: &str) -> Result<()> {
        let inner = &self.inner;
        inner.buffer.lock().unwrap().clear();
        *inner.rms.lock().unwrap() = (0.0, 0.0);
        inner.restart.store(false, Ordering::SeqCst);
        inner.paused.store(false, Ordering::SeqCst);

        // Device choice persists across recordings; pick system defaults on first use
        if inner.loopback_dev.lock().unwrap().is_none() {
            let d = inner.default_loopback();
            if let Some(d) = &d {
                tracing::info!("Using default loopback device: {}", d.name);
            }
            *inner.loopback_dev.lock().unwrap() = d;
        }
        if inner.input_dev.lock().unwrap().is_none() {
            match inner.backend.default_microphone() {
                Ok(d) => {
                    if let Some(d) = &d {
                        tracing::info!("Using default microphone: {}", d.name);
                    }
                    *inner.input_dev.lock().unwrap() = d;
                }
                Err(e) => tracing::warn!("Microphone not available: {}", e),
            }
        }

        let dir = inner.recordings_dir.clone();
        std::fs::create_dir_all(&dir)?;
        let writer = WavWriter::create(&dir.join(format!("{meeting_id}.wav")), inner.sample_rate)?;
        if let Some(old) = inner.wave.lock().unwrap().replace(writer) {
            let _ = old.finalize();
        }

        let generation = inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        inner.active.store(true, Ordering::SeqCst);
        let me = inner.clone();
        let handle =
            std::thread::Builder::new().name("memo-capture".into()).spawn(move || me.capture_loop(generation))?;
        *self.thread.lock().unwrap() = Some(handle);
        tracing::info!("Recording started for meeting {}", meeting_id);
        Ok(())
    }

    fn stop(&self) {
        // Finalize before deactivating: the pipeline re-reads the WAV as soon as `is_active()` turns false
        if let Some(w) = self.inner.wave.lock().unwrap().take() {
            if let Err(e) = w.finalize() {
                tracing::error!("Failed to finalize recording: {}", e);
            }
        }
        self.inner.active.store(false, Ordering::SeqCst);
        tracing::info!("Recording stopped");
    }

    fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
    }

    fn resume(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
    }

    fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::SeqCst)
    }

    async fn read_chunk(&self, timeout: Duration) -> Option<Vec<u8>> {
        let need = self.inner.chunk_size * 2;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let len = self.inner.buffer.lock().unwrap().len();
            if len >= need || !self.is_active() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut buf = self.inner.buffer.lock().unwrap();
        if buf.is_empty() {
            return None;
        }
        let take = need.min(buf.len());
        Some(buf.drain(..take).collect())
    }

    fn switch_device(&self, device_type: &str, device_id: &str) -> bool {
        if !matches!(device_type, "loopback" | "input") {
            tracing::warn!("switch_device: invalid device_type={}", device_type);
            return false;
        }
        let inner = &self.inner;
        let slot = if device_type == "loopback" { &inner.loopback_dev } else { &inner.input_dev };
        let old_name = name_of(&slot.lock().unwrap());
        let new_dev = if !device_id.is_empty() {
            let list = if device_type == "loopback" {
                inner.backend.microphones(true)
            } else {
                inner.backend.microphones(false)
            };
            match list.ok().and_then(|l| l.into_iter().find(|d| d.id == device_id)) {
                Some(d) => Some(d),
                None => {
                    tracing::warn!("switch_device: device_id={} not found", device_id);
                    return false;
                }
            }
        } else if device_type == "loopback" {
            inner.default_loopback()
        } else {
            inner.backend.default_microphone().ok().flatten()
        };
        let Some(new_dev) = new_dev else {
            tracing::warn!("switch_device: no device available for {}", device_type);
            return false;
        };
        tracing::info!("Manual switch {}: {} -> {}", device_type, old_name, new_dev.name);
        let new_name = new_dev.name.clone();
        *slot.lock().unwrap() = Some(new_dev);
        inner.fire_device_switched(device_type, &old_name, &new_name, false);
        inner.restart.store(true, Ordering::SeqCst);
        true
    }

    fn loopback_device_name(&self) -> String {
        name_of(&self.inner.loopback_dev.lock().unwrap())
    }

    fn input_device_name(&self) -> String {
        name_of(&self.inner.input_dev.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Fake backend: devices by id; ids listed in `broken` fail to open.
    struct FakeBackend {
        speakers: Vec<DeviceInfo>,
        mics: Vec<DeviceInfo>,
        broken: Mutex<Vec<String>>,
        value: f32,
        opens: AtomicUsize,
    }

    struct FakeRecorder(f32);

    impl Recorder for FakeRecorder {
        fn read(&mut self, frames: usize, _t: Duration) -> Result<Option<Vec<f32>>> {
            std::thread::sleep(Duration::from_millis(5));
            Ok(Some(vec![self.0; frames]))
        }
        fn flush(&mut self) {}
    }

    fn dev(id: &str, lb: bool) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: format!("{id}-name"), channels: 2, is_loopback: lb }
    }

    impl DeviceBackend for FakeBackend {
        fn speakers(&self) -> Result<Vec<DeviceInfo>> {
            Ok(self.speakers.clone())
        }
        fn microphones(&self, include_loopback: bool) -> Result<Vec<DeviceInfo>> {
            let mut v = self.mics.clone();
            if include_loopback {
                v.extend(self.speakers.iter().map(|s| DeviceInfo { is_loopback: true, ..s.clone() }));
            }
            Ok(v)
        }
        fn default_speaker(&self) -> Result<Option<DeviceInfo>> {
            Ok(self.speakers.first().cloned())
        }
        fn default_microphone(&self) -> Result<Option<DeviceInfo>> {
            Ok(self.mics.first().cloned())
        }
        fn open(&self, device: &DeviceInfo, _sr: u32) -> Result<Box<dyn Recorder>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self.broken.lock().unwrap().contains(&device.id) {
                anyhow::bail!("AssertionError");
            }
            Ok(Box::new(FakeRecorder(self.value)))
        }
    }

    fn backend(broken: &[&str]) -> Arc<FakeBackend> {
        Arc::new(FakeBackend {
            speakers: vec![dev("spk1", false), dev("spk2", false)],
            mics: vec![dev("mic1", false), dev("mic2", false)],
            broken: Mutex::new(broken.iter().map(|s| s.to_string()).collect()),
            value: 0.5,
            opens: AtomicUsize::new(0),
        })
    }

    fn recorder_events(cap: &AudioCapture) -> Arc<Mutex<Vec<(String, String, String)>>> {
        let events = Arc::new(Mutex::new(vec![]));
        let e2 = events.clone();
        cap.set_device_switch_callback(Some(Arc::new(move |t: &str, o: &str, n: &str| {
            e2.lock().unwrap().push((t.into(), o.into(), n.into()))
        })));
        events
    }

    #[test]
    fn candidates_put_current_first() {
        let cap = AudioCapture::new(backend(&[]), std::env::temp_dir());
        *cap.inner.input_dev.lock().unwrap() = Some(dev("mic2", false));
        let ids: Vec<String> = cap.inner.device_candidates("input").into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["mic2", "mic1"]);
    }

    #[test]
    fn open_first_falls_back_and_reports_none() {
        let cap = AudioCapture::new(backend(&["mic1"]), std::env::temp_dir());
        let c = cap.inner.device_candidates("input");
        assert_eq!(cap.inner.open_first("input", &c).unwrap().1.id, "mic2");
        let cap = AudioCapture::new(backend(&["mic1", "mic2"]), std::env::temp_dir());
        let c = cap.inner.device_candidates("input");
        assert!(cap.inner.open_first("input", &c).is_none());
    }

    #[tokio::test]
    async fn capture_auto_fallback_mixes_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let cap = AudioCapture::new(backend(&["mic1"]), dir.path().into());
        let events = recorder_events(&cap);
        cap.start("m1").unwrap();
        let chunk = cap.read_chunk(Duration::from_secs(3)).await.expect("audio chunk");
        assert_eq!(chunk.len(), 3200);
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
        assert!(sample > 16000, "mixed loopback+mic sample {sample}");
        cap.stop();
        assert_eq!(cap.input_device_name(), "mic2-name");
        assert!(events.lock().unwrap().iter().any(|e| e.0 == "input" && e.2 == "mic2-name"));
    }

    #[tokio::test]
    async fn capture_degraded_loopback_only() {
        let dir = tempfile::tempdir().unwrap();
        let cap = AudioCapture::new(backend(&["mic1", "mic2"]), dir.path().into());
        let events = recorder_events(&cap);
        cap.start("m2").unwrap();
        assert!(cap.read_chunk(Duration::from_secs(3)).await.is_some());
        cap.stop();
        assert!(events.lock().unwrap().iter().any(|e| e.0 == "input" && e.2 == "none"));
    }

    #[test]
    fn manual_switch_always_notifies_and_requests_restart() {
        let cap = AudioCapture::new(backend(&[]), std::env::temp_dir());
        let events = recorder_events(&cap);
        assert!(cap.switch_device("input", "mic2"));
        assert!(cap.switch_device("input", "mic2"));
        assert_eq!(events.lock().unwrap().len(), 2);
        assert!(cap.inner.restart.load(Ordering::SeqCst));
        assert!(!cap.switch_device("input", "nope"));
        assert!(!cap.switch_device("bogus", ""));
    }

    #[test]
    fn auto_notifications_are_deduplicated() {
        let cap = AudioCapture::new(backend(&[]), std::env::temp_dir());
        let events = recorder_events(&cap);
        cap.inner.fire_device_switched("input", "a", "b", true);
        cap.inner.fire_device_switched("input", "a", "b", true);
        cap.inner.fire_device_switched("input", "b", "b", false);
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    #[test]
    fn scan_reports_signal_sorted() {
        let cap = AudioCapture::new(backend(&["spk2"]), std::env::temp_dir());
        let res = cap.scan_devices_for_signal("all", 0.01);
        assert_eq!(res.len(), 4);
        assert!(res[0].has_signal);
        let broken = res.iter().find(|r| r.device_id == "spk2").unwrap();
        assert!(!broken.has_signal && broken.is_loopback);
        assert_eq!(res.last().unwrap().rms_level, 0.0);
    }

    #[test]
    fn initial_signal_stats_are_zero() {
        let cap = AudioCapture::new(backend(&[]), std::env::temp_dir());
        assert_eq!(cap.signal_stats(), json!({"loopback_rms": 0.0, "mic_rms": 0.0}));
    }
}
