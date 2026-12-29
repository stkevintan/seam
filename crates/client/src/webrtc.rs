use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use seam_proto::{
    decode_s2c, encode_c2s, extract_epoch_from_annexb, C2S, DC_BULK, DC_CTRL, DC_INPUT, DC_POINTER,
    S2C,
};
use str0m::change::SdpAnswer;
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, RtcConfig};

use crate::audio::AudioPlayer;
use crate::decoder::{DecodedFrame, OpenH264Decoder, VideoDecoder};

#[derive(Debug)]
pub enum ClientEvent {
    Connected,
    Disconnected,
    Control(S2C),
    VideoFrame {
        epoch: Option<u32>,
        frame: DecodedFrame,
    },
}

pub struct ClientConnection {
    pub events: Receiver<ClientEvent>,
    cmd_tx: Sender<(C2S, bool)>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ClientConnection {
    pub fn connect(
        server_addr: SocketAddr,
        local_ip: IpAddr,
        auth_token: Option<&str>,
    ) -> Result<Self, String> {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();

        let socket = UdpSocket::bind((local_ip, 0)).map_err(|e| e.to_string())?;
        let local_addr = socket.local_addr().map_err(|e| e.to_string())?;

        let mut rtc = RtcConfig::new()
            .set_reordering_size_video(256)
            .set_mtu(1150..=1200)
            .build(Instant::now());
        let candidate = Candidate::host(local_addr, "udp").map_err(|e| e.to_string())?;
        rtc.add_local_candidate(candidate);

        let mut api = rtc.sdp_api();
        let video_mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let audio_mid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let ctrl_id = api.add_channel(DC_CTRL.into());
        let input_id = api.add_channel(DC_INPUT.into());
        let pointer_id = api.add_channel_with_config(ChannelConfig {
            label: DC_POINTER.into(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            negotiated: None,
            protocol: String::new(),
        });
        let bulk_id = api.add_channel(DC_BULK.into());

        let (offer, pending) = api
            .apply()
            .ok_or_else(|| "failed to build SDP offer".to_string())?;

        let answer_sdp = http_post_offer(server_addr, &offer.to_sdp_string(), auth_token)?;
        let answer =
            SdpAnswer::from_sdp_string(&answer_sdp).map_err(|e| format!("bad answer SDP: {e}"))?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| format!("accept_answer failed: {e}"))?;

        let join = std::thread::Builder::new()
            .name("seam-client-webrtc".into())
            .spawn(move || {
                run_client_loop(
                    rtc,
                    socket,
                    video_mid,
                    audio_mid,
                    ctrl_id,
                    input_id,
                    pointer_id,
                    bulk_id,
                    ev_tx,
                    cmd_rx,
                    stop_clone,
                );
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            events: ev_rx,
            cmd_tx,
            stop,
            join: Some(join),
        })
    }

    pub fn send(&self, msg: C2S) {
        let _ = self.cmd_tx.send((msg, false));
    }

    /// Sends a message over the reliable ordered `dc-input` channel (used for
    /// `PointerMove` right before `PointerButton`/`PointerScroll` so clicks never
    /// race ahead of unreliable `dc-pointer` updates over high-latency/VPN links).
    pub fn send_reliable(&self, msg: C2S) {
        let _ = self.cmd_tx.send((msg, true));
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_client_loop(
    mut rtc: str0m::Rtc,
    socket: UdpSocket,
    video_mid: Mid,
    audio_mid: Mid,
    ctrl_id: ChannelId,
    input_id: ChannelId,
    pointer_id: ChannelId,
    bulk_id: ChannelId,
    ev_tx: Sender<ClientEvent>,
    cmd_rx: Receiver<(C2S, bool)>,
    stop: Arc<AtomicBool>,
) {
    let mut decoder = match OpenH264Decoder::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("{e}");
            return;
        }
    };
    let mut audio_player = AudioPlayer::try_new();
    let local_addr = socket.local_addr().unwrap();
    let mut buf = vec![0u8; 65536];
    let mut open_channels = 0u8;
    let mut last_pli = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::SeqCst) {
        // Flush outbound C2S commands.
        while let Ok((cmd, force_reliable)) = cmd_rx.try_recv() {
            let target = if force_reliable {
                input_id
            } else {
                match &cmd {
                    C2S::PointerMove { .. } => pointer_id,
                    C2S::Ping { .. } | C2S::ClientHello { .. } => ctrl_id,
                    C2S::ClipboardUpdate { .. } | C2S::BulkChunk { .. } => bulk_id,
                    _ => input_id,
                }
            };
            if let Ok(bytes) = encode_c2s(&cmd) {
                if let Some(mut ch) = rtc.channel(target) {
                    let _ = ch.write(true, &bytes);
                }
            }
        }

        let rtc_timeout = match rtc.poll_output() {
            Ok(Output::Timeout(t)) => t,
            Ok(Output::Transmit(tx)) => {
                let _ = socket.send_to(&tx.contents, tx.destination);
                continue;
            }
            Ok(Output::Event(ev)) => {
                match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        let _ = ev_tx.send(ClientEvent::Disconnected);
                        return;
                    }
                    Event::ChannelOpen(_, label) => {
                        tracing::info!("client datachannel open: {label}");
                        open_channels += 1;
                        if open_channels == 1 {
                            let _ = ev_tx.send(ClientEvent::Connected);
                        }
                    }
                    Event::ChannelData(cd) => {
                        if let Ok(msg) = decode_s2c(&cd.data) {
                            let _ = ev_tx.send(ClientEvent::Control(msg));
                        }
                    }
                    Event::MediaData(data) => {
                        if data.mid == audio_mid {
                            audio_player.push_pcmu(&data.data);
                        } else {
                            let epoch = extract_epoch_from_annexb(&data.data);
                            match decoder.decode_annexb(&data.data) {
                                Ok(Some(frame)) => {
                                    let _ = ev_tx.send(ClientEvent::VideoFrame { epoch, frame });
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    tracing::debug!("decode error: {e}");
                                    if last_pli.elapsed() >= Duration::from_millis(500) {
                                        last_pli = Instant::now();
                                        if let Some(mut writer) = rtc.writer(video_mid) {
                                            let _ = writer.request_keyframe(
                                                None,
                                                KeyframeRequestKind::Pli,
                                            );
                                            tracing::debug!(
                                                "requested keyframe (PLI) after decode error"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            Err(e) => {
                tracing::error!("client rtc poll error: {e}");
                let _ = ev_tx.send(ClientEvent::Disconnected);
                return;
            }
        };

        let wait = rtc_timeout.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            continue;
        }

        let _ = socket.set_read_timeout(Some(wait.min(Duration::from_millis(16))));
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                if let Ok(contents) = (&buf[..n]).try_into() {
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local_addr,
                            contents,
                        },
                    );
                    if let Err(e) = rtc.handle_input(input) {
                        tracing::error!("client rtc receive error: {e}");
                        let _ = ev_tx.send(ClientEvent::Disconnected);
                        return;
                    }
                }
            }
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::ConnectionReset
                    || e.kind() == ErrorKind::Interrupted =>
            {
                if let Err(e) = rtc.handle_input(Input::Timeout(Instant::now())) {
                    tracing::error!("client rtc timeout error: {e}");
                    let _ = ev_tx.send(ClientEvent::Disconnected);
                    return;
                }
            }
            Err(e) => {
                tracing::error!("client udp recv error: {e}");
                let _ = ev_tx.send(ClientEvent::Disconnected);
                return;
            }
        }
    }
}

fn http_post_offer(
    addr: SocketAddr,
    offer_sdp: &str,
    auth_token: Option<&str>,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr} failed: {e}"))?;
    let auth_line = match auth_token {
        Some(t) if !t.is_empty() => format!("Authorization: Bearer {t}\r\n"),
        _ => String::new(),
    };
    let req = format!(
        "POST /offer HTTP/1.1\r\nHost: {addr}\r\n{auth_line}Content-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        offer_sdp.len(),
        offer_sdp
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write offer failed: {e}"))?;

    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| format!("read answer failed: {e}"))?;
    let (head, body) = resp
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from signaling server".to_string())?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!("signaling error: {}", head.lines().next().unwrap_or(head)));
    }
    Ok(body.to_string())
}
