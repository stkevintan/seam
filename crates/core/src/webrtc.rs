use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use wlcast_proto::{
    decode_s2c, encode_c2s, extract_epoch_from_annexb, C2S, DC_BULK, DC_CTRL, DC_INPUT, DC_POINTER,
    S2C,
};
use str0m::change::SdpAnswer;
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
#[cfg(feature = "audio")]
use str0m::format::Codec;
#[cfg(feature = "audio")]
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid};
#[cfg(not(feature = "audio"))]
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, RtcConfig};

#[cfg(feature = "audio")]
use crate::audio::{AudioPlayer, MicCapture};
use crate::decoder::{create_decoder, DecodedFrame, DecoderKind};

#[derive(Debug, Clone)]
pub struct TlsClientConfig {
    /// SNI / hostname (or IP string) used for TLS certificate verification.
    pub server_name: String,
    /// Optional custom PEM CA certificate bundle (`--tls-ca`).
    pub ca_cert_path: Option<PathBuf>,
    /// Skip TLS certificate verification (for `--tls-self-signed` dev/LAN servers).
    pub insecure_skip_verify: bool,
}

/// How received H.264 Access Units are surfaced to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoOutputMode {
    /// Decode in Rust using [`DecoderKind`] and emit [`ClientEvent::VideoFrame`].
    #[default]
    Decoded,
    /// Forward raw H.264 Annex-B Access Units via [`ClientEvent::EncodedVideo`] so native
    /// frontends can feed VideoToolbox/Metal, MediaCodec/Surface, or D3D11/MF zero-copy.
    EncodedAnnexB,
}

/// How received G.711 μ-law (PCMU) audio packets are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioOutputMode {
    /// Play directly through the system audio output (`cpal`, requires `audio` feature).
    #[default]
    System,
    /// Emit raw 8 kHz mono PCMU packets via [`ClientEvent::AudioPcmu`] for native audio engines.
    RawPcmu,
}

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    pub auth_token: Option<String>,
    pub tls: Option<TlsClientConfig>,
    pub mic_enabled: bool,
    pub decoder: DecoderKind,
    pub video_output: VideoOutputMode,
    pub audio_output: AudioOutputMode,
}

#[derive(Debug)]
pub enum ClientEvent {
    Connected,
    Disconnected,
    Control(S2C),
    VideoFrame {
        epoch: Option<u32>,
        frame: DecodedFrame,
    },
    EncodedVideo {
        epoch: Option<u32>,
        annexb: Arc<[u8]>,
    },
    AudioPcmu(Arc<[u8]>),
}

enum ClientCommand {
    Send(C2S, bool),
    RequestKeyframe,
}

/// Thread-safe, cloneable handle for sending commands to a running [`ClientConnection`]
/// or requesting shutdown from another thread (e.g., an FFI callback/UI thread).
#[derive(Clone)]
pub struct ClientHandle {
    cmd_tx: Arc<std::sync::Mutex<Sender<ClientCommand>>>,
    stop: Arc<AtomicBool>,
}

impl ClientHandle {
    pub fn send(&self, msg: C2S) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::Send(msg, false));
        }
    }

    pub fn send_reliable(&self, msg: C2S) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::Send(msg, true));
        }
    }

    pub fn request_keyframe(&self) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::RequestKeyframe);
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

pub struct ClientConnection {
    pub events: Receiver<ClientEvent>,
    cmd_tx: Arc<std::sync::Mutex<Sender<ClientCommand>>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ClientConnection {
    pub fn connect(
        server_addr: SocketAddr,
        local_ip: IpAddr,
        auth_token: Option<&str>,
    ) -> Result<Self, String> {
        let opts = ConnectOptions {
            auth_token: auth_token.map(str::to_string),
            ..ConnectOptions::default()
        };
        Self::connect_with_options(server_addr, local_ip, &opts)
    }

    pub fn connect_with_options(
        server_addr: SocketAddr,
        local_ip: IpAddr,
        opts: &ConnectOptions,
    ) -> Result<Self, String> {
        static CRYPTO_INIT: std::sync::Once = std::sync::Once::new();
        CRYPTO_INIT.call_once(|| {
            str0m::crypto::from_feature_flags().install_process_default();
        });

        if opts.video_output == VideoOutputMode::Decoded {
            #[cfg(not(target_os = "windows"))]
            if opts.decoder == DecoderKind::MediaFoundation {
                return Err("mf-h264 decoder is only supported on Windows".to_string());
            }
            #[cfg(not(target_os = "macos"))]
            if opts.decoder == DecoderKind::VideoToolbox {
                return Err("vt-h264 decoder is only supported on macOS".to_string());
            }
        }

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
        let audio_dir = if opts.mic_enabled {
            Direction::SendRecv
        } else {
            Direction::RecvOnly
        };
        let audio_mid = api.add_media(MediaKind::Audio, audio_dir, None, None, None);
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

        let answer_sdp = http_post_offer(
            server_addr,
            &offer.to_sdp_string(),
            opts.auth_token.as_deref(),
            opts.tls.as_ref(),
        )?;
        let answer =
            SdpAnswer::from_sdp_string(&answer_sdp).map_err(|e| format!("bad answer SDP: {e}"))?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| format!("accept_answer failed: {e}"))?;

        let mic_enabled = opts.mic_enabled;
        let decoder_kind = opts.decoder;
        let video_output = opts.video_output;
        let audio_output = opts.audio_output;
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let join = std::thread::Builder::new()
            .name("wlcast-core-webrtc".into())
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
                    mic_enabled,
                    decoder_kind,
                    video_output,
                    audio_output,
                    init_tx,
                    ev_tx,
                    cmd_rx,
                    stop_clone,
                );
            })
            .map_err(|e| e.to_string())?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                events: ev_rx,
                cmd_tx: Arc::new(std::sync::Mutex::new(cmd_tx)),
                stop,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err("webrtc worker exited before decoder initialization completed".to_string())
            }
        }
    }

    /// Connect to a `wlcast-server` over `iroh` QUIC using a `wlcast-iroh:...` (or `iroh://...`) ticket.
    pub fn connect_iroh(
        ticket: &str,
        relay: &wlcast_transport::IrohRelayConfig,
        opts: &ConnectOptions,
    ) -> Result<Self, String> {
        if opts.video_output == VideoOutputMode::Decoded {
            #[cfg(not(target_os = "windows"))]
            if opts.decoder == DecoderKind::MediaFoundation {
                return Err("mf-h264 decoder is only supported on Windows".to_string());
            }
            #[cfg(not(target_os = "macos"))]
            if opts.decoder == DecoderKind::VideoToolbox {
                return Err("vt-h264 decoder is only supported on macOS".to_string());
            }
        }

        let iroh_session = wlcast_transport::IrohClientSession::connect(
            ticket,
            wlcast_transport::IrohClientConfig {
                relay: relay.clone(),
                auth_token: opts.auth_token.clone(),
            },
        )?;

        let (ev_tx, ev_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();

        let mic_enabled = opts.mic_enabled;
        let decoder_kind = opts.decoder;
        let video_output = opts.video_output;
        let audio_output = opts.audio_output;
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let join = std::thread::Builder::new()
            .name("wlcast-core-iroh".into())
            .spawn(move || {
                run_iroh_client_loop(
                    iroh_session,
                    mic_enabled,
                    decoder_kind,
                    video_output,
                    audio_output,
                    init_tx,
                    ev_tx,
                    cmd_rx,
                    stop_clone,
                );
            })
            .map_err(|e| e.to_string())?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                events: ev_rx,
                cmd_tx: Arc::new(std::sync::Mutex::new(cmd_tx)),
                stop,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err("iroh worker exited before decoder initialization completed".to_string())
            }
        }
    }

    pub fn handle(&self) -> ClientHandle {
        ClientHandle {
            cmd_tx: self.cmd_tx.clone(),
            stop: self.stop.clone(),
        }
    }

    pub fn send(&self, msg: C2S) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::Send(msg, false));
        }
    }

    /// Sends a message over the reliable ordered `dc-input` channel (used for
    /// `PointerMove` right before `PointerButton`/`PointerScroll` so clicks never
    /// race ahead of unreliable `dc-pointer` updates over high-latency/VPN links).
    pub fn send_reliable(&self, msg: C2S) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::Send(msg, true));
        }
    }

    /// Request a fresh H.264 IDR keyframe (PLI) from the server, e.g. when a native
    /// hardware decoder in [`VideoOutputMode::EncodedAnnexB`] resets or misses a reference frame.
    pub fn request_keyframe(&self) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ClientCommand::RequestKeyframe);
        }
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
    mic_enabled: bool,
    decoder_kind: DecoderKind,
    video_output: VideoOutputMode,
    audio_output: AudioOutputMode,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    ev_tx: Sender<ClientEvent>,
    cmd_rx: Receiver<ClientCommand>,
    stop: Arc<AtomicBool>,
) {
    let mut decoder = match video_output {
        VideoOutputMode::Decoded => match create_decoder(decoder_kind) {
            Ok(d) => {
                tracing::info!("video decoder backend: {}", d.name());
                let _ = init_tx.send(Ok(()));
                Some(d)
            }
            Err(e) => {
                tracing::error!("{e}");
                let _ = init_tx.send(Err(e));
                return;
            }
        },
        VideoOutputMode::EncodedAnnexB => {
            tracing::info!("video output mode: encoded Annex-B passthrough");
            let _ = init_tx.send(Ok(()));
            None
        }
    };
    #[cfg(feature = "audio")]
    let mut audio_player = if audio_output == AudioOutputMode::System {
        Some(AudioPlayer::try_new())
    } else {
        None
    };
    #[cfg(feature = "audio")]
    let (_mic_capture, mic_rx) = if mic_enabled {
        match MicCapture::try_new() {
            Some((cap, rx)) => (Some(cap), Some(rx)),
            None => {
                tracing::warn!("--mic requested but no local microphone input device available");
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    #[cfg(not(feature = "audio"))]
    let _ = mic_enabled;
    #[cfg(feature = "audio")]
    let mut mic_pts: u64 = 0;
    let local_addr = socket.local_addr().unwrap();
    let mut buf = vec![0u8; 65536];
    let mut last_pli = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::SeqCst) {
        // Flush outbound C2S commands and PLI requests.
        while let Ok(item) = cmd_rx.try_recv() {
            match item {
                ClientCommand::Send(cmd, force_reliable) => {
                    let target = if force_reliable {
                        input_id
                    } else {
                        match &cmd {
                            C2S::PointerMove { .. } => pointer_id,
                            C2S::Ping { .. }
                            | C2S::ClientHello { .. }
                            | C2S::WindowResize { .. } => ctrl_id,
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
                ClientCommand::RequestKeyframe => {
                    if last_pli.elapsed() >= Duration::from_millis(250) {
                        last_pli = Instant::now();
                        if let Some(mut writer) = rtc.writer(video_mid) {
                            let _ = writer.request_keyframe(None, KeyframeRequestKind::Pli);
                        }
                    }
                }
            }
        }

        // Flush opt-in microphone PCMU frames over WebRTC audio uplink.
        #[cfg(feature = "audio")]
        if let Some(ref rx) = mic_rx {
            while let Ok(pcmu) = rx.try_recv() {
                if let Some(writer) = rtc.writer(audio_mid) {
                    let pt = writer
                        .payload_params()
                        .find(|p| p.spec().codec == Codec::PCMU)
                        .map(|p| p.pt());
                    if let Some(pt) = pt {
                        let len = pcmu.len() as u64;
                        let _ = writer.write(
                            pt,
                            Instant::now(),
                            MediaTime::new(mic_pts, Frequency::EIGHT_KHZ),
                            pcmu,
                        );
                        mic_pts = mic_pts.wrapping_add(len);
                    }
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
                    Event::ChannelOpen(id, label) => {
                        tracing::info!("client datachannel open: {label}");
                        if id == input_id {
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
                            match audio_output {
                                AudioOutputMode::RawPcmu => {
                                    let _ = ev_tx.send(ClientEvent::AudioPcmu(data.data));
                                }
                                AudioOutputMode::System => {
                                    #[cfg(feature = "audio")]
                                    if let Some(ref mut player) = audio_player {
                                        player.push_pcmu(&data.data);
                                    }
                                }
                            }
                        } else {
                            let epoch = extract_epoch_from_annexb(&data.data);
                            if let Some(ref mut dec) = decoder {
                                match dec.decode_annexb(&data.data) {
                                    Ok(Some(frame)) => {
                                        let _ =
                                            ev_tx.send(ClientEvent::VideoFrame { epoch, frame });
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
                            } else {
                                let _ = ev_tx.send(ClientEvent::EncodedVideo {
                                    epoch,
                                    annexb: data.data,
                                });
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

#[allow(clippy::too_many_arguments)]
fn run_iroh_client_loop(
    session: wlcast_transport::IrohClientSession,
    mic_enabled: bool,
    decoder_kind: DecoderKind,
    video_output: VideoOutputMode,
    audio_output: AudioOutputMode,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    ev_tx: Sender<ClientEvent>,
    cmd_rx: Receiver<ClientCommand>,
    stop: Arc<AtomicBool>,
) {
    let mut decoder = match video_output {
        VideoOutputMode::Decoded => match create_decoder(decoder_kind) {
            Ok(dec) => {
                tracing::info!("iroh client video decoder active: {}", dec.name());
                let _ = init_tx.send(Ok(()));
                Some(dec)
            }
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        },
        VideoOutputMode::EncodedAnnexB => {
            tracing::info!("iroh client video output: raw H.264 Annex-B passthrough");
            let _ = init_tx.send(Ok(()));
            None
        }
    };

    #[cfg(feature = "audio")]
    let mut audio_player = if audio_output == AudioOutputMode::System {
        Some(AudioPlayer::try_new())
    } else {
        None
    };
    #[cfg(feature = "audio")]
    let (_mic_capture, mic_rx) = if mic_enabled {
        match MicCapture::try_new() {
            Some((cap, rx)) => (Some(cap), Some(rx)),
            None => {
                tracing::warn!("--mic requested but no local microphone input device available");
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    #[cfg(not(feature = "audio"))]
    let _ = mic_enabled;

    let iroh_handle = session.handle();
    let mut last_pli = Instant::now() - Duration::from_secs(10);

    loop {
        if stop.load(Ordering::Relaxed) {
            iroh_handle.stop();
            let _ = ev_tx.send(ClientEvent::Disconnected);
            return;
        }

        // 1. Drain outbound C2S control / keyframe requests.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ClientCommand::Send(msg, _reliable) => {
                    iroh_handle.send_c2s(msg);
                }
                ClientCommand::RequestKeyframe => {
                    iroh_handle.request_keyframe();
                }
            }
        }

        // 2. Drain captured microphone PCMU packets over QUIC datagrams.
        #[cfg(feature = "audio")]
        if let Some(ref rx) = mic_rx {
            while let Ok(pcmu) = rx.try_recv() {
                iroh_handle.send_mic_pcmu(pcmu);
            }
        }

        // 3. Process inbound iroh transport events.
        match session.events.recv_timeout(Duration::from_millis(16)) {
            Ok(ev) => {
                let mut batch = vec![ev];
                while let Ok(more) = session.events.try_recv() {
                    batch.push(more);
                }
                for item in batch {
                    match item {
                        wlcast_transport::IrohClientEvent::Connected => {
                            let _ = ev_tx.send(ClientEvent::Connected);
                        }
                        wlcast_transport::IrohClientEvent::Disconnected => {
                            let _ = ev_tx.send(ClientEvent::Disconnected);
                            return;
                        }
                        wlcast_transport::IrohClientEvent::Control(msg) => {
                            let _ = ev_tx.send(ClientEvent::Control(msg));
                        }
                        wlcast_transport::IrohClientEvent::AudioPcmu(data) => match audio_output {
                            AudioOutputMode::RawPcmu => {
                                let _ = ev_tx.send(ClientEvent::AudioPcmu(data));
                            }
                            AudioOutputMode::System => {
                                #[cfg(feature = "audio")]
                                if let Some(ref mut player) = audio_player {
                                    player.push_pcmu(&data);
                                }
                            }
                        },
                        wlcast_transport::IrohClientEvent::VideoAu(data) => {
                            let epoch = extract_epoch_from_annexb(&data);
                            if let Some(ref mut dec) = decoder {
                                match dec.decode_annexb(&data) {
                                    Ok(Some(frame)) => {
                                        let _ =
                                            ev_tx.send(ClientEvent::VideoFrame { epoch, frame });
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        tracing::debug!("iroh decode error: {e}");
                                        if last_pli.elapsed() >= Duration::from_millis(500) {
                                            last_pli = Instant::now();
                                            iroh_handle.request_keyframe();
                                            tracing::debug!(
                                                "requested iroh keyframe after decode error"
                                            );
                                        }
                                    }
                                }
                            } else {
                                let _ = ev_tx.send(ClientEvent::EncodedVideo {
                                    epoch,
                                    annexb: data,
                                });
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = ev_tx.send(ClientEvent::Disconnected);
                return;
            }
        }
    }
}

#[derive(Debug)]
struct InsecureCertVerifier;

impl ServerCertVerifier for InsecureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_tls_client_config(tls: &TlsClientConfig) -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls client protocol config failed: {e}"))?;

    let cfg = if tls.insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureCertVerifier))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(ref ca_path) = tls.ca_cert_path {
            let file = File::open(ca_path)
                .map_err(|e| format!("failed to open --tls-ca '{}': {e}", ca_path.display()))?;
            let certs: Vec<CertificateDer<'static>> =
                rustls_pemfile::certs(&mut BufReader::new(file))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("failed to parse --tls-ca PEM: {e}"))?;
            let (added, _) = roots.add_parsable_certificates(certs);
            if added == 0 {
                return Err(format!(
                    "no valid CA certificates found in '{}'",
                    ca_path.display()
                ));
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    Ok(Arc::new(cfg))
}

fn http_post_offer(
    addr: SocketAddr,
    offer_sdp: &str,
    auth_token: Option<&str>,
    tls: Option<&TlsClientConfig>,
) -> Result<String, String> {
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr} failed: {e}"))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

    if let Some(tls_cfg) = tls {
        let client_config = build_tls_client_config(tls_cfg)?;
        let server_name = ServerName::try_from(tls_cfg.server_name.clone())
            .map_err(|e| format!("invalid TLS server name '{}': {e}", tls_cfg.server_name))?;
        let conn = rustls::ClientConnection::new(client_config, server_name)
            .map_err(|e| format!("TLS client init failed: {e}"))?;
        let mut tls_stream = rustls::StreamOwned::new(conn, tcp);
        let host_hdr = if tls_cfg.server_name.contains(':') {
            format!("[{}]:{}", tls_cfg.server_name, addr.port())
        } else {
            format!("{}:{}", tls_cfg.server_name, addr.port())
        };
        http_post_offer_io(&mut tls_stream, &host_hdr, offer_sdp, auth_token)
    } else {
        http_post_offer_io(&mut tcp, &addr.to_string(), offer_sdp, auth_token)
    }
}

fn http_post_offer_io<S: Read + Write>(
    stream: &mut S,
    host_header: &str,
    offer_sdp: &str,
    auth_token: Option<&str>,
) -> Result<String, String> {
    let auth_line = match auth_token {
        Some(t) if !t.is_empty() => format!("Authorization: Bearer {t}\r\n"),
        _ => String::new(),
    };
    let req = format!(
        "POST /offer HTTP/1.1\r\nHost: {host_header}\r\n{auth_line}Content-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        offer_sdp.len(),
        offer_sdp
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write offer failed: {e}"))?;
    let _ = stream.flush();

    let mut resp = String::new();
    let mut saw_unexpected_eof = false;
    match stream.read_to_string(&mut resp) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
            saw_unexpected_eof = true;
        }
        Err(e) => return Err(format!("read answer failed: {e}")),
    }
    let (head, body) = resp
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from signaling server".to_string())?;
    let content_len = head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case("content-length") {
            v.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    if let Some(expected) = content_len {
        if body.len() < expected {
            return Err(format!(
                "truncated HTTP response from signaling server ({} < {expected} bytes)",
                body.len()
            ));
        }
    } else if saw_unexpected_eof {
        return Err("unexpected EOF reading signaling response without Content-Length".to_string());
    }
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "signaling error: {}",
            head.lines().next().unwrap_or(head)
        ));
    }
    Ok(body.to_string())
}
