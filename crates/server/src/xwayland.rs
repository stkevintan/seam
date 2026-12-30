//! Rootless XWayland bridge for `--mode wayland --xwayland` (Linux only).
//!
//! Spawns `Xwayland -rootless` connected directly to Seam's in-process Wayland
//! compositor via `WAYLAND_SOCKET`, runs a minimal `x11rb` X11 Window Manager
//! over `-wm <fd>` (with `CompositeRedirectSubwindows`), and pairs each X11
//! window (`WL_SURFACE_ID`) with its `wl_surface` so legacy X11 apps (e.g.
//! WeChat, xterm, Electron/X11) share the exact same Wayland Atlas + WebRTC
//! pipeline as native Wayland apps.

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    pub enum XWaylandEvent {}
    pub enum XWaylandCmd {}
    pub struct XWaylandBridge;

    pub fn spawn_xwayland_bridge(
        _wayland_socket_name: String,
        _stop: Arc<AtomicBool>,
    ) -> std::io::Result<XWaylandBridge> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "XWayland bridge is only supported on Linux",
        ))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::protocol::composite::{self, Redirect};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
        ConfigureWindowAux, ConnectionExt as XprotoExt, EventMask, InputFocus, PropMode,
        StackMode, Window, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::{DefaultStream, RustConnection};

    /// Events sent from the XWayland X11 WM thread to the Wayland compositor thread.
    #[derive(Debug, Clone)]
    pub enum XWaylandEvent {
        WindowMapped {
            xid: u32,
            override_redirect: bool,
            parent_xid: Option<u32>,
            x: i32,
            y: i32,
            w: u16,
            h: u16,
            title: String,
            app_id: String,
            is_popup: bool,
        },
        PairSurface {
            xid: u32,
            surface_protocol_id: u32,
        },
        WindowGeometry {
            xid: u32,
            x: i32,
            y: i32,
            w: u16,
            h: u16,
        },
        WindowTitle {
            xid: u32,
            title: String,
        },
        WindowUnmapped {
            xid: u32,
        },
        /// Xwayland process exited or its `-wm` connection closed; clear all XWayland windows.
        Disconnected,
    }

    /// Commands sent from the Wayland compositor thread to the XWayland X11 WM thread.
    #[derive(Debug, Clone)]
    pub enum XWaylandCmd {
        Resize { xid: u32, w: u16, h: u16 },
        Focus { xid: u32 },
        Close { xid: u32 },
        ForceClose { xid: u32 },
    }

    pub struct XWaylandBridge {
        pub wl_client_stream: Option<UnixStream>,
        pub event_rx: mpsc::Receiver<XWaylandEvent>,
        pub cmd_tx: mpsc::Sender<XWaylandCmd>,
        pub display_name: Arc<Mutex<Option<String>>>,
        local_stop: Arc<AtomicBool>,
        wm_join: Option<JoinHandle<()>>,
    }

    impl Drop for XWaylandBridge {
        fn drop(&mut self) {
            self.local_stop.store(true, Ordering::SeqCst);
            if let Some(j) = self.wm_join.take() {
                let _ = j.join();
            }
        }
    }

    fn socketpair_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn parse_display_fd_output(raw: &[u8]) -> Option<String> {
        let s = std::str::from_utf8(raw).ok()?.trim();
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(format!(":{s}"))
    }

    fn read_display_fd(
        read_fd: OwnedFd,
        timeout: Duration,
        stop: &AtomicBool,
        local_stop: &AtomicBool,
    ) -> std::io::Result<String> {
        let raw_fd = read_fd.as_raw_fd();
        let mut file = std::fs::File::from(read_fd);
        let mut buf = Vec::with_capacity(16);
        let mut tmp = [0u8; 32];
        let deadline = Instant::now() + timeout;
        while !stop.load(Ordering::SeqCst) && !local_stop.load(Ordering::SeqCst) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for Xwayland -displayfd",
                ));
            }
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(200) as i32) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                continue;
            }
            match file.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.contains(&b'\n') {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        parse_display_fd_output(&buf).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unexpected Xwayland -displayfd output: {:?}",
                    String::from_utf8_lossy(&buf)
                ),
            )
        })
    }

    struct WmAtoms {
        wl_surface_id: Atom,
        wm_protocols: Atom,
        wm_delete_window: Atom,
        net_wm_name: Atom,
        utf8_string: Atom,
        net_wm_window_type: Atom,
        net_wm_window_type_popup_menu: Atom,
        net_wm_window_type_dropdown_menu: Atom,
        net_wm_window_type_tooltip: Atom,
        net_wm_window_type_menu: Atom,
        net_wm_window_type_combo: Atom,
        net_supporting_wm_check: Atom,
        net_supported: Atom,
        net_active_window: Atom,
        net_wm_pid: Atom,
    }

    impl WmAtoms {
        fn intern(conn: &RustConnection) -> Result<Self, String> {
            let get = |name: &[u8]| -> Result<Atom, String> {
                conn.intern_atom(false, name)
                    .map_err(|e| format!("intern_atom send: {e}"))?
                    .reply()
                    .map_err(|e| format!("intern_atom reply: {e}"))
                    .map(|r| r.atom)
            };
            Ok(Self {
                wl_surface_id: get(b"WL_SURFACE_ID")?,
                wm_protocols: get(b"WM_PROTOCOLS")?,
                wm_delete_window: get(b"WM_DELETE_WINDOW")?,
                net_wm_name: get(b"_NET_WM_NAME")?,
                utf8_string: get(b"UTF8_STRING")?,
                net_wm_window_type: get(b"_NET_WM_WINDOW_TYPE")?,
                net_wm_window_type_popup_menu: get(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
                net_wm_window_type_dropdown_menu: get(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
                net_wm_window_type_tooltip: get(b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
                net_wm_window_type_menu: get(b"_NET_WM_WINDOW_TYPE_MENU")?,
                net_wm_window_type_combo: get(b"_NET_WM_WINDOW_TYPE_COMBO")?,
                net_supporting_wm_check: get(b"_NET_SUPPORTING_WM_CHECK")?,
                net_supported: get(b"_NET_SUPPORTED")?,
                net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
                net_wm_pid: get(b"_NET_WM_PID")?,
            })
        }

        fn is_popup_type(&self, ty: Atom) -> bool {
            ty == self.net_wm_window_type_popup_menu
                || ty == self.net_wm_window_type_dropdown_menu
                || ty == self.net_wm_window_type_tooltip
                || ty == self.net_wm_window_type_menu
                || ty == self.net_wm_window_type_combo
        }
    }

    fn read_window_title(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> String {
        if let Ok(cookie) = conn.get_property(false, win, atoms.net_wm_name, atoms.utf8_string, 0, 1024) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).into_owned();
                }
            }
        }
        if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).into_owned();
                }
            }
        }
        String::new()
    }

    fn read_window_app_id(conn: &RustConnection, win: Window) -> String {
        if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256) {
            if let Ok(reply) = cookie.reply() {
                let parts: Vec<&[u8]> = reply
                    .value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(last) = parts.last() {
                    return String::from_utf8_lossy(last).into_owned();
                }
            }
        }
        String::new()
    }

    fn read_transient_for(conn: &RustConnection, win: Window) -> Option<u32> {
        let reply = conn
            .get_property(false, win, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let mut iter = reply.value32()?;
        let p = iter.next()?;
        if p != 0 { Some(p) } else { None }
    }

    fn read_is_popup_type(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> bool {
        let Some(reply) = conn
            .get_property(false, win, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 8)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        reply
            .value32()
            .map(|mut it| it.any(|a| atoms.is_popup_type(a)))
            .unwrap_or(false)
    }

    fn force_close_xwayland_window(conn: &RustConnection, atoms: &WmAtoms, win: Window) {
        let pid = conn
            .get_property(false, win, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()));
        if let Some(pid) = pid {
            if pid > 1 && pid <= i32::MAX as u32 && pid != std::process::id() {
                tracing::info!("XWayland ForceClose xid=0x{win:x} -> SIGTERM pid={pid}");
                unsafe {
                    if libc::kill(pid as libc::pid_t, libc::SIGTERM) == 0 {
                        return;
                    }
                }
            }
        }
        tracing::info!("XWayland ForceClose xid=0x{win:x} -> X11 kill_client");
        let _ = conn.kill_client(win);
        let _ = conn.flush();
    }

    fn send_wm_delete_or_kill(conn: &RustConnection, atoms: &WmAtoms, win: Window) {
        let supports_delete = conn
            .get_property(false, win, atoms.wm_protocols, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|mut it| it.any(|a| a == atoms.wm_delete_window)))
            .unwrap_or(false);
        if supports_delete {
            let ev = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: win,
                type_: atoms.wm_protocols,
                data: ClientMessageData::from([atoms.wm_delete_window, 0, 0, 0, 0]),
            };
            let _ = conn.send_event(false, win, EventMask::NO_EVENT, ev);
        } else {
            let _ = conn.kill_client(win);
        }
        let _ = conn.flush();
    }

    fn run_xwayland_wm_thread(
        mut child: Child,
        disp_r: OwnedFd,
        wm_comp: OwnedFd,
        wayland_socket_name: String,
        display_slot: Arc<Mutex<Option<String>>>,
        event_tx: mpsc::Sender<XWaylandEvent>,
        cmd_rx: mpsc::Receiver<XWaylandCmd>,
        stop: Arc<AtomicBool>,
        local_stop: Arc<AtomicBool>,
    ) {
        let display_name = match read_display_fd(disp_r, Duration::from_secs(15), &stop, &local_stop)
        {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("Xwayland startup failed: {e}");
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };
        tracing::info!(
            "seam-xwayland listening on DISPLAY={display_name} (rootless, bridged to WAYLAND_DISPLAY={wayland_socket_name})"
        );

        let wm_stream = UnixStream::from(wm_comp);
        let _ = wm_stream.set_nonblocking(false);
        let (stream, _) = match DefaultStream::from_unix_stream(wm_stream) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Xwayland -wm DefaultStream wrap failed: {e}");
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };
        let conn =
            match RustConnection::connect_to_stream_with_auth_info(stream, 0, Vec::new(), Vec::new())
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("Xwayland -wm X11 connection failed: {e}");
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
            };

        let root = conn.setup().roots[0].root;
        let atoms = match WmAtoms::intern(&conn) {
            Ok(a) => a,
            Err(e) => {
                tracing::error!("Xwayland WM intern atoms failed: {e}");
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };

        // Redirect all subwindows for offscreen compositing (required by Xwayland -rootless).
        if let Err(e) = composite::redirect_subwindows(&conn, root, Redirect::MANUAL) {
            tracing::warn!("Xwayland CompositeRedirectSubwindows failed: {e}");
        }
        let _ = conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        );

        // Publish EWMH _NET_SUPPORTING_WM_CHECK so GTK/Qt/Electron apps detect a compliant WM.
        if let Ok(wm_win) = conn.generate_id() {
            let _ = conn.create_window(
                0,
                wm_win,
                root,
                -100,
                -100,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &Default::default(),
            );
            let wm_bytes = wm_win.to_ne_bytes();
            let _ = conn.change_property(
                PropMode::REPLACE,
                root,
                atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &wm_bytes,
            );
            let _ = conn.change_property(
                PropMode::REPLACE,
                wm_win,
                atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &wm_bytes,
            );
            let _ = conn.change_property(
                PropMode::REPLACE,
                wm_win,
                atoms.net_wm_name,
                atoms.utf8_string,
                8,
                "seam-xwayland-wm".len() as u32,
                b"seam-xwayland-wm",
            );
            let supported: [u32; 4] = [
                atoms.net_supporting_wm_check,
                atoms.net_wm_name,
                atoms.net_active_window,
                atoms.net_wm_window_type,
            ];
            let sup_bytes: Vec<u8> = supported.iter().flat_map(|a| a.to_ne_bytes()).collect();
            let _ = conn.change_property(
                PropMode::REPLACE,
                root,
                atoms.net_supported,
                AtomEnum::ATOM,
                32,
                supported.len() as u32,
                &sup_bytes,
            );
        }
        let _ = conn.flush();

        struct DisplaySlotGuard(Arc<Mutex<Option<String>>>);
        impl Drop for DisplaySlotGuard {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.lock() {
                    *g = None;
                }
            }
        }
        if let Ok(mut g) = display_slot.lock() {
            *g = Some(display_name.clone());
        }
        let _display_guard = DisplaySlotGuard(display_slot);

        let mut override_redirects: HashMap<u32, bool> = HashMap::new();

        while !stop.load(Ordering::SeqCst) && !local_stop.load(Ordering::SeqCst) {
            if let Ok(Some(status)) = child.try_wait() {
                tracing::warn!("Xwayland exited ({status})");
                break;
            }

            // Handle commands from Wayland compositor thread.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    XWaylandCmd::Resize { xid, w, h } => {
                        let _ = conn.configure_window(
                            xid,
                            &ConfigureWindowAux::new()
                                .width(w.max(1) as u32)
                                .height(h.max(1) as u32),
                        );
                        let _ = conn.flush();
                    }
                    XWaylandCmd::Focus { xid } => {
                        let _ = conn.set_input_focus(
                            InputFocus::POINTER_ROOT,
                            xid,
                            x11rb::CURRENT_TIME,
                        );
                        let _ = conn.configure_window(
                            xid,
                            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                        );
                        let xid_bytes = xid.to_ne_bytes();
                        let _ = conn.change_property(
                            PropMode::REPLACE,
                            root,
                            atoms.net_active_window,
                            AtomEnum::WINDOW,
                            32,
                            1,
                            &xid_bytes,
                        );
                        let _ = conn.flush();
                    }
                    XWaylandCmd::Close { xid } => {
                        send_wm_delete_or_kill(&conn, &atoms, xid);
                    }
                    XWaylandCmd::ForceClose { xid } => {
                        force_close_xwayland_window(&conn, &atoms, xid);
                    }
                }
            }

            // Drain all pending X11 events without blocking.
            loop {
                match conn.poll_for_event() {
                    Ok(Some(ev)) => match ev {
                        Event::CreateNotify(e) => {
                            override_redirects.insert(e.window, e.override_redirect);
                        }
                        Event::MapRequest(e) => {
                            let _ = conn.change_window_attributes(
                                e.window,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            );
                            let _ = conn.map_window(e.window);
                            let _ = conn.flush();
                        }
                        Event::ConfigureRequest(e) => {
                            let mut aux = ConfigureWindowAux::new().border_width(0);
                            if (u16::from(e.value_mask) & 0x01) != 0 {
                                aux = aux.x(e.x as i32);
                            }
                            if (u16::from(e.value_mask) & 0x02) != 0 {
                                aux = aux.y(e.y as i32);
                            }
                            if (u16::from(e.value_mask) & 0x04) != 0 {
                                aux = aux.width(e.width.max(1) as u32);
                            }
                            if (u16::from(e.value_mask) & 0x08) != 0 {
                                aux = aux.height(e.height.max(1) as u32);
                            }
                            let _ = conn.configure_window(e.window, &aux);
                            let _ = conn.flush();
                        }
                        Event::MapNotify(e) => {
                            let or = e.override_redirect
                                || override_redirects.get(&e.window).copied().unwrap_or(false);
                            let geom = conn
                                .get_geometry(e.window)
                                .ok()
                                .and_then(|c| c.reply().ok());
                            let (x, y, w, h) = geom
                                .map(|g| (g.x as i32, g.y as i32, g.width.max(1), g.height.max(1)))
                                .unwrap_or((0, 0, 1, 1));
                            let title = read_window_title(&conn, &atoms, e.window);
                            let app_id = read_window_app_id(&conn, e.window);
                            let parent_xid = read_transient_for(&conn, e.window);
                            let is_popup = or || read_is_popup_type(&conn, &atoms, e.window);
                            let _ = event_tx.send(XWaylandEvent::WindowMapped {
                                xid: e.window,
                                override_redirect: or,
                                parent_xid,
                                x,
                                y,
                                w,
                                h,
                                title,
                                app_id,
                                is_popup,
                            });
                        }
                        Event::ClientMessage(e) => {
                            if e.type_ == atoms.wl_surface_id && e.format == 32 {
                                let surface_protocol_id = e.data.as_data32()[0];
                                if surface_protocol_id != 0 {
                                    let _ = event_tx.send(XWaylandEvent::PairSurface {
                                        xid: e.window,
                                        surface_protocol_id,
                                    });
                                }
                            }
                        }
                        Event::ConfigureNotify(e) => {
                            let _ = event_tx.send(XWaylandEvent::WindowGeometry {
                                xid: e.window,
                                x: e.x as i32,
                                y: e.y as i32,
                                w: e.width.max(1),
                                h: e.height.max(1),
                            });
                        }
                        Event::PropertyNotify(e) => {
                            if e.atom == atoms.net_wm_name || e.atom == Atom::from(AtomEnum::WM_NAME)
                            {
                                let title = read_window_title(&conn, &atoms, e.window);
                                let _ = event_tx.send(XWaylandEvent::WindowTitle {
                                    xid: e.window,
                                    title,
                                });
                            }
                        }
                        Event::UnmapNotify(e) => {
                            let _ = event_tx.send(XWaylandEvent::WindowUnmapped { xid: e.window });
                        }
                        Event::DestroyNotify(e) => {
                            override_redirects.remove(&e.window);
                            let _ = event_tx.send(XWaylandEvent::WindowUnmapped { xid: e.window });
                        }
                        _ => {}
                    },
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("Xwayland WM connection error: {e}");
                        let _ = event_tx.send(XWaylandEvent::Disconnected);
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }

            thread::sleep(Duration::from_millis(8));
        }

        let _ = event_tx.send(XWaylandEvent::Disconnected);
        let _ = child.kill();
        let _ = child.wait();
        tracing::info!("seam-xwayland stopped ({display_name})");
    }

    /// Spawns `Xwayland -rootless` and its accompanying `x11rb` WM thread.
    ///
    /// The caller MUST immediately insert `bridge.wl_client_stream` into the
    /// Wayland `DisplayHandle` and start dispatching clients so `Xwayland` can
    /// complete its registry handshake and emit its `:N` display number.
    pub fn spawn_xwayland_bridge(
        wayland_socket_name: String,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<XWaylandBridge> {
        let (wl_comp, wl_child) = socketpair_cloexec()?;
        let (wm_comp, wm_child) = socketpair_cloexec()?;
        let (disp_r, disp_w) = pipe_cloexec()?;

        let wl_child_raw = wl_child.as_raw_fd();
        let wm_child_raw = wm_child.as_raw_fd();
        let disp_w_raw = disp_w.as_raw_fd();

        let mut cmd = Command::new("Xwayland");
        cmd.args([
            "-rootless",
            "-noreset",
            "-terminate",
            "-displayfd",
            &disp_w_raw.to_string(),
            "-wm",
            &wm_child_raw.to_string(),
        ])
        .env("WAYLAND_SOCKET", wl_child_raw.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

        // SAFETY: only async-signal-safe `fcntl` calls to clear FD_CLOEXEC on
        // the three fds intentionally handed to Xwayland.
        unsafe {
            cmd.pre_exec(move || {
                for fd in [wl_child_raw, wm_child_raw, disp_w_raw] {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("failed to spawn Xwayland (is xwayland installed?): {e}"),
            )
        })?;
        // Close child-side ends in parent immediately.
        drop(wl_child);
        drop(wm_child);
        drop(disp_w);

        let (event_tx, event_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let display_name = Arc::new(Mutex::new(None));
        let display_slot = display_name.clone();
        let local_stop = Arc::new(AtomicBool::new(false));
        let local_stop_w = local_stop.clone();

        let wm_join = thread::Builder::new()
            .name("seam-xwayland-wm".into())
            .spawn(move || {
                run_xwayland_wm_thread(
                    child,
                    disp_r,
                    wm_comp,
                    wayland_socket_name,
                    display_slot,
                    event_tx,
                    cmd_rx,
                    stop,
                    local_stop_w,
                );
            })?;

        Ok(XWaylandBridge {
            wl_client_stream: Some(UnixStream::from(wl_comp)),
            event_rx,
            cmd_tx,
            display_name,
            local_stop,
            wm_join: Some(wm_join),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_display_fd_output_validates_digits() {
            assert_eq!(parse_display_fd_output(b"0\n"), Some(":0".into()));
            assert_eq!(parse_display_fd_output(b"12\r\n"), Some(":12".into()));
            assert_eq!(parse_display_fd_output(b""), None);
            assert_eq!(parse_display_fd_output(b":0\n"), None);
            assert_eq!(parse_display_fd_output(b"abc\n"), None);
        }
    }
}

pub use imp::{spawn_xwayland_bridge, XWaylandBridge, XWaylandCmd, XWaylandEvent};
