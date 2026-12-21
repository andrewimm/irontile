//! XWayland: X11 clients as ordinary tiled windows.
//!
//! An X11 client cannot talk Wayland, so something has to be both an X server
//! for it and a Wayland client on its behalf. That is Xwayland, and what it
//! does not do is decide where windows go -- X11 expects a window manager to
//! be a separate program, and here that program is this compositor. So there
//! are two halves: starting the server, and answering it as its window
//! manager.
//!
//! What comes out the other side is a [`Window`] like any other. The layout
//! engine never learns which kind it placed, because a tiling compositor that
//! tiled its X11 windows differently would be a compositor with two answers to
//! every question.

use irontile_layout::{Command, InsertTarget};
use smithay::desktop::Window;
use smithay::utils::{Logical, Rectangle, Size};
use smithay::wayland::selection::SelectionTarget;
use smithay::xwayland::xwm::settings::Value;
use smithay::xwayland::xwm::{Reorder, ResizeEdge, XwmId};
use smithay::xwayland::{
    X11Surface, X11Wm, XWayland, XWaylandClientData, XWaylandEvent, XwmHandler,
};
use std::sync::Mutex;

use crate::state::Irontile;

/// The X server, and the window manager answering it.
pub struct Xwayland {
    /// The event source the server is, which the loop owns. Held so that the
    /// server can be stopped: removing the source drops it, and a server with
    /// nothing on the other end of its socket exits.
    #[allow(dead_code)]
    token: smithay::reexports::calloop::RegistrationToken,
    /// Present once the server says it is ready, which is a moment or two after
    /// it is started.
    pub wm: Option<X11Wm>,
    /// The display number, for `DISPLAY`. Also `None` until it is ready: a
    /// client started before then would find no server, so the variable is not
    /// set at all rather than set to something that is not listening yet.
    pub display: Option<u32>,
    /// Xwayland's client scale; 1 unless `native_resolution` is on. See
    /// [`client_scale`].
    pub scale: f64,
}

impl std::fmt::Debug for Xwayland {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Xwayland")
            .field("display", &self.display)
            .field("scale", &self.scale)
            .field("wm", &self.wm.is_some())
            .finish()
    }
}

impl Xwayland {
    /// What to put in `DISPLAY`, once there is something listening.
    pub fn display_name(&self) -> Option<String> {
        display_name(self.display)
    }
}

/// The name of a display number, which is what `DISPLAY` holds.
///
/// Free-standing so it can be checked without an X server: what goes in that
/// variable is the whole of how a child finds the server, and a spelling that
/// is nearly right is a program that cannot open a window.
fn display_name(display: Option<u32>) -> Option<String> {
    display.map(|number| format!(":{number}"))
}

/// Starts the X server, and arranges to become its window manager when it is up.
///
/// Started with the session rather than on demand. Xwayland is told to
/// terminate when its last client goes away, and the window manager below is
/// itself a client that never does, so one started here stays for the session:
/// the cost is a process, and the alternative is the first X11 program of the
/// day waiting for a server to boot.
pub fn start(state: &mut Irontile) {
    let handle = state.loop_handle.clone();
    let server = XWayland::spawn(
        &state.display_handle,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        // Xwayland is loud, and none of it is actionable from here: what
        // matters is whether windows appear, which the log below says.
        std::process::Stdio::null(),
        std::process::Stdio::null(),
        |_| {},
    );
    let (server, client) = match server {
        Ok(pair) => pair,
        Err(err) => {
            // Not fatal, and not silent either. A session without Xwayland
            // still runs every Wayland client, so this is one category of
            // program failing to start rather than a session that cannot.
            tracing::warn!(%err, "could not start Xwayland; X11 clients will not run");
            return;
        }
    };

    // Known before the server is listening, because the socket is made here
    // and the server is handed it. That matters: a client started in the same
    // breath can connect and wait, where one told nothing would have had to be
    // started again after the server came up.
    let display_number = server.display_number();

    // Must be set before Xwayland binds wl_output, since it sizes its screen
    // from the outputs it sees then.
    let scale = client_scale(state);
    if scale != 1.0 {
        if let Some(data) = client.get_data::<XWaylandClientData>() {
            data.compositor_state.set_client_scale(scale);
        }
        tracing::info!(
            scale,
            "X11 programs draw at the displays' native resolution"
        );
    }
    let cursor_size = state.config.cursor.size;

    let inserted = handle.insert_source(server, move |event, _, state| match event {
        XWaylandEvent::Ready { x11_socket, .. } => {
            let wm = X11Wm::start_wm(state.loop_handle.clone(), x11_socket, client.clone());
            match wm {
                Ok(mut wm) => {
                    if scale != 1.0 {
                        tell_x11_the_scale(&mut wm, scale, cursor_size);
                    }
                    if let Some(xwayland) = state.xwayland.as_mut() {
                        xwayland.wm = Some(wm);
                    }
                    tracing::info!(display = display_number, "Xwayland is up");
                }
                Err(err) => tracing::warn!(%err, "could not manage Xwayland's windows"),
            }
        }
        XWaylandEvent::Error => {
            tracing::warn!("Xwayland exited while starting up");
            if let Some(xwayland) = state.xwayland.as_mut() {
                xwayland.display = None;
                xwayland.wm = None;
            }
        }
    });

    match inserted {
        Ok(token) => {
            state.xwayland = Some(Xwayland {
                token,
                wm: None,
                display: Some(display_number),
                scale,
            });
            tracing::info!(display = display_number, "Xwayland is starting");
        }
        Err(err) => tracing::warn!(%err, "could not watch Xwayland"),
    }
}

/// The client scale to give Xwayland: 1, or with `native_resolution` on, the
/// largest display scale.
///
/// There is one Xwayland for all displays, so it can only have one scale.
/// Taking the largest means other displays downscale rather than upscale.
/// Falls back to the configured scales if no displays are up yet.
fn client_scale(state: &Irontile) -> f64 {
    if !state.config.xwayland.native_resolution {
        return 1.0;
    }
    let largest = |scales: &mut dyn Iterator<Item = f64>| {
        scales
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .fold(None, |most: Option<f64>, scale| {
                Some(most.map_or(scale, |m| m.max(scale)))
            })
    };
    largest(&mut state.arrangement.iter().map(|spec| spec.scale))
        .or_else(|| largest(&mut state.config.outputs.iter().filter_map(|o| o.scale)))
        .unwrap_or(1.0)
}

/// Sets `Xft/DPI` and `Gtk/CursorThemeSize` over XSETTINGS to match the scale,
/// so GTK and Qt programs keep normal-sized text and cursors.
fn tell_x11_the_scale(wm: &mut X11Wm, scale: f64, cursor_size: i32) {
    // XSETTINGS gives the DPI in 1024ths.
    let dpi = (96.0 * scale * 1024.0).round() as i32;
    let cursor = (f64::from(cursor_size) * scale).round() as i32;
    let settings = [
        ("Xft/DPI".to_owned(), Value::from(dpi)),
        ("Gtk/CursorThemeSize".to_owned(), Value::from(cursor)),
    ];
    if let Err(err) = wm.set_xsettings(settings.into_iter()) {
        tracing::warn!(%err, "could not tell X11 programs the display's scale");
    }
}

impl XwmHandler for Irontile {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwayland
            .as_mut()
            .and_then(|x| x.wm.as_mut())
            .expect("the window manager answers only while it exists")
    }

    /// A window exists, which is not the same as being on screen.
    ///
    /// X11 separates creating a window from mapping it, and a great many are
    /// created and never mapped. Nothing happens here for that reason.
    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    /// The client is asking for its window to be shown.
    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        // Saying yes is what makes the surface appear; until then there is
        // nothing to place.
        if let Err(err) = window.set_mapped(true) {
            tracing::warn!(%err, "could not map an X11 window");
            return;
        }
        let window = Window::new_x11_window(window);
        let id = self.windows.insert(window);
        self.apply(Command::AddWindow {
            window: id,
            workspace: None,
            target: InsertTarget::default(),
        });
        self.reflow();
    }

    /// An override-redirect window has appeared: a menu, a tooltip, a drag icon.
    ///
    /// These are the windows X11 lets a client place itself, and a window
    /// manager that moved them would be moving a menu away from the thing it
    /// dropped out of. It is shown where it asked to be and never tiled.
    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.unmanaged.push(window);
        self.redraw = true;
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.unmanaged.retain(|other| other != &window);
        let Some(id) = self.window_id_of_x11(&window) else {
            self.redraw = true;
            return;
        };
        let placed = self.windows.in_tree(id);
        self.windows.remove(id);
        if placed {
            self.apply(Command::RemoveWindow { window: id });
        }
        self.reflow();
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        // Unmapping usually came first, in which case there is nothing left to
        // forget. A window destroyed while still mapped arrives here only.
        self.unmapped_window(_xwm, window);
    }

    /// The client would like to be a particular size or in a particular place.
    ///
    /// Answered rather than ignored, and answered with the truth: X11 requires
    /// a reply, and a window left waiting for one sits unresized forever. A
    /// tiled window is told the cell it already has, which is the same
    /// conversation an xdg-shell client has when it asks for a size.
    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        if w.is_some() || h.is_some() {
            let current = window.geometry().size;
            remember_wanted_size(
                &window,
                Size::from((
                    w.map_or(current.w, |w| w as i32),
                    h.map_or(current.h, |h| h as i32),
                )),
            );
        }
        if let Some(id) = self.window_id_of_x11(&window) {
            // Floating windows get the size they ask for, but not the position:
            // the user decides where windows go.
            if let Some(size) = wanted_size(&window)
                && self.resize_floating(id, size)
            {
                return;
            }
            if let Some(rect) = self.cell_of_x11(id) {
                let _ = window.configure(Some(rect));
                return;
            }
        }
        // Not ours to place: an override-redirect window, or one that has not
        // been mapped yet. It gets what it asked for.
        let mut geometry = window.geometry();
        if let Some(x) = x {
            geometry.loc.x = x;
        }
        if let Some(y) = y {
            geometry.loc.y = y;
        }
        if let Some(w) = w {
            geometry.size.w = w as i32;
        }
        if let Some(h) = h {
            geometry.size.h = h as i32;
        }
        let _ = window.configure(Some(geometry));
    }

    /// An override-redirect window moved itself, which it is allowed to do.
    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        self.redraw = true;
    }

    /// Resizing and moving belong to the tree, not to the window.
    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _edges: ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}

    /// The clipboard, which X11 and Wayland each have their own idea of.
    ///
    /// Both directions are handled by smithay once these say yes: without them
    /// copying in an X11 program and pasting in a Wayland one silently does
    /// nothing, which is the kind of breakage people blame on the application.
    fn allow_selection_access(&mut self, xwm: XwmId, _selection: SelectionTarget) -> bool {
        self.focused_x11_xwm() == Some(xwm)
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: std::os::unix::io::OwnedFd,
    ) {
        let dh = self.display_handle.clone();
        match selection {
            SelectionTarget::Clipboard => {
                if let Err(err) =
                    smithay::wayland::selection::data_device::request_data_device_client_selection(
                        &self.seat, mime_type, fd,
                    )
                {
                    tracing::warn!(%err, "could not hand the clipboard to an X11 client");
                }
            }
            SelectionTarget::Primary => {
                if let Err(err) =
                    smithay::wayland::selection::primary_selection::request_primary_client_selection(
                        &self.seat, mime_type, fd,
                    )
                {
                    tracing::warn!(%err, "could not hand the selection to an X11 client");
                }
            }
        }
        let _ = dh;
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        // An X11 client owns it now, so there is nothing of ours left to offer
        // the X server. Forgetting it here is what stops a later focus change
        // announcing a stale Wayland selection over the top of this one.
        self.wayland_selection.set(selection, None);
        match selection {
            SelectionTarget::Clipboard => {
                smithay::wayland::selection::data_device::set_data_device_selection(
                    &self.display_handle,
                    &self.seat,
                    mime_types,
                    (),
                )
            }
            SelectionTarget::Primary => {
                smithay::wayland::selection::primary_selection::set_primary_selection(
                    &self.display_handle,
                    &self.seat,
                    mime_types,
                    (),
                )
            }
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        match selection {
            SelectionTarget::Clipboard => {
                smithay::wayland::selection::data_device::clear_data_device_selection(
                    &self.display_handle,
                    &self.seat,
                )
            }
            SelectionTarget::Primary => {
                smithay::wayland::selection::primary_selection::clear_primary_selection(
                    &self.display_handle,
                    &self.seat,
                )
            }
        }
    }
}

impl smithay::wayland::xwayland_shell::XWaylandShellHandler for Irontile {
    fn xwayland_shell_state(
        &mut self,
    ) -> &mut smithay::wayland::xwayland_shell::XWaylandShellState {
        &mut self.xwayland_shell_state
    }
}

smithay::delegate_xwayland_shell!(Irontile);

impl Irontile {
    /// Which X server's window has the keyboard, if one does.
    ///
    /// The question the clipboard is gated on, and the one the re-announce
    /// waits for. It used to be asked as "does *anything* have focus", which
    /// is true essentially always -- including while a Wayland password
    /// manager had it -- so any background X11 process could read the Wayland
    /// clipboard by asking.
    ///
    /// The limit of the guarantee is worth being honest about: all of Xwayland
    /// is a single Wayland client, so this cannot tell the X11 window that
    /// asked from any other. While an X11 window holds the keyboard, every X11
    /// client can still read the selection. What it stops is reading it while
    /// a Wayland window is focused, which is the same line wlroots and
    /// Hyprland draw and as fine a one as this layer can express.
    pub(crate) fn focused_x11_xwm(&self) -> Option<XwmId> {
        self.seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| match focus {
                crate::focus::KeyboardFocus::Window(window) => window.x11_surface().cloned(),
                _ => None,
            })
            .and_then(|surface| surface.xwm_id())
    }

    /// The layout's id for an X11 window, if the tree has one.
    pub fn window_id_of_x11(&self, surface: &X11Surface) -> Option<irontile_layout::WindowId> {
        let wl = surface.wl_surface()?;
        self.windows.id_of(&wl)
    }

    /// Where the tree says an X11 window goes, in the space the displays share.
    ///
    /// X11 has one coordinate space for every screen, and it is the same one
    /// the layout engine works in, so a placement converts without translating.
    fn cell_of_x11(&self, id: irontile_layout::WindowId) -> Option<Rectangle<i32, Logical>> {
        let placement = self.placements.placements.iter().find(|p| p.window == id)?;
        let content = self.content_rect(placement.rect, placement.kind);
        Some(Rectangle::new(
            (content.x, content.y).into(),
            (content.w.max(1), content.h.max(1)).into(),
        ))
    }
}

/// The last size an X11 window asked to be, in our coordinates.
///
/// Kept so a window floated after the fact can be given the size it wanted,
/// rather than the size of the tile it was in.
struct WantedSize(Mutex<Option<Size<i32, Logical>>>);

fn remember_wanted_size(window: &X11Surface, size: Size<i32, Logical>) {
    let data = window.user_data();
    data.insert_if_missing_threadsafe(|| WantedSize(Mutex::new(None)));
    if let Some(wanted) = data.get::<WantedSize>() {
        *wanted.0.lock().unwrap() = Some(size);
    }
}

fn wanted_size(window: &X11Surface) -> Option<Size<i32, Logical>> {
    *window.user_data().get::<WantedSize>()?.0.lock().unwrap()
}

impl Irontile {
    /// Gives a floating window's client area the given size, keeping its top
    /// left corner where it is. Returns false, changing nothing, if the window
    /// isn't floating.
    fn resize_floating(&mut self, id: irontile_layout::WindowId, size: Size<i32, Logical>) -> bool {
        let Some(placement) = self.placements.placements.iter().find(|p| p.window == id) else {
            return false;
        };
        if placement.kind != irontile_layout::PlacementKind::Floating {
            return false;
        }
        let content = self.content_rect(placement.rect, placement.kind);
        let wanted = irontile_layout::Rect::new(content.x, content.y, size.w.max(1), size.h.max(1));
        let border = self.config.theme.border_width;
        self.apply(Command::MoveFloating {
            window: Some(id),
            rect: wanted.inset(-border),
        });
        self.reflow();
        true
    }

    /// Resizes a window that has just been floated to the size it last asked
    /// for, if it is an X11 window that asked. Centred on where it was, since
    /// it is usually shrinking out of a tile.
    pub fn fit_floated_x11(&mut self, id: irontile_layout::WindowId) {
        // Floating takes effect on the next reflow, so do it now.
        self.reflow();
        let Some(size) = self
            .windows
            .window(id)
            .and_then(|window| window.x11_surface())
            .and_then(wanted_size)
        else {
            return;
        };
        let Some(placement) = self.placements.placements.iter().find(|p| p.window == id) else {
            return;
        };
        if placement.kind != irontile_layout::PlacementKind::Floating {
            return;
        }
        let centre = placement.rect.center();
        let border = self.config.theme.border_width;
        let content = irontile_layout::Rect::new(
            centre.x - size.w / 2,
            centre.y - size.h / 2,
            size.w.max(1),
            size.h.max(1),
        );
        self.apply(Command::MoveFloating {
            window: Some(id),
            rect: content.inset(-border),
        });
        self.reflow();
    }

    /// Puts the focused X11 window at the top of X11's own stacking order.
    ///
    /// Tiled windows do not overlap, so this changes nothing on screen. It
    /// changes what X11 clients believe: a great deal of X11 software asks the
    /// server which window is on top and behaves differently for the answer --
    /// menus that dismiss themselves, dialogs that decide they are obscured.
    /// Keeping the server's idea in step with ours costs one request per focus
    /// change.
    pub fn raise_focused_x11(&mut self) {
        let Some(id) = self.placements.focused else {
            return;
        };
        let Some(surface) = self
            .windows
            .window(id)
            .and_then(|window| window.x11_surface())
            .cloned()
        else {
            return;
        };
        if let Some(wm) = self.xwayland.as_mut().and_then(|x| x.wm.as_mut())
            && let Err(err) = wm.raise_window(&surface)
        {
            tracing::debug!(%err, "could not raise an X11 window");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::display_name;

    #[test]
    fn a_display_number_is_named_the_way_x11_names_it() {
        assert_eq!(display_name(Some(0)).as_deref(), Some(":0"));
        assert_eq!(display_name(Some(12)).as_deref(), Some(":12"));
    }

    #[test]
    fn no_server_means_the_variable_is_not_set_at_all() {
        // Rather than set to something empty or plausible: a child that finds
        // DISPLAY set and nothing listening waits, where one that finds it
        // unset says so immediately.
        assert_eq!(display_name(None), None);
    }
}
