use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use seam_proto::{AtlasSlot, C2S, S2C, WindowKind, WindowMeta};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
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
    layouts: VecDeque<LayoutSnapshot>,
    latest_epoch: Option<u32>,
}

impl SeamApp {
    fn new(conn: ClientConnection, force_software: bool) -> Self {
        Self {
            conn,
            renderer: create_renderer(force_software),
            windows_by_remote: HashMap::new(),
            remote_by_winit: HashMap::new(),
            layouts: VecDeque::with_capacity(8),
            latest_epoch: None,
        }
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
                if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                    if let (Some(w), Some(h)) = (patch.w, patch.h) {
                        let scale = win.scale_factor();
                        let cur = win.inner_size().to_logical::<u32>(scale);
                        if cur.width != w as u32 || cur.height != h as u32 {
                            let _ = win.request_inner_size(LogicalSize::new(w as f64, h as f64));
                        }
                    }
                    if let Some(title) = patch.title {
                        win.set_title(&title);
                    }
                }
            }
            S2C::WindowDestroy { win_id } => {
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
        let mut attrs = WindowAttributes::default()
            .with_title(meta.title)
            .with_inner_size(LogicalSize::new(meta.w as f64, meta.h as f64))
            .with_position(LogicalPosition::new(meta.rel_x as f64, meta.rel_y as f64));
        if is_transient_overlay {
            attrs = attrs
                .with_decorations(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
        }
        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                let winit_id = win.id();
                if let Err(e) = self.renderer.register_window(meta.win_id, win.clone()) {
                    tracing::error!("register_window {} failed: {e}", meta.win_id);
                    return;
                }
                self.remote_by_winit.insert(winit_id, meta.win_id);
                self.windows_by_remote.insert(meta.win_id, win);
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
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    let scale = win.scale_factor();
                    let logical = size.to_logical::<u32>(scale);
                    if logical.width > 0 && logical.height > 0 {
                        self.conn.send(C2S::WindowResize {
                            win_id: remote_id,
                            w: logical.width as u16,
                            h: logical.height as u16,
                            scale: scale as f32,
                        });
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
