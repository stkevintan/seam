use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use seam_proto::{
    fnv1a64, split_bulk_c2s, AtlasSlot, BulkAssembler, BulkKind, C2S, MAX_BULK_BYTES, Rect, S2C,
    WindowKind, WindowMeta, WindowStateAction,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, Position, Size};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
#[cfg(target_os = "windows")]
use winit::platform::windows::{WindowAttributesExtWindows, WindowExtWindows};
use winit::window::{
    Fullscreen, ResizeDirection, UserAttentionType, Window, WindowAttributes, WindowId, WindowLevel,
};

use crate::keymap::winit_keycode_to_evdev;
use crate::renderer::{create_renderer, Renderer};
use crate::webrtc::{ClientConnection, ClientEvent, ConnectOptions};

#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub server: SocketAddr,
    pub local_ip: IpAddr,
    pub options: ConnectOptions,
}

#[derive(Debug, Clone)]
struct LayoutSnapshot {
    epoch: u32,
    atlas_w: u16,
    atlas_h: u16,
    slots: Vec<AtlasSlot>,
}

struct SeamApp {
    conn: ClientConnection,
    connect_cfg: ConnectConfig,
    disconnected: bool,
    reconnect_at: Option<Instant>,
    reconnect_attempt: u32,
    renderer: Box<dyn Renderer>,
    windows_by_remote: HashMap<u32, Arc<Window>>,
    remote_by_winit: HashMap<WindowId, u32>,
    meta_by_remote: HashMap<u32, WindowMeta>,
    window_icons: HashMap<u32, (u16, u16, Vec<u8>)>,
    layouts: VecDeque<LayoutSnapshot>,
    active_layout: Option<LayoutSnapshot>,
    clipboard: Option<arboard::Clipboard>,
    last_clipboard: String,
    last_clipboard_img_hash: u64,
    last_clipboard_poll: Instant,
    bulk_rx: BulkAssembler,
    next_transfer_id: u32,
    /// Per-window deadline until which local `WindowEvent::Resized` is NOT
    /// forwarded as `C2S::WindowResize` (suppresses Windows transient WM_CREATE
    /// size spikes and server-initiated `WindowUpdate` echo loops).
    suppress_resize_until: HashMap<u32, Instant>,
    /// Timestamp of the last user-initiated local resize per window, used to
    /// prevent server `WindowUpdate` echoes from fighting active drags.
    last_local_resize: HashMap<u32, Instant>,
    /// Coalesced outbound resize requests flushed at most once every 50ms.
    pending_resize: HashMap<u32, (u16, u16, f32)>,
    /// Server-authoritative target sizes deferred while a window is minimized or mid-drag.
    /// `(target_size, from_minimized)`: `from_minimized == true` takes precedence on restore.
    pending_server_resize: HashMap<u32, (Size, bool)>,
    /// Last synced `(maximized, fullscreen)` state per remote window, for bidirectional OS sync.
    last_window_state: HashMap<u32, (bool, bool)>,
    last_resize_flush: Instant,
    /// Latest local logical cursor position per window, re-sent reliably before clicks/scrolls.
    last_cursor: HashMap<u32, (f32, f32)>,
    /// Last left-click logical position per window so the OS IME candidate box stays anchored.
    last_click_pos: HashMap<u32, (f32, f32)>,
    /// Remote windows where the primary (left) mouse button is currently held down.
    /// Guards OS `drag_window` / `drag_resize_window` so late async `WindowStartMove`
    /// messages after a quick click release never trap Windows in a modal move loop.
    left_button_down: HashSet<u32>,
    /// Server-reported IME caret rectangle per window (takes precedence over `last_click_pos`).
    ime_cursor_rect: HashMap<u32, Rect>,
    /// True while the OS IME has an active preedit composition string (suppresses raw pinyin KeyEvents).
    ime_composing: bool,
    /// Physical keys suppressed on press by the OS IME so their matching release is also suppressed.
    suppressed_keys: HashSet<KeyCode>,
    /// Current OS modifier state (so Ctrl/Alt/Super shortcuts are never suppressed as IME keys).
    modifiers: ModifiersState,
    /// True once this connection has observed at least one local window or tray icon.
    had_remote_surface: bool,
    /// Debounced auto-exit deadline when both local windows and local tray icons reach zero.
    empty_exit_at: Option<Instant>,
    #[cfg(windows)]
    tray_icons: HashMap<String, tray_icon::TrayIcon>,
    #[cfg(windows)]
    tray_id_by_icon_id: HashMap<tray_icon::TrayIconId, String>,
}

const EMPTY_EXIT_DEBOUNCE: Duration = Duration::from_millis(1500);

fn next_empty_exit_deadline(
    current: Option<Instant>,
    now: Instant,
    disconnected: bool,
    had_remote_surface: bool,
    has_windows: bool,
    has_tray_icons: bool,
) -> Option<Instant> {
    if disconnected || !had_remote_surface || has_windows || has_tray_icons {
        None
    } else {
        Some(current.unwrap_or(now + EMPTY_EXIT_DEBOUNCE))
    }
}

impl SeamApp {
    fn new(conn: ClientConnection, connect_cfg: ConnectConfig, force_software: bool) -> Self {
        let clipboard = match arboard::Clipboard::new() {
            Ok(cb) => Some(cb),
            Err(e) => {
                tracing::warn!("local clipboard unavailable: {e}");
                None
            }
        };
        Self {
            conn,
            connect_cfg,
            disconnected: false,
            reconnect_at: None,
            reconnect_attempt: 0,
            renderer: create_renderer(force_software),
            windows_by_remote: HashMap::new(),
            remote_by_winit: HashMap::new(),
            meta_by_remote: HashMap::new(),
            window_icons: HashMap::new(),
            layouts: VecDeque::with_capacity(64),
            active_layout: None,
            clipboard,
            last_clipboard: String::new(),
            last_clipboard_img_hash: 0,
            last_clipboard_poll: Instant::now() - Duration::from_secs(1),
            bulk_rx: BulkAssembler::default(),
            next_transfer_id: 1,
            suppress_resize_until: HashMap::new(),
            last_local_resize: HashMap::new(),
            pending_resize: HashMap::new(),
            pending_server_resize: HashMap::new(),
            last_window_state: HashMap::new(),
            last_resize_flush: Instant::now() - Duration::from_secs(1),
            last_cursor: HashMap::new(),
            last_click_pos: HashMap::new(),
            left_button_down: HashSet::new(),
            ime_cursor_rect: HashMap::new(),
            ime_composing: false,
            suppressed_keys: HashSet::new(),
            modifiers: ModifiersState::empty(),
            had_remote_surface: false,
            empty_exit_at: None,
            #[cfg(windows)]
            tray_icons: HashMap::new(),
            #[cfg(windows)]
            tray_id_by_icon_id: HashMap::new(),
        }
    }

    fn next_tid(&mut self) -> u32 {
        let id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        id
    }

    fn poll_local_clipboard(&mut self) {
        if self.last_clipboard_poll.elapsed() < Duration::from_millis(450) {
            return;
        }
        self.last_clipboard_poll = Instant::now();
        let mut pending_png: Option<Vec<u8>> = None;
        if let Some(cb) = self.clipboard.as_mut() {
            // Check image before text: browsers/apps on Windows often populate both CF_DIB and
            // a text/URL fallback simultaneously when copying an image.
            if let Ok(img) = cb.get_image() {
                if img.width > 0 && img.height > 0 {
                    let h = fnv1a64(&img.bytes) ^ ((img.width as u64) << 32) ^ (img.height as u64);
                    if h != self.last_clipboard_img_hash {
                        self.last_clipboard_img_hash = h;
                        self.last_clipboard.clear();
                        if let Some(png_bytes) =
                            encode_rgba_to_png(img.width as u32, img.height as u32, &img.bytes)
                        {
                            if png_bytes.len() <= MAX_BULK_BYTES {
                                pending_png = Some(png_bytes);
                            } else {
                                tracing::warn!(
                                    "clipboard image too large to sync ({} > {} bytes)",
                                    png_bytes.len(),
                                    MAX_BULK_BYTES
                                );
                            }
                        }
                    }
                }
            } else if let Ok(text) = cb.get_text() {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    self.last_clipboard_img_hash = 0;
                    tracing::debug!("clipboard sync client->server ({} bytes)", text.len());
                    self.conn.send(C2S::ClipboardUpdate { text });
                }
            }
        }
        if let Some(png_bytes) = pending_png {
            let tid = self.next_tid();
            let chunks = split_bulk_c2s(
                tid,
                BulkKind::ClipboardImagePng,
                0,
                "clipboard.png",
                &png_bytes,
            );
            tracing::info!(
                "image clipboard sync client->server: {} bytes ({} chunks)",
                png_bytes.len(),
                chunks.len()
            );
            for c in chunks {
                self.conn.send(c);
            }
        }
    }

    fn compute_popup_position(&self, parent_id: u32, rel_x: i32, rel_y: i32) -> Position {
        let parent_native = self
            .meta_by_remote
            .get(&parent_id)
            .map(|m| is_native_pixel_mode(m.scale))
            .unwrap_or(true);
        if parent_native {
            if let Some(parent_win) = self.windows_by_remote.get(&parent_id) {
                if let Ok(pos) = parent_win.inner_position() {
                    return Position::Physical(PhysicalPosition::new(pos.x + rel_x, pos.y + rel_y));
                }
            }
            if let Some(parent_meta) = self.meta_by_remote.get(&parent_id) {
                return Position::Physical(PhysicalPosition::new(
                    parent_meta.rel_x + rel_x,
                    parent_meta.rel_y + rel_y,
                ));
            }
            return Position::Physical(PhysicalPosition::new(rel_x.max(40), rel_y.max(40)));
        }
        if let Some(parent_win) = self.windows_by_remote.get(&parent_id) {
            let scale = parent_win.scale_factor();
            if let Ok(pos) = parent_win.inner_position() {
                let logical = pos.to_logical::<f64>(scale);
                return Position::Logical(LogicalPosition::new(
                    logical.x + rel_x as f64,
                    logical.y + rel_y as f64,
                ));
            }
        }
        if let Some(parent_meta) = self.meta_by_remote.get(&parent_id) {
            return Position::Logical(LogicalPosition::new(
                (parent_meta.rel_x + rel_x) as f64,
                (parent_meta.rel_y + rel_y) as f64,
            ));
        }
        Position::Logical(LogicalPosition::new(
            rel_x.max(40) as f64,
            rel_y.max(40) as f64,
        ))
    }

    fn find_layout(&self, epoch: Option<u32>) -> Option<&LayoutSnapshot> {
        if let Some(ep) = epoch {
            if let Some(l) = self.layouts.iter().rev().find(|l| l.epoch == ep) {
                return Some(l);
            }
        }
        self.layouts.back()
    }

    fn has_local_tray_icons(&self) -> bool {
        #[cfg(windows)]
        {
            !self.tray_icons.is_empty()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn update_empty_exit_deadline(&mut self) {
        self.empty_exit_at = next_empty_exit_deadline(
            self.empty_exit_at,
            Instant::now(),
            self.disconnected,
            self.had_remote_surface,
            !self.windows_by_remote.is_empty(),
            self.has_local_tray_icons(),
        );
    }

    fn handle_s2c(&mut self, event_loop: &ActiveEventLoop, msg: S2C) {
        match msg {
            S2C::WindowCreate(meta) => {
                self.create_local_window(event_loop, meta);
                if !self.windows_by_remote.is_empty() {
                    self.had_remote_surface = true;
                    self.empty_exit_at = None;
                }
            }
            S2C::WindowUpdate(patch) => {
                let mut moved_overlay: Option<(u32, i32, i32)> = None;
                let mut size_or_scale_changed =
                    patch.w.is_some() || patch.h.is_some() || patch.scale.is_some();
                let mut target_size: Option<Size> = None;
                let mut is_toplevel = false;
                if let Some(meta) = self.meta_by_remote.get_mut(&patch.win_id) {
                    if let Some(x) = patch.rel_x {
                        meta.rel_x = x;
                    }
                    if let Some(y) = patch.rel_y {
                        meta.rel_y = y;
                    }
                    if let Some(w) = patch.w {
                        meta.w = w;
                    }
                    if let Some(h) = patch.h {
                        meta.h = h;
                    }
                    if let Some(s) = patch.scale {
                        meta.scale = remote_scale_of(s);
                    }
                    if let Some(ref t) = patch.title {
                        meta.title = t.clone();
                    }
                    is_toplevel = !is_transient_kind(meta.kind);
                    if size_or_scale_changed {
                        target_size = Some(if is_native_pixel_mode(meta.scale) {
                            Size::Physical(PhysicalSize::new(
                                meta.w.max(1) as u32,
                                meta.h.max(1) as u32,
                            ))
                        } else {
                            let (lw, lh) = meta_logical_size(meta.w, meta.h, meta.scale);
                            Size::Logical(LogicalSize::new(lw as f64, lh as f64))
                        });
                    }
                    if !is_toplevel && (patch.rel_x.is_some() || patch.rel_y.is_some()) {
                        if let Some(pid) = meta.parent_id {
                            moved_overlay = Some((pid, meta.rel_x, meta.rel_y));
                        }
                    }
                } else {
                    size_or_scale_changed = false;
                }
                if let Some((pid, rx, ry)) = moved_overlay {
                    let pos = self.compute_popup_position(pid, rx, ry);
                    if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                        win.set_outer_position(pos);
                    }
                }
                if is_toplevel && patch.scale.is_some() {
                    self.update_toplevel_max_size(patch.win_id);
                }
                if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                    if size_or_scale_changed {
                        if let Some(target) = target_size {
                            if win.is_minimized() == Some(true) {
                                // Defer server resize until the window is unminimized so restore
                                // does not overwrite the remote size with stale pre-minimize dims.
                                self.pending_server_resize
                                    .insert(patch.win_id, (target, true));
                            } else {
                                let recently_dragged = self
                                    .last_local_resize
                                    .get(&patch.win_id)
                                    .is_some_and(|t| t.elapsed() < Duration::from_millis(800));
                                if recently_dragged {
                                    // Defer clamped/authoritative server size until drag settles.
                                    self.pending_server_resize
                                        .insert(patch.win_id, (target, false));
                                } else {
                                    self.pending_server_resize.remove(&patch.win_id);
                                    if Self::window_needs_resize(win, target) {
                                        self.suppress_resize_until.insert(
                                            patch.win_id,
                                            Instant::now() + Duration::from_millis(200),
                                        );
                                        let _ = win.request_inner_size(target);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(title) = patch.title {
                        win.set_title(&title);
                    }
                }
            }
            S2C::WindowDestroy { win_id } => {
                self.meta_by_remote.remove(&win_id);
                self.window_icons.remove(&win_id);
                self.suppress_resize_until.remove(&win_id);
                self.last_local_resize.remove(&win_id);
                self.pending_resize.remove(&win_id);
                self.pending_server_resize.remove(&win_id);
                self.last_window_state.remove(&win_id);
                self.last_cursor.remove(&win_id);
                self.last_click_pos.remove(&win_id);
                self.left_button_down.remove(&win_id);
                self.ime_cursor_rect.remove(&win_id);
                if let Some(win) = self.windows_by_remote.remove(&win_id) {
                    self.remote_by_winit.remove(&win.id());
                    self.renderer.remove_window(win_id);
                }
                self.update_empty_exit_deadline();
            }
            S2C::AtlasLayout {
                epoch,
                atlas_w,
                atlas_h,
                slots,
            } => {
                if self.layouts.len() >= 64 {
                    self.layouts.pop_front();
                }
                self.layouts.push_back(LayoutSnapshot {
                    epoch,
                    atlas_w,
                    atlas_h,
                    slots,
                });
                let win_ids: Vec<u32> = self.windows_by_remote.keys().copied().collect();
                for wid in win_ids {
                    self.update_toplevel_max_size(wid);
                }
            }
            S2C::ClipboardUpdate { text } => {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    self.last_clipboard_img_hash = 0;
                    if let Some(cb) = self.clipboard.as_mut() {
                        if let Err(e) = cb.set_text(text) {
                            tracing::warn!("set local clipboard failed: {e}");
                        } else {
                            tracing::debug!("clipboard sync server->client applied");
                        }
                    }
                }
            }
            S2C::BulkChunk {
                transfer_id,
                kind,
                name,
                total_len,
                offset,
                data,
            } => {
                if let Some(done) = self.bulk_rx.push(
                    transfer_id,
                    kind,
                    0,
                    name,
                    total_len,
                    offset,
                    &data,
                ) {
                    if done.kind == BulkKind::ClipboardImagePng {
                        if let Some((w, h, rgba)) = decode_png_to_rgba(&done.bytes) {
                            let h_val = fnv1a64(&rgba) ^ ((w as u64) << 32) ^ (h as u64);
                            self.last_clipboard_img_hash = h_val;
                            self.last_clipboard.clear();
                            if let Some(cb) = self.clipboard.as_mut() {
                                let img = arboard::ImageData {
                                    width: w,
                                    height: h,
                                    bytes: Cow::Owned(rgba),
                                };
                                if let Err(e) = cb.set_image(img) {
                                    tracing::warn!("set local image clipboard failed: {e}");
                                } else {
                                    tracing::info!(
                                        "image clipboard sync server->client applied ({w}x{h})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            S2C::DesktopNotification {
                app_name,
                summary,
                body,
            } => {
                tracing::info!("desktop notification [{app_name}] {summary}: {body}");
                show_desktop_notification(&app_name, &summary, &body);
            }
            S2C::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            } => {
                self.upsert_tray_icon(id, title, tooltip, icon_w, icon_h, icon_rgba);
                if self.has_local_tray_icons() {
                    self.had_remote_surface = true;
                    self.empty_exit_at = None;
                }
            }
            S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            } => {
                let expected = width as usize * height as usize * 4;
                if width > 0 && height > 0 && rgba.len() == expected {
                    let is_transient = self
                        .meta_by_remote
                        .get(&win_id)
                        .is_some_and(|m| is_transient_kind(m.kind));
                    if !is_transient {
                        if let Some(win) = self.windows_by_remote.get(&win_id) {
                            if let Ok(icon) = winit::window::Icon::from_rgba(
                                rgba.clone(),
                                width as u32,
                                height as u32,
                            ) {
                                win.set_window_icon(Some(icon.clone()));
                                #[cfg(target_os = "windows")]
                                win.set_taskbar_icon(Some(icon));
                            }
                        }
                    }
                    self.window_icons.insert(win_id, (width, height, rgba));
                }
            }
            S2C::TrayRemove { id } => {
                self.remove_tray_icon(&id);
                self.update_empty_exit_deadline();
            }
            S2C::ImeState {
                win_id,
                enabled,
                cursor_rect,
            } => {
                if !enabled {
                    self.ime_cursor_rect.remove(&win_id);
                } else if cursor_rect.w > 0 || cursor_rect.h > 0 {
                    self.ime_cursor_rect.insert(win_id, cursor_rect);
                }
                if let Some(win) = self.windows_by_remote.get(&win_id) {
                    win.set_ime_allowed(enabled);
                }
                if enabled {
                    self.sync_ime_cursor_area(win_id);
                }
            }
            S2C::WindowStartMove { win_id } => {
                if self.left_button_down.remove(&win_id) {
                    if let Some(win) = self.windows_by_remote.get(&win_id) {
                        if let Err(e) = win.drag_window() {
                            tracing::debug!("drag_window(0x{win_id:x}) failed: {e}");
                        }
                    }
                }
            }
            S2C::WindowStartResize { win_id, direction } => {
                if let Some(dir) = ewmh_resize_direction(direction) {
                    if self.left_button_down.remove(&win_id) {
                        if let Some(win) = self.windows_by_remote.get(&win_id) {
                            if let Err(e) = win.drag_resize_window(dir) {
                                tracing::debug!(
                                    "drag_resize_window(0x{win_id:x}, {dir:?}) failed: {e}"
                                );
                            }
                        }
                    }
                }
            }
            S2C::WindowState { win_id, action } => {
                let Some(win) = self.windows_by_remote.get(&win_id) else {
                    return;
                };
                match action {
                    WindowStateAction::SetMinimized(minimized) => {
                        win.set_minimized(minimized);
                    }
                    WindowStateAction::SetMaximized(maximized) => {
                        self.pending_server_resize.remove(&win_id);
                        self.suppress_resize_until.remove(&win_id);
                        let target = maximized.unwrap_or_else(|| !win.is_maximized());
                        let cur_fs = win.fullscreen().is_some();
                        self.last_window_state.insert(win_id, (target, cur_fs));
                        win.set_maximized(target);
                    }
                    WindowStateAction::SetFullscreen(fullscreen) => {
                        self.pending_server_resize.remove(&win_id);
                        self.suppress_resize_until.remove(&win_id);
                        let target = fullscreen.unwrap_or_else(|| win.fullscreen().is_none());
                        let cur_max = win.is_maximized();
                        self.last_window_state.insert(win_id, (cur_max, target));
                        win.set_fullscreen(if target {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                    }
                    WindowStateAction::SetLevel(level) => {
                        let wl = if level > 0 {
                            WindowLevel::AlwaysOnTop
                        } else if level < 0 {
                            WindowLevel::AlwaysOnBottom
                        } else {
                            WindowLevel::Normal
                        };
                        win.set_window_level(wl);
                    }
                    WindowStateAction::Activate => {
                        if win.is_minimized() == Some(true) {
                            win.set_minimized(false);
                        }
                        win.focus_window();
                    }
                    WindowStateAction::RequestAttention(critical) => {
                        let kind = if critical {
                            UserAttentionType::Critical
                        } else {
                            UserAttentionType::Informational
                        };
                        win.request_user_attention(Some(kind));
                    }
                }
            }
            _ => {}
        }
    }

    fn create_local_window(&mut self, event_loop: &ActiveEventLoop, meta: WindowMeta) {
        if self.windows_by_remote.contains_key(&meta.win_id) {
            return;
        }
        let is_transient_overlay = is_transient_kind(meta.kind);
        let native_px = is_native_pixel_mode(meta.scale);
        let (logical_w, logical_h) = meta_logical_size(meta.w, meta.h, meta.scale);
        let initial_size: Size = if native_px {
            Size::Physical(PhysicalSize::new(
                meta.w.max(1) as u32,
                meta.h.max(1) as u32,
            ))
        } else {
            Size::Logical(LogicalSize::new(logical_w as f64, logical_h as f64))
        };
        let pos: Position = if let Some(pid) = meta.parent_id {
            self.compute_popup_position(pid, meta.rel_x, meta.rel_y)
        } else if native_px {
            Position::Physical(PhysicalPosition::new(meta.rel_x, meta.rel_y))
        } else {
            Position::Logical(LogicalPosition::new(meta.rel_x as f64, meta.rel_y as f64))
        };
        let mut attrs = WindowAttributes::default()
            .with_title(meta.title.clone())
            .with_inner_size(initial_size)
            .with_position(pos);
        if !is_transient_overlay {
            if let Some((iw, ih, rgba)) = self.window_icons.get(&meta.win_id) {
                if let Ok(icon) =
                    winit::window::Icon::from_rgba(rgba.clone(), *iw as u32, *ih as u32)
                {
                    attrs = attrs.with_window_icon(Some(icon.clone()));
                    #[cfg(target_os = "windows")]
                    {
                        attrs = attrs.with_taskbar_icon(Some(icon));
                    }
                }
            }
        }
        if is_transient_overlay {
            attrs = attrs
                .with_decorations(false)
                .with_active(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
            #[cfg(target_os = "windows")]
            {
                attrs = attrs.with_skip_taskbar(true);
            }
        } else if !meta.decorated {
            attrs = attrs.with_decorations(false);
        }
        match event_loop.create_window(attrs) {
            Ok(win) => {
                if !is_transient_overlay {
                    win.set_ime_allowed(true);
                    if let Some(l) = self.layouts.back() {
                        if native_px {
                            win.set_max_inner_size(Some(Size::Physical(PhysicalSize::new(
                                l.atlas_w.max(1) as u32,
                                l.atlas_h.max(1) as u32,
                            ))));
                        } else {
                            let (mw, mh) = atlas_max_logical_size(l.atlas_w, l.atlas_h, meta.scale);
                            win.set_max_inner_size(Some(Size::Logical(LogicalSize::new(mw, mh))));
                        }
                    }
                }
                let local_scale = win.scale_factor() as f32;
                let remote_scale = remote_scale_of(meta.scale);
                let win = Arc::new(win);
                let winit_id = win.id();
                if let Err(e) = self.renderer.register_window(meta.win_id, win.clone()) {
                    tracing::error!("register_window {} failed: {e}", meta.win_id);
                    return;
                }
                let win_id = meta.win_id;
                self.remote_by_winit.insert(winit_id, win_id);
                self.windows_by_remote.insert(win_id, win);
                self.suppress_resize_until
                    .insert(win_id, Instant::now() + Duration::from_millis(300));
                self.meta_by_remote.insert(win_id, meta);
                if !is_transient_overlay && (local_scale - remote_scale).abs() > 0.05 {
                    self.conn.send(C2S::WindowResize {
                        win_id,
                        w: logical_w.min(u16::MAX as u32) as u16,
                        h: logical_h.min(u16::MAX as u32) as u16,
                        scale: local_scale,
                    });
                }
            }
            Err(e) => tracing::error!("create_window {} failed: {e}", meta.win_id),
        }
    }

    fn drain_network(&mut self, event_loop: &ActiveEventLoop) {
        if self.disconnected {
            if let Some(due) = self.reconnect_at {
                if Instant::now() >= due {
                    tracing::info!(
                        "attempting reconnect #{} to {} ...",
                        self.reconnect_attempt,
                        self.connect_cfg.server
                    );
                    match ClientConnection::connect_with_options(
                        self.connect_cfg.server,
                        self.connect_cfg.local_ip,
                        &self.connect_cfg.options,
                    ) {
                        Ok(new_conn) => {
                            tracing::info!("reconnected to seam-server!");
                            self.conn = new_conn;
                            self.disconnected = false;
                            self.reconnect_at = None;
                            self.reconnect_attempt = 0;
                        }
                        Err(e) => {
                            self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                            let delay_secs = (1u64 << self.reconnect_attempt.min(3)).min(5);
                            tracing::warn!(
                                "reconnect failed: {e}; retrying in {delay_secs}s"
                            );
                            self.reconnect_at =
                                Some(Instant::now() + Duration::from_secs(delay_secs));
                        }
                    }
                }
            }
            return;
        }

        let mut latest_frame = None;
        loop {
            match self.conn.events.try_recv() {
                Ok(ClientEvent::Control(msg)) => self.handle_s2c(event_loop, msg),
                Ok(ClientEvent::VideoFrame { epoch, frame }) => {
                    latest_frame = Some((epoch, frame));
                }
                Ok(ClientEvent::Disconnected) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.handle_disconnect();
                    return;
                }
                Ok(ClientEvent::Connected) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }

        self.poll_tray_events();

        if let Some((epoch, frame)) = latest_frame {
            self.renderer.upload_frame(&frame);
            if let Some(layout) = self.find_layout(epoch).cloned() {
                for slot in &layout.slots {
                    let remote_scale = self
                        .meta_by_remote
                        .get(&slot.win_id)
                        .map(|m| remote_scale_of(m.scale))
                        .unwrap_or(1.0);
                    let local_scale = self
                        .windows_by_remote
                        .get(&slot.win_id)
                        .map(|w| w.scale_factor() as f32)
                        .unwrap_or(1.0);
                    let eff_scale = effective_remote_scale(remote_scale, local_scale);
                    self.renderer.render_window(
                        slot.win_id,
                        slot,
                        layout.atlas_w,
                        layout.atlas_h,
                        eff_scale,
                        local_scale,
                    );
                }
                self.active_layout = Some(layout);
            }
        }
    }

    fn render_window_from_active_layout(&mut self, win_id: u32) {
        let Some(layout) = self.active_layout.clone() else {
            return;
        };
        let Some(slot) = layout.slots.iter().find(|s| s.win_id == win_id) else {
            return;
        };
        let remote_scale = self
            .meta_by_remote
            .get(&win_id)
            .map(|m| remote_scale_of(m.scale))
            .unwrap_or(1.0);
        let local_scale = self
            .windows_by_remote
            .get(&win_id)
            .map(|w| w.scale_factor() as f32)
            .unwrap_or(1.0);
        let eff_scale = effective_remote_scale(remote_scale, local_scale);
        self.renderer.render_window(
            win_id,
            slot,
            layout.atlas_w,
            layout.atlas_h,
            eff_scale,
            local_scale,
        );
    }

    fn update_toplevel_max_size(&self, win_id: u32) {
        let (Some(win), Some(meta), Some(layout)) = (
            self.windows_by_remote.get(&win_id),
            self.meta_by_remote.get(&win_id),
            self.layouts.back(),
        ) else {
            return;
        };
        if is_transient_kind(meta.kind) {
            return;
        }
        if is_native_pixel_mode(meta.scale) {
            win.set_max_inner_size(Some(Size::Physical(PhysicalSize::new(
                layout.atlas_w.max(1) as u32,
                layout.atlas_h.max(1) as u32,
            ))));
        } else {
            let (mw, mh) = atlas_max_logical_size(layout.atlas_w, layout.atlas_h, meta.scale);
            win.set_max_inner_size(Some(Size::Logical(LogicalSize::new(mw, mh))));
        }
    }

    fn reposition_child_overlays(&self, parent_id: u32) {
        let children: Vec<(u32, i32, i32)> = self
            .meta_by_remote
            .values()
            .filter(|m| is_transient_kind(m.kind) && m.parent_id == Some(parent_id))
            .map(|m| (m.win_id, m.rel_x, m.rel_y))
            .collect();
        for (child_id, rx, ry) in children {
            if let Some(child_win) = self.windows_by_remote.get(&child_id) {
                let pos = self.compute_popup_position(parent_id, rx, ry);
                child_win.set_outer_position(pos);
            }
        }
    }

    fn handle_disconnect(&mut self) {
        tracing::warn!("server disconnected, scheduling auto-reconnect in 1s");
        for win_id in self.windows_by_remote.keys().copied().collect::<Vec<_>>() {
            self.renderer.remove_window(win_id);
        }
        self.windows_by_remote.clear();
        self.remote_by_winit.clear();
        self.meta_by_remote.clear();
        self.window_icons.clear();
        self.layouts.clear();
        self.active_layout = None;
        self.suppressed_keys.clear();
        self.ime_composing = false;
        self.ime_cursor_rect.clear();
        self.last_click_pos.clear();
        self.left_button_down.clear();
        self.pending_server_resize.clear();
        self.last_window_state.clear();
        self.had_remote_surface = false;
        self.empty_exit_at = None;
        #[cfg(windows)]
        {
            self.tray_icons.clear();
            self.tray_id_by_icon_id.clear();
        }
        self.disconnected = true;
        self.reconnect_attempt = 1;
        self.reconnect_at = Some(Instant::now() + Duration::from_secs(1));
    }

    fn sync_ime_cursor_area(&self, remote_id: u32) {
        if let Some(win) = self.windows_by_remote.get(&remote_id) {
            let native_px = self
                .meta_by_remote
                .get(&remote_id)
                .map(|m| is_native_pixel_mode(m.scale))
                .unwrap_or(true);
            if let Some(&rect) = self.ime_cursor_rect.get(&remote_id) {
                if native_px {
                    win.set_ime_cursor_area(
                        Position::Physical(PhysicalPosition::new(rect.x, rect.y)),
                        Size::Physical(PhysicalSize::new(rect.w.max(1) as u32, rect.h.max(1) as u32)),
                    );
                } else {
                    win.set_ime_cursor_area(
                        Position::Logical(LogicalPosition::new(rect.x as f64, rect.y as f64)),
                        Size::Logical(LogicalSize::new(rect.w.max(1) as f64, rect.h.max(1) as f64)),
                    );
                }
            } else if let Some(&(x, y)) = self.last_click_pos.get(&remote_id) {
                if native_px {
                    win.set_ime_cursor_area(
                        Position::Physical(PhysicalPosition::new(x.round() as i32, y.round() as i32)),
                        Size::Physical(PhysicalSize::new(1, 24)),
                    );
                } else {
                    win.set_ime_cursor_area(
                        Position::Logical(LogicalPosition::new(x as f64, y as f64)),
                        Size::Logical(LogicalSize::new(1.0, 24.0)),
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    fn upsert_tray_icon(
        &mut self,
        id: String,
        title: String,
        tooltip: String,
        icon_w: u16,
        icon_h: u16,
        icon_rgba: Vec<u8>,
    ) {
        let tip = if !tooltip.is_empty() { tooltip } else { title };
        let Ok(icon) = tray_icon::Icon::from_rgba(icon_rgba, icon_w as u32, icon_h as u32) else {
            return;
        };
        if let Some(existing) = self.tray_icons.get(&id) {
            let _ = existing.set_icon(Some(icon));
            let _ = existing.set_tooltip(Some(tip));
            return;
        }
        match tray_icon::TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip(tip)
            .build()
        {
            Ok(tray) => {
                tracing::info!("Windows system tray icon created for remote SNI '{id}'");
                self.tray_id_by_icon_id.insert(tray.id().clone(), id.clone());
                self.tray_icons.insert(id, tray);
            }
            Err(e) => tracing::warn!("create Windows tray icon failed: {e}"),
        }
    }

    #[cfg(not(windows))]
    fn upsert_tray_icon(
        &mut self,
        _id: String,
        _title: String,
        _tooltip: String,
        _icon_w: u16,
        _icon_h: u16,
        _icon_rgba: Vec<u8>,
    ) {
    }

    #[cfg(windows)]
    fn remove_tray_icon(&mut self, id: &str) {
        if let Some(tray) = self.tray_icons.remove(id) {
            self.tray_id_by_icon_id.remove(tray.id());
        }
    }

    #[cfg(not(windows))]
    fn remove_tray_icon(&mut self, _id: &str) {}

    #[cfg(windows)]
    fn poll_tray_events(&mut self) {
        while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
            if let tray_icon::TrayIconEvent::Click {
                id,
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            } = ev
            {
                if let Some(remote_tray_id) = self.tray_id_by_icon_id.get(&id).cloned() {
                    tracing::info!("tray left-click -> C2S::TrayActivate '{remote_tray_id}'");
                    self.conn.send_reliable(C2S::TrayActivate {
                        id: remote_tray_id,
                        x: 0,
                        y: 0,
                    });
                    // Also unminimize & focus the main local window immediately.
                    if let Some((&win_id, _)) = self
                        .meta_by_remote
                        .iter()
                        .find(|(_, m)| m.kind == WindowKind::Toplevel)
                    {
                        if let Some(win) = self.windows_by_remote.get(&win_id) {
                            win.set_minimized(false);
                            win.focus_window();
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(windows))]
    fn poll_tray_events(&mut self) {}

    fn window_needs_resize(win: &Window, target: Size) -> bool {
        let scale = win.scale_factor();
        match target {
            Size::Physical(ps) => {
                let cur = win.inner_size();
                cur.width != ps.width || cur.height != ps.height
            }
            Size::Logical(ls) => {
                let cur = win.inner_size().to_logical::<u32>(scale);
                cur.width != ls.width as u32 || cur.height != ls.height as u32
            }
        }
    }

    fn apply_pending_server_resizes(&mut self) {
        if self.pending_server_resize.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        for (&win_id, &(target, from_minimized)) in &self.pending_server_resize {
            let Some(win) = self.windows_by_remote.get(&win_id) else {
                ready.push((win_id, None));
                continue;
            };
            if win.is_minimized() == Some(true) {
                continue;
            }
            let drag_settled = from_minimized
                || self
                    .last_local_resize
                    .get(&win_id)
                    .map_or(true, |t| t.elapsed() >= Duration::from_millis(800));
            if drag_settled {
                ready.push((win_id, Some(target)));
            }
        }
        for (win_id, target) in ready {
            self.pending_server_resize.remove(&win_id);
            if let (Some(target), Some(win)) = (target, self.windows_by_remote.get(&win_id)) {
                if Self::window_needs_resize(win, target) {
                    self.suppress_resize_until
                        .insert(win_id, Instant::now() + Duration::from_millis(200));
                    let _ = win.request_inner_size(target);
                }
            }
        }
    }

    fn flush_pending_resizes(&mut self) {
        if self.pending_resize.is_empty()
            || self.last_resize_flush.elapsed() < Duration::from_millis(50)
        {
            return;
        }
        self.last_resize_flush = Instant::now();
        for (win_id, (w, h, scale)) in self.pending_resize.drain() {
            self.conn.send(C2S::WindowResize {
                win_id,
                w,
                h,
                scale,
            });
        }
    }
}

impl ApplicationHandler for SeamApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            std::time::Instant::now() + Duration::from_millis(8),
        ));
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_network(event_loop);
        if let Some(deadline) = self.empty_exit_at {
            if Instant::now() >= deadline {
                tracing::info!(
                    "all remote windows and tray icons closed for {:?}; exiting client",
                    EMPTY_EXIT_DEBOUNCE
                );
                event_loop.exit();
                return;
            }
        }
        self.apply_pending_server_resizes();
        self.flush_pending_resizes();
        self.poll_local_clipboard();
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            std::time::Instant::now() + Duration::from_millis(8),
        ));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(&remote_id) = self.remote_by_winit.get(&window_id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                self.conn.send(C2S::WindowClose { win_id: remote_id });
                if let Some(win) = self.windows_by_remote.remove(&remote_id) {
                    self.remote_by_winit.remove(&win.id());
                    self.renderer.remove_window(remote_id);
                }
                if self.windows_by_remote.is_empty() && !self.has_local_tray_icons() {
                    event_loop.exit();
                } else {
                    self.update_empty_exit_deadline();
                }
            }
            WindowEvent::Resized(size) => {
                self.renderer.resize_window(remote_id, size.width, size.height);
                if size.width == 0 || size.height == 0 {
                    return;
                }
                self.render_window_from_active_layout(remote_id);
                if self
                    .meta_by_remote
                    .get(&remote_id)
                    .is_some_and(|m| is_transient_kind(m.kind))
                {
                    return;
                }
                if let Some(&deadline) = self.suppress_resize_until.get(&remote_id) {
                    if Instant::now() < deadline {
                        return;
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    // Windows emits a small transient WM_SIZE (e.g. 160x28) when minimizing a
                    // window; never forward minimized sizes to the remote X11/Wayland server.
                    if win.is_minimized() == Some(true) {
                        return;
                    }
                    // Keep remote _NET_WM_STATE in sync when the user maximizes/restores or
                    // toggles fullscreen via local OS shortcuts (Win+Up/Down, Aero Snap, etc.).
                    let cur_state = (win.is_maximized(), win.fullscreen().is_some());
                    let prev_state = self
                        .last_window_state
                        .get(&remote_id)
                        .copied()
                        .unwrap_or((false, false));
                    if cur_state != prev_state {
                        self.last_window_state.insert(remote_id, cur_state);
                        self.conn.send_c2s(C2S::WindowStateSync {
                            win_id: remote_id,
                            maximized: cur_state.0,
                            fullscreen: cur_state.1,
                        });
                    }
                    // If the remote app resized while we were minimized, apply that authoritative
                    // size on restore instead of forwarding the stale pre-minimize dimensions back.
                    if matches!(self.pending_server_resize.get(&remote_id), Some(&(_, true))) {
                        if let Some((target, _)) = self.pending_server_resize.remove(&remote_id) {
                            if Self::window_needs_resize(win, target) {
                                self.suppress_resize_until.insert(
                                    remote_id,
                                    Instant::now() + Duration::from_millis(200),
                                );
                                let _ = win.request_inner_size(target);
                            }
                            return;
                        }
                    }
                    let scale = win.scale_factor();
                    let native_px = self
                        .meta_by_remote
                        .get(&remote_id)
                        .map(|m| is_native_pixel_mode(m.scale))
                        .unwrap_or(true);
                    let (req_w, req_h) = if native_px {
                        (
                            size.width.min(u16::MAX as u32) as u16,
                            size.height.min(u16::MAX as u32) as u16,
                        )
                    } else {
                        let logical = size.to_logical::<u32>(scale);
                        (
                            logical.width.min(u16::MAX as u32) as u16,
                            logical.height.min(u16::MAX as u32) as u16,
                        )
                    };
                    if req_w > 0 && req_h > 0 {
                        let changed = self
                            .meta_by_remote
                            .get(&remote_id)
                            .map(|m| {
                                if native_px {
                                    m.w != req_w || m.h != req_h
                                } else {
                                    let (cur_lw, cur_lh) = meta_logical_size(m.w, m.h, m.scale);
                                    cur_lw != req_w as u32 || cur_lh != req_h as u32
                                }
                            })
                            .unwrap_or(true);
                        if changed {
                            if let Some(m) = self.meta_by_remote.get_mut(&remote_id) {
                                if native_px {
                                    m.w = req_w;
                                    m.h = req_h;
                                } else {
                                    let rs = remote_scale_of(m.scale);
                                    m.w = ((req_w as f32 * rs)
                                        .round()
                                        .clamp(1.0, u16::MAX as f32))
                                        as u16;
                                    m.h = ((req_h as f32 * rs)
                                        .round()
                                        .clamp(1.0, u16::MAX as f32))
                                        as u16;
                                }
                            }
                            self.pending_server_resize.remove(&remote_id);
                            self.last_local_resize.insert(remote_id, Instant::now());
                            self.pending_resize
                                .insert(remote_id, (req_w, req_h, scale as f32));
                            self.flush_pending_resizes();
                        }
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                tracing::info!(
                    "window 0x{:x} scale factor changed to {:.2}x",
                    remote_id,
                    scale_factor
                );
                self.update_toplevel_max_size(remote_id);
                self.reposition_child_overlays(remote_id);
                let is_overlay = self
                    .meta_by_remote
                    .get(&remote_id)
                    .is_some_and(|m| is_transient_kind(m.kind));
                if !is_overlay {
                    let logical_dims = self
                        .meta_by_remote
                        .get(&remote_id)
                        .map(|m| meta_logical_size(m.w, m.h, m.scale))
                        .or_else(|| {
                            self.windows_by_remote.get(&remote_id).and_then(|win| {
                                let size = win.inner_size();
                                if size.width > 0 && size.height > 0 {
                                    let l = size.to_logical::<u32>(win.scale_factor());
                                    (l.width > 0 && l.height > 0).then_some((l.width, l.height))
                                } else {
                                    None
                                }
                            })
                        });
                    if let Some((lw, lh)) = logical_dims {
                        self.pending_resize.insert(
                            remote_id,
                            (
                                lw.min(u16::MAX as u32) as u16,
                                lh.min(u16::MAX as u32) as u16,
                                scale_factor as f32,
                            ),
                        );
                        self.flush_pending_resizes();
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    win.request_redraw();
                }
            }
            WindowEvent::Moved(_) => {
                self.reposition_child_overlays(remote_id);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let native_px = self
                    .meta_by_remote
                    .get(&remote_id)
                    .map(|m| is_native_pixel_mode(m.scale))
                    .unwrap_or(true);
                let (lx, ly) = if native_px {
                    (position.x as f32, position.y as f32)
                } else {
                    let scale = self
                        .windows_by_remote
                        .get(&remote_id)
                        .map(|w| w.scale_factor())
                        .unwrap_or(1.0);
                    ((position.x / scale) as f32, (position.y / scale) as f32)
                };
                self.last_cursor.insert(remote_id, (lx, ly));
                self.conn.send(C2S::PointerMove {
                    win_id: remote_id,
                    x: lx,
                    y: ly,
                });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            self.left_button_down.insert(remote_id);
                        }
                        ElementState::Released => {
                            self.left_button_down.remove(&remote_id);
                        }
                    }
                }
                let btn = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 3,
                    _ => 0,
                };
                if let Some(&(x, y)) = self.last_cursor.get(&remote_id) {
                    self.conn.send_reliable(C2S::PointerMove {
                        win_id: remote_id,
                        x,
                        y,
                    });
                    if button == MouseButton::Left && state == ElementState::Pressed {
                        self.last_click_pos.insert(remote_id, (x, y));
                        self.sync_ime_cursor_area(remote_id);
                    }
                }
                self.conn.send(C2S::PointerButton {
                    win_id: remote_id,
                    button: btn,
                    pressed: state == ElementState::Pressed,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 32.0, p.y as f32 / 32.0),
                };
                if let Some(&(x, y)) = self.last_cursor.get(&remote_id) {
                    self.conn.send_reliable(C2S::PointerMove {
                        win_id: remote_id,
                        x,
                        y,
                    });
                }
                self.conn.send(C2S::PointerScroll {
                    win_id: remote_id,
                    dx,
                    dy,
                });
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    let has_shortcut_mod = self.modifiers.control_key()
                        || self.modifiers.alt_key()
                        || self.modifiers.super_key();
                    let is_ime_key = !has_shortcut_mod
                        && (self.ime_composing
                            || matches!(
                                event.logical_key,
                                Key::Named(NamedKey::Process) | Key::Unidentified(_)
                            ));
                    match event.state {
                        ElementState::Pressed if is_ime_key => {
                            self.suppressed_keys.insert(code);
                            return;
                        }
                        ElementState::Released if self.suppressed_keys.remove(&code) => {
                            return;
                        }
                        _ => {}
                    }
                    if let Some(evdev) = winit_keycode_to_evdev(code) {
                        self.conn.send(C2S::KeyEvent {
                            keycode: evdev,
                            pressed: event.state == ElementState::Pressed,
                            modifiers: 0,
                        });
                    }
                }
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    self.sync_ime_cursor_area(remote_id);
                } else {
                    self.ime_composing = false;
                    self.suppressed_keys.clear();
                    self.modifiers = ModifiersState::empty();
                    self.left_button_down.remove(&remote_id);
                }
                self.conn.send(C2S::WindowFocus {
                    win_id: remote_id,
                    focused,
                });
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => {
                    // Ime::Enabled only means IME is turned on for this window, NOT that an
                    // active preedit composition is in progress. Setting ime_composing=true here
                    // would swallow Backspace/Enter/Arrows when not composing.
                    self.sync_ime_cursor_area(remote_id);
                }
                Ime::Commit(text) => {
                    self.ime_composing = false;
                    if !text.is_empty() {
                        tracing::info!("IME commit -> server: {} bytes", text.len());
                        self.conn.send(C2S::ImeCommit {
                            win_id: remote_id,
                            text,
                        });
                    }
                }
                Ime::Preedit(text, cursor) => {
                    self.ime_composing = !text.is_empty();
                    if self.ime_composing {
                        self.sync_ime_cursor_area(remote_id);
                    }
                    self.conn.send(C2S::ImePreedit {
                        win_id: remote_id,
                        text,
                        cursor: cursor.map(|(a, b)| (a as u32, b as u32)),
                    });
                }
                Ime::Disabled => {
                    self.ime_composing = false;
                    self.suppressed_keys.clear();
                }
            },
            WindowEvent::DroppedFile(path) => {
                let meta = match std::fs::metadata(&path) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!("failed inspecting dropped file {}: {e}", path.display());
                        return;
                    }
                };
                if !meta.is_file() {
                    tracing::warn!("ignoring non-regular dropped path: {}", path.display());
                    return;
                }
                if meta.len() == 0 {
                    tracing::warn!("ignoring empty dropped file: {}", path.display());
                    return;
                }
                if meta.len() > MAX_BULK_BYTES as u64 {
                    tracing::warn!(
                        "dropped file {} exceeds {} MiB limit ({} bytes)",
                        path.display(),
                        MAX_BULK_BYTES / (1024 * 1024),
                        meta.len()
                    );
                    return;
                }
                match std::fs::read(&path) {
                    Ok(bytes) if bytes.is_empty() => {
                        tracing::warn!("ignoring empty dropped file: {}", path.display());
                    }
                    Ok(bytes) if bytes.len() > MAX_BULK_BYTES => {
                        tracing::warn!(
                            "dropped file {} exceeds {} MiB limit ({} bytes)",
                            path.display(),
                            MAX_BULK_BYTES / (1024 * 1024),
                            bytes.len()
                        );
                    }
                    Ok(bytes) => {
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("dropped-file")
                            .to_string();
                        let tid = self.next_tid();
                        let chunks = split_bulk_c2s(
                            tid,
                            BulkKind::FileDrop,
                            remote_id,
                            &name,
                            &bytes,
                        );
                        tracing::info!(
                            "file drop client->server: {} ({} bytes, {} chunks) -> win=0x{:x}",
                            name,
                            bytes.len(),
                            chunks.len(),
                            remote_id
                        );
                        for c in chunks {
                            self.conn.send(c);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed reading dropped file {}: {e}", path.display());
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_window_from_active_layout(remote_id);
            }
            _ => {}
        }
    }
}

pub fn run_gui(
    conn: ClientConnection,
    connect_cfg: ConnectConfig,
    force_software: bool,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("event loop init failed: {e}"))?;
    let mut app = SeamApp::new(conn, connect_cfg, force_software);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop failed: {e}"))
}

fn encode_rgba_to_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(out)
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w * h * 4);
            for chunk in raw.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w * h * 4);
            for chunk in raw.chunks_exact(2) {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w * h * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((w, h, rgba))
}

fn show_desktop_notification(app_name: &str, summary: &str, body: &str) {
    #[cfg(target_os = "windows")]
    {
        let title = if app_name.is_empty() {
            summary.to_string()
        } else {
            format!("{app_name} · {summary}")
        };
        let esc = |s: &str| s.replace('\'', "''").replace(['\r', '\n'], " ");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $n = New-Object System.Windows.Forms.NotifyIcon; \
             $n.Icon = [System.Drawing.SystemIcons]::Information; \
             $n.Visible = $true; \
             $n.ShowBalloonTip(5000, '{}', '{}', [System.Windows.Forms.ToolTipIcon]::Info); \
             Start-Sleep -Seconds 6; $n.Dispose()",
            esc(&title),
            esc(body)
        );
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let title = if app_name.is_empty() {
            summary.to_string()
        } else {
            format!("{app_name}: {summary}")
        };
        let _ = std::process::Command::new("notify-send")
            .args([&title, body])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (app_name, summary, body);
    }
}

#[inline]
fn is_transient_kind(kind: WindowKind) -> bool {
    matches!(kind, WindowKind::Popup | WindowKind::Menu | WindowKind::Tooltip)
}

#[inline]
fn remote_scale_of(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.max(0.25)
    } else {
        1.0
    }
}

/// Returns true when the remote window is rendered at 1x (e.g. standard X11 apps) and should be
/// mapped 1:1 to local physical pixels rather than DPI-upscaled on HiDPI displays.
#[inline]
fn is_native_pixel_mode(remote_scale: f32) -> bool {
    (remote_scale_of(remote_scale) - 1.0).abs() <= 0.05
}

/// Effective remote scale passed to the renderer so 1x windows draw 1:1 to local physical pixels.
#[inline]
fn effective_remote_scale(remote_scale: f32, local_scale: f32) -> f32 {
    if is_native_pixel_mode(remote_scale) {
        remote_scale_of(local_scale)
    } else {
        remote_scale_of(remote_scale)
    }
}

/// Convert remote window buffer dimensions `(w, h)` and `scale` into logical points.
fn meta_logical_size(w: u16, h: u16, scale: f32) -> (u32, u32) {
    let rs = remote_scale_of(scale) as f64;
    let lw = ((w as f64) / rs).round().max(1.0) as u32;
    let lh = ((h as f64) / rs).round().max(1.0) as u32;
    (lw, lh)
}

/// Compute the maximum logical size a toplevel window can grow to without exceeding the atlas.
fn atlas_max_logical_size(atlas_w: u16, atlas_h: u16, remote_scale: f32) -> (f64, f64) {
    let rs = remote_scale_of(remote_scale) as f64;
    (
        ((atlas_w as f64) / rs).floor().max(1.0),
        ((atlas_h as f64) / rs).floor().max(1.0),
    )
}

/// Map EWMH `_NET_WM_MOVERESIZE` direction (0..=7) to winit `ResizeDirection`.
fn ewmh_resize_direction(direction: u8) -> Option<ResizeDirection> {
    match direction {
        0 => Some(ResizeDirection::NorthWest),
        1 => Some(ResizeDirection::North),
        2 => Some(ResizeDirection::NorthEast),
        3 => Some(ResizeDirection::East),
        4 => Some(ResizeDirection::SouthEast),
        5 => Some(ResizeDirection::South),
        6 => Some(ResizeDirection::SouthWest),
        7 => Some(ResizeDirection::West),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewmh_resize_direction_maps_all_eight_edges() {
        assert_eq!(ewmh_resize_direction(0), Some(ResizeDirection::NorthWest));
        assert_eq!(ewmh_resize_direction(3), Some(ResizeDirection::East));
        assert_eq!(ewmh_resize_direction(4), Some(ResizeDirection::SouthEast));
        assert_eq!(ewmh_resize_direction(7), Some(ResizeDirection::West));
        assert_eq!(ewmh_resize_direction(8), None);
    }

    #[test]
    fn meta_logical_size_divides_hidpi_buffer_dimensions() {
        assert_eq!(meta_logical_size(800, 600, 1.0), (800, 600));
        assert_eq!(meta_logical_size(1600, 1200, 2.0), (800, 600));
        assert_eq!(meta_logical_size(1200, 900, 1.5), (800, 600));
        assert_eq!(meta_logical_size(0, 0, f32::NAN), (1, 1));
    }

    #[test]
    fn atlas_max_logical_size_accounts_for_remote_scale() {
        assert_eq!(atlas_max_logical_size(1920, 1080, 1.0), (1920.0, 1080.0));
        assert_eq!(atlas_max_logical_size(1920, 1080, 2.0), (960.0, 540.0));
        assert_eq!(atlas_max_logical_size(1920, 1080, 1.5), (1280.0, 720.0));
    }

    #[test]
    fn native_pixel_mode_maps_1x_windows_one_to_one_on_hidpi_monitors() {
        assert!(is_native_pixel_mode(1.0));
        assert!(is_native_pixel_mode(f32::NAN));
        assert!(!is_native_pixel_mode(0.5));
        assert!(!is_native_pixel_mode(0.75));
        assert!(!is_native_pixel_mode(1.5));
        assert!(!is_native_pixel_mode(2.0));
        assert_eq!(effective_remote_scale(1.0, 1.5), 1.5);
        assert_eq!(effective_remote_scale(1.0, 2.0), 2.0);
        assert_eq!(effective_remote_scale(0.5, 1.5), 0.5);
        assert_eq!(effective_remote_scale(1.5, 1.5), 1.5);
        assert_eq!(effective_remote_scale(2.0, 1.5), 2.0);
    }

    #[test]
    fn empty_exit_deadline_requires_seen_surface_and_no_windows_or_tray() {
        let now = Instant::now();
        // Before any window or tray icon arrives, never schedule exit.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, false, false, false),
            None
        );
        // While disconnected (reconnecting), never schedule exit.
        assert_eq!(
            next_empty_exit_deadline(None, now, true, true, false, false),
            None
        );
        // Active tray icon (e.g. minimized to systray) keeps client alive.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, true, false, true),
            None
        );
        // Active window keeps client alive.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, true, true, false),
            None
        );
        // 0 windows + 0 tray after having seen a surface schedules debounced exit.
        let deadline = next_empty_exit_deadline(None, now, false, true, false, false)
            .expect("should schedule debounced exit");
        assert_eq!(deadline, now + EMPTY_EXIT_DEBOUNCE);
        // Repeated checks preserve the original deadline instead of resetting it.
        assert_eq!(
            next_empty_exit_deadline(
                Some(deadline),
                now + Duration::from_millis(500),
                false,
                true,
                false,
                false
            ),
            Some(deadline)
        );
        // A new window or tray icon cancels the pending exit.
        assert_eq!(
            next_empty_exit_deadline(Some(deadline), now, false, true, true, false),
            None
        );
        assert_eq!(
            next_empty_exit_deadline(Some(deadline), now, false, true, false, true),
            None
        );
    }
}

