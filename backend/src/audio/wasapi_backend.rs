//! WASAPI backend (Windows): microphones = capture endpoints, system audio = loopback of
//! render endpoints. Streams are opened in shared mode with AUTOCONVERTPCM and a float32
//! format we construct ourselves, so endpoints whose mix format is 16-bit PCM (Bluetooth
//! HFP, some OEM virtual devices) open fine — the issue the Python `sc_pcm_patch` worked around.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use wasapi::{
    AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};

use super::device::{DeviceBackend, DeviceInfo, Recorder};

pub struct WasapiBackend;

fn com_init() {
    // Idempotent per thread; RPC_E_CHANGED_MODE is harmless for our usage.
    let _ = wasapi::initialize_mta();
}

fn info(device: &Device, is_loopback: bool) -> Result<DeviceInfo> {
    let channels = device.get_device_format().map(|f| f.get_nchannels()).unwrap_or(2);
    Ok(DeviceInfo {
        id: device.get_id().map_err(|e| anyhow!("{e}"))?,
        name: device.get_friendlyname().unwrap_or_else(|_| "Unknown device".into()),
        channels,
        is_loopback,
    })
}

fn list(direction: Direction, is_loopback: bool) -> Result<Vec<DeviceInfo>> {
    com_init();
    let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("{e}"))?;
    let collection = enumerator.get_device_collection(direction).map_err(|e| anyhow!("{e}"))?;
    let mut out = vec![];
    for device in &collection {
        match device.map_err(|e| anyhow!("{e}")).and_then(|d| info(&d, is_loopback)) {
            Ok(i) => out.push(i),
            Err(e) => tracing::debug!("Skipping audio endpoint: {}", e),
        }
    }
    Ok(out)
}

fn default_device(direction: Direction, is_loopback: bool) -> Result<Option<DeviceInfo>> {
    com_init();
    let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("{e}"))?;
    match enumerator.get_default_device(direction) {
        Ok(d) => Ok(Some(info(&d, is_loopback)?)),
        Err(_) => Ok(None),
    }
}

impl DeviceBackend for WasapiBackend {
    fn speakers(&self) -> Result<Vec<DeviceInfo>> {
        list(Direction::Render, false)
    }

    fn microphones(&self, include_loopback: bool) -> Result<Vec<DeviceInfo>> {
        let mut mics = list(Direction::Capture, false)?;
        if include_loopback {
            mics.extend(list(Direction::Render, true)?);
        }
        Ok(mics)
    }

    fn default_speaker(&self) -> Result<Option<DeviceInfo>> {
        default_device(Direction::Render, true)
    }

    fn default_microphone(&self) -> Result<Option<DeviceInfo>> {
        default_device(Direction::Capture, false)
    }

    fn open(&self, device: &DeviceInfo, sample_rate: u32) -> Result<Box<dyn Recorder>> {
        com_init();
        let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("{e}"))?;
        let dev = enumerator.get_device(&device.id).map_err(|e| anyhow!("{e}"))?;
        let mut client = dev.get_iaudioclient().map_err(|e| anyhow!("{e}"))?;
        let channels = client.get_mixformat().map(|f| f.get_nchannels()).unwrap_or(device.channels).max(1) as usize;
        let format = WaveFormat::new(32, 32, SampleType::Float, sample_rate as usize, channels, None);
        let mode = StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 10_000_000 };
        // Capture direction on a render endpoint = loopback (handled by wasapi)
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(|e| anyhow!("initialize '{}': {e}", device.name))?;
        let capture = client.get_audiocaptureclient().map_err(|e| anyhow!("{e}"))?;
        client.start_stream().map_err(|e| anyhow!("{e}"))?;
        Ok(Box::new(WasapiRecorder { client, capture, channels, pending: VecDeque::new() }))
    }
}

struct WasapiRecorder {
    client: AudioClient,
    capture: AudioCaptureClient,
    channels: usize,
    pending: VecDeque<u8>,
}

impl WasapiRecorder {
    fn pull(&mut self) -> Result<()> {
        loop {
            match self.capture.get_next_packet_size().map_err(|e| anyhow!("{e}"))? {
                Some(n) if n > 0 => {
                    self.capture.read_from_device_to_deque(&mut self.pending).map_err(|e| anyhow!("{e}"))?;
                }
                _ => return Ok(()),
            }
        }
    }
}

impl Recorder for WasapiRecorder {
    fn read(&mut self, frames: usize, timeout: Duration) -> Result<Option<Vec<f32>>> {
        let frame_bytes = 4 * self.channels;
        let need = frames * frame_bytes;
        let deadline = Instant::now() + timeout;
        while self.pending.len() < need {
            self.pull()?;
            if self.pending.len() >= need {
                break;
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let bytes: Vec<u8> = self.pending.drain(..need).collect();
        let mono = bytes
            .chunks_exact(frame_bytes)
            .map(|frame| {
                let sum: f32 = frame.as_chunks::<4>().0.iter().map(|s| f32::from_le_bytes(*s)).sum();
                sum / self.channels as f32
            })
            .collect();
        Ok(Some(mono))
    }

    fn flush(&mut self) {
        let _ = self.pull();
        self.pending.clear();
    }
}

impl Drop for WasapiRecorder {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}
