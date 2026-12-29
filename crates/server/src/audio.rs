use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// Captures PulseAudio/PipeWire monitor audio as 8 kHz mono G.711 μ-law (PCMU)
/// 20 ms frames (160 bytes each), ready to write directly to a str0m WebRTC `MediaKind::Audio` track.
/// Prefers lightweight native `parec` and falls back to `ffmpeg` if `parec` is unavailable.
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
            let parec_attempt = Command::new("parec")
                .args([
                    "--format=ulaw",
                    "--rate=8000",
                    "--channels=1",
                    "--raw",
                    "--latency-msec=20",
                    "--device",
                    &source,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();

            let mut child = match parec_attempt {
                Ok(c) => {
                    tracing::info!("audio capture backend: parec (native ulaw 8kHz mono)");
                    c
                }
                Err(parec_err) => {
                    tracing::debug!("parec unavailable ({parec_err}), falling back to ffmpeg");
                    match Command::new("ffmpeg")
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
                        Ok(c) => {
                            tracing::info!("audio capture backend: ffmpeg (pulse -> ulaw)");
                            c
                        }
                        Err(e) => {
                            tracing::warn!(
                                "failed to spawn audio capture (parec: {parec_err}; ffmpeg: {e})"
                            );
                            return;
                        }
                    }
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
