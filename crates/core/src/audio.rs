#[cfg(feature = "audio")]
use std::collections::VecDeque;
#[cfg(feature = "audio")]
use std::sync::mpsc::{self, Receiver};
#[cfg(feature = "audio")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "audio")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Decodes one ITU-T G.711 μ-law (PCMU) byte into normalized `f32` in `[-1.0, 1.0]`.
#[inline]
pub fn decode_mulaw_sample(u_val: u8) -> f32 {
    let u = !u_val;
    let sign = u & 0x80;
    let exponent = ((u >> 4) & 0x07) as i32;
    let mantissa = (u & 0x0f) as i32;
    let mut sample = ((mantissa << 3) + 0x84) << exponent;
    sample -= 0x84;
    if sign != 0 {
        sample = -sample;
    }
    (sample as f32) / 32768.0
}

#[cfg(feature = "audio")]
pub struct AudioPlayer {
    queue: Arc<Mutex<VecDeque<f32>>>,
    dst_rate: u32,
    _stream: Option<cpal::Stream>,
    frames_received: u64,
}

#[cfg(feature = "audio")]
impl AudioPlayer {
    pub fn try_new() -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(16_000)));
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            tracing::info!("no local audio output device; WebRTC audio will be discarded");
            return Self {
                queue,
                dst_rate: 48_000,
                _stream: None,
                frames_received: 0,
            };
        };
        let Ok(cfg) = device.default_output_config() else {
            return Self {
                queue,
                dst_rate: 48_000,
                _stream: None,
                frames_received: 0,
            };
        };
        let dst_rate = cfg.sample_rate().0;
        let channels = cfg.channels() as usize;
        let q_clone = queue.clone();

        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &cfg.into(),
                move |data: &mut [f32], _| {
                    let mut q = q_clone.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let s = q.pop_front().unwrap_or(0.0);
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                |err| tracing::warn!("audio stream error: {err}"),
                None,
            ),
            cpal::SampleFormat::I16 => device.build_output_stream(
                &cfg.into(),
                move |data: &mut [i16], _| {
                    let mut q = q_clone.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let s = (q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 32767.0) as i16;
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                |err| tracing::warn!("audio stream error: {err}"),
                None,
            ),
            _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
        };

        match stream {
            Ok(s) => {
                if let Err(e) = s.play() {
                    tracing::warn!("audio stream play failed: {e}");
                    return Self {
                        queue,
                        dst_rate,
                        _stream: None,
                        frames_received: 0,
                    };
                }
                tracing::info!(
                    "WebRTC audio output active: {} ({}Hz, {}ch)",
                    device.name().unwrap_or_else(|_| "default".into()),
                    dst_rate,
                    channels
                );
                Self {
                    queue,
                    dst_rate,
                    _stream: Some(s),
                    frames_received: 0,
                }
            }
            Err(e) => {
                tracing::info!("audio output unavailable ({e}); WebRTC audio muted");
                Self {
                    queue,
                    dst_rate,
                    _stream: None,
                    frames_received: 0,
                }
            }
        }
    }

    pub fn push_pcmu(&mut self, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        self.frames_received += 1;
        if self.frames_received == 1 || self.frames_received % 250 == 0 {
            tracing::info!(
                "WebRTC audio PCMU frames received: {} (last={}B)",
                self.frames_received,
                payload.len()
            );
        }
        if self._stream.is_none() {
            return;
        }
        let ratio = (self.dst_rate as f64) / 8000.0;
        let out_len = ((payload.len() as f64) * ratio).round() as usize;
        let mut q = self.queue.lock().unwrap();
        // Cap jitter buffer to ~200ms to keep latency low.
        let max_samples = (self.dst_rate as usize) / 5;
        if q.len() > max_samples {
            let drop_n = q.len() - max_samples / 2;
            q.drain(..drop_n);
        }
        for i in 0..out_len {
            let src_pos = (i as f64) / ratio;
            let idx = (src_pos as usize).min(payload.len() - 1);
            let next_idx = (idx + 1).min(payload.len() - 1);
            let frac = (src_pos - idx as f64) as f32;
            let s0 = decode_mulaw_sample(payload[idx]);
            let s1 = decode_mulaw_sample(payload[next_idx]);
            q.push_back(s0 + (s1 - s0) * frac);
        }
    }
}

/// ITU-T G.711 μ-law encoder (f32 [-1.0, 1.0] -> 8-bit PCMU byte).
pub fn encode_mulaw_sample(sample: f32) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32635;

    let mut pcm = (sample.clamp(-1.0, 1.0) * 32767.0) as i32;
    let sign = if pcm < 0 {
        pcm = -pcm;
        0x80u8
    } else {
        0u8
    };
    if pcm > CLIP {
        pcm = CLIP;
    }
    pcm += BIAS;

    let mut exponent = 7u8;
    let mut mask = 0x4000;
    while exponent > 0 && (pcm & mask) == 0 {
        exponent -= 1;
        mask >>= 1;
    }
    let mantissa = ((pcm >> (exponent + 3)) & 0x0f) as u8;
    !(sign | (exponent << 4) | mantissa)
}

/// Opt-in local microphone capture (default input device -> 8 kHz mono 20 ms PCMU frames).
#[cfg(feature = "audio")]
pub struct MicCapture {
    _stream: cpal::Stream,
}

#[cfg(feature = "audio")]
impl MicCapture {
    pub fn try_new() -> Option<(Self, Receiver<Vec<u8>>)> {
        let host = cpal::default_host();
        let device = host.default_input_device()?;
        let config = device.default_input_config().ok()?;
        let src_rate = config.sample_rate().0;
        let channels = config.channels() as usize;
        if src_rate == 0 || channels == 0 {
            return None;
        }
        let sample_format = config.sample_format();
        let stream_config: cpal::StreamConfig = config.into();
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);

        let err_fn = |err| tracing::warn!("cpal mic capture error: {err}");
        let mut phase = 0.0f64;
        let step = 8000.0 / (src_rate as f64);
        let mut frame = Vec::with_capacity(160);

        let mut push_mono = move |mono: f32| {
            phase += step;
            while phase >= 1.0 {
                phase -= 1.0;
                frame.push(encode_mulaw_sample(mono));
                if frame.len() >= 160 {
                    let out = std::mem::replace(&mut frame, Vec::with_capacity(160));
                    let _ = tx.try_send(out);
                }
            }
        };

        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_input_stream(
                &stream_config,
                move |data: &[f32], _| {
                    for chunk in data.chunks(channels) {
                        let sum: f32 = chunk.iter().copied().sum();
                        push_mono(sum / channels as f32);
                    }
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    for chunk in data.chunks(channels) {
                        let sum: f32 = chunk.iter().map(|&s| s as f32 / 32768.0).sum();
                        push_mono(sum / channels as f32);
                    }
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::U16 => device.build_input_stream(
                &stream_config,
                move |data: &[u16], _| {
                    for chunk in data.chunks(channels) {
                        let sum: f32 = chunk
                            .iter()
                            .map(|&s| (s as f32 - 32768.0) / 32768.0)
                            .sum();
                        push_mono(sum / channels as f32);
                    }
                },
                err_fn,
                None,
            ),
            other => {
                tracing::warn!("unsupported mic input sample format: {other:?}");
                return None;
            }
        }
        .ok()?;

        if let Err(e) = stream.play() {
            tracing::warn!("failed to start mic capture stream: {e}");
            return None;
        }
        tracing::info!("mic capture active: {} Hz, {} ch -> 8 kHz PCMU", src_rate, channels);
        Some((Self { _stream: stream }, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mulaw_encode_decode_roundtrip() {
        for &s in &[-0.95f32, -0.5, -0.1, 0.0, 0.1, 0.5, 0.95] {
            let encoded = encode_mulaw_sample(s);
            let decoded = decode_mulaw_sample(encoded);
            assert!(
                (decoded - s).abs() < 0.04,
                "roundtrip error too large for {s}: encoded={encoded:#x}, decoded={decoded}"
            );
        }
    }
}
