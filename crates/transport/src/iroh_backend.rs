use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use bytes::Bytes;
use data_encoding::BASE64URL_NOPAD;
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, SecretKey};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tokio_mpsc;
use wlcast_proto::{decode_c2s, decode_s2c, encode_c2s, encode_s2c, C2S, S2C};

use crate::{ServerTransport, ServerTransportEvent};

/// ALPN protocol identifier for wlcast over iroh QUIC.
pub const WLCAST_IROH_ALPN: &[u8] = b"wlcast/iroh/1";

/// Prefix for serialized wlcast iroh connection tickets.
pub const WLCAST_IROH_TICKET_PREFIX: &str = "wlcast-iroh:";

const HANDSHAKE_VERSION: u16 = 1;
const KIND_S2C: u8 = 0x01;
const KIND_C2S: u8 = 0x02;
const KIND_REQUEST_KEYFRAME: u8 = 0x03;

const STREAM_VIDEO_AU: u8 = 0x10;
const DGRAM_AUDIO_PCMU: u8 = 0x20;

const MAX_CONTROL_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_VIDEO_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Returns `true` if `raw` looks like a wlcast iroh ticket or `iroh://` target.
pub fn is_iroh_target(raw: &str) -> bool {
    let s = raw.trim();
    s.starts_with(WLCAST_IROH_TICKET_PREFIX) || s.starts_with("iroh://")
}

/// Self-contained connection ticket for dialing a `wlcast-server` over iroh.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrohTicket {
    pub addr: EndpointAddr,
    pub auth_token: Option<String>,
}

impl IrohTicket {
    pub fn new(addr: EndpointAddr, auth_token: Option<String>) -> Self {
        Self { addr, auth_token }
    }

    pub fn encode(&self) -> Result<String, String> {
        let bytes = postcard::to_allocvec(self)
            .map_err(|e| format!("failed to serialize iroh ticket: {e}"))?;
        Ok(format!(
            "{WLCAST_IROH_TICKET_PREFIX}{}",
            BASE64URL_NOPAD.encode(&bytes)
        ))
    }

    pub fn decode(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let s = s.strip_prefix("iroh://").unwrap_or(s);
        let b64 = s.strip_prefix(WLCAST_IROH_TICKET_PREFIX).unwrap_or(s);
        let bytes = BASE64URL_NOPAD
            .decode(b64.as_bytes())
            .map_err(|e| format!("invalid iroh ticket base64: {e}"))?;
        postcard::from_bytes(&bytes).map_err(|e| format!("invalid iroh ticket payload: {e}"))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct IrohClientHandshake {
    version: u16,
    auth_token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
enum IrohServerHandshake {
    Accepted,
    Rejected { reason: String },
}

/// Relay configuration for an iroh endpoint.
#[derive(Debug, Clone, Default)]
pub enum IrohRelayConfig {
    /// Use iroh's default public relay servers (n0).
    #[default]
    Default,
    /// Use one or more custom self-hosted iroh relay URLs.
    Custom(Vec<String>),
    /// Disable relays completely (direct LAN / loopback only; ideal for offline tests).
    Disabled,
}

impl IrohRelayConfig {
    fn to_relay_mode(&self) -> Result<RelayMode, String> {
        match self {
            Self::Default => Ok(RelayMode::Default),
            Self::Disabled => Ok(RelayMode::Disabled),
            Self::Custom(urls) => {
                if urls.is_empty() {
                    return Err("custom iroh relay list cannot be empty".to_string());
                }
                let map = RelayMap::try_from_iter(urls.iter().map(String::as_str))
                    .map_err(|e| format!("invalid iroh relay URL: {e}"))?;
                Ok(RelayMode::Custom(map))
            }
        }
    }
}

/// Configuration for hosting a `wlcast-server` iroh endpoint.
#[derive(Debug, Clone, Default)]
pub struct IrohServerConfig {
    pub relay: IrohRelayConfig,
    /// Optional path to load/save a persistent 32-byte Ed25519 secret key so EndpointId stays stable.
    pub key_path: Option<std::path::PathBuf>,
    /// Optional shared auth token required on the control handshake.
    pub auth_token: Option<String>,
}

/// Configuration for connecting a `wlcast` client over iroh.
#[derive(Debug, Clone, Default)]
pub struct IrohClientConfig {
    pub relay: IrohRelayConfig,
    /// Optional auth token override (falls back to token embedded in [`IrohTicket`]).
    pub auth_token: Option<String>,
}

/// Load a persistent `SecretKey` from `path` (raw 32 bytes or 64-char hex), or generate and save one.
pub fn load_or_generate_secret_key(path: Option<&Path>) -> Result<SecretKey, String> {
    let Some(path) = path else {
        return Ok(SecretKey::generate());
    };

    if path.exists() {
        let raw = std::fs::read(path)
            .map_err(|e| format!("failed to read iroh key {}: {e}", path.display()))?;
        if raw.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&raw);
            return Ok(SecretKey::from_bytes(&arr));
        }
        let text = String::from_utf8(raw)
            .map_err(|_| format!("iroh key {} is neither 32 raw bytes nor UTF-8 hex", path.display()))?;
        let trimmed = text.trim();
        if trimmed.len() == 64 {
            let bytes = decode_hex_32(trimmed)?;
            return Ok(SecretKey::from_bytes(&bytes));
        }
        return Err(format!(
            "iroh key {} has invalid length (expected 32 raw bytes or 64 hex chars)",
            path.display()
        ));
    }

    let key = SecretKey::generate();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create key dir {}: {e}", parent.display()))?;
        }
    }
    let hex = encode_hex(&key.to_bytes());
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("failed to create iroh key {}: {e}", path.display()))?;
        file.write_all(format!("{hex}\n").as_bytes())
            .map_err(|e| format!("failed to write iroh key {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{hex}\n"))
            .map_err(|e| format!("failed to write iroh key {}: {e}", path.display()))?;
    }
    Ok(key)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], String> {
    if hex.len() != 64 {
        return Err("expected 64 hex characters".to_string());
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex character '{}'", b as char)),
    }
}

fn build_endpoint_builder(
    relay: &IrohRelayConfig,
    secret_key: Option<SecretKey>,
    alpns: Vec<Vec<u8>>,
) -> Result<iroh::endpoint::Builder, String> {
    let relay_mode = relay.to_relay_mode()?;
    let mut builder = Endpoint::builder(presets::N0).relay_mode(relay_mode);
    if let Some(sk) = secret_key {
        builder = builder.secret_key(sk);
    }
    if !alpns.is_empty() {
        builder = builder.alpns(alpns);
    }
    Ok(builder)
}

async fn write_frame(send: &mut SendStream, kind: u8, payload: &[u8]) -> Result<(), String> {
    let len = u32::try_from(payload.len())
        .map_err(|_| "frame payload exceeds u32::MAX".to_string())?;
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..5].copy_from_slice(&len.to_be_bytes());
    send.write_all(&header)
        .await
        .map_err(|e| format!("iroh stream write header failed: {e}"))?;
    if !payload.is_empty() {
        send.write_all(payload)
            .await
            .map_err(|e| format!("iroh stream write payload failed: {e}"))?;
    }
    Ok(())
}

async fn read_frame(recv: &mut RecvStream, max_len: usize) -> Result<(u8, Vec<u8>), String> {
    let mut header = [0u8; 5];
    recv.read_exact(&mut header)
        .await
        .map_err(|e| format!("iroh stream read header failed: {e}"))?;
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max_len {
        return Err(format!(
            "iroh frame size {len} exceeds maximum allowed {max_len}"
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        recv.read_exact(&mut buf)
            .await
            .map_err(|e| format!("iroh stream read payload failed: {e}"))?;
    }
    Ok((kind, buf))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Server-side iroh listener & ServerTransport implementation
// ============================================================================

/// Running iroh server endpoint that accepts authenticated `wlcast` QUIC sessions.
pub struct IrohServerHandle {
    pub endpoint_id: EndpointId,
    pub ticket: String,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl IrohServerHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Spawn an iroh QUIC listener on a dedicated Tokio runtime thread.
///
/// Each accepted, authenticated connection invokes `on_session(IrohServerTransport)` on a fresh
/// OS thread (matching `wlcast-server`'s existing synchronous session loop model).
pub fn spawn_iroh_server<F>(
    config: IrohServerConfig,
    stop: Arc<AtomicBool>,
    on_session: F,
) -> Result<IrohServerHandle, String>
where
    F: Fn(IrohServerTransport) + Send + Sync + 'static,
{
    let secret_key = load_or_generate_secret_key(config.key_path.as_deref())?;
    let on_session = Arc::new(on_session);
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(EndpointId, String), String>>();
    let stop_bg = stop.clone();

    let join = std::thread::Builder::new()
        .name("wlcast-iroh-server".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("tokio runtime build failed: {e}")));
                    return;
                }
            };

            rt.block_on(async move {
                let builder = match build_endpoint_builder(
                    &config.relay,
                    Some(secret_key),
                    vec![WLCAST_IROH_ALPN.to_vec()],
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                let endpoint = match builder.bind().await {
                    Ok(ep) => ep,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("iroh endpoint bind failed: {e}")));
                        return;
                    }
                };

                // If relays are enabled, wait briefly for home relay registration so the ticket
                // includes a reachable RelayUrl.
                if !matches!(config.relay, IrohRelayConfig::Disabled) {
                    let _ = tokio::time::timeout(Duration::from_secs(5), endpoint.online()).await;
                }

                let endpoint_id = endpoint.id();
                let addr = endpoint.addr();
                let ticket = match IrohTicket::new(addr, config.auth_token.clone()).encode() {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        endpoint.close().await;
                        return;
                    }
                };

                let _ = ready_tx.send(Ok((endpoint_id, ticket)));
                tracing::info!("iroh server endpoint listening: id={endpoint_id}");

                let auth_token = config.auth_token.clone();
                loop {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let incoming = match tokio::time::timeout(
                        Duration::from_millis(250),
                        endpoint.accept(),
                    )
                    .await
                    {
                        Ok(Some(inc)) => inc,
                        Ok(None) => break,
                        Err(_) => continue,
                    };

                    let auth_token = auth_token.clone();
                    let on_session = on_session.clone();
                    let rt_handle = tokio::runtime::Handle::current();
                    tokio::spawn(async move {
                        let conn = match incoming.await {
                            Ok(c) => c,
                            Err(e) => {
                                tracing::warn!("iroh incoming connection failed: {e}");
                                return;
                            }
                        };
                        let remote_id = conn.remote_id();
                        tracing::info!("iroh peer connected: {remote_id}");

                        let (mut ctrl_send, mut ctrl_recv) = match conn.accept_bi().await {
                            Ok(pair) => pair,
                            Err(e) => {
                                tracing::warn!("iroh accept_bi failed from {remote_id}: {e}");
                                return;
                            }
                        };

                        // Verify client handshake + optional auth token.
                        let hs = match read_frame(&mut ctrl_recv, 64 * 1024).await {
                            Ok((_, bytes)) => match postcard::from_bytes::<IrohClientHandshake>(&bytes) {
                                Ok(h) => h,
                                Err(e) => {
                                    tracing::warn!("invalid iroh handshake from {remote_id}: {e}");
                                    conn.close(1u32.into(), b"invalid handshake");
                                    return;
                                }
                            },
                            Err(e) => {
                                tracing::warn!("iroh handshake read error from {remote_id}: {e}");
                                conn.close(1u32.into(), b"handshake read error");
                                return;
                            }
                        };

                        if hs.version != HANDSHAKE_VERSION {
                            let rej = IrohServerHandshake::Rejected {
                                reason: format!("unsupported protocol version {}", hs.version),
                            };
                            if let Ok(b) = postcard::to_allocvec(&rej) {
                                let _ = write_frame(&mut ctrl_send, KIND_S2C, &b).await;
                            }
                            let _ = ctrl_send.finish();
                            conn.close(2u32.into(), b"version mismatch");
                            return;
                        }

                        if let Some(expected) = auth_token.as_deref() {
                            let ok = hs
                                .auth_token
                                .as_deref()
                                .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
                            if !ok {
                                tracing::warn!("rejected unauthorized iroh peer {remote_id}");
                                let rej = IrohServerHandshake::Rejected {
                                    reason: "unauthorized".to_string(),
                                };
                                if let Ok(b) = postcard::to_allocvec(&rej) {
                                    let _ = write_frame(&mut ctrl_send, KIND_S2C, &b).await;
                                }
                                let _ = ctrl_send.finish();
                                conn.close(3u32.into(), b"unauthorized");
                                return;
                            }
                        }

                        let ok_bytes = match postcard::to_allocvec(&IrohServerHandshake::Accepted) {
                            Ok(b) => b,
                            Err(_) => return,
                        };
                        if let Err(e) = write_frame(&mut ctrl_send, KIND_S2C, &ok_bytes).await {
                            tracing::warn!("iroh handshake ack failed: {e}");
                            return;
                        }

                        let transport = IrohServerTransport::new(
                            conn,
                            ctrl_send,
                            ctrl_recv,
                            rt_handle,
                        );
                        let _ = std::thread::Builder::new()
                            .name("wlcast-iroh-session".into())
                            .spawn(move || {
                                on_session(transport);
                            });
                    });
                }

                endpoint.close().await;
            });
        })
        .map_err(|e| format!("spawn wlcast-iroh-server thread failed: {e}"))?;

    let (endpoint_id, ticket) = ready_rx
        .recv()
        .map_err(|_| "iroh server thread exited before ready".to_string())??;

    Ok(IrohServerHandle {
        endpoint_id,
        ticket,
        stop,
        join: Some(join),
    })
}

/// [`ServerTransport`] backed by an authenticated iroh QUIC [`Connection`].
pub struct IrohServerTransport {
    conn: Connection,
    ctrl_tx: tokio_mpsc::UnboundedSender<Vec<u8>>,
    video_tx: tokio_mpsc::Sender<Vec<u8>>,
    event_rx: mpsc::Receiver<ServerTransportEvent>,
    disconnected: Arc<AtomicBool>,
}

impl IrohServerTransport {
    fn new(
        conn: Connection,
        mut ctrl_send: SendStream,
        mut ctrl_recv: RecvStream,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::unbounded_channel::<Vec<u8>>();
        // Bounded video queue (depth 4) prevents stale frames from piling up under congestion.
        let (video_tx, mut video_rx) = tokio_mpsc::channel::<Vec<u8>>(4);
        let (event_tx, event_rx) = mpsc::channel::<ServerTransportEvent>();
        let disconnected = Arc::new(AtomicBool::new(false));

        // 1. Outbound control stream writer
        let disc_w = disconnected.clone();
        let ev_tx_w = event_tx.clone();
        rt.spawn(async move {
            while let Some(payload) = ctrl_rx.recv().await {
                if write_frame(&mut ctrl_send, KIND_S2C, &payload).await.is_err() {
                    break;
                }
            }
            let _ = ctrl_send.finish();
            if !disc_w.swap(true, Ordering::SeqCst) {
                let _ = ev_tx_w.send(ServerTransportEvent::Disconnected);
            }
        });

        // 2. Inbound control stream reader
        let disc_r = disconnected.clone();
        let ev_tx_r = event_tx.clone();
        rt.spawn(async move {
            loop {
                match read_frame(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES).await {
                    Ok((KIND_C2S, payload)) => {
                        if let Ok(msg) = decode_c2s(&payload) {
                            if ev_tx_r.send(ServerTransportEvent::Control(msg)).is_err() {
                                break;
                            }
                        }
                    }
                    Ok((KIND_REQUEST_KEYFRAME, _)) => {
                        if ev_tx_r.send(ServerTransportEvent::RequestKeyframe).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            if !disc_r.swap(true, Ordering::SeqCst) {
                let _ = ev_tx_r.send(ServerTransportEvent::Disconnected);
            }
        });

        // 3. Outbound video frames on per-frame QUIC uni-streams (MoQ-style, zero cross-frame HoL)
        let conn_v = conn.clone();
        let disc_v = disconnected.clone();
        rt.spawn(async move {
            let mut seq: u64 = 0;
            while let Some(au) = video_rx.recv().await {
                if disc_v.load(Ordering::Relaxed) {
                    break;
                }
                seq = seq.wrapping_add(1);
                let mut stream = match conn_v.open_uni().await {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let len = match u32::try_from(au.len()) {
                    Ok(l) => l,
                    Err(_) => continue,
                };
                let mut hdr = [0u8; 13];
                hdr[0] = STREAM_VIDEO_AU;
                hdr[1..9].copy_from_slice(&seq.to_be_bytes());
                hdr[9..13].copy_from_slice(&len.to_be_bytes());
                if stream.write_all(&hdr).await.is_err() || stream.write_all(&au).await.is_err() {
                    break;
                }
                let _ = stream.finish();
            }
        });

        // 4. Inbound microphone PCMU datagrams
        let conn_a = conn.clone();
        let ev_tx_a = event_tx.clone();
        rt.spawn(async move {
            while let Ok(dgram) = conn_a.read_datagram().await {
                if dgram.len() > 1 && dgram[0] == DGRAM_AUDIO_PCMU {
                    if ev_tx_a
                        .send(ServerTransportEvent::MicPcmu(dgram[1..].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });

        Self {
            conn,
            ctrl_tx,
            video_tx,
            event_rx,
            disconnected,
        }
    }
}

impl Drop for IrohServerTransport {
    fn drop(&mut self) {
        self.disconnected.store(true, Ordering::SeqCst);
        self.conn.close(0u32.into(), b"session ended");
    }
}

impl ServerTransport for IrohServerTransport {
    fn is_control_ready(&self) -> bool {
        !self.disconnected.load(Ordering::Relaxed)
    }

    fn is_video_ready(&self) -> bool {
        !self.disconnected.load(Ordering::Relaxed)
    }

    fn is_audio_ready(&self) -> bool {
        !self.disconnected.load(Ordering::Relaxed)
    }

    fn send_control(&mut self, msg: &S2C, _bulk: bool) {
        if let Ok(bytes) = encode_s2c(msg) {
            let _ = self.ctrl_tx.send(bytes);
        }
    }

    fn send_video_au(&mut self, annexb_with_sei: Vec<u8>) -> Result<(), String> {
        if self.disconnected.load(Ordering::Relaxed) {
            return Err("iroh peer disconnected".to_string());
        }
        match self.video_tx.try_send(annexb_with_sei) {
            Ok(()) => Ok(()),
            Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                Err("iroh video queue full (frame dropped)".to_string())
            }
            Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                Err("iroh video sender closed".to_string())
            }
        }
    }

    fn send_audio_pcmu(&mut self, pcmu: Vec<u8>) {
        if self.disconnected.load(Ordering::Relaxed) || pcmu.is_empty() {
            return;
        }
        let mut buf = Vec::with_capacity(1 + pcmu.len());
        buf.push(DGRAM_AUDIO_PCMU);
        buf.extend_from_slice(&pcmu);
        let _ = self.conn.send_datagram(Bytes::from(buf));
    }

    fn poll_events(&mut self, max_wait: Duration) -> Vec<ServerTransportEvent> {
        let mut out = Vec::new();
        let first = if max_wait.is_zero() {
            self.event_rx.try_recv().ok()
        } else {
            self.event_rx.recv_timeout(max_wait).ok()
        };
        if let Some(ev) = first {
            out.push(ev);
        }
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

// ============================================================================
// Client-side iroh connector
// ============================================================================

/// Events produced by an active [`IrohClientSession`].
#[derive(Debug)]
pub enum IrohClientEvent {
    Connected,
    Disconnected,
    Control(S2C),
    VideoAu(Arc<[u8]>),
    AudioPcmu(Arc<[u8]>),
}

enum IrohClientCmd {
    SendC2s(C2S),
    RequestKeyframe,
    SendMicPcmu(Vec<u8>),
}

/// Thread-safe handle for sending commands over an active [`IrohClientSession`].
#[derive(Clone)]
pub struct IrohClientHandle {
    cmd_tx: tokio_mpsc::UnboundedSender<IrohClientCmd>,
    stop: Arc<AtomicBool>,
}

impl IrohClientHandle {
    pub fn send_c2s(&self, msg: C2S) {
        let _ = self.cmd_tx.send(IrohClientCmd::SendC2s(msg));
    }

    pub fn request_keyframe(&self) {
        let _ = self.cmd_tx.send(IrohClientCmd::RequestKeyframe);
    }

    pub fn send_mic_pcmu(&self, pcmu: Vec<u8>) {
        let _ = self.cmd_tx.send(IrohClientCmd::SendMicPcmu(pcmu));
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Active client-side iroh QUIC session.
pub struct IrohClientSession {
    pub events: mpsc::Receiver<IrohClientEvent>,
    handle: IrohClientHandle,
    join: Option<std::thread::JoinHandle<()>>,
}

impl IrohClientSession {
    pub fn connect(ticket_str: &str, cfg: IrohClientConfig) -> Result<Self, String> {
        let ticket = IrohTicket::decode(ticket_str)?;
        let auth_token = cfg.auth_token.or(ticket.auth_token);
        let addr = ticket.addr;
        let relay = cfg.relay;

        let (event_tx, event_rx) = mpsc::channel::<IrohClientEvent>();
        let (cmd_tx, mut cmd_rx) = tokio_mpsc::unbounded_channel::<IrohClientCmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let join = std::thread::Builder::new()
            .name("wlcast-iroh-client".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("tokio runtime build failed: {e}")));
                        return;
                    }
                };

                rt.block_on(async move {
                    let builder = match build_endpoint_builder(&relay, None, Vec::new()) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let endpoint = match builder.bind().await {
                        Ok(ep) => ep,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("iroh client bind failed: {e}")));
                            return;
                        }
                    };

                    let conn = match endpoint.connect(addr, WLCAST_IROH_ALPN).await {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("iroh connect failed: {e}")));
                            endpoint.close().await;
                            return;
                        }
                    };

                    let (mut ctrl_send, mut ctrl_recv) = match conn.open_bi().await {
                        Ok(pair) => pair,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("iroh open_bi failed: {e}")));
                            conn.close(1u32.into(), b"open_bi failed");
                            endpoint.close().await;
                            return;
                        }
                    };

                    let hs = IrohClientHandshake {
                        version: HANDSHAKE_VERSION,
                        auth_token,
                    };
                    let hs_bytes = match postcard::to_allocvec(&hs) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("handshake serialize error: {e}")));
                            endpoint.close().await;
                            return;
                        }
                    };
                    if let Err(e) = write_frame(&mut ctrl_send, KIND_C2S, &hs_bytes).await {
                        let _ = ready_tx.send(Err(e));
                        endpoint.close().await;
                        return;
                    }

                    match read_frame(&mut ctrl_recv, 64 * 1024).await {
                        Ok((_, bytes)) => match postcard::from_bytes::<IrohServerHandshake>(&bytes) {
                            Ok(IrohServerHandshake::Accepted) => {}
                            Ok(IrohServerHandshake::Rejected { reason }) => {
                                let _ = ready_tx.send(Err(format!("server rejected connection: {reason}")));
                                conn.close(1u32.into(), b"rejected");
                                endpoint.close().await;
                                return;
                            }
                            Err(e) => {
                                let _ = ready_tx.send(Err(format!("invalid server handshake: {e}")));
                                endpoint.close().await;
                                return;
                            }
                        },
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("server handshake failed: {e}")));
                            endpoint.close().await;
                            return;
                        }
                    }

                    let _ = ready_tx.send(Ok(()));
                    let _ = event_tx.send(IrohClientEvent::Connected);

                    // 1. Outbound commands (C2S + RequestKeyframe + Mic PCMU)
                    let conn_cmd = conn.clone();
                    let stop_cmd = stop_bg.clone();
                    let cmd_task = tokio::spawn(async move {
                        while !stop_cmd.load(Ordering::Relaxed) {
                            let cmd = match tokio::time::timeout(
                                Duration::from_millis(100),
                                cmd_rx.recv(),
                            )
                            .await
                            {
                                Ok(Some(c)) => c,
                                Ok(None) => break,
                                Err(_) => continue,
                            };
                            match cmd {
                                IrohClientCmd::SendC2s(msg) => {
                                    if let Ok(bytes) = encode_c2s(&msg) {
                                        if write_frame(&mut ctrl_send, KIND_C2S, &bytes)
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                                IrohClientCmd::RequestKeyframe => {
                                    if write_frame(&mut ctrl_send, KIND_REQUEST_KEYFRAME, &[])
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                IrohClientCmd::SendMicPcmu(pcmu) => {
                                    if !pcmu.is_empty() {
                                        let mut buf = Vec::with_capacity(1 + pcmu.len());
                                        buf.push(DGRAM_AUDIO_PCMU);
                                        buf.extend_from_slice(&pcmu);
                                        let _ = conn_cmd.send_datagram(Bytes::from(buf));
                                    }
                                }
                            }
                        }
                        let _ = ctrl_send.finish();
                    });

                    // 2. Inbound control messages (S2C)
                    let ev_ctrl = event_tx.clone();
                    let ctrl_task = tokio::spawn(async move {
                        loop {
                            match read_frame(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES).await {
                                Ok((KIND_S2C, payload)) => {
                                    if let Ok(msg) = decode_s2c(&payload) {
                                        if ev_ctrl.send(IrohClientEvent::Control(msg)).is_err() {
                                            break;
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(_) => break,
                            }
                        }
                    });

                    // 3. Inbound video frames (per-frame uni-streams, drop out-of-order older frames)
                    let conn_v = conn.clone();
                    let ev_v = event_tx.clone();
                    let video_task = tokio::spawn(async move {
                        let last_seq = Arc::new(std::sync::Mutex::new(0u64));
                        while let Ok(mut recv) = conn_v.accept_uni().await {
                            let ev_v = ev_v.clone();
                            let last_seq = last_seq.clone();
                            tokio::spawn(async move {
                                let mut hdr = [0u8; 13];
                                if recv.read_exact(&mut hdr).await.is_err() {
                                    return;
                                }
                                if hdr[0] != STREAM_VIDEO_AU {
                                    return;
                                }
                                let seq = u64::from_be_bytes([
                                    hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8],
                                ]);
                                let len = u32::from_be_bytes([hdr[9], hdr[10], hdr[11], hdr[12]])
                                    as usize;
                                if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
                                    return;
                                }
                                let mut au = vec![0u8; len];
                                if recv.read_exact(&mut au).await.is_err() {
                                    return;
                                }
                                // Serialize sequence check/update and enqueue so H.264 AUs are
                                // always delivered in strictly increasing sequence order.
                                let mut last =
                                    last_seq.lock().unwrap_or_else(|e| e.into_inner());
                                if seq > *last {
                                    *last = seq;
                                    let _ = ev_v.send(IrohClientEvent::VideoAu(Arc::from(au)));
                                }
                            });
                        }
                    });

                    // 4. Inbound audio PCMU datagrams
                    let conn_a = conn.clone();
                    let ev_a = event_tx.clone();
                    let audio_task = tokio::spawn(async move {
                        while let Ok(dgram) = conn_a.read_datagram().await {
                            if dgram.len() > 1 && dgram[0] == DGRAM_AUDIO_PCMU {
                                if ev_a
                                    .send(IrohClientEvent::AudioPcmu(Arc::from(&dgram[1..])))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    });

                    // Wait until either control stream closes, connection closes, or stop requested.
                    tokio::select! {
                        _ = ctrl_task => {}
                        _ = conn.closed() => {}
                        _ = async {
                            while !stop_bg.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        } => {
                            conn.close(0u32.into(), b"client stop");
                        }
                    }

                    cmd_task.abort();
                    video_task.abort();
                    audio_task.abort();
                    let _ = event_tx.send(IrohClientEvent::Disconnected);
                    endpoint.close().await;
                });
            })
            .map_err(|e| format!("spawn wlcast-iroh-client thread failed: {e}"))?;

        ready_rx
            .recv()
            .map_err(|_| "iroh client thread exited before connecting".to_string())??;

        Ok(Self {
            events: event_rx,
            handle: IrohClientHandle { cmd_tx, stop },
            join: Some(join),
        })
    }

    pub fn handle(&self) -> IrohClientHandle {
        self.handle.clone()
    }

    pub fn stop(mut self) {
        self.handle.stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for IrohClientSession {
    fn drop(&mut self) {
        self.handle.stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use wlcast_proto::{ChromaFormat, VideoCodec};

    #[test]
    fn ticket_roundtrip_and_detection() {
        let key = SecretKey::generate();
        let addr = EndpointAddr::new(key.public());
        let ticket = IrohTicket::new(addr.clone(), Some("secret-123".to_string()));
        let encoded = ticket.encode().expect("encode ticket");
        assert!(is_iroh_target(&encoded));
        assert!(is_iroh_target(&format!("iroh://{encoded}")));
        assert!(!is_iroh_target("127.0.0.1:9000"));
        assert!(!is_iroh_target("https://example.com:9000"));

        let decoded = IrohTicket::decode(&encoded).expect("decode ticket");
        assert_eq!(decoded.addr.id, addr.id);
        assert_eq!(decoded.auth_token.as_deref(), Some("secret-123"));
    }

    #[test]
    fn iroh_local_end_to_end_control_video_audio_and_auth() {
        let stop = Arc::new(AtomicBool::new(false));
        let (srv_ready_tx, srv_ready_rx) = mpsc::channel::<()>();
        let (srv_kf_tx, srv_kf_rx) = mpsc::channel::<()>();

        let server = spawn_iroh_server(
            IrohServerConfig {
                relay: IrohRelayConfig::Disabled,
                key_path: None,
                auth_token: Some("tok-abc".to_string()),
            },
            stop.clone(),
            move |mut transport| {
                let _ = srv_ready_tx.send(());
                transport.send_control(
                    &S2C::ServerHello {
                        session_id: 7,
                        video_codec: VideoCodec::H264,
                        chroma: ChromaFormat::Yuv420,
                        supports_audio: true,
                    },
                    false,
                );
                let _ = transport.send_video_au(vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]);
                transport.send_audio_pcmu(vec![0x7f; 160]);

                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    for ev in transport.poll_events(Duration::from_millis(50)) {
                        match ev {
                            ServerTransportEvent::Control(C2S::Ping { seq }) => {
                                transport.send_control(&S2C::Pong { seq }, false);
                            }
                            ServerTransportEvent::RequestKeyframe => {
                                let _ = srv_kf_tx.send(());
                            }
                            ServerTransportEvent::Disconnected => return,
                            _ => {}
                        }
                    }
                }
            },
        )
        .expect("spawn iroh server");

        // 1. Wrong token must be rejected.
        let bad = IrohClientSession::connect(
            &server.ticket,
            IrohClientConfig {
                relay: IrohRelayConfig::Disabled,
                auth_token: Some("wrong-token".to_string()),
            },
        );
        assert!(bad.is_err(), "expected unauthorized client to be rejected");

        // 2. Valid token succeeds and exchanges control + video + audio + keyframe request.
        let client = IrohClientSession::connect(
            &server.ticket,
            IrohClientConfig {
                relay: IrohRelayConfig::Disabled,
                auth_token: None, // uses token embedded in ticket
            },
        )
        .expect("connect iroh client");

        srv_ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server accepted session");

        let handle = client.handle();
        handle.send_c2s(C2S::Ping { seq: 99 });
        handle.request_keyframe();

        let mut got_hello = false;
        let mut got_pong = false;
        let mut got_video = false;
        let mut got_audio = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline
            && !(got_hello && got_pong && got_video && got_audio)
        {
            if let Ok(ev) = client.events.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    IrohClientEvent::Control(S2C::ServerHello { session_id: 7, .. }) => {
                        got_hello = true;
                    }
                    IrohClientEvent::Control(S2C::Pong { seq: 99 }) => {
                        got_pong = true;
                    }
                    IrohClientEvent::VideoAu(au) if au.as_ref() == [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e] => {
                        got_video = true;
                    }
                    IrohClientEvent::AudioPcmu(pkt) if pkt.len() == 160 => {
                        got_audio = true;
                    }
                    _ => {}
                }
            }
        }

        assert!(got_hello, "did not receive ServerHello over iroh");
        assert!(got_pong, "did not receive Pong over iroh");
        assert!(got_video, "did not receive VideoAu over iroh");
        assert!(got_audio, "did not receive AudioPcmu over iroh");
        srv_kf_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server did not receive RequestKeyframe over iroh");

        client.stop();
        server.stop();
    }
}
