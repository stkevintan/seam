use std::collections::{HashMap, VecDeque};

use wlcast_proto::{
    AppEntry, AtlasSlot, BulkAssembler, BulkKind, ChromaFormat, CursorShape, ImageEncoding, Rect,
    S2C, VideoCodec, WindowMeta, WindowStateAction,
};

const MAX_LAYOUT_HISTORY: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutSnapshot {
    pub epoch: u32,
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub slots: Vec<AtlasSlot>,
}

/// High-level, platform-agnostic UI effects emitted by [`SessionState::apply_control`].
/// Native frontends (winit CLI, Swift/Metal Apple app, Win32/WinUI app, Kotlin/Android app)
/// render these effects using their native windowing and OS APIs without re-implementing
/// protocol bookkeeping or layout-epoch synchronization.
#[derive(Debug, Clone)]
pub enum SessionEffect {
    ServerHello {
        session_id: u64,
        video_codec: VideoCodec,
        chroma: ChromaFormat,
        supports_audio: bool,
    },
    WindowCreated(WindowMeta),
    WindowUpdated(WindowMeta),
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
        shape: CursorShape,
    },
    ImeState {
        win_id: u32,
        enabled: bool,
        cursor_rect: Rect,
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
        action: WindowStateAction,
    },
    LayoutChanged(LayoutSnapshot),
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
    ClipboardText(String),
    ClipboardImagePng(Vec<u8>),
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
        items: Vec<wlcast_proto::TrayMenuItem>,
    },
    AppList {
        apps: Vec<AppEntry>,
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

/// Headless protocol & window-table state machine shared by all wlcast clients.
#[derive(Default)]
pub struct SessionState {
    pub windows: HashMap<u32, WindowMeta>,
    pub window_icons: HashMap<u32, (u16, u16, Vec<u8>)>,
    pub remote_apps: Vec<AppEntry>,
    layouts: VecDeque<LayoutSnapshot>,
    active_layout: Option<LayoutSnapshot>,
    bulk_rx: BulkAssembler,
}

impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_layout(&self) -> Option<&LayoutSnapshot> {
        self.active_layout.as_ref()
    }

    /// Resolve the atlas layout matching a decoded/encoded video frame's SEI `epoch`.
    /// Updates and returns `active_layout` so every window crop uses the exact slot geometry
    /// encoded into that video frame.
    pub fn select_layout_for_epoch(&mut self, epoch: Option<u32>) -> Option<&LayoutSnapshot> {
        if let Some(ep) = epoch {
            if let Some(pos) = self.layouts.iter().rposition(|l| l.epoch == ep) {
                let chosen = self.layouts[pos].clone();
                if pos > 0 {
                    self.layouts.drain(..pos);
                }
                self.active_layout = Some(chosen);
            }
        } else if let Some(latest) = self.layouts.back().cloned() {
            self.active_layout = Some(latest);
        }
        self.active_layout.as_ref()
    }

    /// Clear transient state on disconnect before reconnecting.
    pub fn reset(&mut self) {
        self.windows.clear();
        self.window_icons.clear();
        self.remote_apps.clear();
        self.layouts.clear();
        self.active_layout = None;
        self.bulk_rx = BulkAssembler::default();
    }

    /// Apply an inbound `S2C` control message and return the resulting platform-agnostic effects.
    pub fn apply_control(&mut self, msg: S2C) -> Vec<SessionEffect> {
        let mut out = Vec::new();
        match msg {
            S2C::ServerHello {
                session_id,
                video_codec,
                chroma,
                supports_audio,
            } => {
                out.push(SessionEffect::ServerHello {
                    session_id,
                    video_codec,
                    chroma,
                    supports_audio,
                });
            }
            S2C::WindowCreate(meta) => {
                self.windows.insert(meta.win_id, meta.clone());
                out.push(SessionEffect::WindowCreated(meta));
            }
            S2C::WindowUpdate(patch) => {
                if let Some(meta) = self.windows.get_mut(&patch.win_id) {
                    if let Some(rx) = patch.rel_x {
                        meta.rel_x = rx;
                    }
                    if let Some(ry) = patch.rel_y {
                        meta.rel_y = ry;
                    }
                    if let Some(w) = patch.w {
                        meta.w = w;
                    }
                    if let Some(h) = patch.h {
                        meta.h = h;
                    }
                    if let Some(s) = patch.scale {
                        meta.scale = s;
                    }
                    if let Some(t) = patch.title {
                        meta.title = t;
                    }
                    out.push(SessionEffect::WindowUpdated(meta.clone()));
                }
            }
            S2C::WindowDestroy { win_id } => {
                self.windows.remove(&win_id);
                self.window_icons.remove(&win_id);
                out.push(SessionEffect::WindowRemoved { win_id });
            }
            S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            } => {
                if width > 0 && height > 0 && rgba.len() == (width as usize) * (height as usize) * 4
                {
                    self.window_icons
                        .insert(win_id, (width, height, rgba.clone()));
                    out.push(SessionEffect::WindowIcon {
                        win_id,
                        width,
                        height,
                        rgba,
                    });
                }
            }
            S2C::CursorShape { win_id, shape } => {
                out.push(SessionEffect::CursorChanged { win_id, shape });
            }
            S2C::ImeState {
                win_id,
                enabled,
                cursor_rect,
            } => {
                out.push(SessionEffect::ImeState {
                    win_id,
                    enabled,
                    cursor_rect,
                });
            }
            S2C::WindowStartMove { win_id } => {
                out.push(SessionEffect::WindowStartMove { win_id });
            }
            S2C::WindowStartResize { win_id, direction } => {
                out.push(SessionEffect::WindowStartResize { win_id, direction });
            }
            S2C::WindowState { win_id, action } => {
                out.push(SessionEffect::WindowState { win_id, action });
            }
            S2C::AtlasLayout {
                epoch,
                atlas_w,
                atlas_h,
                slots,
            } => {
                let snap = LayoutSnapshot {
                    epoch,
                    atlas_w,
                    atlas_h,
                    slots,
                };
                self.layouts.push_back(snap.clone());
                while self.layouts.len() > MAX_LAYOUT_HISTORY {
                    self.layouts.pop_front();
                }
                if self.active_layout.is_none() {
                    self.active_layout = Some(snap.clone());
                }
                out.push(SessionEffect::LayoutChanged(snap));
            }
            S2C::DirectFrame {
                win_id,
                w,
                h,
                encoding,
                bytes,
            } => {
                out.push(SessionEffect::DirectFrame {
                    win_id,
                    w,
                    h,
                    encoding,
                    bytes,
                });
            }
            S2C::LosslessPatch {
                win_id,
                x,
                y,
                w,
                h,
                encoding,
                bytes,
            } => {
                out.push(SessionEffect::LosslessPatch {
                    win_id,
                    x,
                    y,
                    w,
                    h,
                    encoding,
                    bytes,
                });
            }
            S2C::ClipboardUpdate { text } => {
                out.push(SessionEffect::ClipboardText(text));
            }
            S2C::BulkChunk {
                transfer_id,
                kind,
                name,
                total_len,
                offset,
                data,
            } => {
                if let Some(done) =
                    self.bulk_rx
                        .push(transfer_id, kind, 0, name, total_len, offset, &data)
                {
                    if done.kind == BulkKind::ClipboardImagePng {
                        out.push(SessionEffect::ClipboardImagePng(done.bytes));
                    }
                }
            }
            S2C::OpenUrl { url } => {
                out.push(SessionEffect::OpenUrl { url });
            }
            S2C::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            } => {
                out.push(SessionEffect::TrayUpdate {
                    id,
                    title,
                    tooltip,
                    icon_w,
                    icon_h,
                    icon_rgba,
                });
            }
            S2C::TrayRemove { id } => {
                out.push(SessionEffect::TrayRemove { id });
            }
            S2C::TrayMenuUpdate { id, items } => {
                out.push(SessionEffect::TrayMenuUpdate { id, items });
            }
            S2C::AppList { apps } => {
                self.remote_apps = apps.clone();
                out.push(SessionEffect::AppList { apps });
            }
            S2C::DesktopNotification {
                app_name,
                summary,
                body,
            } => {
                out.push(SessionEffect::DesktopNotification {
                    app_name,
                    summary,
                    body,
                });
            }
            S2C::Pong { seq } => {
                out.push(SessionEffect::Pong { seq });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wlcast_proto::{WindowKind, WindowMetaPatch};

    fn sample_meta(win_id: u32) -> WindowMeta {
        WindowMeta {
            win_id,
            kind: WindowKind::Toplevel,
            parent_id: None,
            rel_x: 0,
            rel_y: 0,
            w: 800,
            h: 600,
            scale: 1.0,
            title: "Test".into(),
            app_id: "org.example.Test".into(),
            accept_focus: true,
            input_region: None,
            decorated: false,
        }
    }

    #[test]
    fn window_lifecycle_and_epoch_selection() {
        let mut st = SessionState::new();
        let fx = st.apply_control(S2C::WindowCreate(sample_meta(1)));
        assert!(matches!(fx.as_slice(), [SessionEffect::WindowCreated(m)] if m.win_id == 1));
        assert_eq!(st.windows.len(), 1);

        let patch = WindowMetaPatch {
            win_id: 1,
            rel_x: None,
            rel_y: None,
            w: Some(1024),
            h: None,
            scale: Some(1.5),
            title: Some("Renamed".into()),
        };
        let fx = st.apply_control(S2C::WindowUpdate(patch));
        assert!(matches!(
            fx.as_slice(),
            [SessionEffect::WindowUpdated(m)] if m.title == "Renamed" && m.w == 1024 && (m.scale - 1.5).abs() < 1e-3
        ));

        st.apply_control(S2C::AtlasLayout {
            epoch: 1,
            atlas_w: 1024,
            atlas_h: 768,
            slots: vec![],
        });
        st.apply_control(S2C::AtlasLayout {
            epoch: 2,
            atlas_w: 1280,
            atlas_h: 720,
            slots: vec![],
        });
        assert_eq!(st.active_layout().unwrap().epoch, 1);
        assert_eq!(st.select_layout_for_epoch(Some(2)).unwrap().epoch, 2);
        assert_eq!(st.active_layout().unwrap().atlas_w, 1280);

        // When epoch is None (e.g., SEI missing), fall back to the newest layout snapshot.
        st.apply_control(S2C::AtlasLayout {
            epoch: 3,
            atlas_w: 1920,
            atlas_h: 1080,
            slots: vec![],
        });
        assert_eq!(st.select_layout_for_epoch(None).unwrap().epoch, 3);
        assert_eq!(st.active_layout().unwrap().atlas_w, 1920);

        // Duplicate epoch picks the newest snapshot via rposition.
        st.apply_control(S2C::AtlasLayout {
            epoch: 3,
            atlas_w: 2560,
            atlas_h: 1440,
            slots: vec![],
        });
        assert_eq!(st.select_layout_for_epoch(Some(3)).unwrap().atlas_w, 2560);

        st.apply_control(S2C::WindowDestroy { win_id: 1 });
        assert!(st.windows.is_empty());
    }
}
