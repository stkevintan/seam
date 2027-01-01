mod types;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use wlcast_core::{
    is_iroh_target, AudioOutputMode, ClientConnection, ClientEvent, ClientHandle, ConnectOptions,
    DecoderKind, IrohRelayConfig, SessionState, TlsClientConfig, VideoOutputMode,
};
use wlcast_proto::{split_bulk_c2s, BulkKind, C2S, ChromaFormat, VideoCodec, MAX_BULK_BYTES};

pub use types::*;

uniffi::setup_scaffolding!();

/// Callback interface implemented by native Apple (Swift), Android (Kotlin), or desktop apps
/// to receive connection lifecycle events, headless `SessionState` UI effects, and video/audio.
#[uniffi::export(callback_interface)]
pub trait WlcastEventHandler: Send + Sync {
    fn on_connected(&self);
    fn on_disconnected(&self);
    fn on_effect(&self, effect: FfiSessionEffect);
    /// Delivered when `video_output == FfiVideoOutputMode::EncodedAnnexB`.
    /// `layout` is already matched to `epoch` via `SessionState::select_layout_for_epoch`.
    fn on_encoded_video(
        &self,
        epoch: Option<u32>,
        layout: Option<FfiLayoutSnapshot>,
        annexb: Vec<u8>,
    );
    /// Delivered when `video_output == FfiVideoOutputMode::DecodedSoftware`.
    fn on_decoded_frame(
        &self,
        epoch: Option<u32>,
        layout: Option<FfiLayoutSnapshot>,
        frame: FfiDecodedFrame,
    );
    /// Delivered when `audio_output == FfiAudioOutputMode::RawPcmu` (8 kHz mono G.711 u-law).
    fn on_audio_pcmu(&self, pcmu: Vec<u8>);
}

#[derive(uniffi::Object)]
pub struct WlcastClient {
    handle: ClientHandle,
    state: Arc<RwLock<SessionState>>,
    next_transfer_id: AtomicU32,
    dispatch_join: Mutex<Option<JoinHandle<()>>>,
}

#[uniffi::export]
impl WlcastClient {
    /// Connect to a `wlcast-server` signaling endpoint and start the background WebRTC &
    /// headless `SessionState` dispatch loop.
    #[uniffi::constructor]
    pub fn connect(
        config: FfiConnectConfig,
        handler: Box<dyn WlcastEventHandler>,
    ) -> Result<Arc<Self>, FfiError> {
        let video_output = match config.video_output {
            FfiVideoOutputMode::EncodedAnnexB => VideoOutputMode::EncodedAnnexB,
            FfiVideoOutputMode::DecodedSoftware => VideoOutputMode::Decoded,
        };
        let forward_audio = config.audio_output == FfiAudioOutputMode::RawPcmu;

        let conn = if is_iroh_target(&config.server_addr) {
            let opts = ConnectOptions {
                auth_token: config.auth_token,
                tls: None,
                mic_enabled: false,
                decoder: DecoderKind::OpenH264,
                video_output,
                audio_output: AudioOutputMode::RawPcmu,
            };
            ClientConnection::connect_iroh(&config.server_addr, &IrohRelayConfig::Default, &opts)
                .map_err(|detail| FfiError::ConnectionFailed { detail })?
        } else {
            let server_addr = resolve_server_addr(&config.server_addr)?;
            let local_ip = match config.local_ip.as_deref() {
                Some(s) if !s.trim().is_empty() => s.trim().parse::<IpAddr>().map_err(|e| {
                    FfiError::InvalidAddress {
                        detail: format!("invalid local_ip '{s}': {e}"),
                    }
                })?,
                _ => detect_local_ip(server_addr),
            };

            let tls = config.tls.map(|t| TlsClientConfig {
                server_name: t.server_name,
                ca_cert_path: t.ca_cert_path.map(PathBuf::from),
                insecure_skip_verify: t.insecure_skip_verify,
            });

            let opts = ConnectOptions {
                auth_token: config.auth_token,
                tls,
                mic_enabled: false,
                decoder: DecoderKind::OpenH264,
                video_output,
                audio_output: AudioOutputMode::RawPcmu,
            };

            ClientConnection::connect_with_options(server_addr, local_ip, &opts)
                .map_err(|detail| FfiError::ConnectionFailed { detail })?
        };
        let handle = conn.handle();
        let state = Arc::new(RwLock::new(SessionState::new()));
        let state_bg = state.clone();

        let join = std::thread::Builder::new()
            .name("wlcast-ffi-dispatch".into())
            .spawn(move || {
                while let Ok(ev) = conn.events.recv() {
                    match ev {
                        ClientEvent::Connected => {
                            handler.on_connected();
                        }
                        ClientEvent::Disconnected => {
                            if let Ok(mut st) = state_bg.write() {
                                st.reset();
                            }
                            handler.on_disconnected();
                        }
                        ClientEvent::Control(msg) => {
                            let effects = match state_bg.write() {
                                Ok(mut st) => st.apply_control(msg),
                                Err(_) => continue,
                            };
                            for fx in effects {
                                handler.on_effect(fx.into());
                            }
                        }
                        ClientEvent::EncodedVideo { epoch, annexb } => {
                            let layout = state_bg
                                .write()
                                .ok()
                                .and_then(|mut st| st.select_layout_for_epoch(epoch).cloned())
                                .map(Into::into);
                            handler.on_encoded_video(epoch, layout, annexb.to_vec());
                        }
                        ClientEvent::VideoFrame { epoch, frame } => {
                            let layout = state_bg
                                .write()
                                .ok()
                                .and_then(|mut st| st.select_layout_for_epoch(epoch).cloned())
                                .map(Into::into);
                            handler.on_decoded_frame(epoch, layout, frame.into());
                        }
                        ClientEvent::AudioPcmu(pcmu) => {
                            if forward_audio {
                                handler.on_audio_pcmu(pcmu.to_vec());
                            }
                        }
                    }
                }
                conn.shutdown();
            })
            .map_err(|e| FfiError::ConnectionFailed {
                detail: format!("failed to spawn dispatch thread: {e}"),
            })?;

        Ok(Arc::new(Self {
            handle,
            state,
            next_transfer_id: AtomicU32::new(1),
            dispatch_join: Mutex::new(Some(join)),
        }))
    }

    /// Snapshot of all currently mapped remote windows.
    pub fn windows(&self) -> Vec<FfiWindowMeta> {
        self.state
            .read()
            .map(|st| st.windows.values().cloned().map(Into::into).collect())
            .unwrap_or_default()
    }

    /// Cached RGBA icon for `win_id`, if the server has sent one.
    pub fn window_icon(&self, win_id: u32) -> Option<FfiWindowIcon> {
        self.state.read().ok().and_then(|st| {
            st.window_icons
                .get(&win_id)
                .map(|(width, height, rgba)| FfiWindowIcon {
                    width: *width,
                    height: *height,
                    rgba: rgba.clone(),
                })
        })
    }

    /// Currently active atlas layout snapshot.
    pub fn active_layout(&self) -> Option<FfiLayoutSnapshot> {
        self.state
            .read()
            .ok()
            .and_then(|st| st.active_layout().cloned().map(Into::into))
    }

    /// Resolve and activate the atlas layout matching `epoch` (or the newest layout if `None`).
    pub fn select_layout_for_epoch(&self, epoch: Option<u32>) -> Option<FfiLayoutSnapshot> {
        self.state
            .write()
            .ok()
            .and_then(|mut st| st.select_layout_for_epoch(epoch).cloned().map(Into::into))
    }

    /// Cached list of remote `.desktop` GUI applications advertised by `AppList`.
    pub fn remote_apps(&self) -> Vec<FfiAppEntry> {
        self.state
            .read()
            .map(|st| st.remote_apps.iter().cloned().map(Into::into).collect())
            .unwrap_or_default()
    }

    /// Send `C2S::ClientHello` after receiving `on_connected`.
    pub fn send_client_hello(&self, displays: Vec<FfiDisplayInfo>, resume_session_id: Option<u64>) {
        self.handle.send(C2S::ClientHello {
            supported_codecs: vec![(VideoCodec::H264, ChromaFormat::Yuv420)],
            displays: displays.into_iter().map(Into::into).collect(),
            resume_session_id,
        });
    }

    pub fn send_window_move(&self, win_id: u32, x: i32, y: i32) {
        self.handle.send(C2S::WindowMove { win_id, x, y });
    }

    pub fn send_window_resize(&self, win_id: u32, w: u16, h: u16, scale: f32) {
        self.handle.send(C2S::WindowResize {
            win_id,
            w,
            h,
            scale,
        });
    }

    pub fn send_window_focus(&self, win_id: u32, focused: bool) {
        self.handle.send(C2S::WindowFocus { win_id, focused });
    }

    pub fn send_window_close(&self, win_id: u32) {
        self.handle.send(C2S::WindowClose { win_id });
    }

    pub fn send_window_force_close(&self, win_id: u32) {
        self.handle.send(C2S::WindowForceClose { win_id });
    }

    pub fn send_window_state_sync(&self, win_id: u32, maximized: bool, fullscreen: bool) {
        self.handle.send(C2S::WindowStateSync {
            win_id,
            maximized,
            fullscreen,
        });
    }

    pub fn send_window_set_visible(&self, win_id: u32, visible: bool) {
        self.handle
            .send(C2S::WindowSetVisible { win_id, visible });
    }

    /// Unreliable pointer motion over `dc-pointer` (low latency for hover/drag).
    pub fn send_pointer_move(&self, win_id: u32, x: f32, y: f32) {
        self.handle.send(C2S::PointerMove { win_id, x, y });
    }

    /// Ordered reliable pointer move over `dc-input` (use right before click/scroll).
    pub fn send_pointer_move_reliable(&self, win_id: u32, x: f32, y: f32) {
        self.handle.send_reliable(C2S::PointerMove { win_id, x, y });
    }

    pub fn send_pointer_button(&self, win_id: u32, button: u32, pressed: bool) {
        self.handle.send(C2S::PointerButton {
            win_id,
            button,
            pressed,
        });
    }

    pub fn send_pointer_scroll(&self, win_id: u32, dx: f32, dy: f32) {
        self.handle.send(C2S::PointerScroll { win_id, dx, dy });
    }

    pub fn send_key_event(&self, keycode: u32, pressed: bool, modifiers: u16) {
        self.handle.send(C2S::KeyEvent {
            keycode,
            pressed,
            modifiers,
        });
    }

    pub fn send_ime_preedit(
        &self,
        win_id: u32,
        text: String,
        cursor_start: Option<u32>,
        cursor_end: Option<u32>,
    ) {
        let cursor = match (cursor_start, cursor_end) {
            (Some(s), Some(e)) => Some((s, e)),
            _ => None,
        };
        self.handle.send(C2S::ImePreedit {
            win_id,
            text,
            cursor,
        });
    }

    pub fn send_ime_commit(&self, win_id: u32, text: String) {
        self.handle.send(C2S::ImeCommit { win_id, text });
    }

    pub fn send_clipboard_text(&self, text: String) {
        self.handle.send(C2S::ClipboardUpdate { text });
    }

    pub fn send_clipboard_image_png(&self, png_bytes: Vec<u8>) -> Result<(), FfiError> {
        self.send_bulk(BulkKind::ClipboardImagePng, 0, String::new(), &png_bytes)
    }

    pub fn send_file_drop(&self, win_id: u32, name: String, bytes: Vec<u8>) -> Result<(), FfiError> {
        self.send_bulk(BulkKind::FileDrop, win_id, name, &bytes)
    }

    pub fn send_tray_activate(&self, id: String, x: i32, y: i32) {
        self.handle.send(C2S::TrayActivate { id, x, y });
    }

    pub fn send_tray_menu_click(&self, id: String, item_id: i32) {
        self.handle.send(C2S::TrayMenuClick { id, item_id });
    }

    pub fn request_app_list(&self) {
        self.handle.send(C2S::RequestAppList);
    }

    pub fn launch_app(&self, id: String) {
        self.handle.send(C2S::LaunchApp { id });
    }

    pub fn set_url_forwarding(&self, enabled: bool) {
        self.handle.send(C2S::SetUrlForwarding { enabled });
    }

    pub fn open_url_remote(&self, url: String) {
        self.handle.send(C2S::OpenUrlRemote { url });
    }

    pub fn send_ping(&self, seq: u64) {
        self.handle.send(C2S::Ping { seq });
    }

    /// Request a fresh H.264 IDR keyframe (PLI) from the server.
    pub fn request_keyframe(&self) {
        self.handle.request_keyframe();
    }

    /// Stop the WebRTC session and join the background dispatch thread (safe to call from
    /// any thread, including inside an `WlcastEventHandler` callback).
    pub fn disconnect(&self) {
        self.handle.stop();
        let join = self.dispatch_join.lock().ok().and_then(|mut g| g.take());
        if let Some(j) = join {
            if j.thread().id() != std::thread::current().id() {
                let _ = j.join();
            }
        }
    }
}

impl WlcastClient {
    fn send_bulk(
        &self,
        kind: BulkKind,
        win_id: u32,
        name: String,
        bytes: &[u8],
    ) -> Result<(), FfiError> {
        if bytes.len() > MAX_BULK_BYTES {
            return Err(FfiError::BulkTooLarge {
                actual_bytes: bytes.len() as u64,
                max_bytes: MAX_BULK_BYTES as u64,
            });
        }
        if bytes.is_empty() {
            return Ok(());
        }
        let transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        for chunk in split_bulk_c2s(transfer_id, kind, win_id, &name, bytes) {
            self.handle.send(chunk);
        }
        Ok(())
    }
}

impl Drop for WlcastClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn resolve_server_addr(addr: &str) -> Result<SocketAddr, FfiError> {
    let trimmed = addr.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Ok(sock);
    }
    trimmed
        .to_socket_addrs()
        .map_err(|e| FfiError::InvalidAddress {
            detail: format!("failed to resolve '{trimmed}': {e}"),
        })?
        .next()
        .ok_or_else(|| FfiError::InvalidAddress {
            detail: format!("no socket address resolved for '{trimmed}'"),
        })
}

fn detect_local_ip(server_addr: SocketAddr) -> IpAddr {
    let bind_addr: SocketAddr = if server_addr.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    if let Ok(sock) = UdpSocket::bind(bind_addr) {
        if sock.connect(server_addr).is_ok() {
            if let Ok(local) = sock.local_addr() {
                if !local.ip().is_unspecified() {
                    return local.ip();
                }
            }
        }
    }
    if server_addr.is_ipv6() {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}
