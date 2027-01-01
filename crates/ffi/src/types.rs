use wlcast_core::{DecodedFrame, LayoutSnapshot, SessionEffect};
use wlcast_proto::{
    AppEntry, AtlasSlot, ChromaFormat, CursorShape, DisplayInfo, ImageEncoding, Rect, VideoCodec,
    WindowKind, WindowMeta, WindowStateAction,
};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("invalid server or local address: {detail}")]
    InvalidAddress { detail: String },
    #[error("connection failed: {detail}")]
    ConnectionFailed { detail: String },
    #[error("bulk payload exceeds maximum size ({max_bytes} bytes): got {actual_bytes}")]
    BulkTooLarge { actual_bytes: u64, max_bytes: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiVideoOutputMode {
    /// Forward raw H.264 Annex-B Access Units via `on_encoded_video` for native hardware decoders
    /// (VideoToolbox/Metal, MediaCodec/Surface, D3D11/MediaFoundation).
    EncodedAnnexB,
    /// Software-decode via OpenH264 inside Rust and emit I420 frames via `on_decoded_frame`.
    DecodedSoftware,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiAudioOutputMode {
    /// Forward raw 8 kHz mono G.711 u-law (PCMU) packets via `on_audio_pcmu`.
    RawPcmu,
    /// Ignore incoming audio packets.
    Disabled,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiTlsConfig {
    /// SNI / hostname (or IP string) used for TLS certificate verification.
    pub server_name: String,
    /// Optional path to a custom PEM CA certificate bundle.
    pub ca_cert_path: Option<String>,
    /// Skip TLS certificate verification (for self-signed dev/LAN servers).
    pub insecure_skip_verify: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiConnectConfig {
    /// Server signaling address (`host:port` or `ip:port`).
    pub server_addr: String,
    /// Optional local bind IP for ICE host candidate. Auto-detected when `None`.
    pub local_ip: Option<String>,
    /// Optional bearer token (`--token` / `WLCAST_TOKEN`).
    pub auth_token: Option<String>,
    /// Optional TLS configuration for signaling HTTPS.
    pub tls: Option<FfiTlsConfig>,
    pub video_output: FfiVideoOutputMode,
    pub audio_output: FfiAudioOutputMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiVideoCodec {
    H264,
    Hevc,
    Av1,
}

impl From<VideoCodec> for FfiVideoCodec {
    fn from(v: VideoCodec) -> Self {
        match v {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
            VideoCodec::Av1 => Self::Av1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiChromaFormat {
    Yuv420,
    Yuv444,
}

impl From<ChromaFormat> for FfiChromaFormat {
    fn from(v: ChromaFormat) -> Self {
        match v {
            ChromaFormat::Yuv420 => Self::Yuv420,
            ChromaFormat::Yuv444 => Self::Yuv444,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiWindowKind {
    Toplevel,
    Popup,
    Menu,
    Tooltip,
}

impl From<WindowKind> for FfiWindowKind {
    fn from(v: WindowKind) -> Self {
        match v {
            WindowKind::Toplevel => Self::Toplevel,
            WindowKind::Popup => Self::Popup,
            WindowKind::Menu => Self::Menu,
            WindowKind::Tooltip => Self::Tooltip,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiImageEncoding {
    WebpLossless,
    WebpLossy,
    Png,
}

impl From<ImageEncoding> for FfiImageEncoding {
    fn from(v: ImageEncoding) -> Self {
        match v {
            ImageEncoding::WebpLossless => Self::WebpLossless,
            ImageEncoding::WebpLossy => Self::WebpLossy,
            ImageEncoding::Png => Self::Png,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiCursorShape {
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

impl From<CursorShape> for FfiCursorShape {
    fn from(c: CursorShape) -> Self {
        match c {
            CursorShape::Default => Self::Default,
            CursorShape::ContextMenu => Self::ContextMenu,
            CursorShape::Help => Self::Help,
            CursorShape::Pointer => Self::Pointer,
            CursorShape::Progress => Self::Progress,
            CursorShape::Wait => Self::Wait,
            CursorShape::Cell => Self::Cell,
            CursorShape::Crosshair => Self::Crosshair,
            CursorShape::Text => Self::Text,
            CursorShape::VerticalText => Self::VerticalText,
            CursorShape::Alias => Self::Alias,
            CursorShape::Copy => Self::Copy,
            CursorShape::Move => Self::Move,
            CursorShape::NoDrop => Self::NoDrop,
            CursorShape::NotAllowed => Self::NotAllowed,
            CursorShape::Grab => Self::Grab,
            CursorShape::Grabbing => Self::Grabbing,
            CursorShape::EResize => Self::EResize,
            CursorShape::NResize => Self::NResize,
            CursorShape::NeResize => Self::NeResize,
            CursorShape::NwResize => Self::NwResize,
            CursorShape::SResize => Self::SResize,
            CursorShape::SeResize => Self::SeResize,
            CursorShape::SwResize => Self::SwResize,
            CursorShape::WResize => Self::WResize,
            CursorShape::EwResize => Self::EwResize,
            CursorShape::NsResize => Self::NsResize,
            CursorShape::NeswResize => Self::NeswResize,
            CursorShape::NwseResize => Self::NwseResize,
            CursorShape::ColResize => Self::ColResize,
            CursorShape::RowResize => Self::RowResize,
            CursorShape::AllScroll => Self::AllScroll,
            CursorShape::ZoomIn => Self::ZoomIn,
            CursorShape::ZoomOut => Self::ZoomOut,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiWindowStateAction {
    SetMinimized { minimized: bool },
    SetMaximized { maximized: Option<bool> },
    SetFullscreen { fullscreen: Option<bool> },
    SetLevel { level: i8 },
    Activate,
    RequestAttention { critical: bool },
}

impl From<WindowStateAction> for FfiWindowStateAction {
    fn from(a: WindowStateAction) -> Self {
        match a {
            WindowStateAction::SetMinimized(minimized) => Self::SetMinimized { minimized },
            WindowStateAction::SetMaximized(maximized) => Self::SetMaximized { maximized },
            WindowStateAction::SetFullscreen(fullscreen) => Self::SetFullscreen { fullscreen },
            WindowStateAction::SetLevel(level) => Self::SetLevel { level },
            WindowStateAction::Activate => Self::Activate,
            WindowStateAction::RequestAttention(critical) => Self::RequestAttention { critical },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiRect {
    pub x: i32,
    pub y: i32,
    pub w: u16,
    pub h: u16,
}

impl From<Rect> for FfiRect {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiWindowMeta {
    pub win_id: u32,
    pub kind: FfiWindowKind,
    pub parent_id: Option<u32>,
    pub rel_x: i32,
    pub rel_y: i32,
    pub w: u16,
    pub h: u16,
    pub scale: f32,
    pub title: String,
    pub app_id: String,
    pub accept_focus: bool,
    pub input_region: Option<Vec<FfiRect>>,
    pub decorated: bool,
}

impl From<WindowMeta> for FfiWindowMeta {
    fn from(m: WindowMeta) -> Self {
        Self {
            win_id: m.win_id,
            kind: m.kind.into(),
            parent_id: m.parent_id,
            rel_x: m.rel_x,
            rel_y: m.rel_y,
            w: m.w,
            h: m.h,
            scale: m.scale,
            title: m.title,
            app_id: m.app_id,
            accept_focus: m.accept_focus,
            input_region: m
                .input_region
                .map(|rs| rs.into_iter().map(Into::into).collect()),
            decorated: m.decorated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiAtlasSlot {
    pub win_id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl From<AtlasSlot> for FfiAtlasSlot {
    fn from(s: AtlasSlot) -> Self {
        Self {
            win_id: s.win_id,
            x: s.x,
            y: s.y,
            w: s.w,
            h: s.h,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiLayoutSnapshot {
    pub epoch: u32,
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub slots: Vec<FfiAtlasSlot>,
}

impl From<LayoutSnapshot> for FfiLayoutSnapshot {
    fn from(l: LayoutSnapshot) -> Self {
        Self {
            epoch: l.epoch,
            atlas_w: l.atlas_w,
            atlas_h: l.atlas_h,
            slots: l.slots.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiDisplayInfo {
    pub w: u16,
    pub h: u16,
    pub scale: f32,
}

impl From<FfiDisplayInfo> for DisplayInfo {
    fn from(d: FfiDisplayInfo) -> Self {
        Self {
            w: d.w,
            h: d.h,
            scale: d.scale,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAppEntry {
    pub id: String,
    pub name: String,
    pub generic_name: String,
    pub categories: String,
}

impl From<AppEntry> for FfiAppEntry {
    fn from(a: AppEntry) -> Self {
        Self {
            id: a.id,
            name: a.name,
            generic_name: a.generic_name,
            categories: a.categories,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiWindowIcon {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

/// Owned I420 (YUV 4:2:0) decoded frame emitted when `video_output == DecodedSoftware`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiDecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl From<DecodedFrame> for FfiDecodedFrame {
    fn from(f: DecodedFrame) -> Self {
        Self {
            width: f.width as u32,
            height: f.height as u32,
            y: f.y,
            u: f.u,
            v: f.v,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiTrayMenuItem {
    pub id: i32,
    pub parent_id: i32,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
    pub checked: Option<bool>,
}

fn flatten_tray_menu(
    items: Vec<wlcast_proto::TrayMenuItem>,
    parent_id: i32,
    out: &mut Vec<FfiTrayMenuItem>,
) {
    for item in items {
        let id = item.id;
        out.push(FfiTrayMenuItem {
            id,
            parent_id,
            label: item.label,
            enabled: item.enabled,
            is_separator: item.is_separator,
            checked: item.checked,
        });
        flatten_tray_menu(item.children, id, out);
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSessionEffect {
    ServerHello {
        session_id: u64,
        video_codec: FfiVideoCodec,
        chroma: FfiChromaFormat,
        supports_audio: bool,
    },
    WindowCreated {
        window: FfiWindowMeta,
    },
    WindowUpdated {
        window: FfiWindowMeta,
    },
    WindowRemoved {
        win_id: u32,
    },
    WindowIcon {
        win_id: u32,
        width: u16,
        height: u16,
        rgba: Vec<u8>,
    },
    CursorChanged {
        win_id: u32,
        shape: FfiCursorShape,
    },
    ImeState {
        win_id: u32,
        enabled: bool,
        cursor_rect: FfiRect,
    },
    WindowStartMove {
        win_id: u32,
    },
    WindowStartResize {
        win_id: u32,
        direction: u8,
    },
    WindowState {
        win_id: u32,
        action: FfiWindowStateAction,
    },
    LayoutChanged {
        layout: FfiLayoutSnapshot,
    },
    DirectFrame {
        win_id: u32,
        w: u16,
        h: u16,
        encoding: FfiImageEncoding,
        bytes: Vec<u8>,
    },
    LosslessPatch {
        win_id: u32,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        encoding: FfiImageEncoding,
        bytes: Vec<u8>,
    },
    ClipboardText {
        text: String,
    },
    ClipboardImagePng {
        png_bytes: Vec<u8>,
    },
    OpenUrl {
        url: String,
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
    TrayMenuUpdate {
        id: String,
        items: Vec<FfiTrayMenuItem>,
    },
    AppList {
        apps: Vec<FfiAppEntry>,
    },
    DesktopNotification {
        app_name: String,
        summary: String,
        body: String,
    },
    Pong {
        seq: u64,
    },
}

impl From<SessionEffect> for FfiSessionEffect {
    fn from(fx: SessionEffect) -> Self {
        match fx {
            SessionEffect::ServerHello {
                session_id,
                video_codec,
                chroma,
                supports_audio,
            } => Self::ServerHello {
                session_id,
                video_codec: video_codec.into(),
                chroma: chroma.into(),
                supports_audio,
            },
            SessionEffect::WindowCreated(window) => Self::WindowCreated {
                window: window.into(),
            },
            SessionEffect::WindowUpdated(window) => Self::WindowUpdated {
                window: window.into(),
            },
            SessionEffect::WindowRemoved { win_id } => Self::WindowRemoved { win_id },
            SessionEffect::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            } => Self::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            },
            SessionEffect::CursorChanged { win_id, shape } => Self::CursorChanged {
                win_id,
                shape: shape.into(),
            },
            SessionEffect::ImeState {
                win_id,
                enabled,
                cursor_rect,
            } => Self::ImeState {
                win_id,
                enabled,
                cursor_rect: cursor_rect.into(),
            },
            SessionEffect::WindowStartMove { win_id } => Self::WindowStartMove { win_id },
            SessionEffect::WindowStartResize { win_id, direction } => {
                Self::WindowStartResize { win_id, direction }
            }
            SessionEffect::WindowState { win_id, action } => Self::WindowState {
                win_id,
                action: action.into(),
            },
            SessionEffect::LayoutChanged(layout) => Self::LayoutChanged {
                layout: layout.into(),
            },
            SessionEffect::DirectFrame {
                win_id,
                w,
                h,
                encoding,
                bytes,
            } => Self::DirectFrame {
                win_id,
                w,
                h,
                encoding: encoding.into(),
                bytes,
            },
            SessionEffect::LosslessPatch {
                win_id,
                x,
                y,
                w,
                h,
                encoding,
                bytes,
            } => Self::LosslessPatch {
                win_id,
                x,
                y,
                w,
                h,
                encoding: encoding.into(),
                bytes,
            },
            SessionEffect::ClipboardText(text) => Self::ClipboardText { text },
            SessionEffect::ClipboardImagePng(png_bytes) => Self::ClipboardImagePng { png_bytes },
            SessionEffect::OpenUrl { url } => Self::OpenUrl { url },
            SessionEffect::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            } => Self::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            },
            SessionEffect::TrayRemove { id } => Self::TrayRemove { id },
            SessionEffect::TrayMenuUpdate { id, items } => {
                let mut flat = Vec::new();
                flatten_tray_menu(items, 0, &mut flat);
                Self::TrayMenuUpdate { id, items: flat }
            }
            SessionEffect::AppList { apps } => Self::AppList {
                apps: apps.into_iter().map(Into::into).collect(),
            },
            SessionEffect::DesktopNotification {
                app_name,
                summary,
                body,
            } => Self::DesktopNotification {
                app_name,
                summary,
                body,
            },
            SessionEffect::Pong { seq } => Self::Pong { seq },
        }
    }
}
