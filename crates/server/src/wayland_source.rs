//! Headless rootless Wayland compositor (`--mode wayland`) implemented in pure Rust
//! on top of `wayland-server` + `wayland-protocols`.
//!
//! Runs as a persistent server-lifetime compositor thread (so Wayland clients stay
//! alive across WebRTC reconnects) and exposes a `WindowSource` adapter (`WaylandWindowSource`)
//! that packs every mapped `xdg_toplevel` / `xdg_popup` surface into `seam_atlas::Atlas`.

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use seam_atlas::AtlasSnapshot;
    use seam_proto::{C2S, S2C};

    use crate::source::WindowSource;

    #[derive(Clone)]
    pub struct WaylandCompositorHandle;

    pub fn spawn_wayland_compositor(
        _socket: Option<String>,
        _stop: Arc<AtomicBool>,
    ) -> std::io::Result<(WaylandCompositorHandle, JoinHandle<()>)> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Wayland compositor mode is only supported on Linux",
        ))
    }

    pub struct WaylandWindowSource;

    impl WaylandWindowSource {
        pub fn attach(
            _handle: WaylandCompositorHandle,
            _atlas_w: u16,
            _atlas_h: u16,
        ) -> Result<Self, String> {
            Err("Wayland compositor mode is only supported on Linux".into())
        }
    }

    impl WindowSource for WaylandWindowSource {
        fn initial_messages(&self) -> Vec<S2C> {
            Vec::new()
        }
        fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            unreachable!()
        }
        fn atlas_rgba(&self) -> &[u8] {
            &[]
        }
        fn atlas_dims(&self) -> (usize, usize) {
            (0, 0)
        }
        fn handle_input(&mut self, _msg: C2S) -> Vec<S2C> {
            Vec::new()
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::io::Write;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use seam_atlas::{AtlasSnapshot, SlackShelfAtlas};
    use seam_proto::{C2S, S2C, WindowKind, WindowMeta, WindowMetaPatch};
    use wayland_protocols::xdg::decoration::zv1::server::{
        zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1},
        zxdg_toplevel_decoration_v1::{self, Mode as DecorationMode, ZxdgToplevelDecorationV1},
    };
    use wayland_protocols::xdg::shell::server::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::{self, Anchor, Gravity, XdgPositioner},
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, State as ToplevelState, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    };
    use wayland_server::backend::{ClientData, ClientId, DisconnectReason, ObjectId};
    use wayland_server::protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::{self, WlCompositor},
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{self, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
        wl_output::{self, Subpixel, Transform, WlOutput},
        wl_pointer::{self, Axis, ButtonState, WlPointer},
        wl_region::{self, WlRegion},
        wl_seat::{self, Capability, WlSeat},
        wl_shm::{self, Format as ShmFormat, WlShm},
        wl_shm_pool::{self, WlShmPool},
        wl_subcompositor::{self, WlSubcompositor},
        wl_subsurface::{self, WlSubsurface},
        wl_surface::{self, WlSurface},
    };
    use wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
        Resource, WEnum,
    };

    use crate::source::WindowSource;

    /// Snapshot of a live Wayland window published by the compositor thread.
    #[derive(Clone)]
    struct WindowSnapshot {
        meta: WindowMeta,
        rgba: Arc<Vec<u8>>,
        frame_seq: u64,
        meta_seq: u64,
    }

    /// Tracks XKB modifier state from raw Linux evdev keycodes (since seam-client
    /// sends raw modifier key presses/releases with `modifiers: 0`).
    #[derive(Default)]
    struct ModifierTracker {
        held: HashSet<u32>,
        caps_locked: bool,
        explicit_mask: u32,
    }

    impl ModifierTracker {
        fn is_modifier_keycode(keycode: u32) -> bool {
            matches!(keycode, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126)
        }

        fn depressed(&self) -> u32 {
            let mut mask = self.explicit_mask;
            if self.held.contains(&42) || self.held.contains(&54) {
                mask |= 1 << 0; // Shift
            }
            if self.held.contains(&29) || self.held.contains(&97) {
                mask |= 1 << 2; // Control
            }
            if self.held.contains(&56) || self.held.contains(&100) {
                mask |= 1 << 3; // Mod1 (Alt)
            }
            if self.held.contains(&125) || self.held.contains(&126) {
                mask |= 1 << 6; // Mod4 (Super)
            }
            mask
        }

        fn locked(&self) -> u32 {
            if self.caps_locked {
                1 << 1 // Lock (CapsLock)
            } else {
                0
            }
        }

        /// Updates tracked state and returns true if `(depressed, locked)` changed.
        fn update(&mut self, keycode: u32, pressed: bool, explicit_modifiers: u16) -> bool {
            let before = (self.depressed(), self.locked());
            if keycode == 58 && pressed {
                self.caps_locked = !self.caps_locked;
            } else if Self::is_modifier_keycode(keycode) && keycode != 58 {
                if pressed {
                    self.held.insert(keycode);
                } else {
                    self.held.remove(&keycode);
                }
            }
            self.explicit_mask = explicit_modifiers as u32;
            let after = (self.depressed(), self.locked());
            before != after
        }
    }

    #[derive(Default)]
    struct SharedState {
        windows: HashMap<u32, WindowSnapshot>,
    }

    /// Cloneable handle to the persistent Wayland compositor thread.
    #[derive(Clone)]
    pub struct WaylandCompositorHandle {
        pub socket_name: String,
        shared: Arc<Mutex<SharedState>>,
        input_tx: mpsc::Sender<C2S>,
    }

    struct SeamClientData {
        disconnected: Arc<AtomicBool>,
    }
    impl ClientData for SeamClientData {
        fn initialized(&self, _client_id: ClientId) {}
        fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
            self.disconnected.store(true, Ordering::Release);
        }
    }

    struct ShmPoolInner {
        fd: OwnedFd,
        ptr: *mut libc::c_void,
        size: usize,
    }

    // SAFETY: ShmPoolInner is only accessed from the single compositor thread
    // (or dropped when its Arc refcount reaches 0).
    unsafe impl Send for ShmPoolInner {}
    unsafe impl Sync for ShmPoolInner {}

    impl ShmPoolInner {
        fn new(fd: OwnedFd, size: usize) -> Result<Self, String> {
            if size == 0 {
                return Err("wl_shm_pool size must be > 0".into());
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(format!(
                    "mmap wl_shm_pool({size}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { fd, ptr, size })
        }

        fn resize(&mut self, new_size: usize) -> Result<(), String> {
            if new_size <= self.size {
                return Ok(());
            }
            let new_ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    new_size,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    self.fd.as_raw_fd(),
                    0,
                )
            };
            if new_ptr == libc::MAP_FAILED {
                return Err(format!(
                    "mmap resize wl_shm_pool({new_size}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            unsafe {
                libc::munmap(self.ptr, self.size);
            }
            self.ptr = new_ptr;
            self.size = new_size;
            Ok(())
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: ptr is valid for self.size bytes for the lifetime of the mmap.
            unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.size) }
        }
    }

    impl Drop for ShmPoolInner {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.size > 0 {
                unsafe {
                    libc::munmap(self.ptr, self.size);
                }
            }
        }
    }

    #[derive(Clone)]
    struct ShmPoolData {
        inner: Option<Arc<Mutex<ShmPoolInner>>>,
    }

    #[derive(Clone)]
    struct ShmBufferData {
        resource: WlBuffer,
        pool: ShmPoolData,
        offset: usize,
        width: u32,
        height: u32,
        stride: usize,
        format: ShmFormat,
    }

    #[derive(Clone, Default)]
    struct PositionerData {
        width: i32,
        height: i32,
        anchor_rect: (i32, i32, i32, i32),
        anchor: Option<Anchor>,
        gravity: Option<Gravity>,
        offset: (i32, i32),
    }

    impl PositionerData {
        fn compute_geometry(&self) -> (i32, i32, i32, i32) {
            let (ax, ay, aw, ah) = self.anchor_rect;
            let anchor_x = match self.anchor {
                Some(Anchor::Left | Anchor::TopLeft | Anchor::BottomLeft) => ax,
                Some(Anchor::Right | Anchor::TopRight | Anchor::BottomRight) => ax + aw,
                _ => ax + aw / 2,
            };
            let anchor_y = match self.anchor {
                Some(Anchor::Top | Anchor::TopLeft | Anchor::TopRight) => ay,
                Some(Anchor::Bottom | Anchor::BottomLeft | Anchor::BottomRight) => ay + ah,
                _ => ay + ah / 2,
            };
            let x = match self.gravity {
                Some(Gravity::Left | Gravity::TopLeft | Gravity::BottomLeft) => {
                    anchor_x - self.width
                }
                Some(Gravity::Right | Gravity::TopRight | Gravity::BottomRight) => anchor_x,
                _ => anchor_x - self.width / 2,
            } + self.offset.0;
            let y = match self.gravity {
                Some(Gravity::Top | Gravity::TopLeft | Gravity::TopRight) => anchor_y - self.height,
                Some(Gravity::Bottom | Gravity::BottomLeft | Gravity::BottomRight) => anchor_y,
                _ => anchor_y - self.height / 2,
            } + self.offset.1;
            (x, y, self.width.max(1), self.height.max(1))
        }
    }

    struct SurfaceState {
        resource: WlSurface,
        pending_buffer: Option<Option<WlBuffer>>,
        current_buffer: Option<WlBuffer>,
        frame_callbacks: Vec<WlCallback>,
        buffer_scale: i32,
        win_id: Option<u32>,
    }

    enum XdgRole {
        None,
        Toplevel {
            resource: XdgToplevel,
            title: String,
            app_id: String,
            initial_configured: bool,
            last_w: u16,
            last_h: u16,
        },
        Popup {
            resource: XdgPopup,
            parent_win_id: Option<u32>,
            rel_x: i32,
            rel_y: i32,
            initial_configured: bool,
            last_w: u16,
            last_h: u16,
        },
    }

    struct XdgSurfaceState {
        win_id: u32,
        surface_id: ObjectId,
        resource: XdgSurface,
        role: XdgRole,
    }

    struct CompositorState {
        start_time: Instant,
        next_win_id: u32,
        next_serial: u32,
        shared: Arc<Mutex<SharedState>>,
        surfaces: HashMap<ObjectId, SurfaceState>,
        buffers: HashMap<ObjectId, ShmBufferData>,
        xdg_surfaces: HashMap<ObjectId, XdgSurfaceState>,
        win_to_xdg: HashMap<u32, ObjectId>,
        toplevel_to_xdg: HashMap<ObjectId, ObjectId>,
        popup_to_xdg: HashMap<ObjectId, ObjectId>,
        positioners: HashMap<ObjectId, PositionerData>,
        pointers: Vec<WlPointer>,
        keyboards: Vec<WlKeyboard>,
        focused_win: Option<u32>,
        pointer_win: Option<u32>,
        last_pointer_pos: (f64, f64),
        modifiers: ModifierTracker,
    }

    impl CompositorState {
        fn new(shared: Arc<Mutex<SharedState>>) -> Self {
            Self {
                start_time: Instant::now(),
                next_win_id: 1,
                next_serial: 1,
                shared,
                surfaces: HashMap::new(),
                buffers: HashMap::new(),
                xdg_surfaces: HashMap::new(),
                win_to_xdg: HashMap::new(),
                toplevel_to_xdg: HashMap::new(),
                popup_to_xdg: HashMap::new(),
                positioners: HashMap::new(),
                pointers: Vec::new(),
                keyboards: Vec::new(),
                focused_win: None,
                pointer_win: None,
                last_pointer_pos: (0.0, 0.0),
                modifiers: ModifierTracker::default(),
            }
        }

        fn now_ms(&self) -> u32 {
            self.start_time.elapsed().as_millis() as u32
        }

        fn next_serial(&mut self) -> u32 {
            let s = self.next_serial;
            self.next_serial = self.next_serial.wrapping_add(1).max(1);
            s
        }

        fn alloc_win_id(&mut self) -> u32 {
            let id = self.next_win_id;
            self.next_win_id = self.next_win_id.wrapping_add(1).max(1);
            id
        }

        fn prune_dead_seat_resources(&mut self) {
            self.pointers.retain(|p| p.is_alive());
            self.keyboards.retain(|k| k.is_alive());
        }

        fn prune_dead_resources(&mut self) {
            self.prune_dead_seat_resources();
            let dead_wins: Vec<u32> = self
                .xdg_surfaces
                .values()
                .filter(|xs| !xs.resource.is_alive())
                .map(|xs| xs.win_id)
                .collect();
            self.xdg_surfaces.retain(|_, xs| xs.resource.is_alive());
            self.surfaces.retain(|_, s| s.resource.is_alive());
            self.buffers.retain(|_, b| b.resource.is_alive());
            self.win_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            self.toplevel_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            self.popup_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            for wid in dead_wins {
                self.remove_window(wid);
            }
        }

        fn remove_window(&mut self, win_id: u32) {
            if let Ok(mut shared) = self.shared.lock() {
                if shared.windows.remove(&win_id).is_some() {
                    tracing::info!("wayland window unmapped: win={win_id}");
                }
            }
            if self.focused_win == Some(win_id) {
                self.focused_win = None;
            }
            if self.pointer_win == Some(win_id) {
                self.pointer_win = None;
            }
        }

        fn commit_surface(&mut self, surf_id: &ObjectId) {
            let now = self.now_ms();
            let Some(surf) = self.surfaces.get_mut(surf_id) else {
                return;
            };
            let attached = surf.pending_buffer.take();
            if let Some(ref pending) = attached {
                surf.current_buffer = pending.clone();
            }
            let callbacks: Vec<WlCallback> = surf.frame_callbacks.drain(..).collect();
            let scale = surf.buffer_scale.max(1) as f32;
            let win_id = surf.win_id;

            for cb in callbacks {
                cb.done(now);
            }

            let Some(win_id) = win_id else {
                return;
            };
            let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                return;
            };

            // Send initial configure on the first commit before a buffer is attached.
            let need_initial_configure = match self.xdg_surfaces.get(&xdg_id) {
                Some(xs) => match &xs.role {
                    XdgRole::Toplevel {
                        initial_configured, ..
                    } => !*initial_configured,
                    XdgRole::Popup {
                        initial_configured, ..
                    } => !*initial_configured,
                    XdgRole::None => false,
                },
                None => false,
            };
            if need_initial_configure {
                let serial = self.next_serial();
                if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                    match &mut xs.role {
                        XdgRole::Toplevel {
                            resource,
                            initial_configured,
                            ..
                        } => {
                            *initial_configured = true;
                            let states: Vec<u8> =
                                (ToplevelState::Activated as u32).to_ne_bytes().to_vec();
                            resource.configure(0, 0, states);
                            xs.resource.configure(serial);
                        }
                        XdgRole::Popup {
                            resource,
                            rel_x,
                            rel_y,
                            initial_configured,
                            last_w,
                            last_h,
                            ..
                        } => {
                            *initial_configured = true;
                            resource.configure(
                                *rel_x,
                                *rel_y,
                                (*last_w).max(1) as i32,
                                (*last_h).max(1) as i32,
                            );
                            xs.resource.configure(serial);
                        }
                        XdgRole::None => {}
                    }
                }
            }

            let buf = match attached {
                // Commit without a new wl_surface.attach: do not re-read or re-release
                // a buffer that was already copied and released on an earlier commit.
                None => return,
                // Client explicitly attached a null buffer -> unmapped.
                Some(None) => {
                    self.remove_window(win_id);
                    return;
                }
                Some(Some(buf)) => buf,
            };

            let Some(buf_data) = self.buffers.get(&buf.id()).cloned() else {
                buf.release();
                return;
            };

            let rgba = match copy_shm_buffer_to_rgba(&buf_data) {
                Some(px) => px,
                None => {
                    buf.release();
                    return;
                }
            };
            // Release immediately because we copied the pixels into our snapshot.
            buf.release();

            let w = buf_data.width.min(u16::MAX as u32) as u16;
            let h = buf_data.height.min(u16::MAX as u32) as u16;
            if w == 0 || h == 0 {
                self.remove_window(win_id);
                return;
            }

            let meta = {
                let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) else {
                    return;
                };
                match &mut xs.role {
                    XdgRole::Toplevel {
                        title,
                        app_id,
                        last_w,
                        last_h,
                        ..
                    } => {
                        *last_w = w;
                        *last_h = h;
                        WindowMeta {
                            win_id,
                            kind: WindowKind::Toplevel,
                            parent_id: None,
                            rel_x: 0,
                            rel_y: 0,
                            w,
                            h,
                            scale,
                            title: if title.is_empty() {
                                if app_id.is_empty() {
                                    format!("Wayland Window {win_id}")
                                } else {
                                    app_id.clone()
                                }
                            } else {
                                title.clone()
                            },
                            app_id: if app_id.is_empty() {
                                "wayland".into()
                            } else {
                                app_id.clone()
                            },
                            accept_focus: true,
                            input_region: None,
                        }
                    }
                    XdgRole::Popup {
                        parent_win_id,
                        rel_x,
                        rel_y,
                        last_w,
                        last_h,
                        ..
                    } => {
                        *last_w = w;
                        *last_h = h;
                        WindowMeta {
                            win_id,
                            kind: WindowKind::Popup,
                            parent_id: *parent_win_id,
                            rel_x: *rel_x,
                            rel_y: *rel_y,
                            w,
                            h,
                            scale,
                            title: String::new(),
                            app_id: "wayland-popup".into(),
                            accept_focus: false,
                            input_region: None,
                        }
                    }
                    XdgRole::None => return,
                }
            };

            let rgba = Arc::new(rgba);
            let mut is_new_toplevel = false;
            if let Ok(mut shared) = self.shared.lock() {
                if let Some(existing) = shared.windows.get_mut(&win_id) {
                    let meta_changed = existing.meta.w != meta.w
                        || existing.meta.h != meta.h
                        || existing.meta.title != meta.title
                        || existing.meta.rel_x != meta.rel_x
                        || existing.meta.rel_y != meta.rel_y;
                    existing.meta = meta;
                    existing.rgba = rgba;
                    existing.frame_seq = existing.frame_seq.wrapping_add(1);
                    if meta_changed {
                        existing.meta_seq = existing.meta_seq.wrapping_add(1);
                    }
                } else {
                    is_new_toplevel = meta.kind == WindowKind::Toplevel;
                    tracing::info!(
                        "wayland window mapped: win={win_id} kind={:?} {}x{} title={:?} app_id={:?}",
                        meta.kind,
                        meta.w,
                        meta.h,
                        meta.title,
                        meta.app_id
                    );
                    shared.windows.insert(
                        win_id,
                        WindowSnapshot {
                            meta,
                            rgba,
                            frame_seq: 1,
                            meta_seq: 1,
                        },
                    );
                }
            }

            if is_new_toplevel && self.focused_win.is_none() {
                self.set_keyboard_focus(Some(win_id));
            }
        }

        fn surface_for_win(&self, win_id: u32) -> Option<WlSurface> {
            let xdg_id = self.win_to_xdg.get(&win_id)?;
            let xs = self.xdg_surfaces.get(xdg_id)?;
            self.surfaces.get(&xs.surface_id).map(|s| s.resource.clone())
        }

        fn set_keyboard_focus(&mut self, target: Option<u32>) {
            if self.focused_win == target {
                return;
            }
            self.prune_dead_seat_resources();
            let old = self.focused_win.take();
            if let Some(old_id) = old {
                if let Some(old_surf) = self.surface_for_win(old_id) {
                    let serial = self.next_serial();
                    for kb in &self.keyboards {
                        if kb.client() == old_surf.client() {
                            kb.leave(serial, &old_surf);
                        }
                    }
                }
            }
            if let Some(new_id) = target {
                if let Some(new_surf) = self.surface_for_win(new_id) {
                    let serial = self.next_serial();
                    for kb in &self.keyboards {
                        if kb.client() == new_surf.client() {
                            kb.enter(serial, &new_surf, Vec::new());
                            kb.modifiers(
                                serial,
                                self.modifiers.depressed(),
                                0,
                                self.modifiers.locked(),
                                0,
                            );
                        }
                    }
                    self.focused_win = Some(new_id);
                }
            }
        }

        fn ensure_pointer_enter(&mut self, win_id: u32, x: f64, y: f64) {
            self.prune_dead_seat_resources();
            if self.pointer_win == Some(win_id) {
                return;
            }
            if let Some(old_id) = self.pointer_win.take() {
                if let Some(old_surf) = self.surface_for_win(old_id) {
                    let serial = self.next_serial();
                    for p in &self.pointers {
                        if p.client() == old_surf.client() {
                            p.leave(serial, &old_surf);
                            if p.version() >= 5 {
                                p.frame();
                            }
                        }
                    }
                }
            }
            if let Some(new_surf) = self.surface_for_win(win_id) {
                let serial = self.next_serial();
                for p in &self.pointers {
                    if p.client() == new_surf.client() {
                        p.enter(serial, &new_surf, x, y);
                        if p.version() >= 5 {
                            p.frame();
                        }
                    }
                }
                self.pointer_win = Some(win_id);
            }
        }

        fn handle_c2s(&mut self, msg: C2S) {
            match msg {
                C2S::PointerMove { win_id, x, y } => {
                    let (fx, fy) = (x as f64, y as f64);
                    self.last_pointer_pos = (fx, fy);
                    self.ensure_pointer_enter(win_id, fx, fy);
                    let time = self.now_ms();
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                p.motion(time, fx, fy);
                                if p.version() >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::PointerButton {
                    win_id,
                    button,
                    pressed,
                } => {
                    let linux_btn = match button {
                        1 => 0x110u32, // BTN_LEFT
                        2 => 0x111u32, // BTN_RIGHT
                        3 => 0x112u32, // BTN_MIDDLE
                        other => other,
                    };
                    let (fx, fy) = self.last_pointer_pos;
                    self.ensure_pointer_enter(win_id, fx, fy);
                    if pressed {
                        self.set_keyboard_focus(Some(win_id));
                    }
                    let serial = self.next_serial();
                    let time = self.now_ms();
                    let state = if pressed {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                p.button(serial, time, linux_btn, state);
                                if p.version() >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::PointerScroll { win_id, dx, dy } => {
                    let (fx, fy) = self.last_pointer_pos;
                    self.ensure_pointer_enter(win_id, fx, fy);
                    let time = self.now_ms();
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                if dy.abs() > 0.01 {
                                    // Wayland VerticalScroll positive = down; Seam dy > 0 = wheel up.
                                    p.axis(time, Axis::VerticalScroll, (-dy as f64) * 15.0);
                                }
                                if dx.abs() > 0.01 {
                                    p.axis(time, Axis::HorizontalScroll, (dx as f64) * 15.0);
                                }
                                if p.version() >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::KeyEvent {
                    keycode,
                    pressed,
                    modifiers,
                } => {
                    if keycode == 0 {
                        return;
                    }
                    // Always track modifier presses/releases even when no window is focused
                    // (e.g. releasing Ctrl after Ctrl+D closes the last terminal).
                    let mod_changed = self.modifiers.update(keycode, pressed, modifiers);
                    let Some(focus_win) = self.focused_win else {
                        return;
                    };
                    let Some(surf) = self.surface_for_win(focus_win) else {
                        return;
                    };
                    let serial = self.next_serial();
                    let time = self.now_ms();
                    let state = if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let mserial = if mod_changed {
                        Some(self.next_serial())
                    } else {
                        None
                    };
                    let mods_depressed = self.modifiers.depressed();
                    let mods_locked = self.modifiers.locked();
                    for kb in &self.keyboards {
                        if kb.client() == surf.client() {
                            kb.key(serial, time, keycode, state);
                            if let Some(ms) = mserial {
                                kb.modifiers(ms, mods_depressed, 0, mods_locked, 0);
                            }
                        }
                    }
                }
                C2S::WindowFocus { win_id, focused } => {
                    if focused {
                        self.set_keyboard_focus(Some(win_id));
                    } else if self.focused_win == Some(win_id) {
                        self.set_keyboard_focus(None);
                    }
                }
                C2S::WindowResize { win_id, w, h, .. } => {
                    let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                        return;
                    };
                    let serial = self.next_serial();
                    if let Some(xs) = self.xdg_surfaces.get(&xdg_id) {
                        if let XdgRole::Toplevel { resource, .. } = &xs.role {
                            let states: Vec<u8> =
                                (ToplevelState::Activated as u32).to_ne_bytes().to_vec();
                            resource.configure(w.max(1) as i32, h.max(1) as i32, states);
                            xs.resource.configure(serial);
                        }
                    }
                }
                C2S::WindowClose { win_id } => {
                    let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                        return;
                    };
                    if let Some(xs) = self.xdg_surfaces.get(&xdg_id) {
                        match &xs.role {
                            XdgRole::Toplevel { resource, .. } => resource.close(),
                            XdgRole::Popup { resource, .. } => resource.popup_done(),
                            XdgRole::None => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Converts an XRGB8888 / ARGB8888 (little-endian BGRA) SHM buffer into tightly packed RGBA8888.
    fn copy_shm_buffer_to_rgba(buf: &ShmBufferData) -> Option<Vec<u8>> {
        let w = buf.width as usize;
        let h = buf.height as usize;
        if w == 0 || h == 0 || buf.stride < w.checked_mul(4)? {
            return None;
        }
        let required = buf
            .offset
            .checked_add(buf.stride.checked_mul(h)?)?;
        let pool = buf.pool.inner.as_ref()?.lock().ok()?;
        let src = pool.as_slice();
        if required > src.len() {
            return None;
        }
        let opaque = buf.format == ShmFormat::Xrgb8888;
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let row = &src[buf.offset + y * buf.stride..buf.offset + y * buf.stride + w * 4];
            let dst = &mut out[y * w * 4..(y + 1) * w * 4];
            for (s, d) in row.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[2]; // R
                d[1] = s[1]; // G
                d[2] = s[0]; // B
                d[3] = if opaque { 255 } else { s[3] }; // A
            }
        }
        Some(out)
    }

    /// Minimal standard US evdev XKB keymap sent to Wayland clients on `wl_seat::get_keyboard`.
    const MINIMAL_EVDEV_XKB_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 255;
    <ESC>  = 9;   <AE01> = 10;  <AE02> = 11;  <AE03> = 12;  <AE04> = 13;
    <AE05> = 14;  <AE06> = 15;  <AE07> = 16;  <AE08> = 17;  <AE09> = 18;
    <AE10> = 19;  <AE11> = 20;  <AE12> = 21;  <BKSP> = 22;  <TAB>  = 23;
    <AD01> = 24;  <AD02> = 25;  <AD03> = 26;  <AD04> = 27;  <AD05> = 28;
    <AD06> = 29;  <AD07> = 30;  <AD08> = 31;  <AD09> = 32;  <AD10> = 33;
    <AD11> = 34;  <AD12> = 35;  <RTRN> = 36;  <LCTL> = 37;
    <AC01> = 38;  <AC02> = 39;  <AC03> = 40;  <AC04> = 41;  <AC05> = 42;
    <AC06> = 43;  <AC07> = 44;  <AC08> = 45;  <AC09> = 46;  <AC10> = 47;
    <AC11> = 48;  <TLDE> = 49;  <LFSH> = 50;  <BKSL> = 51;
    <AB01> = 52;  <AB02> = 53;  <AB03> = 54;  <AB04> = 55;  <AB05> = 56;
    <AB06> = 57;  <AB07> = 58;  <AB08> = 59;  <AB09> = 60;  <AB10> = 61;
    <RTSH> = 62;  <LALT> = 64;  <SPCE> = 65;  <CAPS> = 66;
    <RCTL> = 105; <RALT> = 108; <HOME> = 110; <UP>   = 111; <PGUP> = 112;
    <LEFT> = 113; <RGHT> = 114; <END>  = 115; <DOWN> = 116; <PGDN> = 117;
    <DELE> = 119; <LWIN> = 133;
};
xkb_types "(unnamed)" {
    virtual_modifiers NumLock,Alt,LevelThree,Super;
    type "ONE_LEVEL" { modifiers= none; level_name[Level1]= "Any"; };
    type "TWO_LEVEL" { modifiers= Shift; map[Shift]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Shift"; };
    type "ALPHABETIC" { modifiers= Shift+Lock; map[Shift]= Level2; map[Lock]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Caps"; };
};
xkb_compatibility "(unnamed)" {
    interpret.useModMapMods= AnyLevel;
    interpret Shift_L+AnyOf(all)   { action= SetMods(modifiers=Shift); };
    interpret Shift_R+AnyOf(all)   { action= SetMods(modifiers=Shift); };
    interpret Control_L+AnyOf(all) { action= SetMods(modifiers=Control); };
    interpret Control_R+AnyOf(all) { action= SetMods(modifiers=Control); };
    interpret Alt_L+AnyOf(all)     { action= SetMods(modifiers=Mod1); };
    interpret Alt_R+AnyOf(all)     { action= SetMods(modifiers=Mod1); };
    interpret Super_L+AnyOf(all)   { action= SetMods(modifiers=Mod4); };
    interpret Caps_Lock+AnyOf(all) { action= LockMods(modifiers=Lock); };
    interpret Any+AnyOf(all)       { action= SetMods(modifiers=modMapMods); };
};
xkb_symbols "(unnamed)" {
    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] };       key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };   key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };      key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };       key <TAB>  { [ Tab, ISO_Left_Tab ] };
    key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] }; key <AD05> { [ t, T ] }; key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] }; key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] }; key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] }; key <RTRN> { [ Return ] };
    key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] }; key <AC05> { [ g, G ] }; key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] }; key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] }; key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] }; key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] }; key <AB05> { [ b, B ] }; key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] }; key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] }; key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] };
    key <LFSH> { [ Shift_L ] };   key <RTSH> { [ Shift_R ] };
    key <LCTL> { [ Control_L ] }; key <RCTL> { [ Control_R ] };
    key <LALT> { [ Alt_L ] };     key <RALT> { [ Alt_R ] };
    key <LWIN> { [ Super_L ] };   key <CAPS> { [ Caps_Lock ] };
    key <UP>   { [ Up ] };        key <DOWN> { [ Down ] };
    key <LEFT> { [ Left ] };      key <RGHT> { [ Right ] };
    key <HOME> { [ Home ] };      key <END>  { [ End ] };
    key <PGUP> { [ Prior ] };     key <PGDN> { [ Next ] };
    key <DELE> { [ Delete ] };
    modifier_map Shift   { <LFSH>, <RTSH> };
    modifier_map Lock    { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1    { <LALT>, <RALT> };
    modifier_map Mod4    { <LWIN> };
};
};
"#;

    fn send_keymap(kb: &WlKeyboard) {
        let bytes = MINIMAL_EVDEV_XKB_KEYMAP.as_bytes();
        // Use an anonymous memfd so no predictable path is created in /tmp.
        let raw_fd = unsafe { libc::memfd_create(c"seam-keymap".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            tracing::warn!(
                "memfd_create for keymap failed: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut file = std::fs::File::from(owned);
        if file.write_all(bytes).is_ok() && file.write_all(&[0]).is_ok() {
            let fd: BorrowedFd<'_> = file.as_fd();
            kb.keymap(KeymapFormat::XkbV1, fd, (bytes.len() + 1) as u32);
        }
    }

    // ---- Wayland GlobalDispatch & Dispatch implementations ----

    impl GlobalDispatch<WlCompositor, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlCompositor>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlCompositor, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &WlCompositor,
            request: wl_compositor::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_compositor::Request::CreateSurface { id } => {
                    let surf = data_init.init(id, ());
                    let sid = surf.id();
                    state.surfaces.insert(
                        sid,
                        SurfaceState {
                            resource: surf,
                            pending_buffer: None,
                            current_buffer: None,
                            frame_callbacks: Vec::new(),
                            buffer_scale: 1,
                            win_id: None,
                        },
                    );
                }
                wl_compositor::Request::CreateRegion { id } => {
                    data_init.init(id, ());
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlRegion, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlRegion,
            _request: wl_region::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlSubcompositor, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlSubcompositor>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlSubcompositor, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlSubcompositor,
            request: wl_subcompositor::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_subcompositor::Request::GetSubsurface { id, .. } = request {
                data_init.init(id, ());
            }
        }
    }

    impl Dispatch<WlSubsurface, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlSubsurface,
            _request: wl_subsurface::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlDataDeviceManager, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlDataDeviceManager>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlDataDeviceManager, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlDataDeviceManager,
            request: wl_data_device_manager::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_data_device_manager::Request::CreateDataSource { id } => {
                    data_init.init(id, ());
                }
                wl_data_device_manager::Request::GetDataDevice { id, .. } => {
                    data_init.init(id, ());
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlDataDevice, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlDataDevice,
            _request: wl_data_device::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlDataSource, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlDataSource,
            _request: wl_data_source::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlDataOffer, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlDataOffer,
            _request: wl_data_offer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlCallback, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlCallback,
            _request: wl_callback::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlSurface, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlSurface,
            request: wl_surface::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let sid = resource.id();
            match request {
                wl_surface::Request::Attach { buffer, .. } => {
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.pending_buffer = Some(buffer);
                    }
                }
                wl_surface::Request::Frame { callback } => {
                    let cb = data_init.init(callback, ());
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.frame_callbacks.push(cb);
                    }
                }
                wl_surface::Request::SetBufferScale { scale } => {
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.buffer_scale = scale.max(1);
                    }
                }
                wl_surface::Request::Commit => {
                    state.commit_surface(&sid);
                }
                wl_surface::Request::Destroy => {
                    if let Some(s) = state.surfaces.remove(&sid) {
                        if let Some(wid) = s.win_id {
                            state.remove_window(wid);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    impl GlobalDispatch<WlShm, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlShm>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let shm = data_init.init(resource, ());
            shm.format(ShmFormat::Argb8888);
            shm.format(ShmFormat::Xrgb8888);
        }
    }

    impl Dispatch<WlShm, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            resource: &WlShm,
            request: wl_shm::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_shm::Request::CreatePool { id, fd, size } = request {
                if size <= 0 {
                    resource.post_error(wl_shm::Error::InvalidStride, "shm pool size must be positive");
                    data_init.init(id, ShmPoolData { inner: None });
                    return;
                }
                match ShmPoolInner::new(fd, size as usize) {
                    Ok(inner) => {
                        data_init.init(
                            id,
                            ShmPoolData {
                                inner: Some(Arc::new(Mutex::new(inner))),
                            },
                        );
                    }
                    Err(e) => {
                        tracing::warn!("wl_shm::create_pool failed: {e}");
                        resource.post_error(wl_shm::Error::InvalidFd, e);
                        data_init.init(id, ShmPoolData { inner: None });
                    }
                }
            }
        }
    }

    impl Dispatch<WlShmPool, ShmPoolData> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlShmPool,
            request: wl_shm_pool::Request,
            data: &ShmPoolData,
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_shm_pool::Request::CreateBuffer {
                    id,
                    offset,
                    width,
                    height,
                    stride,
                    format,
                } => {
                    let buf = data_init.init(id, ());
                    let fmt = match format {
                        WEnum::Value(f @ (ShmFormat::Argb8888 | ShmFormat::Xrgb8888)) => f,
                        _ => {
                            resource.post_error(
                                wl_shm::Error::InvalidFormat,
                                "only ARGB8888 and XRGB8888 are supported",
                            );
                            return;
                        }
                    };
                    if offset >= 0 && width > 0 && height > 0 && stride > 0 {
                        state.buffers.insert(
                            buf.id(),
                            ShmBufferData {
                                resource: buf,
                                pool: data.clone(),
                                offset: offset as usize,
                                width: width as u32,
                                height: height as u32,
                                stride: stride as usize,
                                format: fmt,
                            },
                        );
                    } else {
                        resource.post_error(
                            wl_shm::Error::InvalidStride,
                            "invalid buffer dimensions or offset",
                        );
                    }
                }
                wl_shm_pool::Request::Resize { size } => {
                    if size > 0 {
                        if let Some(pool) = data.inner.as_ref() {
                            if let Ok(mut inner) = pool.lock() {
                                if let Err(e) = inner.resize(size as usize) {
                                    tracing::warn!("{e}");
                                }
                            }
                        }
                    }
                }
                wl_shm_pool::Request::Destroy => {}
                _ => {}
            }
        }
    }

    impl Dispatch<WlBuffer, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlBuffer,
            request: wl_buffer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_buffer::Request::Destroy = request {
                state.buffers.remove(&resource.id());
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WlBuffer,
            _data: &(),
        ) {
            state.buffers.remove(&resource.id());
        }
    }

    impl GlobalDispatch<WlOutput, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlOutput>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let output = data_init.init(resource, ());
            output.geometry(
                0,
                0,
                508,
                286,
                Subpixel::Unknown,
                "seam".into(),
                "seam-virtual".into(),
                Transform::Normal,
            );
            output.mode(wl_output::Mode::Current | wl_output::Mode::Preferred, 1920, 1080, 60_000);
            if output.version() >= 2 {
                output.scale(1);
                output.done();
            }
        }
    }

    impl Dispatch<WlOutput, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlOutput,
            _request: wl_output::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlSeat, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlSeat>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let seat = data_init.init(resource, ());
            seat.capabilities(Capability::Pointer | Capability::Keyboard);
            if seat.version() >= 2 {
                seat.name("seam-seat".into());
            }
        }
    }

    impl Dispatch<WlSeat, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &WlSeat,
            request: wl_seat::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_seat::Request::GetPointer { id } => {
                    let p = data_init.init(id, ());
                    state.pointers.push(p);
                }
                wl_seat::Request::GetKeyboard { id } => {
                    let kb = data_init.init(id, ());
                    send_keymap(&kb);
                    if kb.version() >= 4 {
                        kb.repeat_info(25, 400);
                    }
                    state.keyboards.push(kb);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlPointer, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlPointer,
            _request: wl_pointer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlKeyboard, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlKeyboard,
            _request: wl_keyboard::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<XdgWmBase, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<XdgWmBase>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<XdgWmBase, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &XdgWmBase,
            request: xdg_wm_base::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                xdg_wm_base::Request::CreatePositioner { id } => {
                    let pos = data_init.init(id, ());
                    state.positioners.insert(pos.id(), PositionerData::default());
                }
                xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                    let xs = data_init.init(id, ());
                    let win_id = state.alloc_win_id();
                    let sid = surface.id();
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.win_id = Some(win_id);
                    }
                    let xid = xs.id();
                    state.xdg_surfaces.insert(
                        xid.clone(),
                        XdgSurfaceState {
                            win_id,
                            surface_id: sid,
                            resource: xs,
                            role: XdgRole::None,
                        },
                    );
                    state.win_to_xdg.insert(win_id, xid);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgPositioner, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgPositioner,
            request: xdg_positioner::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let pid = resource.id();
            match request {
                xdg_positioner::Request::SetSize { width, height } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.width = width;
                        p.height = height;
                    }
                }
                xdg_positioner::Request::SetAnchorRect {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.anchor_rect = (x, y, width, height);
                    }
                }
                xdg_positioner::Request::SetAnchor { anchor } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        if let WEnum::Value(a) = anchor {
                            p.anchor = Some(a);
                        }
                    }
                }
                xdg_positioner::Request::SetGravity { gravity } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        if let WEnum::Value(g) = gravity {
                            p.gravity = Some(g);
                        }
                    }
                }
                xdg_positioner::Request::SetOffset { x, y } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.offset = (x, y);
                    }
                }
                xdg_positioner::Request::Destroy => {
                    state.positioners.remove(&pid);
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &XdgPositioner,
            _data: &(),
        ) {
            state.positioners.remove(&resource.id());
        }
    }

    impl Dispatch<XdgSurface, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgSurface,
            request: xdg_surface::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let xid = resource.id();
            match request {
                xdg_surface::Request::GetToplevel { id } => {
                    let tl = data_init.init(id, ());
                    let tid = tl.id();
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        xs.role = XdgRole::Toplevel {
                            resource: tl,
                            title: String::new(),
                            app_id: String::new(),
                            initial_configured: false,
                            last_w: 0,
                            last_h: 0,
                        };
                        state.toplevel_to_xdg.insert(tid, xid);
                    }
                }
                xdg_surface::Request::GetPopup {
                    id,
                    parent,
                    positioner,
                } => {
                    let popup = data_init.init(id, ());
                    let pop_id = popup.id();
                    let parent_win_id = parent
                        .as_ref()
                        .and_then(|p| state.xdg_surfaces.get(&p.id()))
                        .map(|p| p.win_id);
                    let (rx, ry, pw, ph) = state
                        .positioners
                        .get(&positioner.id())
                        .map(PositionerData::compute_geometry)
                        .unwrap_or((0, 0, 200, 150));
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        xs.role = XdgRole::Popup {
                            resource: popup,
                            parent_win_id,
                            rel_x: rx,
                            rel_y: ry,
                            initial_configured: false,
                            last_w: pw.max(1).min(u16::MAX as i32) as u16,
                            last_h: ph.max(1).min(u16::MAX as i32) as u16,
                        };
                        state.popup_to_xdg.insert(pop_id, xid);
                    }
                }
                xdg_surface::Request::Destroy => {
                    if let Some(xs) = state.xdg_surfaces.remove(&xid) {
                        state.win_to_xdg.remove(&xs.win_id);
                        state.remove_window(xs.win_id);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgToplevel, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgToplevel,
            request: xdg_toplevel::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let tid = resource.id();
            let Some(xid) = state.toplevel_to_xdg.get(&tid).cloned() else {
                return;
            };
            match request {
                xdg_toplevel::Request::SetTitle { title } => {
                    let mut win_id = None;
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        win_id = Some(xs.win_id);
                        if let XdgRole::Toplevel { title: t, .. } = &mut xs.role {
                            *t = title.clone();
                        }
                    }
                    if let Some(wid) = win_id {
                        if let Ok(mut shared) = state.shared.lock() {
                            if let Some(snap) = shared.windows.get_mut(&wid) {
                                if snap.meta.title != title {
                                    snap.meta.title = title;
                                    snap.meta_seq = snap.meta_seq.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
                xdg_toplevel::Request::SetAppId { app_id } => {
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        if let XdgRole::Toplevel { app_id: a, .. } = &mut xs.role {
                            *a = app_id;
                        }
                    }
                }
                xdg_toplevel::Request::Destroy => {
                    state.toplevel_to_xdg.remove(&tid);
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        let wid = xs.win_id;
                        xs.role = XdgRole::None;
                        state.remove_window(wid);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgPopup, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgPopup,
            request: xdg_popup::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let xdg_popup::Request::Destroy = request {
                let pid = resource.id();
                if let Some(xid) = state.popup_to_xdg.remove(&pid) {
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        let wid = xs.win_id;
                        xs.role = XdgRole::None;
                        state.remove_window(wid);
                    }
                }
            }
        }
    }

    impl GlobalDispatch<ZxdgDecorationManagerV1, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<ZxdgDecorationManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<ZxdgDecorationManagerV1, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &ZxdgDecorationManagerV1,
            request: zxdg_decoration_manager_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, .. } = request {
                let dec = data_init.init(id, ());
                // Tell clients to use server-side decoration so they don't draw duplicate titlebars.
                dec.configure(DecorationMode::ServerSide);
            }
        }
    }

    impl Dispatch<ZxdgToplevelDecorationV1, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            resource: &ZxdgToplevelDecorationV1,
            request: zxdg_toplevel_decoration_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let zxdg_toplevel_decoration_v1::Request::SetMode { .. }
            | zxdg_toplevel_decoration_v1::Request::UnsetMode = request
            {
                resource.configure(DecorationMode::ServerSide);
            }
        }
    }

    fn ensure_xdg_runtime_dir() -> std::io::Result<String> {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !dir.is_empty() {
                let _ = std::fs::create_dir_all(&dir);
                return Ok(dir);
            }
        }
        let fallback = format!("/tmp/seam-xdg-runtime-{}", unsafe { libc::getuid() });
        std::fs::create_dir_all(&fallback)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700));
        }
        // SAFETY: called during single-threaded startup before spawning compositor.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &fallback);
        }
        Ok(fallback)
    }

    /// Starts the persistent rootless Wayland compositor on `$XDG_RUNTIME_DIR/<socket>`.
    pub fn spawn_wayland_compositor(
        socket: Option<String>,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<(WaylandCompositorHandle, JoinHandle<()>)> {
        let runtime_dir = ensure_xdg_runtime_dir()?;
        let listener = match socket {
            Some(name) if !name.is_empty() => ListeningSocket::bind(&name).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("bind Wayland socket {name:?}: {e}"),
                )
            })?,
            _ => ListeningSocket::bind_auto("seam", 0..32).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("bind auto Wayland socket: {e}"),
                )
            })?,
        };
        let socket_name = listener
            .socket_name()
            .and_then(|s| s.to_str().map(String::from))
            .unwrap_or_else(|| "seam-0".into());

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let (input_tx, input_rx) = mpsc::channel::<C2S>();

        tracing::info!(
            "seam-wayland rootless compositor listening on WAYLAND_DISPLAY={socket_name} (XDG_RUNTIME_DIR={runtime_dir})"
        );

        let shared_w = shared.clone();
        let sock_log = socket_name.clone();
        let join = thread::Builder::new()
            .name("seam-wayland".into())
            .spawn(move || {
                let mut display: Display<CompositorState> = match Display::new() {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::error!("Wayland Display::new failed: {e}");
                        return;
                    }
                };
                let mut dh = display.handle();
                dh.create_global::<CompositorState, WlCompositor, _>(4, ());
                dh.create_global::<CompositorState, WlSubcompositor, _>(1, ());
                dh.create_global::<CompositorState, WlShm, _>(1, ());
                dh.create_global::<CompositorState, WlOutput, _>(3, ());
                dh.create_global::<CompositorState, WlSeat, _>(7, ());
                dh.create_global::<CompositorState, WlDataDeviceManager, _>(3, ());
                dh.create_global::<CompositorState, XdgWmBase, _>(3, ());
                dh.create_global::<CompositorState, ZxdgDecorationManagerV1, _>(1, ());

                let client_disconnected = Arc::new(AtomicBool::new(false));
                let mut state = CompositorState::new(shared_w);
                while !stop.load(Ordering::SeqCst) {
                    // Accept any waiting Wayland clients (non-blocking).
                    while let Ok(Some(stream)) = listener.accept() {
                        let data = Arc::new(SeamClientData {
                            disconnected: client_disconnected.clone(),
                        });
                        if let Err(e) = dh.insert_client(stream, data) {
                            tracing::warn!("insert Wayland client failed: {e}");
                        }
                    }
                    // Drain C2S input from active WebRTC session.
                    while let Ok(msg) = input_rx.try_recv() {
                        state.handle_c2s(msg);
                    }
                    // Dispatch client requests & flush outgoing events.
                    if let Err(e) = display.dispatch_clients(&mut state) {
                        tracing::warn!("Wayland dispatch_clients error: {e}");
                    }
                    if client_disconnected.swap(false, Ordering::AcqRel) {
                        state.prune_dead_resources();
                    }
                    let _ = display.flush_clients();
                    thread::sleep(Duration::from_millis(4));
                }
                tracing::info!("seam-wayland compositor stopped ({sock_log})");
            })?;

        Ok((
            WaylandCompositorHandle {
                socket_name,
                shared,
                input_tx,
            },
            join,
        ))
    }

    /// Per-WebRTC-session `WindowSource` adapter backed by the persistent `WaylandCompositorHandle`.
    pub struct WaylandWindowSource {
        handle: WaylandCompositorHandle,
        atlas: SlackShelfAtlas,
        rgba: Vec<u8>,
        tracked: HashMap<u32, (u64, u64)>, // win_id -> (frame_seq, meta_seq)
        initial_events: Vec<S2C>,
        dirty: bool,
    }

    impl WaylandWindowSource {
        pub fn attach(
            handle: WaylandCompositorHandle,
            atlas_w: u16,
            atlas_h: u16,
        ) -> Result<Self, String> {
            let mut src = Self {
                handle,
                atlas: SlackShelfAtlas::new(atlas_w, atlas_h, Duration::from_secs(5)),
                rgba: vec![0u8; atlas_w as usize * atlas_h as usize * 4],
                tracked: HashMap::new(),
                initial_events: Vec::new(),
                dirty: true,
            };
            let (evs, _) = src.sync_from_compositor();
            src.initial_events = evs;
            Ok(src)
        }

        fn blit_to_atlas(&mut self, slot: seam_proto::AtlasSlot, src_rgba: &[u8]) {
            let (aw, ah) = self.atlas.dimensions();
            let aw = aw as usize;
            let ah = ah as usize;
            let sx = slot.x as usize;
            let sy = slot.y as usize;
            let sw = slot.w as usize;
            let sh = slot.h as usize;
            if sw == 0 || sh == 0 || src_rgba.len() < sw * sh * 4 {
                return;
            }
            let copy_w = sw.min(aw.saturating_sub(sx));
            let copy_h = sh.min(ah.saturating_sub(sy));
            for y in 0..copy_h {
                let s_off = y * sw * 4;
                let d_off = ((sy + y) * aw + sx) * 4;
                self.rgba[d_off..d_off + copy_w * 4]
                    .copy_from_slice(&src_rgba[s_off..s_off + copy_w * 4]);
            }
        }

        fn sync_from_compositor(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            let now = Instant::now();
            let snapshots: Vec<WindowSnapshot> = self
                .handle
                .shared
                .lock()
                .map(|g| g.windows.values().cloned().collect())
                .unwrap_or_default();

            let mut events = Vec::new();
            let mut seen = HashSet::with_capacity(snapshots.len());
            let mut layout_changed = false;
            let mut updated_pixels: Vec<u32> = Vec::new();

            for snap in &snapshots {
                let wid = snap.meta.win_id;
                seen.insert(wid);
                match self.tracked.get(&wid).copied() {
                    None => {
                        match self.atlas.upsert_window(wid, snap.meta.w, snap.meta.h, now) {
                            Ok(_epoch_bumped) => {
                                self.tracked.insert(wid, (snap.frame_seq, snap.meta_seq));
                                events.push(S2C::WindowCreate(snap.meta.clone()));
                                updated_pixels.push(wid);
                                layout_changed = true;
                                self.dirty = true;
                            }
                            Err(e) => {
                                tracing::warn!("wayland atlas upsert win={wid} failed: {e}");
                            }
                        }
                    }
                    Some((last_fseq, last_mseq)) => {
                        if snap.frame_seq != last_fseq || snap.meta_seq != last_mseq {
                            match self.atlas.upsert_window(wid, snap.meta.w, snap.meta.h, now) {
                                Ok(epoch_bumped) => {
                                    if epoch_bumped {
                                        layout_changed = true;
                                    }
                                    updated_pixels.push(wid);
                                    self.dirty = true;
                                    if snap.meta_seq != last_mseq {
                                        events.push(S2C::WindowUpdate(WindowMetaPatch {
                                            win_id: wid,
                                            rel_x: Some(snap.meta.rel_x),
                                            rel_y: Some(snap.meta.rel_y),
                                            w: Some(snap.meta.w),
                                            h: Some(snap.meta.h),
                                            title: Some(snap.meta.title.clone()),
                                        }));
                                    }
                                    self.tracked.insert(wid, (snap.frame_seq, snap.meta_seq));
                                }
                                Err(e) => {
                                    tracing::warn!("wayland atlas update win={wid} failed: {e}");
                                }
                            }
                        }
                    }
                }
            }

            let removed: Vec<u32> = self
                .tracked
                .keys()
                .copied()
                .filter(|wid| !seen.contains(wid))
                .collect();
            for wid in removed {
                self.tracked.remove(&wid);
                self.atlas.hide_window(wid, now);
                events.push(S2C::WindowDestroy { win_id: wid });
                layout_changed = true;
                self.dirty = true;
            }

            let atlas_snap = self.atlas.snapshot();
            // If layout changed (e.g. repack), re-blit all windows so the atlas matches the new slots.
            if layout_changed {
                self.rgba.fill(0);
                for slot in &atlas_snap.slots {
                    if let Some(ws) = snapshots.iter().find(|s| s.meta.win_id == slot.win_id) {
                        self.blit_to_atlas(*slot, &ws.rgba);
                    }
                }
                let (aw, ah) = self.atlas.dimensions();
                events.push(S2C::AtlasLayout {
                    epoch: atlas_snap.epoch,
                    atlas_w: aw,
                    atlas_h: ah,
                    slots: atlas_snap.slots.clone(),
                });
            } else if !updated_pixels.is_empty() {
                for wid in updated_pixels {
                    if let (Some(slot), Some(ws)) = (
                        atlas_snap.slots.iter().find(|s| s.win_id == wid),
                        snapshots.iter().find(|s| s.meta.win_id == wid),
                    ) {
                        self.blit_to_atlas(*slot, &ws.rgba);
                    }
                }
            }
            (events, atlas_snap)
        }
    }

    impl WindowSource for WaylandWindowSource {
        fn initial_messages(&self) -> Vec<S2C> {
            self.initial_events.clone()
        }

        fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            self.sync_from_compositor()
        }

        fn atlas_rgba(&self) -> &[u8] {
            &self.rgba
        }

        fn atlas_dims(&self) -> (usize, usize) {
            let (w, h) = self.atlas.dimensions();
            (w as usize, h as usize)
        }

        fn handle_input(&mut self, msg: C2S) -> Vec<S2C> {
            let _ = self.handle.input_tx.send(msg);
            Vec::new()
        }

        fn take_dirty(&mut self) -> bool {
            let d = self.dirty;
            self.dirty = false;
            d
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn xdg_positioner_computes_popup_geometry() {
            let pos = PositionerData {
                width: 180,
                height: 240,
                anchor_rect: (100, 50, 40, 20),
                anchor: Some(Anchor::BottomLeft),
                gravity: Some(Gravity::BottomRight),
                offset: (4, 2),
            };
            assert_eq!(pos.compute_geometry(), (104, 72, 180, 240));
        }

        #[test]
        fn modifier_tracker_derives_xkb_masks_from_evdev_keycodes() {
            let mut m = ModifierTracker::default();
            assert_eq!((m.depressed(), m.locked()), (0, 0));

            // Left Shift + Right Shift simultaneously: releasing only Left Shift keeps Shift active.
            assert!(m.update(42, true, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(!m.update(54, true, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(!m.update(42, false, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(m.update(54, false, 0));
            assert_eq!(m.depressed(), 0);

            // Ctrl + Alt + Super
            assert!(m.update(29, true, 0));
            assert!(m.update(56, true, 0));
            assert!(m.update(125, true, 0));
            assert_eq!(m.depressed(), (1 << 2) | (1 << 3) | (1 << 6));
            assert!(m.update(29, false, 0));
            assert!(m.update(56, false, 0));
            assert!(m.update(125, false, 0));
            assert_eq!(m.depressed(), 0);

            // CapsLock toggles on press only (release does not untoggle).
            assert!(m.update(58, true, 0));
            assert_eq!(m.locked(), 1 << 1);
            assert!(!m.update(58, false, 0));
            assert_eq!(m.locked(), 1 << 1);
            assert!(m.update(58, true, 0));
            assert_eq!(m.locked(), 0);
        }
    }
}

pub use imp::{spawn_wayland_compositor, WaylandCompositorHandle, WaylandWindowSource};
