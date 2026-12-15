//! Audio device abstraction. The Windows implementation uses WASAPI (loopback for
//! system audio + capture endpoints for microphones); other platforms get a no-device
//! backend (the app ships for Windows only, tests use a fake backend).

use std::time::Duration;

use anyhow::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub channels: u16,
    pub is_loopback: bool,
}

/// An opened capture stream producing mono f32 samples at the requested rate.
/// Created and used on a single thread (WASAPI COM objects are not `Send`).
pub trait Recorder {
    /// Read exactly `frames` mono samples, waiting up to `timeout`. `Ok(None)` on timeout
    /// (partial data stays buffered).
    fn read(&mut self, frames: usize, timeout: Duration) -> Result<Option<Vec<f32>>>;
    /// Drop any buffered/pending audio (used while paused).
    fn flush(&mut self);
}

pub trait DeviceBackend: Send + Sync + 'static {
    /// Render endpoints (their loopback streams capture system audio).
    fn speakers(&self) -> Result<Vec<DeviceInfo>>;
    /// Capture endpoints; with `include_loopback` also the loopback of every speaker.
    fn microphones(&self, include_loopback: bool) -> Result<Vec<DeviceInfo>>;
    fn default_speaker(&self) -> Result<Option<DeviceInfo>>;
    fn default_microphone(&self) -> Result<Option<DeviceInfo>>;
    fn open(&self, device: &DeviceInfo, sample_rate: u32) -> Result<Box<dyn Recorder>>;
}

pub struct NullBackend;

impl DeviceBackend for NullBackend {
    fn speakers(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![])
    }
    fn microphones(&self, _include_loopback: bool) -> Result<Vec<DeviceInfo>> {
        Ok(vec![])
    }
    fn default_speaker(&self) -> Result<Option<DeviceInfo>> {
        Ok(None)
    }
    fn default_microphone(&self) -> Result<Option<DeviceInfo>> {
        Ok(None)
    }
    fn open(&self, device: &DeviceInfo, _sample_rate: u32) -> Result<Box<dyn Recorder>> {
        anyhow::bail!("audio capture is not supported on this platform ({})", device.name)
    }
}

/// Platform default backend.
pub fn default_backend() -> std::sync::Arc<dyn DeviceBackend> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(super::wasapi_backend::WasapiBackend)
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(NullBackend)
    }
}
