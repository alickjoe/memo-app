//! Minimal WAV helpers mirroring Python's `wave` module semantics:
//! the reader returns raw PCM frame bytes, the writer streams 16-bit mono PCM.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{anyhow, bail, Result};

pub struct WavData {
    pub frames: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_width: u16,
}

/// Read a PCM WAV file (format tag 1 or WAVE_FORMAT_EXTENSIBLE) and return the raw data bytes.
pub fn read_wav(path: &Path) -> Result<WavData> {
    let mut buf = Vec::new();
    File::open(path)?.read_to_end(&mut buf)?;
    parse_wav(&buf)
}

pub fn parse_wav(buf: &[u8]) -> Result<WavData> {
    if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        bail!("file does not start with RIFF id");
    }
    let mut pos = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into()?) as usize;
        let body_start = pos + 8;
        let body_end = (body_start + size).min(buf.len());
        let body = &buf[body_start..body_end];
        if id == b"fmt " {
            if body.len() < 16 {
                bail!("bad fmt chunk");
            }
            let tag = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let rate = u32::from_le_bytes(body[4..8].try_into()?);
            let bits = u16::from_le_bytes([body[14], body[15]]);
            if tag != 1 && tag != 0xFFFE {
                bail!("unknown format: {tag}");
            }
            fmt = Some((tag, channels, rate, bits));
        } else if id == b"data" {
            let (_, channels, rate, bits) = fmt.ok_or_else(|| anyhow!("data chunk before fmt chunk"))?;
            let width = bits.div_ceil(8);
            let frame = (width as usize * channels as usize).max(1);
            let usable = body.len() / frame * frame;
            return Ok(WavData { frames: body[..usable].to_vec(), sample_rate: rate, channels, sample_width: width });
        }
        pos = body_start + size + (size & 1);
    }
    bail!("data chunk not found")
}

/// Encode PCM16 mono bytes as an in-memory WAV file.
pub fn encode_wav_pcm16(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    write_header(&mut out, sample_rate, pcm.len() as u32).expect("in-memory write");
    out.extend_from_slice(pcm);
    out
}

fn write_header<W: Write>(w: &mut W, sample_rate: u32, data_len: u32) -> std::io::Result<()> {
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_len).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&(sample_rate * 2).to_le_bytes())?;
    w.write_all(&2u16.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_len.to_le_bytes())?;
    Ok(())
}

/// Streaming 16-bit mono WAV writer; sizes are patched on `finalize`.
pub struct WavWriter {
    file: BufWriter<File>,
    sample_rate: u32,
    data_len: u32,
}

impl WavWriter {
    pub fn create(path: &Path, sample_rate: u32) -> Result<Self> {
        let mut file = BufWriter::new(File::create(path)?);
        write_header(&mut file, sample_rate, 0)?;
        Ok(Self { file, sample_rate, data_len: 0 })
    }

    pub fn write_pcm(&mut self, pcm: &[u8]) -> Result<()> {
        self.file.write_all(pcm)?;
        self.data_len = self.data_len.saturating_add(pcm.len() as u32);
        Ok(())
    }

    pub fn finalize(mut self) -> Result<()> {
        self.file.flush()?;
        let mut f = self.file.into_inner().map_err(|e| anyhow!(e.to_string()))?;
        f.seek(SeekFrom::Start(0))?;
        write_header(&mut f, self.sample_rate, self.data_len)?;
        f.flush()?;
        Ok(())
    }
}

/// PCM16 little-endian bytes → i16 samples.
pub fn pcm16_samples(bytes: &[u8]) -> impl Iterator<Item = i16> + '_ {
    bytes.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_writer_and_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let mut w = WavWriter::create(&path, 16000).unwrap();
        w.write_pcm(&[1, 0, 2, 0, 3, 0]).unwrap();
        w.finalize().unwrap();
        let data = read_wav(&path).unwrap();
        assert_eq!(data.sample_rate, 16000);
        assert_eq!(data.channels, 1);
        assert_eq!(data.frames, vec![1, 0, 2, 0, 3, 0]);
    }
}
