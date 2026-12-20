//! What keyboard focus can point at.
//!
//! Focus is not always a toplevel. A popup takes focus for as long as its grab
//! lasts, and a layer surface that asks for keyboard interactivity takes it
//! away from the tiling tree entirely. Modelling that as an enum rather than a
//! bare `WlSurface` is what lets smithay's popup grab machinery work, since a
//! grab has to be able to say "focus went back to the window underneath".

use std::borrow::Cow;

use smithay::desktop::{LayerSurface, PopupKind, Window};
use smithay::input::Seat;
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Serial};
use smithay::wayland::seat::WaylandFocus;
use smithay::xwayland::X11Surface;

use crate::state::Irontile;

#[derive(Clone, Debug, PartialEq)]
pub enum KeyboardFocus {
    Window(Window),
    /// Boxed because a `PopupKind` is an order of magnitude larger than the
    /// other variants, and focus is copied around on every input event.
    Popup(Box<PopupKind>),
    Layer(LayerSurface),
    /// The lock screen, which takes the keyboard from everything else for as
    /// long as the session is locked.
    Lock(smithay::wayland::session_lock::LockSurface),
}

impl KeyboardFocus {
    /// The surface events are delivered to.
    ///
    /// An option, because an X11 window exists before Xwayland has made it a
    /// surface: the window manager is told about it the moment the client
    /// creates it, and the surface follows a beat later. Returning `None`
    /// there rather than asserting is the difference between a keystroke going
    /// nowhere for one frame and the session ending in a panic.
    /// The X11 window behind this focus, if it is one.
    ///
    /// X11 windows also need the X input focus set, which only the window
    /// manager does. Xwayland delivers keys by X focus, so without it an X11
    /// window gets no keyboard input.
    fn x11(&self) -> Option<&X11Surface> {
        match self {
            KeyboardFocus::Window(window) => window.x11_surface(),
            _ => None,
        }
    }

    pub fn surface(&self) -> Option<WlSurface> {
        match self {
            KeyboardFocus::Window(window) => {
                window.wl_surface().map(|surface| surface.into_owned())
            }
            KeyboardFocus::Popup(popup) => Some(popup.wl_surface().clone()),
            KeyboardFocus::Layer(layer) => Some(layer.wl_surface().clone()),
            KeyboardFocus::Lock(lock) => Some(lock.wl_surface().clone()),
        }
    }
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        match self {
            KeyboardFocus::Window(window) => window.alive(),
            KeyboardFocus::Popup(popup) => popup.alive(),
            KeyboardFocus::Layer(layer) => layer.alive(),
            KeyboardFocus::Lock(lock) => lock.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            KeyboardFocus::Window(window) => window.wl_surface(),
            KeyboardFocus::Popup(popup) => Some(Cow::Owned(popup.wl_surface().clone())),
            KeyboardFocus::Layer(layer) => Some(Cow::Owned(layer.wl_surface().clone())),
            KeyboardFocus::Lock(lock) => Some(Cow::Owned(lock.wl_surface().clone())),
        }
    }

    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        use smithay::reexports::wayland_server::Resource;
        self.surface()
            .is_some_and(|surface| surface.id().same_client_as(object_id))
    }
}

impl From<PopupKind> for KeyboardFocus {
    fn from(popup: PopupKind) -> Self {
        KeyboardFocus::Popup(Box::new(popup))
    }
}

/// Pointer focus stays a plain surface: the pointer cares only about which
/// surface is under it, never about what role that surface plays.
///
/// smithay needs this conversion to be infallible for popup grabs, and only
/// for those. A popup is created by a client that already has a window on
/// screen, and an X11 popup never comes this way -- it is an
/// override-redirect window, which takes no grab and holds no focus.
impl From<KeyboardFocus> for WlSurface {
    fn from(focus: KeyboardFocus) -> Self {
        focus
            .surface()
            .expect("a window taking a popup grab has a surface")
    }
}

/// Each method forwards to the focused `wl_surface`, and does nothing if there
/// is no surface yet (only possible for X11 windows). X11 windows go through
/// smithay's `X11Surface` target instead, which also sets the X input focus.
impl KeyboardTarget<Irontile> for KeyboardFocus {
    fn enter(
        &self,
        seat: &Seat<Irontile>,
        data: &mut Irontile,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        if let Some(x11) = self.x11() {
            return KeyboardTarget::enter(x11, seat, data, keys, serial);
        }
        let Some(surface) = self.surface() else {
            return;
        };
        KeyboardTarget::enter(&surface, seat, data, keys, serial);
    }

    fn leave(&self, seat: &Seat<Irontile>, data: &mut Irontile, serial: Serial) {
        if let Some(x11) = self.x11() {
            return KeyboardTarget::leave(x11, seat, data, serial);
        }
        let Some(surface) = self.surface() else {
            return;
        };
        KeyboardTarget::leave(&surface, seat, data, serial);
    }

    fn key(
        &self,
        seat: &Seat<Irontile>,
        data: &mut Irontile,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: u32,
    ) {
        if let Some(x11) = self.x11() {
            return KeyboardTarget::key(x11, seat, data, key, state, serial, time);
        }
        let Some(surface) = self.surface() else {
            return;
        };
        KeyboardTarget::key(&surface, seat, data, key, state, serial, time);
    }

    fn modifiers(
        &self,
        seat: &Seat<Irontile>,
        data: &mut Irontile,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        if let Some(x11) = self.x11() {
            return KeyboardTarget::modifiers(x11, seat, data, modifiers, serial);
        }
        let Some(surface) = self.surface() else {
            return;
        };
        KeyboardTarget::modifiers(&surface, seat, data, modifiers, serial);
    }
}
