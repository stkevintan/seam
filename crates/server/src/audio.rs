use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// Captures PulseAudio/PipeWire monitor audio via `ffmpeg` as 8 kHz mono G.711 μ-law (PCMU)
/// 20 ms frames (160 bytes each), ready to write directly to a str0m WebRTC `MediaKind::Audio` track.
pub fn spawn_pulse_pcmu_capture() -> Option<Receiver<Vec<u8>>> {
    let source = std::env::var("SEAM_AUDIO_SOURCE").ok()?;
    let source = source.trim().to_string();
    if source.is_empty() {
        return None;
    }

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _ = thread::Builder::new()
        .name("seam-audio-cap".into())
        .spawn(move || {
            tracing::info!("starting PulseAudio PCMU capture from source '{source}'");
            let mut child = match Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "pulse",
                    "-i",
                    &source,
                    "-ac",
                    "1",
                    "-ar",
                    "8000",
                    "-c:a",
                    "pcm_mulaw",
                    "-f",
                    "mulaw",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("failed to spawn ffmpeg audio capture: {e}");
                    return;
                }
            };

            let Some(mut stdout) = child.stdout.take() else {
                let _ = child.kill();
                return;
            };

            let mut frame = [0u8; 160]; // 20ms @ 8000Hz mono PCMU
            loop {
                match stdout.read_exact(&mut frame) {
                    Ok(()) => {
                        if tx.send(frame.to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::info!("audio capture stream ended: {e}");
                        break;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });

    Some(rx)
}
