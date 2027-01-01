use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u8 = 2;

pub const DC_CTRL: &str = "dc-ctrl";
pub const DC_INPUT: &str = "dc-input";
pub const DC_POINTER: &str = "dc-pointer";
pub const DC_BULK: &str = "dc-bulk";

/// Chunk payload size for `BulkChunk` transfers over `dc-bulk` (well below SCTP MTU/limits).
pub const BULK_CHUNK_SIZE: usize = 16 * 1024;
/// Safety ceiling for a single bulk transfer (32 MiB).
pub const MAX_BULK_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkKind {
    ClipboardImagePng,
    FileDrop,
}

/// Fixed 16-byte UUID for Seam H.264 SEI User Data Unregistered (payloadType = 5).
/// Carries the exact `layout_epoch: u32` inside each encoded video Access Unit.
pub const SEAM_EPOCH_SEI_UUID: [u8; 16] = [
    0x53, 0x45, 0x41, 0x4d, // "SEAM"
    0x45, 0x50, 0x4f, 0x43, // "EPOC"
    0x48, 0x56, 0x30, 0x31, // "HV01"
    0xa7, 0x3c, 0x91, 0xe4,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChromaFormat {
    Yuv420,
    Yuv444,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    Toplevel,
    Popup,
    Menu,
    Tooltip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageEncoding {
    WebpLossless,
    WebpLossy,
    Png,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowMeta {
    pub win_id: u32,
    pub kind: WindowKind,
    pub parent_id: Option<u32>,
    pub rel_x: i32,
    pub rel_y: i32,
    pub w: u16,
    pub h: u16,
    pub scale: f32,
    pub title: String,
    pub app_id: String,
    pub accept_focus: bool,
    pub input_region: Option<Vec<Rect>>,
    pub decorated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowMetaPatch {
    pub win_id: u32,
    pub rel_x: Option<i32>,
    pub rel_y: Option<i32>,
    pub w: Option<u16>,
    pub h: Option<u16>,
    pub scale: Option<f32>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasSlot {
    pub win_id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub w: u16,
    pub h: u16,
    pub scale: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    /// Desktop entry identifier (e.g. `firefox.desktop`), used by `C2S::LaunchApp`.
    pub id: String,
    /// Human-readable application name from `[Desktop Entry] Name=`.
    pub name: String,
    /// Optional short subtitle/generic name from `GenericName=`.
    pub generic_name: String,
    /// Semicolon-separated XDG categories (e.g. `Network;WebBrowser;`).
    pub categories: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowStateAction {
    /// Minimize (`true`) or restore/unminimize (`false`) the local OS window.
    SetMinimized(bool),
    /// `Some(true)` = maximize, `Some(false)` = restore/unmaximize, `None` = toggle.
    SetMaximized(Option<bool>),
    /// `Some(true)` = borderless fullscreen, `Some(false)` = exit fullscreen, `None` = toggle.
    SetFullscreen(Option<bool>),
    /// Window stacking level: `-1` = always on bottom, `0` = normal, `1` = always on top.
    SetLevel(i8),
    /// Unminimize (if minimized) and raise/focus the local OS window.
    Activate,
    /// Request taskbar/dock user attention (`true` = critical, `false` = informational).
    RequestAttention(bool),
}

/// One entry in a remote system tray icon's native context menu (`com.canonical.dbusmenu`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayMenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
    pub checked: Option<bool>,
    pub children: Vec<TrayMenuItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum S2C {
    ServerHello {
        session_id: u64,
        video_codec: VideoCodec,
        chroma: ChromaFormat,
        supports_audio: bool,
    },
    WindowCreate(WindowMeta),
    WindowUpdate(WindowMetaPatch),
    WindowDestroy {
        win_id: u32,
    },
    AtlasLayout {
        epoch: u32,
        atlas_w: u16,
        atlas_h: u16,
        slots: Vec<AtlasSlot>,
    },
    DirectFrame {
        win_id: u32,
        w: u16,
        h: u16,
        encoding: ImageEncoding,
        bytes: Vec<u8>,
    },
    LosslessPatch {
        win_id: u32,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        encoding: ImageEncoding,
        bytes: Vec<u8>,
    },
    ImeState {
        win_id: u32,
        enabled: bool,
        cursor_rect: Rect,
    },
    ClipboardUpdate {
        text: String,
    },
    BulkChunk {
        transfer_id: u32,
        kind: BulkKind,
        name: String,
        total_len: u32,
        offset: u32,
        data: Vec<u8>,
    },
    DesktopNotification {
        app_name: String,
        summary: String,
        body: String,
    },
    TrayUpdate {
        id: String,
        title: String,
        tooltip: String,
        icon_w: u16,
        icon_h: u16,
        icon_rgba: Vec<u8>,
    },
    TrayRemove {
        id: String,
    },
    Pong {
        seq: u64,
    },
    WindowIcon {
        win_id: u32,
        width: u16,
        height: u16,
        rgba: Vec<u8>,
    },
    WindowStartMove {
        win_id: u32,
    },
    WindowStartResize {
        win_id: u32,
        /// EWMH `_NET_WM_MOVERESIZE` direction (0=NW, 1=N, 2=NE, 3=E, 4=SE, 5=S, 6=SW, 7=W).
        direction: u8,
    },
    WindowState {
        win_id: u32,
        action: WindowStateAction,
    },
    /// Server-discovered GUI `.desktop` applications available to launch remotely.
    AppList {
        apps: Vec<AppEntry>,
    },
    /// Server requests the client to open an `http://` or `https://` URL in the local OS browser.
    OpenUrl {
        url: String,
    },
    /// Server notifies the client of the active pointer cursor shape for a window.
    CursorShape {
        win_id: u32,
        shape: CursorShape,
    },
    /// Native context menu layout (`com.canonical.dbusmenu`) for a remote system tray icon.
    TrayMenuUpdate {
        id: String,
        items: Vec<TrayMenuItem>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum C2S {
    ClientHello {
        supported_codecs: Vec<(VideoCodec, ChromaFormat)>,
        displays: Vec<DisplayInfo>,
        resume_session_id: Option<u64>,
    },
    WindowMove {
        win_id: u32,
        x: i32,
        y: i32,
    },
    WindowResize {
        win_id: u32,
        w: u16,
        h: u16,
        scale: f32,
    },
    WindowFocus {
        win_id: u32,
        focused: bool,
    },
    WindowClose {
        win_id: u32,
    },
    PointerMove {
        win_id: u32,
        x: f32,
        y: f32,
    },
    PointerButton {
        win_id: u32,
        button: u32,
        pressed: bool,
    },
    PointerScroll {
        win_id: u32,
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        keycode: u32,
        pressed: bool,
        modifiers: u16,
    },
    ImePreedit {
        win_id: u32,
        text: String,
        cursor: Option<(u32, u32)>,
    },
    ImeCommit {
        win_id: u32,
        text: String,
    },
    ClipboardUpdate {
        text: String,
    },
    TrayActivate {
        id: String,
        x: i32,
        y: i32,
    },
    BulkChunk {
        transfer_id: u32,
        kind: BulkKind,
        win_id: u32,
        name: String,
        total_len: u32,
        offset: u32,
        data: Vec<u8>,
    },
    Ping {
        seq: u64,
    },
    /// Client notifies server when the local OS window's maximized or fullscreen state changes
    /// (e.g. via OS shortcuts like Win+Up/Down, Aero Snap, or native titlebar double-click),
    /// so the remote WM's `_NET_WM_STATE` stays in sync with the client.
    WindowStateSync {
        win_id: u32,
        maximized: bool,
        fullscreen: bool,
    },
    /// Force-terminate the process owning `win_id` (`SIGTERM` via `_NET_WM_PID` / Wayland PID).
    WindowForceClose {
        win_id: u32,
    },
    /// Client notifies server whether a window is currently visible or hidden in the Session Manager.
    /// Hidden windows pause frame capture/streaming to save CPU and bandwidth until unhidden.
    WindowSetVisible {
        win_id: u32,
        visible: bool,
    },
    /// Request a fresh scan of remote `.desktop` GUI applications.
    RequestAppList,
    /// Launch a previously advertised `.desktop` application by its `AppEntry::id`.
    LaunchApp {
        id: String,
    },
    /// Toggle whether the server should forward external URLs to this client (`true`) or open them remotely (`false`).
    SetUrlForwarding {
        enabled: bool,
    },
    /// Bounce a URL back to the server to open in the remote browser (e.g. client-side override or rule match).
    OpenUrlRemote {
        url: String,
    },
    /// Client clicked an item in a remote system tray icon's native `dbusmenu` context menu.
    TrayMenuClick {
        id: String,
        item_id: i32,
    },
}

#[derive(Debug)]
pub enum ProtoError {
    Empty,
    UnsupportedVersion(u8),
    Codec(postcard::Error),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Empty => write!(f, "empty protocol frame"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::Codec(e) => write!(f, "postcard codec error: {e}"),
        }
    }
}

impl std::error::Error for ProtoError {}

pub fn encode_s2c(msg: &S2C) -> Result<Vec<u8>, ProtoError> {
    let mut out = vec![PROTOCOL_VERSION];
    let payload = postcard::to_allocvec(msg).map_err(ProtoError::Codec)?;
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_s2c(bytes: &[u8]) -> Result<S2C, ProtoError> {
    let (&ver, rest) = bytes.split_first().ok_or(ProtoError::Empty)?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion(ver));
    }
    postcard::from_bytes(rest).map_err(ProtoError::Codec)
}

pub fn encode_c2s(msg: &C2S) -> Result<Vec<u8>, ProtoError> {
    let mut out = vec![PROTOCOL_VERSION];
    let payload = postcard::to_allocvec(msg).map_err(ProtoError::Codec)?;
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_c2s(bytes: &[u8]) -> Result<C2S, ProtoError> {
    let (&ver, rest) = bytes.split_first().ok_or(ProtoError::Empty)?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion(ver));
    }
    postcard::from_bytes(rest).map_err(ProtoError::Codec)
}

/// Build an Annex-B H.264 SEI NALU (user_data_unregistered, type=5) carrying `layout_epoch`.
/// Uses emulation-prevention byte escaping (0x00 0x00 0x03) so it is 100% H.264 compliant.
pub fn build_epoch_sei_nalu(epoch: u32) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(2 + 16 + 4 + 1);
    rbsp.push(5); // payloadType = user_data_unregistered
    rbsp.push(20); // payloadSize = 16 (UUID) + 4 (u32 BE)
    rbsp.extend_from_slice(&SEAM_EPOCH_SEI_UUID);
    rbsp.extend_from_slice(&epoch.to_be_bytes());
    rbsp.push(0x80); // rbsp_trailing_bits

    let mut out = Vec::with_capacity(4 + 1 + rbsp.len() + 4);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x06]); // Start code + NALU header (type 6 = SEI)
    let mut zero_count = 0u8;
    for b in rbsp {
        if zero_count == 2 && b <= 3 {
            out.push(0x03);
            zero_count = 0;
        }
        out.push(b);
        if b == 0 {
            zero_count = zero_count.saturating_add(1);
        } else {
            zero_count = 0;
        }
    }
    out
}

/// Scan an Annex-B H.264 Access Unit and extract the `layout_epoch` from Seam's SEI NALU if present.
pub fn extract_epoch_from_annexb(annexb: &[u8]) -> Option<u32> {
    let mut i = 0;
    while i + 4 < annexb.len() {
        let start_len = if annexb[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if annexb[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let nalu_start = i + start_len;
        if nalu_start >= annexb.len() {
            break;
        }
        let mut nalu_end = nalu_start + 1;
        while nalu_end + 2 < annexb.len() {
            if annexb[nalu_end] == 0
                && annexb[nalu_end + 1] == 0
                && (annexb[nalu_end + 2] == 1
                    || (nalu_end + 3 < annexb.len()
                        && annexb[nalu_end + 2] == 0
                        && annexb[nalu_end + 3] == 1))
            {
                break;
            }
            nalu_end += 1;
        }
        if nalu_end + 2 >= annexb.len() {
            nalu_end = annexb.len();
        }

        let nalu = &annexb[nalu_start..nalu_end];
        if !nalu.is_empty() && (nalu[0] & 0x1f) == 6 {
            let rbsp = unescape_rbsp(&nalu[1..]);
            if rbsp.len() >= 22
                && rbsp[0] == 5
                && rbsp[1] == 20
                && rbsp[2..18] == SEAM_EPOCH_SEI_UUID
            {
                let epoch = u32::from_be_bytes([rbsp[18], rbsp[19], rbsp[20], rbsp[21]]);
                return Some(epoch);
            }
        }
        i = nalu_end;
    }
    None
}

fn unescape_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zero_count = 0u8;
    for &b in ebsp {
        if zero_count == 2 && b == 0x03 {
            zero_count = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zero_count = zero_count.saturating_add(1);
        } else {
            zero_count = 0;
        }
    }
    out
}

/// Fast non-cryptographic 64-bit FNV-1a hash used to deduplicate clipboard images.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn split_bulk_s2c(transfer_id: u32, kind: BulkKind, name: &str, bytes: &[u8]) -> Vec<S2C> {
    if bytes.is_empty() || bytes.len() > MAX_BULK_BYTES {
        return Vec::new();
    }
    let total_len = bytes.len() as u32;
    let mut out = Vec::with_capacity((bytes.len() + BULK_CHUNK_SIZE - 1) / BULK_CHUNK_SIZE);
    for (idx, chunk) in bytes.chunks(BULK_CHUNK_SIZE).enumerate() {
        out.push(S2C::BulkChunk {
            transfer_id,
            kind,
            name: if idx == 0 {
                name.to_string()
            } else {
                String::new()
            },
            total_len,
            offset: (idx * BULK_CHUNK_SIZE) as u32,
            data: chunk.to_vec(),
        });
    }
    out
}

pub fn split_bulk_c2s(
    transfer_id: u32,
    kind: BulkKind,
    win_id: u32,
    name: &str,
    bytes: &[u8],
) -> Vec<C2S> {
    if bytes.is_empty() || bytes.len() > MAX_BULK_BYTES {
        return Vec::new();
    }
    let total_len = bytes.len() as u32;
    let mut out = Vec::with_capacity((bytes.len() + BULK_CHUNK_SIZE - 1) / BULK_CHUNK_SIZE);
    for (idx, chunk) in bytes.chunks(BULK_CHUNK_SIZE).enumerate() {
        out.push(C2S::BulkChunk {
            transfer_id,
            kind,
            win_id,
            name: if idx == 0 {
                name.to_string()
            } else {
                String::new()
            },
            total_len,
            offset: (idx * BULK_CHUNK_SIZE) as u32,
            data: chunk.to_vec(),
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedBulk {
    pub kind: BulkKind,
    pub win_id: u32,
    pub name: String,
    pub bytes: Vec<u8>,
}

struct InFlightBulk {
    kind: BulkKind,
    win_id: u32,
    name: String,
    total_len: usize,
    buf: Vec<u8>,
    received: usize,
}

#[derive(Default)]
pub struct BulkAssembler {
    in_flight: std::collections::HashMap<u32, InFlightBulk>,
}

impl BulkAssembler {
    pub fn push(
        &mut self,
        transfer_id: u32,
        kind: BulkKind,
        win_id: u32,
        name: String,
        total_len: u32,
        offset: u32,
        data: &[u8],
    ) -> Option<CompletedBulk> {
        let total = total_len as usize;
        let off = offset as usize;
        if total == 0 || total > MAX_BULK_BYTES || off.checked_add(data.len())? > total {
            return None;
        }
        // Keep bounded memory if stale transfers accumulate.
        if self.in_flight.len() >= 16 && !self.in_flight.contains_key(&transfer_id) {
            self.in_flight.clear();
        }
        let entry = self.in_flight.entry(transfer_id).or_insert_with(|| InFlightBulk {
            kind,
            win_id,
            name: name.clone(),
            total_len: total,
            buf: vec![0u8; total],
            received: 0,
        });
        if entry.total_len != total || entry.kind != kind {
            self.in_flight.remove(&transfer_id);
            return None;
        }
        if entry.name.is_empty() && !name.is_empty() {
            entry.name = name;
        }
        entry.buf[off..off + data.len()].copy_from_slice(data);
        entry.received = entry.received.saturating_add(data.len());
        if entry.received >= entry.total_len {
            let done = self.in_flight.remove(&transfer_id)?;
            Some(CompletedBulk {
                kind: done.kind,
                win_id: done.win_id,
                name: done.name,
                bytes: done.buf,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_s2c_and_c2s() {
        let msg = S2C::AtlasLayout {
            epoch: 42,
            atlas_w: 1280,
            atlas_h: 720,
            slots: vec![AtlasSlot {
                win_id: 1,
                x: 0,
                y: 0,
                w: 640,
                h: 480,
            }],
        };
        let bytes = encode_s2c(&msg).unwrap();
        assert_eq!(bytes[0], PROTOCOL_VERSION);
        assert_eq!(decode_s2c(&bytes).unwrap(), msg);

        let cmsg = C2S::PointerButton {
            win_id: 7,
            button: 1,
            pressed: true,
        };
        let cbytes = encode_c2s(&cmsg).unwrap();
        assert_eq!(decode_c2s(&cbytes).unwrap(), cmsg);
    }

    #[test]
    fn sei_epoch_roundtrip_with_emulation_prevention() {
        // Test epochs that trigger 0x00 0x00 0x00..0x03 emulation prevention
        for epoch in [0u32, 1, 2, 3, 0x0000_0001, 0x0000_0300, 0xdead_beef, u32::MAX] {
            let mut au = build_epoch_sei_nalu(epoch);
            au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]); // fake IDR
            assert_eq!(extract_epoch_from_annexb(&au), Some(epoch));
        }
    }

    #[test]
    fn bulk_chunk_split_and_reassemble() {
        let payload: Vec<u8> = (0..(BULK_CHUNK_SIZE * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = split_bulk_c2s(9, BulkKind::FileDrop, 0x42, "photo.png", &payload);
        assert_eq!(chunks.len(), 3);
        let mut asm = BulkAssembler::default();
        let mut done = None;
        for ch in chunks {
            if let C2S::BulkChunk {
                transfer_id,
                kind,
                win_id,
                name,
                total_len,
                offset,
                data,
            } = ch
            {
                done = asm.push(transfer_id, kind, win_id, name, total_len, offset, &data);
            }
        }
        let done = done.expect("completed bulk");
        assert_eq!(done.kind, BulkKind::FileDrop);
        assert_eq!(done.win_id, 0x42);
        assert_eq!(done.name, "photo.png");
        assert_eq!(done.bytes, payload);
    }

    #[test]
    fn roundtrip_tray_menu_messages() {
        let menu = S2C::TrayMenuUpdate {
            id: "org.kde.StatusNotifierItem-40-2/StatusNotifierItem".into(),
            items: vec![
                TrayMenuItem {
                    id: 1,
                    label: "显示".into(),
                    enabled: true,
                    is_separator: false,
                    checked: None,
                    children: vec![],
                },
                TrayMenuItem {
                    id: 2,
                    label: String::new(),
                    enabled: true,
                    is_separator: true,
                    checked: None,
                    children: vec![],
                },
                TrayMenuItem {
                    id: 3,
                    label: "退出微信".into(),
                    enabled: true,
                    is_separator: false,
                    checked: Some(false),
                    children: vec![],
                },
            ],
        };
        let bytes = encode_s2c(&menu).unwrap();
        assert_eq!(decode_s2c(&bytes).unwrap(), menu);

        let click = C2S::TrayMenuClick {
            id: "org.kde.StatusNotifierItem-40-2/StatusNotifierItem".into(),
            item_id: 3,
        };
        let cbytes = encode_c2s(&click).unwrap();
        assert_eq!(decode_c2s(&cbytes).unwrap(), click);
    }
}
