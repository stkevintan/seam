use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use seam_proto::{AtlasSlot, C2S, S2C, WindowKind, WindowMeta};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::{Window, WindowAttributes, WindowId, WindowLevel};

use crate::keymap::winit_keycode_to_evdev;
use crate::renderer::{create_renderer, Renderer};
use crate::webrtc::{ClientConnection, ClientEvent};

#[derive(Debug, Clone)]
struct LayoutSnapshot {
    epoch: u32,
    atlas_w: u16,
    atlas_h: u16,
    slots: Vec<AtlasSlot>,
}

struct SeamApp {
    conn: ClientConnection,
    renderer: Box<dyn Renderer>,
    windows_by_remote: HashMap<u32, Arc<Window>>,
    remote_by_winit: HashMap<WindowId, u32>,
    meta_by_remote: HashMap<u32, WindowMeta>,
    layouts: VecDeque<LayoutSnapshot>,
    latest_epoch: Option<u32>,
    clipboard: Option<arboard::Clipboard>,
    last_clipboard: String,
    last_clipboard_poll: Instant,
    /// Per-window deadline until which local `WindowEvent::Resized` is NOT
    /// forwarded as `C2S::WindowResize` (suppresses Windows transient WM_CREATE
    /// size spikes and server-initiated `WindowUpdate` echo loops).
    suppress_resize_until: HashMap<u32, Instant>,
}

impl SeamApp {
    fn new(conn: ClientConnection, force_software: bool) -> Self {
        let clipboard = match arboard::Clipboard::new() {
            Ok(cb) => Some(cb),
            Err(e) => {
                tracing::warn!("local clipboard unavailable: {e}");
                None
            }
        };
        Self {
            conn,
            renderer: create_renderer(force_software),
            windows_by_remote: HashMap::new(),
            remote_by_winit: HashMap::new(),
            meta_by_remote: HashMap::new(),
            layouts: VecDeque::with_capacity(8),
            latest_epoch: None,
            clipboard,
            last_clipboard: String::new(),
            last_clipboard_poll: Instant::now() - Duration::from_secs(1),
            suppress_resize_until: HashMap::new(),
        }
    }

    fn poll_local_clipboard(&mut self) {
        if self.last_clipboard_poll.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.last_clipboard_poll = Instant::now();
        if let Some(cb) = self.clipboard.as_mut() {
            if let Ok(text) = cb.get_text() {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    tracing::debug!("clipboard sync client->server ({} bytes)", text.len());
                    self.conn.send(C2S::ClipboardUpdate { text });
                }
            }
        }
    }

    fn compute_popup_position(&self, parent_id: u32, rel_x: i32, rel_y: i32) -> LogicalPosition<f64> {
        if let Some(parent_win) = self.windows_by_remote.get(&parent_id) {
            let scale = parent_win.scale_factor();
            if let Ok(pos) = parent_win.inner_position() {
                let logical = pos.to_logical::<f64>(scale);
                return LogicalPosition::new(logical.x + rel_x as f64, logical.y + rel_y as f64);
            }
        }
        if let Some(parent_meta) = self.meta_by_remote.get(&parent_id) {
            return LogicalPosition::new(
                (parent_meta.rel_x + rel_x) as f64,
                (parent_meta.rel_y + rel_y) as f64,
            );
        }
        LogicalPosition::new(rel_x.max(40) as f64, rel_y.max(40) as f64)
    }

    fn find_layout(&self, epoch: Option<u32>) -> Option<&LayoutSnapshot> {
        if let Some(ep) = epoch {
            if let Some(l) = self.layouts.iter().rev().find(|l| l.epoch == ep) {
                return Some(l);
            }
        }
        self.layouts.back()
    }

    fn handle_s2c(&mut self, event_loop: &ActiveEventLoop, msg: S2C) {
        match msg {
            S2C::WindowCreate(meta) => self.create_local_window(event_loop, meta),
            S2C::WindowUpdate(patch) => {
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
                    if let Some(ref t) = patch.title {
                        meta.title = t.clone();
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                    if let (Some(w), Some(h)) = (patch.w, patch.h) {
                        let scale = win.scale_factor();
                        let cur = win.inner_size().to_logical::<u32>(scale);
                        if cur.width != w as u32 || cur.height != h as u32 {
                            self.suppress_resize_until
                                .insert(patch.win_id, Instant::now() + Duration::from_millis(200));
                            let _ = win.request_inner_size(LogicalSize::new(w as f64, h as f64));
                        }
                    }
                    if let Some(title) = patch.title {
                        win.set_title(&title);
                    }
                }
            }
            S2C::WindowDestroy { win_id } => {
                self.meta_by_remote.remove(&win_id);
                self.suppress_resize_until.remove(&win_id);
                if let Some(win) = self.windows_by_remote.remove(&win_id) {
                    self.remote_by_winit.remove(&win.id());
                    self.renderer.remove_window(win_id);
                }
            }
            S2C::AtlasLayout {
                epoch,
                atlas_w,
                atlas_h,
                slots,
            } => {
                if self.layouts.len() >= 8 {
                    self.layouts.pop_front();
                }
                self.layouts.push_back(LayoutSnapshot {
                    epoch,
                    atlas_w,
                    atlas_h,
                    slots,
                });
            }
            S2C::ClipboardUpdate { text } => {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    if let Some(cb) = self.clipboard.as_mut() {
                        if let Err(e) = cb.set_text(text) {
                            tracing::warn!("set local clipboard failed: {e}");
                        } else {
                            tracing::debug!("clipboard sync server->client applied");
                        }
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
        let is_transient_overlay = matches!(
            meta.kind,
            WindowKind::Popup | WindowKind::Menu | WindowKind::Tooltip
        );
        let pos = if let Some(pid) = meta.parent_id {
            self.compute_popup_position(pid, meta.rel_x, meta.rel_y)
        } else {
            LogicalPosition::new(meta.rel_x as f64, meta.rel_y as f64)
        };
        let mut attrs = WindowAttributes::default()
            .with_title(meta.title.clone())
            .with_inner_size(LogicalSize::new(meta.w as f64, meta.h as f64))
            .with_position(pos);
        if is_transient_overlay {
            attrs = attrs
                .with_decorations(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
        }
        match event_loop.create_window(attrs) {
            Ok(win) => {
                if !is_transient_overlay {
                    win.set_ime_allowed(true);
                }
                let win = Arc::new(win);
                let winit_id = win.id();
                if let Err(e) = self.renderer.register_window(meta.win_id, win.clone()) {
                    tracing::error!("register_window {} failed: {e}", meta.win_id);
                    return;
                }
                self.remote_by_winit.insert(winit_id, meta.win_id);
                self.windows_by_remote.insert(meta.win_id, win);
                self.suppress_resize_until
                    .insert(meta.win_id, Instant::now() + Duration::from_millis(300));
                self.meta_by_remote.insert(meta.win_id, meta);
            }
            Err(e) => tracing::error!("create_window {} failed: {e}", meta.win_id),
        }
    }

    fn drain_network(&mut self, event_loop: &ActiveEventLoop) {
        let mut latest_frame = None;
        while let Ok(ev) = self.conn.events.try_recv() {
            match ev {
                ClientEvent::Control(msg) => self.handle_s2c(event_loop, msg),
                ClientEvent::VideoFrame { epoch, frame } => {
                    latest_frame = Some((epoch, frame));
                }
                ClientEvent::Disconnected => {
                    tracing::info!("server disconnected, exiting");
                    event_loop.exit();
                    return;
                }
                ClientEvent::Connected => {}
            }
        }

        if let Some((epoch, frame)) = latest_frame {
            self.latest_epoch = epoch;
            self.renderer.upload_frame(&frame);
            if let Some(layout) = self.find_layout(epoch).cloned() {
                for slot in &layout.slots {
                    self.renderer
                        .render_window(slot.win_id, slot, layout.atlas_w, layout.atlas_h);
                }
            }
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
                if self.windows_by_remote.is_empty() {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                self.renderer.resize_window(remote_id, size.width, size.height);
                if let Some(&deadline) = self.suppress_resize_until.get(&remote_id) {
                    if Instant::now() < deadline {
                        return;
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    let scale = win.scale_factor();
                    let logical = size.to_logical::<u32>(scale);
                    if logical.width > 0 && logical.height > 0 {
                        let changed = self
                            .meta_by_remote
                            .get(&remote_id)
                            .map(|m| m.w as u32 != logical.width || m.h as u32 != logical.height)
                            .unwrap_or(true);
                        if changed {
                            if let Some(m) = self.meta_by_remote.get_mut(&remote_id) {
                                m.w = logical.width as u16;
                                m.h = logical.height as u16;
                            }
                            self.conn.send(C2S::WindowResize {
                                win_id: remote_id,
                                w: logical.width as u16,
                                h: logical.height as u16,
                                scale: scale as f32,
                            });
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = self
                    .windows_by_remote
                    .get(&remote_id)
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                self.conn.send(C2S::PointerMove {
                    win_id: remote_id,
                    x: (position.x / scale) as f32,
                    y: (position.y / scale) as f32,
                });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let btn = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 3,
                    _ => 0,
                };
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
                self.conn.send(C2S::PointerScroll {
                    win_id: remote_id,
                    dx,
                    dy,
                });
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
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
                self.conn.send(C2S::WindowFocus {
                    win_id: remote_id,
                    focused,
                });
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Commit(text) if !text.is_empty() => {
                    self.conn.send(C2S::ImeCommit {
                        win_id: remote_id,
                        text,
                    });
                }
                Ime::Preedit(text, cursor) => {
                    self.conn.send(C2S::ImePreedit {
                        win_id: remote_id,
                        text,
                        cursor: cursor.map(|(a, b)| (a as u32, b as u32)),
                    });
                }
                _ => {}
            },
            WindowEvent::RedrawRequested => {
                if let Some(layout) = self.find_layout(self.latest_epoch).cloned() {
                    if let Some(slot) = layout.slots.iter().find(|s| s.win_id == remote_id) {
                        self.renderer
                            .render_window(remote_id, slot, layout.atlas_w, layout.atlas_h);
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn run_gui(conn: ClientConnection, force_software: bool) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("event loop init failed: {e}"))?;
    let mut app = SeamApp::new(conn, force_software);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop failed: {e}"))
}
