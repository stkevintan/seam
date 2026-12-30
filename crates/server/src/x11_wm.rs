//! Built-in frameless rootless X11 Window Manager (`seam-wm`).
//!
//! Runs for the lifetime of `seam-server` whenever `--mode x11` is active and no
//! external WM (such as Openbox) already owns `SUBSTRUCTURE_REDIRECT` on the root
//! window. Provides the minimal ICCCM + EWMH contract that modern X11 toolkits
//! (Qt 6 / WeChat 4.0, GTK, Electron) require—`_NET_SUPPORTING_WM_CHECK`,
//! `_NET_SUPPORTED`, `WM_S<n>`, `WM_STATE`, `MapRequest`, `ConfigureRequest`,
//! `_NET_ACTIVE_WINDOW`, `_NET_CLOSE_WINDOW`, `_NET_MOVERESIZE_WINDOW`, and
//! `_NET_CLIENT_LIST`—without drawing any window frames, titlebars, or panels.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigWindow,
    ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    InputFocus, MapState, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

#[derive(Debug, Clone, Copy)]
struct WmAtoms {
    net_wm_name: Atom,
    net_active_window: Atom,
    net_supporting_wm_check: Atom,
    net_supported: Atom,
    net_client_list: Atom,
    net_client_list_stacking: Atom,
    net_close_window: Atom,
    net_moveresize_window: Atom,
    net_wm_moveresize: Atom,
    net_wm_state: Atom,
    net_wm_window_type: Atom,
    type_normal: Atom,
    type_dialog: Atom,
    type_dock: Atom,
    type_desktop: Atom,
    type_menu: Atom,
    type_dropdown_menu: Atom,
    type_popup_menu: Atom,
    type_tooltip: Atom,
    utf8_string: Atom,
    wm_state: Atom,
    wm_protocols: Atom,
    wm_delete_window: Atom,
    wm_take_focus: Atom,
    wm_sn: Atom,
}

impl WmAtoms {
    fn intern(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom send failed: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply failed: {e}"))
        };
        let wm_sn_name = format!("WM_S{screen_num}");
        Ok(Self {
            net_wm_name: intern(b"_NET_WM_NAME")?,
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            net_supporting_wm_check: intern(b"_NET_SUPPORTING_WM_CHECK")?,
            net_supported: intern(b"_NET_SUPPORTED")?,
            net_client_list: intern(b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: intern(b"_NET_CLIENT_LIST_STACKING")?,
            net_close_window: intern(b"_NET_CLOSE_WINDOW")?,
            net_moveresize_window: intern(b"_NET_MOVERESIZE_WINDOW")?,
            net_wm_moveresize: intern(b"_NET_WM_MOVERESIZE")?,
            net_wm_state: intern(b"_NET_WM_STATE")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            type_normal: intern(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            type_dialog: intern(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            type_dock: intern(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            type_desktop: intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            type_menu: intern(b"_NET_WM_WINDOW_TYPE_MENU")?,
            type_dropdown_menu: intern(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
            type_popup_menu: intern(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            type_tooltip: intern(b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
            utf8_string: intern(b"UTF8_STRING")?,
            wm_state: intern(b"WM_STATE")?,
            wm_protocols: intern(b"WM_PROTOCOLS")?,
            wm_delete_window: intern(b"WM_DELETE_WINDOW")?,
            wm_take_focus: intern(b"WM_TAKE_FOCUS")?,
            wm_sn: intern(wm_sn_name.as_bytes())?,
        })
    }
}

struct RootlessWm {
    conn: RustConnection,
    root: Window,
    check_win: Window,
    atoms: WmAtoms,
    managed: HashSet<Window>,
    active: Option<Window>,
}

impl RootlessWm {
    fn try_start(display: Option<&str>) -> Result<Option<Self>, String> {
        let (conn, screen_num) = RustConnection::connect(display)
            .map_err(|e| format!("X11 WM connect({display:?}) failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = WmAtoms::intern(&conn, screen_num)?;

        // Attempt to acquire SUBSTRUCTURE_REDIRECT on root. If another WM (e.g. openbox)
        // is already running, X11 returns BadAccess and we gracefully stay out of its way.
        let acquire = conn
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ),
            )
            .map_err(|e| format!("WM change_window_attributes send failed: {e}"))?
            .check();
        if acquire.is_err() {
            tracing::info!("external X11 WM already active; built-in seam-wm standing down");
            return Ok(None);
        }

        let check_win = conn
            .generate_id()
            .map_err(|e| format!("WM generate_id failed: {e}"))?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            check_win,
            root,
            -100,
            -100,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .map_err(|e| format!("WM create check_win failed: {e}"))?;

        let _ = conn.change_property32(
            PropMode::REPLACE,
            check_win,
            atoms.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check_win],
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            check_win,
            atoms.net_wm_name,
            atoms.utf8_string,
            b"seam-wm",
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check_win],
        );
        let supported = [
            atoms.net_supporting_wm_check,
            atoms.net_supported,
            atoms.net_client_list,
            atoms.net_client_list_stacking,
            atoms.net_active_window,
            atoms.net_wm_name,
            atoms.net_wm_window_type,
            atoms.type_normal,
            atoms.type_dialog,
            atoms.type_dock,
            atoms.type_desktop,
            atoms.type_menu,
            atoms.type_dropdown_menu,
            atoms.type_popup_menu,
            atoms.type_tooltip,
            atoms.net_wm_state,
            atoms.net_close_window,
            atoms.net_moveresize_window,
            atoms.net_wm_moveresize,
        ];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms.net_supported,
            AtomEnum::ATOM,
            &supported,
        );
        let _ = conn.set_selection_owner(check_win, atoms.wm_sn, x11rb::CURRENT_TIME);
        let _ = conn.flush();

        let disp = display.unwrap_or("$DISPLAY");
        tracing::info!(
            "built-in frameless rootless X11 WM (seam-wm) active on display={disp} root=0x{root:x} check=0x{check_win:x}"
        );

        let mut wm = Self {
            conn,
            root,
            check_win,
            atoms,
            managed: HashSet::new(),
            active: None,
        };
        wm.adopt_existing();
        Ok(Some(wm))
    }

    fn adopt_existing(&mut self) {
        let Ok(cookie) = self.conn.query_tree(self.root) else {
            return;
        };
        let Ok(tree) = cookie.reply() else {
            return;
        };
        let mut last_top = None;
        for xwin in tree.children {
            if xwin == self.check_win {
                continue;
            }
            let Ok(attr_cookie) = self.conn.get_window_attributes(xwin) else {
                continue;
            };
            let Ok(attr) = attr_cookie.reply() else {
                continue;
            };
            if attr.override_redirect || attr.map_state != MapState::VIEWABLE {
                continue;
            }
            self.set_wm_state(xwin, 1);
            self.managed.insert(xwin);
            if !self.is_dock_or_desktop(xwin) {
                last_top = Some(xwin);
            }
        }
        self.publish_client_list();
        if let Some(top) = last_top {
            self.activate_window(top);
        } else {
            self.publish_active_window(0);
        }
        let _ = self.conn.flush();
    }

    fn run(mut self, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            let mut handled = false;
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => {
                        handled = true;
                        self.handle_event(ev);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("seam-wm X11 event loop ended: {e}");
                        return;
                    }
                }
            }
            if handled {
                let _ = self.conn.flush();
            } else {
                thread::sleep(Duration::from_millis(8));
            }
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::MapRequest(e) => {
                if e.window == self.check_win {
                    return;
                }
                let _ = self
                    .conn
                    .configure_window(e.window, &ConfigureWindowAux::new().border_width(0));
                self.set_wm_state(e.window, 1);
                let _ = self.conn.map_window(e.window);
                self.managed.insert(e.window);
                self.publish_client_list();
                if !self.is_dock_or_desktop(e.window) {
                    self.activate_window(e.window);
                }
                tracing::debug!("seam-wm mapped window 0x{:x}", e.window);
            }
            Event::ConfigureRequest(e) => {
                let aux = build_configure_aux_from_request(&e);
                let _ = self.conn.configure_window(e.window, &aux);
            }
            Event::ClientMessage(e) => {
                self.handle_client_message(e);
            }
            Event::UnmapNotify(e) => {
                if self.managed.remove(&e.window) {
                    self.set_wm_state(e.window, 0);
                    self.publish_client_list();
                    if self.active == Some(e.window) {
                        self.focus_fallback();
                    }
                }
            }
            Event::DestroyNotify(e) => {
                if self.managed.remove(&e.window) {
                    self.publish_client_list();
                    if self.active == Some(e.window) {
                        self.focus_fallback();
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_client_message(&mut self, ev: ClientMessageEvent) {
        if ev.type_ == self.atoms.net_active_window {
            if self.managed.contains(&ev.window) {
                self.activate_window(ev.window);
            }
        } else if ev.type_ == self.atoms.net_close_window {
            if ev.window != 0 && ev.window != self.root {
                self.send_wm_delete(ev.window);
            }
        } else if ev.type_ == self.atoms.net_moveresize_window {
            if ev.window != 0 && ev.window != self.root {
                let data = ev.data.as_data32();
                let flags = data[0];
                let mut aux = ConfigureWindowAux::new();
                if (flags & (1 << 8)) != 0 {
                    aux = aux.x(data[1] as i32);
                }
                if (flags & (1 << 9)) != 0 {
                    aux = aux.y(data[2] as i32);
                }
                if (flags & (1 << 10)) != 0 {
                    aux = aux.width(data[3].max(1));
                }
                if (flags & (1 << 11)) != 0 {
                    aux = aux.height(data[4].max(1));
                }
                let _ = self.conn.configure_window(ev.window, &aux);
            }
        }
    }

    fn activate_window(&mut self, xwin: Window) {
        self.active = Some(xwin);
        let _ = self.conn.configure_window(
            xwin,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, xwin, x11rb::CURRENT_TIME);
        self.send_wm_protocol(xwin, self.atoms.wm_take_focus);
        self.publish_active_window(xwin);
    }

    fn focus_fallback(&mut self) {
        if let Some(&next) = self
            .managed
            .iter()
            .find(|&&w| !self.is_dock_or_desktop(w))
        {
            self.activate_window(next);
        } else {
            self.active = None;
            self.publish_active_window(0);
        }
    }

    fn set_wm_state(&self, xwin: Window, state: u32) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            xwin,
            self.atoms.wm_state,
            self.atoms.wm_state,
            &[state, 0],
        );
    }

    fn publish_active_window(&self, xwin: Window) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            &[xwin],
        );
    }

    fn publish_client_list(&self) {
        let mut ids: Vec<u32> = self.managed.iter().copied().collect();
        ids.sort_unstable();
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list,
            AtomEnum::WINDOW,
            &ids,
        );
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list_stacking,
            AtomEnum::WINDOW,
            &ids,
        );
    }

    fn is_dock_or_desktop(&self, xwin: Window) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            0,
            8,
        ) else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        reply.value32().is_some_and(|mut atoms| {
            atoms.any(|a| a == self.atoms.type_dock || a == self.atoms.type_desktop)
        })
    }

    fn send_wm_protocol(&self, xwin: Window, proto: Atom) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.wm_protocols,
            AtomEnum::ATOM,
            0,
            32,
        ) else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let supported = reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|a| a == proto));
        if supported {
            let ev = ClientMessageEvent::new(
                32,
                xwin,
                self.atoms.wm_protocols,
                [proto, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            let _ = self
                .conn
                .send_event(false, xwin, EventMask::NO_EVENT, ev);
        }
        supported
    }

    fn send_wm_delete(&self, xwin: Window) {
        if !self.send_wm_protocol(xwin, self.atoms.wm_delete_window) {
            let _ = self.conn.destroy_window(xwin);
        }
    }
}

impl Drop for RootlessWm {
    fn drop(&mut self) {
        for atom in [
            self.atoms.net_supporting_wm_check,
            self.atoms.net_supported,
            self.atoms.net_active_window,
            self.atoms.net_client_list,
            self.atoms.net_client_list_stacking,
        ] {
            let _ = self.conn.delete_property(self.root, atom);
        }
        let _ = self.conn.destroy_window(self.check_win);
        let _ = self.conn.flush();
    }
}

fn build_configure_aux_from_request(ev: &ConfigureRequestEvent) -> ConfigureWindowAux {
    build_configure_aux(
        ev.value_mask,
        ev.x,
        ev.y,
        ev.width,
        ev.height,
        ev.sibling,
        ev.stack_mode,
    )
}

fn build_configure_aux(
    mask: ConfigWindow,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    sibling: Window,
    stack_mode: StackMode,
) -> ConfigureWindowAux {
    let mut aux = ConfigureWindowAux::new();
    if mask.contains(ConfigWindow::X) {
        aux = aux.x(x as i32);
    }
    if mask.contains(ConfigWindow::Y) {
        aux = aux.y(y as i32);
    }
    if mask.contains(ConfigWindow::WIDTH) {
        aux = aux.width(width.max(1) as u32);
    }
    if mask.contains(ConfigWindow::HEIGHT) {
        aux = aux.height(height.max(1) as u32);
    }
    if mask.contains(ConfigWindow::BORDER_WIDTH) {
        // Keep all windows strictly frameless.
        aux = aux.border_width(0);
    }
    if mask.contains(ConfigWindow::SIBLING) {
        aux = aux.sibling(sibling);
    }
    if mask.contains(ConfigWindow::STACK_MODE) {
        aux = aux.stack_mode(stack_mode);
    }
    aux
}

/// Spawns the built-in frameless rootless X11 WM background thread when no external
/// WM is running on `display`. Returns `None` if another WM is active or X11 is unavailable.
pub fn spawn_rootless_wm(
    display: Option<String>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    match RootlessWm::try_start(display.as_deref()) {
        Ok(Some(wm)) => thread::Builder::new()
            .name("seam-x11-wm".into())
            .spawn(move || wm.run(stop))
            .ok(),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("failed to start built-in seam-wm: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::build_configure_aux;
    use x11rb::protocol::xproto::{ConfigWindow, StackMode};

    #[test]
    fn configure_request_mask_maps_fields_and_strips_border() {
        let mask = ConfigWindow::X
            | ConfigWindow::WIDTH
            | ConfigWindow::HEIGHT
            | ConfigWindow::BORDER_WIDTH
            | ConfigWindow::STACK_MODE;
        let aux = build_configure_aux(mask, 40, 80, 0, 600, 0x99, StackMode::ABOVE);
        assert_eq!(aux.x, Some(40));
        assert_eq!(aux.y, None);
        assert_eq!(aux.width, Some(1));
        assert_eq!(aux.height, Some(600));
        assert_eq!(aux.border_width, Some(0));
        assert_eq!(aux.sibling, None);
        assert_eq!(aux.stack_mode, Some(StackMode::ABOVE));
    }
}
