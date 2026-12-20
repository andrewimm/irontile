//! Compositor state and protocol plumbing.
//!
//! [`Irontile`] holds the Wayland protocol state alongside an
//! [`irontile_layout::Layout`]. It owns no layout policy of its own: protocol
//! events become layout commands, and the [`Frame`] that comes back becomes
//! surface configures and render elements.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use irontile_layout::{
    Command, Direction, Event, Frame, InsertTarget, Layout, LayoutError, Output as LayoutOutput,
    OutputId, PlacementKind, Point as LayoutPoint, Rect, Size, WindowId, WorkspaceId, dispatch,
    frame,
};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::element::solid::SolidColorBuffer;
use smithay::desktop::{PopupManager, layer_map_for_output};
use smithay::input::keyboard::Keycode;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_server::backend::GlobalId;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DisplayHandle};
use smithay::utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Size as SmithaySize};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::fractional_scale::{
    FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale,
};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::seat::WaylandFocus as _;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
    set_data_device_focus,
};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
};
use smithay::wayland::selection::wlr_data_control::{
    DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::shell::wlr_layer::WlrLayerShellState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_output, delegate_seat, delegate_shm,
};

use crate::backend::Backend;
use crate::config::Config;
use crate::registry::Registry;

/// The display of the nested backend, which always has exactly one.
pub const NESTED_OUTPUT: OutputId = OutputId(1);

/// A display as a backend describes it.
///
/// Physical size and scale are kept apart because they answer different
/// questions: the display scans out `physical` pixels, while windows are laid
/// out in the logical space that falls out of dividing by `scale`. Conflating
/// them is what makes a HiDPI display either tiny or blurry.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputSpec {
    pub id: OutputId,
    pub name: String,
    /// Top-left corner in the global logical coordinate space.
    pub position: LayoutPoint,
    /// Size in physical pixels, as the display scans out.
    pub physical: Size,
    /// Logical pixels per physical pixel.
    pub scale: f64,
    pub refresh: i32,
    pub transform: smithay::utils::Transform,
    /// A protocol object the backend already made for this display.
    ///
    /// The session backend has to create one before it can build a
    /// `DrmCompositor`, and that compositor reads the scale back out of it when
    /// it sizes elements. Two `Output`s for one display means the scale can be
    /// set on the wrong one, and then windows are composited at the wrong size
    /// while everything drawn from an explicit rectangle stays right.
    pub output: Option<Output>,
}

impl OutputSpec {
    pub fn new(id: OutputId, name: impl Into<String>, physical: Size) -> Self {
        Self {
            id,
            name: name.into(),
            position: LayoutPoint::new(0, 0),
            physical,
            scale: 1.0,
            refresh: 60_000,
            transform: smithay::utils::Transform::Normal,
            output: None,
        }
    }

    /// Adopts a protocol object the backend already created.
    pub fn with_output(mut self, output: Output) -> Self {
        self.output = Some(output);
        self
    }

    pub fn at(mut self, position: LayoutPoint) -> Self {
        self.position = position;
        self
    }

    /// The rectangle this display occupies in the space windows live in.
    pub fn logical(&self) -> Rect {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        // Rounded rather than truncated, so a 1.5 scale on an odd size does not
        // silently lose a pixel column off the right of the display.
        let w = (f64::from(self.physical.w) / scale).round() as i32;
        let h = (f64::from(self.physical.h) / scale).round() as i32;
        Rect::new(self.position.x, self.position.y, w.max(1), h.max(1))
    }
}

/// How long a held binding waits before it starts repeating, and how many times
/// a second it repeats after that. The same numbers clients are told to use for
/// typing, so a held binding and a held letter feel the same.
pub const REPEAT_DELAY_MS: i32 = 200;

/// How long a frame may stand before it is drawn again regardless.
///
/// The redraw flag should catch everything; this is what happens when it does
/// not. A second of staleness is a bug worth finding, not a session worth
/// losing, and one frame a second costs nothing next to sixty.
const RENDER_BACKSTOP: Duration = Duration::from_secs(1);
pub const REPEAT_RATE_HZ: i32 = 25;

/// A binding firing over and over while its key is held.
#[derive(Debug)]
pub struct KeyRepeat {
    /// The key holding it open. Only its release ends the repeat, so rolling
    /// onto another key does not silently leave one running.
    pub code: Keycode,
    pub token: RegistrationToken,
}

/// A pointer drag the compositor is handling itself.
///
/// Implemented as state consulted by the input handler rather than as a
/// `PointerGrab`, because a grab's purpose is to intercept events *and still
/// route them*, and here the client deliberately sees nothing for the duration.
/// Pointer focus is cleared when one starts, so no client is left believing the
/// pointer is still inside it. A formal grab would be the right shape if a
/// future gesture needed the client to see the drag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drag {
    pub window: WindowId,
    /// Where the pointer was at the last motion, so each step is a delta.
    pub last: Point<f64, Logical>,
    pub kind: DragKind,
    /// The window a carried one would change places with if it were let go now.
    ///
    /// Tracked as the pointer moves rather than worked out on release, because
    /// it is also what is drawn picked out: you should be able to see where a
    /// window is going to land before you drop it there.
    pub onto: Option<WindowId>,
}

/// The two windows that should change places when a drag is let go.
///
/// `None` for every drag that is not a carry, for a carry dropped over nothing,
/// and for one dropped back on itself -- which is what letting go without having
/// gone anywhere looks like, and must not be mistaken for a rearrangement.
pub fn swap_on_release(drag: Drag) -> Option<(WindowId, WindowId)> {
    if !matches!(drag.kind, DragKind::Carry) {
        return None;
    }
    let onto = drag.onto?;
    (onto != drag.window).then_some((drag.window, onto))
}

/// What a drag is doing to the window it holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragKind {
    Resize {
        /// Which edges follow the pointer. Either may be absent: grabbing along
        /// one edge resizes in that axis alone, and only a corner moves both.
        horizontal: Option<Direction>,
        vertical: Option<Direction>,
    },
    /// The whole window follows the pointer, and its new position is kept.
    ///
    /// A floating window: where it sits is its own, so the drag writes it down.
    Move,
    /// A tiled window carried above the tree.
    ///
    /// Nothing in the layout changes while it is held -- where a tiled window
    /// sits is the layout's to decide, and writing a position down would only be
    /// overruled by the next reflow. Only the picture follows the pointer. On
    /// release it changes places with whatever it was dropped on, which is a
    /// thing the tree *can* say: the two windows swap cells.
    ///
    /// Swapping rather than inserting is deliberate. Dropping a window into a
    /// tree that then has to decide which side of its neighbour it landed on,
    /// and whether that makes a new split, is a great deal of guessing about
    /// intent from a single point; swapping is unambiguous, reversible by doing
    /// it again, and still rearranges the screen substantially -- a window
    /// swapped between a tall pair and a wide one comes out a different shape.
    Carry,
}

/// The mime types a Wayland client has offered, per selection.
///
/// Two of them because the clipboard and the primary selection are separate
/// and a client may own one without the other.
#[derive(Debug, Default)]
pub struct SelectionMimes {
    clipboard: Option<Vec<String>>,
    primary: Option<Vec<String>>,
}

impl SelectionMimes {
    pub fn set(&mut self, target: SelectionTarget, mimes: Option<Vec<String>>) {
        match target {
            SelectionTarget::Clipboard => self.clipboard = mimes,
            SelectionTarget::Primary => self.primary = mimes,
        }
    }

    fn get(&self, target: SelectionTarget) -> Option<Vec<String>> {
        match target {
            SelectionTarget::Clipboard => self.clipboard.clone(),
            SelectionTarget::Primary => self.primary.clone(),
        }
    }
}

/// A connected display and the protocol object advertising it.
#[derive(Debug)]
pub struct OutputEntry {
    pub id: OutputId,
    pub output: Output,
    global: GlobalId,
    /// This display's desktops, sliding past one another.
    ///
    /// One number for the whole display rather than one per window: see
    /// [`crate::motion::Slide`].
    pub slide: crate::motion::Slide,
}

pub struct Irontile {
    pub display_handle: DisplayHandle,
    pub start_time: Instant,
    pub socket_name: String,
    pub running: bool,
    /// Set whenever something changed the layout; the next tick reflows.
    pub dirty: bool,
    /// Set whenever what is on screen should be drawn again.
    ///
    /// Deliberately not the same flag as `dirty`. That one means the layout has
    /// to be recomputed, and anything that reflows eagerly -- mapping a window
    /// does -- clears it before the loop comes round, so a render gated on it
    /// would skip the very frame that was needed and leave the last one on
    /// screen forever. This is set by anything that changes what a frame would
    /// look like, whether or not the layout moved.
    pub redraw: bool,
    /// When a frame was last put on screen, for the backstop below.
    pub last_render: Instant,
    /// Windows still being drawn after the desktop they are on went away.
    ///
    /// Not part of the frame: nothing may find them by asking where a window is,
    /// because they are not anywhere any more. They exist so that changing
    /// desktop can be watched rather than merely noticed, and they are dropped
    /// the moment they have finished leaving.
    pub departing: Vec<irontile_layout::Placement>,
    /// Which desktop each display was last showing, so that a change can be
    /// told from a reflow that happened for any of the other reasons.
    pub showing: HashMap<OutputId, WorkspaceId>,
    /// When animations were last stepped.
    ///
    /// Separate from `last_render` because they answer different questions: one
    /// paces the screen, this one measures how much time an animation should be
    /// charged for. Keeping them apart is what lets animations be advanced from
    /// more than one place -- the event loop and every display's vblank --
    /// without any of them double-counting.
    pub last_advance: Instant,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    /// Held for its global; clients ask through it and are always told
    /// server-side.
    #[allow(dead_code)]
    pub xdg_decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    /// Held for its protocol globals; dropping it would withdraw `wl_output`
    /// and `xdg_output` from clients.
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    /// Lets a client ask for a window to be brought to the front -- the
    /// protocol behind a link opened in a terminal raising the browser that
    /// handles it, and behind an application started twice focusing the copy
    /// that is already running instead of opening another.
    pub xdg_activation_state: XdgActivationState,
    /// Middle-click paste. Held for its global.
    #[allow(dead_code)]
    pub primary_selection_state: PrimarySelectionState,
    /// Reading and setting the clipboard without holding focus, which is the
    /// only way a clipboard manager or a paste helper can work: the ordinary
    /// data device only ever offers the selection to the focused client, so
    /// anything else has to take the focus to read it, and taking the focus
    /// means mapping a window. Both spellings, old and new, because a client
    /// picks whichever it finds and `wl-paste` looks for each in turn.
    #[allow(dead_code)]
    pub wlr_data_control_state: WlrDataControlState,
    #[allow(dead_code)]
    pub ext_data_control_state: ExtDataControlState,
    /// Tells clients how long the seat has been idle, which is what an idle
    /// daemon waits on before dimming, locking or suspending.
    pub idle_notifier: smithay::wayland::idle_notify::IdleNotifierState<Irontile>,
    pub idle_inhibit_state: smithay::wayland::idle_inhibit::IdleInhibitManagerState,
    /// What a Wayland client has put on the clipboard, by target.
    ///
    /// Kept so it can be offered to the X server again when an X11 window
    /// takes the keyboard. `None` is either nothing there or an X11 client
    /// owning it, which are the same thing from here: in both cases there is
    /// nothing of ours to announce.
    pub wayland_selection: crate::state::SelectionMimes,
    /// Whether an X11 window had the keyboard last time focus was settled.
    x11_had_focus: bool,
    /// Whether anything on screen is currently asking to stay awake.
    ///
    /// Kept rather than recomputed because the display timeout asks every
    /// pass of the event loop, and the answer involves walking every inhibitor
    /// against every placement.
    pub idle_inhibited: bool,
    /// When to stop driving the displays, and whether they are stopped.
    pub blanking: crate::power::Blanking,
    /// Surfaces asking the session to stay awake.
    ///
    /// Held rather than acted on directly: an inhibitor only counts while its
    /// surface is actually on screen, and a video paused on a desktop you are
    /// not looking at should not keep the display lit.
    pub idle_inhibitors: std::collections::HashSet<WlSurface>,
    /// Lets clients name a cursor instead of supplying a buffer for it. Held
    /// for its global.
    #[allow(dead_code)]
    pub cursor_shape_state: CursorShapeManagerState,
    /// pointer-constraints and relative-pointer globals; see `constraint.rs`.
    #[allow(dead_code)]
    pub pointer_constraints_state: smithay::wayland::pointer_constraints::PointerConstraintsState,
    #[allow(dead_code)]
    pub relative_pointer_state: smithay::wayland::relative_pointer::RelativePointerManagerState,
    /// Lets a client be told the exact scale of the display it is on, rather
    /// than the whole number `wl_output` is limited to. Held for its global.
    #[allow(dead_code)]
    pub fractional_scale_state: FractionalScaleManagerState,
    pub session_lock_state: smithay::wayland::session_lock::SessionLockManagerState,
    /// Set while the session is locked. See [`crate::lock`].
    pub session_lock: Option<crate::lock::Lock>,
    /// Screenshots that have been asked for and not yet taken.
    pub screencopy: crate::screencopy::Screencopy,
    /// The mark drawn while something is copying the screen. Held here rather
    /// than inside `Screencopy` so the two can be borrowed at once: the copy
    /// is served from the same element list the mark is drawn into.
    pub indicator: crate::indicator::Indicator,
    /// Required alongside fractional scale: a client rendering at 1.5x has no
    /// way to say how large the result should be without it. Held for its
    /// global.
    #[allow(dead_code)]
    pub viewporter_state: smithay::wayland::viewporter::ViewporterState,
    pub popups: PopupManager,
    pub seat: Seat<Self>,
    /// Connected displays, paired with the protocol object each is advertised
    /// through. The layout engine's arrangement is the source of truth; these
    /// exist so clients can be told about them.
    pub outputs: Vec<OutputEntry>,
    pub peers: crate::ipc::Peers,

    pub layout: Layout,
    pub windows: Registry,
    /// The most recent frame, kept so rendering and hit-testing agree with what
    /// clients were last configured for.
    /// The displays as the backend described them, before work areas.
    pub arrangement: Vec<OutputSpec>,
    pub placements: Frame,
    pub config: Config,
    /// Where the configuration came from, so a reload reads the same file.
    pub config_path: std::path::PathBuf,
    /// Set while the pointer is resizing a window.
    pub drag: Option<Drag>,
    /// Total travel of a swipe in progress, if it has the right number of
    /// fingers. `None` means no swipe is being followed.
    pub swipe: Option<(f64, f64)>,
    /// The binding currently repeating, if a key is being held down.
    pub repeat: Option<KeyRepeat>,
    /// Children started and not yet waited for. See [`Irontile::spawn`].
    children: std::cell::RefCell<Vec<std::process::Child>>,
    /// Kept so that a held binding can drive itself from a timer. Holding a key
    /// produces no further events -- repeat is the compositor's job, and for a
    /// binding it cannot be handed to the client the way typing is.
    pub loop_handle: LoopHandle<'static, Irontile>,
    /// The renderer, if there is one. Kept here rather than in the backend's
    /// event loop so that a client's dmabuf can be imported the moment it
    /// arrives.
    pub backend: Backend,
    pub dmabuf_state: DmabufState,
    /// Present once a backend with a renderer has advertised its formats.
    #[allow(dead_code)]
    pub dmabuf_global: Option<DmabufGlobal>,
    /// Where pointer images come from. Only a backend that has to draw its own
    /// pointer uses it.
    pub cursor: crate::cursor::CursorSource,
    /// What the focused client last asked the pointer to look like.
    pub cursor_status: smithay::input::pointer::CursorImageStatus,
    /// A pointer image the compositor is imposing, whatever the client asked
    /// for.
    ///
    /// Resizing is the compositor's gesture, not the window's, so the window
    /// has no way to know it should be showing a resize arrow -- and over the
    /// gap between two windows there is no client to ask. Set while the pointer
    /// is on an edge it could grab, and for as long as a drag lasts.
    pub cursor_hint: Option<smithay::input::pointer::CursorIcon>,
    /// The X server and its window manager, once started. `None` on a session
    /// where Xwayland could not be started, which is a session that runs every
    /// Wayland client and no X11 one.
    pub xwayland: Option<crate::xwayland::Xwayland>,
    /// Surfaces whose layer surface has been destroyed and which may still
    /// commit afterwards. See [`Irontile::new_surface`].
    pub layer_gone: std::collections::HashSet<WlSurface>,
    /// X11 windows the tree does not place: menus, tooltips, drag icons. They
    /// are drawn where they put themselves, above everything the tree placed.
    pub unmanaged: Vec<smithay::xwayland::X11Surface>,
    /// Held for its global, which is how Xwayland associates an X11 window with
    /// the wl_surface it made for it.
    #[allow(dead_code)]
    pub xwayland_shell_state: smithay::wayland::xwayland_shell::XWaylandShellState,
}

/// Hand-written because much of the protocol state smithay holds is not
/// `Debug`, and because the useful summary of a compositor is what it is
/// managing, not every delegate it owns.
impl std::fmt::Debug for Irontile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Irontile")
            .field("socket", &self.socket_name)
            .field("outputs", &self.outputs.len())
            .field("workspaces", &self.layout.workspaces().count())
            .field("placements", &self.placements.placements.len())
            .field("focused", &self.layout.focused_window())
            .field("backend", &self.backend)
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

impl Irontile {
    pub fn new(
        display_handle: DisplayHandle,
        socket_name: String,
        config: Config,
        config_path: std::path::PathBuf,
        loop_handle: LoopHandle<'static, Irontile>,
    ) -> Self {
        let dh = &display_handle;
        let mut seat_state = SeatState::new();
        let seat = seat_state.new_wl_seat(dh, "irontile");
        let layout_config = config.layout;
        let config_cursor = config.cursor.clone();

        // Built before the rest because both data-control globals are told
        // about it: without it they would carry the clipboard and not the
        // middle-click selection, and a paste helper would quietly get one of
        // the two.
        let primary_selection_state = PrimarySelectionState::new::<Self>(dh);
        // Every client, which is what this protocol is for and worth saying
        // out loud: it hands any client the clipboard without focus and
        // without the user doing anything. There is no way to offer it to
        // clipboard managers alone -- a compositor cannot tell one from
        // anything else that asks -- so the choice is this or no clipboard
        // manager, no paste helper, and a blank window every time something
        // reaches for the clipboard.
        let wlr_data_control_state =
            WlrDataControlState::new::<Self, _>(dh, Some(&primary_selection_state), |_| true);
        let ext_data_control_state =
            ExtDataControlState::new::<Self, _>(dh, Some(&primary_selection_state), |_| true);

        Self {
            display_handle: display_handle.clone(),
            start_time: Instant::now(),
            socket_name,
            running: true,
            dirty: true,
            redraw: true,
            last_render: Instant::now(),
            departing: Vec::new(),
            showing: HashMap::new(),
            last_advance: Instant::now(),
            compositor_state: CompositorState::new::<Self>(dh),
            xdg_shell_state: XdgShellState::new::<Self>(dh),
            layer_shell_state: WlrLayerShellState::new::<Self>(dh),
            xdg_decoration_state: XdgDecorationState::new::<Self>(dh),
            shm_state: ShmState::new::<Self>(dh, Vec::new()),
            output_manager_state: OutputManagerState::new_with_xdg_output::<Self>(dh),
            seat_state,
            data_device_state: DataDeviceState::new::<Self>(dh),
            xdg_activation_state: XdgActivationState::new::<Self>(dh),
            primary_selection_state,
            wlr_data_control_state,
            ext_data_control_state,
            idle_notifier: smithay::wayland::idle_notify::IdleNotifierState::new(
                dh,
                loop_handle.clone(),
            ),
            idle_inhibit_state: smithay::wayland::idle_inhibit::IdleInhibitManagerState::new::<Self>(
                dh,
            ),
            idle_inhibitors: std::collections::HashSet::new(),
            idle_inhibited: false,
            wayland_selection: crate::state::SelectionMimes::default(),
            x11_had_focus: false,
            blanking: crate::power::Blanking::new(
                config.power.display_off_after,
                std::time::Instant::now(),
            ),
            cursor_shape_state: CursorShapeManagerState::new::<Self>(dh),
            pointer_constraints_state:
                smithay::wayland::pointer_constraints::PointerConstraintsState::new::<Self>(dh),
            relative_pointer_state:
                smithay::wayland::relative_pointer::RelativePointerManagerState::new::<Self>(dh),
            fractional_scale_state: FractionalScaleManagerState::new::<Self>(dh),
            session_lock_state: smithay::wayland::session_lock::SessionLockManagerState::new::<
                Self,
                _,
            >(
                dh,
                // Any client may lock. A compositor has no way to tell the lock
                // screen it was configured with from anything else asking, and
                // refusing everything would mean no lock at all.
                |_| true,
            ),
            session_lock: None,
            screencopy: crate::screencopy::Screencopy::new(dh),
            indicator: crate::indicator::Indicator::default(),
            viewporter_state: smithay::wayland::viewporter::ViewporterState::new::<Self>(dh),
            popups: PopupManager::default(),
            seat,
            outputs: Vec::new(),
            peers: crate::ipc::Peers::default(),
            layout: Layout::new(layout_config),
            windows: Registry::default(),
            arrangement: Vec::new(),
            placements: Frame::default(),
            config,
            config_path,
            drag: None,
            swipe: None,
            repeat: None,
            children: std::cell::RefCell::new(Vec::new()),
            loop_handle,
            backend: Backend::Headless,
            dmabuf_state: DmabufState::new(),
            dmabuf_global: None,
            cursor: crate::cursor::CursorSource::new(&config_cursor.theme, config_cursor.size),
            cursor_status: smithay::input::pointer::CursorImageStatus::default_named(),
            cursor_hint: None,
            xwayland: None,
            layer_gone: std::collections::HashSet::new(),
            unmanaged: Vec::new(),
            xwayland_shell_state: smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(
                dh,
            ),
        }
    }

    /// Advertises the buffer formats the renderer accepts.
    ///
    /// Called once a backend has its renderer. Without this clients fall back
    /// to shared memory, which means every frame is drawn on the CPU and copied.
    pub fn advertise_dmabuf(&mut self) {
        let Some(formats) = self.backend.dmabuf_formats() else {
            tracing::info!("no renderer; clients will use shared memory");
            return;
        };
        let count = formats.iter().count();

        // Version 4 of the protocol carries feedback naming the device to
        // allocate on. Without it a client has no way to pick a GPU and falls
        // back to shared memory, so this is the difference between clients
        // rendering on the GPU and rendering on the CPU.
        let global = match self.backend.dmabuf_main_device() {
            Some(device) => {
                match DmabufFeedbackBuilder::new(device, formats.clone()).build() {
                    Ok(feedback) => {
                        tracing::info!(formats = count, device, "advertising dmabuf with feedback");
                        self.dmabuf_state
                            .create_global_with_default_feedback::<Self>(
                                &self.display_handle,
                                &feedback,
                            )
                    }
                    Err(err) => {
                        // Falling back still works; clients just cannot tell
                        // which GPU to use.
                        tracing::warn!(%err, "could not build dmabuf feedback");
                        self.dmabuf_state
                            .create_global::<Self>(&self.display_handle, formats)
                    }
                }
            }
            None => {
                tracing::info!(formats = count, "advertising dmabuf");
                self.dmabuf_state
                    .create_global::<Self>(&self.display_handle, formats)
            }
        };
        self.dmabuf_global = Some(global);
    }

    /// The pointer image to draw on a display, and where its hotspot sits.
    ///
    /// `None` means the client asked for no pointer at all, or is drawing one
    /// itself through a surface, which the renderer handles separately.
    pub fn cursor_image(&mut self, scale: f64) -> Option<crate::cursor::CursorImage> {
        use smithay::input::pointer::CursorImageStatus;
        // What the compositor is doing outranks what the window last asked for.
        if let Some(icon) = self.cursor_hint {
            return Some(self.cursor.image(icon, scale));
        }
        match self.cursor_status.clone() {
            CursorImageStatus::Hidden => None,
            CursorImageStatus::Named(icon) => Some(self.cursor.image(icon, scale)),
            // A surface is composited from its own buffer, not from a theme.
            CursorImageStatus::Surface(_) => None,
        }
    }

    /// The surface a client is drawing the pointer with, and its hotspot.
    pub fn cursor_surface(&self) -> Option<(WlSurface, (i32, i32))> {
        use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData};
        // A client drawing its own pointer still does not get to draw one for a
        // gesture that is not its own.
        if self.cursor_hint.is_some() {
            return None;
        }
        let CursorImageStatus::Surface(surface) = &self.cursor_status else {
            return None;
        };
        if !surface.alive() {
            return None;
        }
        let hotspot = smithay::wayland::compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<CursorImageSurfaceData>()
                .map(|data| {
                    let attrs = data.lock().unwrap();
                    (attrs.hotspot.x, attrs.hotspot.y)
                })
                .unwrap_or((0, 0))
        });
        Some((surface.clone(), hotspot))
    }

    /// Re-reads the configuration file.
    ///
    /// A configuration that fails to load leaves the running one in place. The
    /// alternative -- exiting over a typo -- would take the session with it.
    pub fn reload_config(&mut self) {
        match Config::load_from(&self.config_path) {
            Ok(config) => {
                if config.cursor != self.config.cursor {
                    self.cursor =
                        crate::cursor::CursorSource::new(&config.cursor.theme, config.cursor.size);
                }
                self.layout.set_config(config.layout);
                // Restarts the countdown, so shortening the timeout cannot
                // blank the screen the file is being edited on.
                self.blanking
                    .set_timeout(config.power.display_off_after, std::time::Instant::now());
                self.config = config;
                self.dirty = true;
                tracing::info!("configuration reloaded");
            }
            Err(err) => tracing::error!(%err, "keeping the running configuration"),
        }
    }

    /// Replaces the set of connected displays.
    ///
    /// This is the one path by which displays appear, move, resize or go away,
    /// for every backend. It keeps the protocol objects clients see in step
    /// with the arrangement the layout engine works from.
    pub fn configure_outputs(&mut self, specs: &[OutputSpec]) -> Vec<Event> {
        let specs = &self.arrange(specs);
        // Withdraw displays that are gone, so clients stop referring to them.
        let keep: Vec<OutputId> = specs.iter().map(|s| s.id).collect();
        self.outputs.retain(|entry| {
            if keep.contains(&entry.id) {
                return true;
            }
            self.display_handle
                .remove_global::<Irontile>(entry.global.clone());
            false
        });

        for spec in specs {
            let mode = Mode {
                size: (spec.physical.w, spec.physical.h).into(),
                refresh: spec.refresh,
            };
            let entry = match self.outputs.iter().find(|e| e.id == spec.id) {
                Some(entry) => entry,
                None => {
                    // Adopted when the backend made one, so that a display has
                    // exactly one `Output` and every part of the compositor
                    // reads the same scale from it.
                    let output = spec.output.clone().unwrap_or_else(|| {
                        Output::new(
                            spec.name.clone(),
                            PhysicalProperties {
                                size: (0, 0).into(),
                                subpixel: Subpixel::Unknown,
                                make: "irontile".into(),
                                model: spec.name.clone(),
                            },
                        )
                    });
                    let global = output.create_global::<Irontile>(&self.display_handle);
                    self.outputs.push(OutputEntry {
                        id: spec.id,
                        output,
                        global,
                        slide: crate::motion::Slide::default(),
                    });
                    self.outputs.last().expect("just pushed")
                }
            };
            entry.output.change_current_state(
                Some(mode),
                Some(spec.transform),
                Some(smithay::output::Scale::Fractional(spec.scale)),
                Some((spec.position.x, spec.position.y).into()),
            );
            entry.output.set_preferred(mode);
        }

        self.arrangement = specs.to_vec();
        let events = self.publish_outputs();
        self.number_unnamed_workspaces();
        events
    }

    /// Hands the layout engine the current displays and their work areas.
    ///
    /// The work area is a display minus whatever layer-shell surfaces have
    /// reserved on it, which is why this is separate from `configure_outputs`:
    /// a bar appearing changes the work area without changing the arrangement.
    pub fn publish_outputs(&mut self) -> Vec<Event> {
        let layout_outputs: Vec<LayoutOutput> = self
            .arrangement
            .iter()
            .map(|spec| {
                let logical = spec.logical();
                let mut output = LayoutOutput::new(spec.id, spec.name.clone(), logical);
                if let Some(entry) = self.outputs.iter().find(|e| e.id == spec.id) {
                    let mut map = smithay::desktop::layer_map_for_output(&entry.output);
                    // The zone is only recomputed when the map is arranged, and
                    // it is derived from the display's size. Reading it without
                    // arranging returns the zone for whatever size the display
                    // was when the map was first built, which is wrong the
                    // moment a display is resized.
                    map.arrange();
                    let zone = map.non_exclusive_zone();
                    // The zone is relative to its display; the layout engine
                    // works in one global coordinate space.
                    output.work_area = Rect::new(
                        logical.x + zone.loc.x,
                        logical.y + zone.loc.y,
                        zone.size.w,
                        zone.size.h,
                    );
                }
                output
            })
            .collect();
        let events = self.layout.reconfigure_outputs(layout_outputs);
        self.dirty = true;
        self.peers.broadcast(&events);
        events
    }

    /// Applies the configured settings to a set of displays and decides where
    /// the ones without a position go.
    ///
    /// Displays with an explicit position keep it, and the rest are laid end to
    /// end to the right of everything placed. That ordering matters: plugging
    /// in a monitor should never shift one the user has already positioned.
    pub fn arrange(&self, specs: &[OutputSpec]) -> Vec<OutputSpec> {
        let mut out: Vec<OutputSpec> = Vec::with_capacity(specs.len());
        let mut unplaced: Vec<usize> = Vec::new();

        for spec in specs {
            let mut spec = spec.clone();
            let mut placed = false;
            if let Some(config) = self.config.output(&spec.name) {
                if !config.enabled {
                    // A display turned off in the configuration is not part of
                    // the arrangement at all; the layout engine never sees it.
                    continue;
                }
                if let Some(scale) = config.scale {
                    spec.scale = scale;
                }
                if let Some(transform) = config.transform {
                    spec.transform = transform_of(transform);
                }
                if let Some((x, y)) = config.position {
                    spec.position = LayoutPoint::new(x, y);
                    placed = true;
                }
            }
            if !placed {
                unplaced.push(out.len());
            }
            out.push(spec);
        }

        let mut next_x = out
            .iter()
            .enumerate()
            .filter(|(i, _)| !unplaced.contains(i))
            .map(|(_, spec)| spec.logical().right())
            .max()
            .unwrap_or(0);
        for index in unplaced {
            let spec = &mut out[index];
            spec.position = LayoutPoint::new(next_x, 0);
            next_x += spec.logical().w;
        }
        out
    }

    /// The protocol object for a display.
    pub fn smithay_output(&self, id: OutputId) -> Option<&Output> {
        self.outputs.iter().find(|e| e.id == id).map(|e| &e.output)
    }

    /// The protocol object for the focused display.
    pub fn focused_smithay_output(&self) -> Option<&Output> {
        self.layout
            .focused_output()
            .and_then(|id| self.smithay_output(id))
            .or_else(|| self.outputs.first().map(|e| &e.output))
    }

    /// Gives every unnamed desktop the lowest free number.
    ///
    /// A desktop the layout engine created on its own -- the first one on a
    /// display, or the replacement left behind when a desktop is moved away --
    /// would otherwise have no name, and so no way to reach it by number.
    fn number_unnamed_workspaces(&mut self) {
        let unnamed: Vec<_> = self
            .layout
            .workspaces()
            .filter(|w| w.name.is_none())
            .map(|w| w.id)
            .collect();
        for ws in unnamed {
            let Some(number) =
                (1..=999).find(|n| self.layout.workspace_named(&n.to_string()).is_none())
            else {
                break;
            };
            let _ = self.layout.rename_workspace(ws, Some(number.to_string()));
        }
    }

    /// Resolves a desktop number to an id, creating the desktop on first use.
    ///
    /// The layout engine addresses desktops by id and knows nothing about
    /// numbering; numeric names are layered on here, which is what makes
    /// "switch to workspace 4" work without the engine having a fixed set of
    /// numbered slots.
    pub fn workspace_by_number(&mut self, number: u32) -> WorkspaceId {
        let name = number.to_string();
        if let Some(ws) = self.layout.workspace_named(&name) {
            return ws.id;
        }
        let workspace = self.layout.create_workspace(Some(name));
        // This does not go through `dispatch`, so the event has to be raised
        // here; a subscriber that missed it would never learn the desktop
        // exists.
        self.peers
            .broadcast(&[Event::WorkspaceCreated { workspace }]);
        workspace
    }

    /// The desktop `step` places along from the one on screen.
    ///
    /// Counted by number rather than by walking the desktops that exist, so a
    /// swipe past the last one makes the next -- the same as pressing its
    /// number would. Desktops are numbered from one, so stepping back from the
    /// first stays there rather than wrapping round to somewhere unexpected.
    pub fn workspace_step(&mut self, step: i32) -> WorkspaceId {
        let current = self
            .layout
            .focused_output()
            .and_then(|output| self.layout.active_workspace(output))
            .and_then(|id| self.layout.workspaces().find(|ws| ws.id == id))
            .and_then(|ws| ws.name.as_deref())
            .and_then(|name| name.parse::<i32>().ok())
            .unwrap_or(1);
        self.workspace_by_number(current.saturating_add(step).max(1) as u32)
    }

    /// Applies a command, reporting the resulting events.
    pub fn apply(&mut self, command: Command) -> Vec<Event> {
        match self.try_apply(command) {
            Ok(events) => events,
            // A binding pressed with nothing focused is a no-op, not a fault.
            Err(LayoutError::UnknownWindow(_)) => Vec::new(),
            Err(err) => {
                tracing::warn!(%err, "layout rejected a command");
                Vec::new()
            }
        }
    }

    /// Applies a command, surfacing a rejection so the control socket can
    /// report it rather than swallowing it.
    pub fn try_apply(&mut self, command: Command) -> Result<Vec<Event>, LayoutError> {
        // A display change has to go through `configure_outputs`, which also
        // creates and withdraws the protocol objects clients see. Letting it
        // reach the layout engine directly would leave the two disagreeing
        // about which displays exist.
        if let Command::ReconfigureOutputs { outputs } = &command {
            let specs: Vec<OutputSpec> = outputs
                .iter()
                .map(|o| {
                    // A caller naming displays over the socket describes them
                    // in logical terms, which is the only space it knows about.
                    OutputSpec::new(o.id, o.name.clone(), Size::new(o.logical.w, o.logical.h))
                        .at(LayoutPoint::new(o.logical.x, o.logical.y))
                })
                .collect();
            return Ok(self.configure_outputs(&specs));
        }

        let events = dispatch(&mut self.layout, command)?;
        if !events.is_empty() {
            self.dirty = true;
        }
        for event in &events {
            tracing::debug!(?event);
        }
        if events
            .iter()
            .any(|e| matches!(e, Event::WorkspaceCreated { .. }))
        {
            self.number_unnamed_workspaces();
        }
        // Subscribers see events from key bindings and from the socket alike.
        self.peers.broadcast(&events);
        Ok(events)
    }

    /// The rectangle the client's own surface occupies, once the border quad
    /// drawn behind it is accounted for.
    pub fn content_rect(&self, cell: Rect, kind: PlacementKind) -> Rect {
        match kind {
            // A fullscreen window covers the display outright; a border would
            // make it not fullscreen.
            PlacementKind::Fullscreen => cell,
            _ => cell.inset(self.config.theme.border_width),
        }
    }

    /// Recomputes the frame and pushes it out to clients.
    ///
    /// Configures are sent through `send_pending_configure`, which is a no-op
    /// when nothing about a window actually changed, so this is safe to call
    /// whenever anything might have moved.
    pub fn reflow(&mut self) {
        self.dirty = false;
        let computed = frame(&self.layout);

        // Configure every window the tree placed, including ones that have not
        // drawn yet: telling a new window its cell before it paints is what
        // stops it painting at the wrong size and then snapping.
        for placement in &computed.placements {
            self.configure(placement);
        }

        // What is actually on screen, though, is only what has drawn. Filtering
        // once here rather than at render time keeps hit testing and the
        // control socket agreeing with the display.
        let next = Frame {
            placements: computed
                .placements
                .into_iter()
                .filter(|p| !self.windows.is_unmapped(p.window))
                .collect(),
            focused: computed.focused,
        };

        if next != self.placements {
            for p in &next.placements {
                tracing::debug!(
                    window = p.window.0,
                    workspace = p.workspace.0,
                    kind = ?p.kind,
                    focused = p.focused,
                    rect = format!("{}x{}+{}+{}", p.rect.w, p.rect.h, p.rect.x, p.rect.y),
                    "placed"
                );
            }
        }
        // Before the frame is replaced, because what is leaving a display and
        // what is arriving on it is the difference between the two frames.
        self.begin_slides(&next);
        self.placements = next;
        // Everything that sets `dirty` arrives here, so this one line covers
        // every layout change without having to find them all.
        self.redraw = true;
        // Before the borders, which are sized from where a window is being
        // drawn rather than from where it is going.
        self.sync_motion();
        self.sync_borders();
        self.sync_surface_outputs();
        self.refresh_keyboard_focus();
        self.raise_focused_x11();
        // What is on screen decides which inhibitors count, so this belongs
        // wherever that changes rather than only where one is created.
        self.refresh_idle_inhibit();
    }

    /// Tells one client the cell it has been given.
    fn configure(&self, placement: &irontile_layout::Placement) {
        let Some(window) = self.windows.window(placement.window) else {
            return;
        };
        let content = self.content_rect(placement.rect, placement.kind);
        let fullscreen = placement.kind == PlacementKind::Fullscreen;
        match window.underlying_surface() {
            smithay::desktop::WindowSurface::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
                    state.size = Some((content.w.max(1), content.h.max(1)).into());
                    // Every edge is tiled: the client is not free to resize itself
                    // and should square off its corners.
                    state.states.set(State::TiledLeft);
                    state.states.set(State::TiledRight);
                    state.states.set(State::TiledTop);
                    state.states.set(State::TiledBottom);
                    if fullscreen {
                        state.states.set(State::Fullscreen);
                    } else {
                        state.states.unset(State::Fullscreen);
                    }
                    if placement.focused {
                        state.states.set(State::Activated);
                    } else {
                        state.states.unset(State::Activated);
                    }
                });
                toplevel.send_pending_configure();
            }
            // X11 has no configure to hold pending and no double buffering of
            // it: each of these is a request on the wire, sent now. The
            // position goes with the size, because an X11 window is placed in
            // the one coordinate space every screen shares rather than being
            // told a size and positioned by the compositor.
            smithay::desktop::WindowSurface::X11(surface) => {
                let rect = smithay::utils::Rectangle::new(
                    (content.x, content.y).into(),
                    (content.w.max(1), content.h.max(1)).into(),
                );
                if surface.is_fullscreen() != fullscreen {
                    let _ = surface.set_fullscreen(fullscreen);
                }
                if surface.is_activated() != placement.focused {
                    let _ = surface.set_activated(placement.focused);
                }
                if surface.geometry() != rect {
                    let _ = surface.configure(Some(rect));
                }
            }
        }
    }

    /// The topmost layer surface asking for the keyboard, if any.
    ///
    /// Overlay before top before the rest, so a launcher drawn over a bar is
    /// the one that receives what is typed.
    fn keyboard_layer(&self) -> Option<smithay::desktop::LayerSurface> {
        use smithay::wayland::shell::wlr_layer::Layer;
        for wanted in [Layer::Overlay, Layer::Top, Layer::Bottom, Layer::Background] {
            for entry in &self.outputs {
                let map = smithay::desktop::layer_map_for_output(&entry.output);
                if let Some(layer) = map
                    .layers()
                    .rev()
                    .find(|l| l.layer() == wanted && l.can_receive_keyboard_focus())
                {
                    return Some(layer.clone());
                }
            }
        }
        None
    }

    /// The scale of the display a surface is being shown on.
    ///
    /// Falls back to the focused display, which is where a surface that is not
    /// placed yet -- one still waiting for its first buffer -- will appear.
    fn scale_for_surface(&self, surface: &WlSurface) -> f64 {
        // A layer surface belongs to a display outright rather than through a
        // placement, and it asks this the moment it binds the object -- before
        // it has drawn anything, and so before it appears in any placement.
        if let Some(entry) = self.outputs.iter().find(|entry| {
            layer_map_for_output(&entry.output)
                .layer_for_surface(surface, smithay::desktop::WindowSurfaceType::ALL)
                .is_some()
        }) {
            return display_scale(&entry.output);
        }
        let output = self
            .windows
            .find(surface)
            .and_then(|(id, _)| {
                self.placements
                    .placements
                    .iter()
                    .find(|p| p.window == id)
                    .map(|p| p.output)
            })
            .or_else(|| self.layout.focused_output());
        output
            .and_then(|id| self.smithay_output(id))
            .map(|output| output.current_scale().fractional_scale())
            .unwrap_or(1.0)
    }

    /// Tells each window which display it is on, and at what scale.
    ///
    /// Without the enter event a client has no idea which display it is on and
    /// so renders at scale one, which the compositor then has to resample. This
    /// is what makes a window sharp on a scaled display rather than merely the
    /// right size.
    fn sync_surface_outputs(&self) {
        for entry in &self.outputs {
            let scale = display_scale(&entry.output);

            // Panels first. A layer surface is on exactly the display that owns
            // it, so it is told so outright -- and without that a bar renders
            // at scale one and is resampled, which is the one thing a bar full
            // of text cannot afford.
            let layers: Vec<_> = {
                // One guard: taking the map again while it is already held is a
                // panic, not a borrow error.
                let map = layer_map_for_output(&entry.output);
                map.layers()
                    .filter_map(|layer| {
                        let size = map.layer_geometry(layer)?.size;
                        Some((layer.wl_surface().clone(), size))
                    })
                    // A panel between sizes has no rectangle for a moment, and
                    // saying so would tell it that it has left the display it
                    // is sitting on. It has not: a layer surface belongs to the
                    // display that owns it for as long as it is mapped, and
                    // going quiet for a frame says nothing untrue.
                    //
                    // A client that hears "you have left" believes it, and a
                    // toolkit that sizes itself as a share of its monitor then
                    // has no monitor to take a share of.
                    .filter(|(_, size)| size.w > 0 && size.h > 0)
                    .collect()
            };
            for (surface, size) in layers {
                smithay::desktop::utils::output_update(
                    &entry.output,
                    Some(smithay::utils::Rectangle::from_size(size)),
                    &surface,
                );
                smithay::wayland::compositor::with_states(&surface, |states| {
                    with_fractional_scale(states, |fractional| {
                        fractional.set_preferred_scale(scale);
                    });
                });
            }

            for placement in &self.placements.placements {
                let Some(window) = self.windows.window(placement.window) else {
                    continue;
                };
                let Some(surface) = window.toplevel().map(|t| t.wl_surface().clone()) else {
                    continue;
                };
                // The overlap is given in surface-local coordinates, so a
                // window on this display covers all of itself and a window
                // elsewhere covers none of it.
                let overlap = (placement.output == entry.id).then(|| {
                    smithay::utils::Rectangle::from_size(
                        (placement.rect.w, placement.rect.h).into(),
                    )
                });
                smithay::desktop::utils::output_update(&entry.output, overlap, &surface);

                if placement.output == entry.id {
                    smithay::wayland::compositor::with_states(&surface, |states| {
                        with_fractional_scale(states, |fractional| {
                            fractional.set_preferred_scale(scale);
                        });
                    });
                }
            }
        }
    }

    /// Every panel and overlay on screen, bottom stratum first.
    ///
    /// A layer surface is neither a window nor a display, so nothing else
    /// reported here describes one -- which leaves a bar or a notification that
    /// fails to appear with nothing to look at but the screen it is not on.
    pub fn layer_infos(&self) -> Vec<irontile_ipc::LayerInfo> {
        use irontile_ipc::{LayerInfo, LayerKind};
        use smithay::wayland::shell::wlr_layer::{ExclusiveZone, KeyboardInteractivity, Layer};

        let mut out = Vec::new();
        for spec in &self.arrangement {
            let Some(entry) = self.outputs.iter().find(|e| e.id == spec.id) else {
                continue;
            };
            let area = spec.logical();
            let map = layer_map_for_output(&entry.output);
            for layer in map.layers() {
                let Some(geometry) = map.layer_geometry(layer) else {
                    continue;
                };
                // A panel that has unmapped itself keeps its place in the map
                // with nothing in it. It is not on screen, and reporting it as
                // though it were is how "it never opened again" reads as "it is
                // still open".
                if geometry.size.w <= 0 || geometry.size.h <= 0 {
                    continue;
                }
                let state = layer.cached_state();
                out.push(LayerInfo {
                    namespace: layer.namespace().to_owned(),
                    layer: match state.layer {
                        Layer::Background => LayerKind::Background,
                        Layer::Bottom => LayerKind::Bottom,
                        Layer::Top => LayerKind::Top,
                        Layer::Overlay => LayerKind::Overlay,
                    },
                    output: spec.id,
                    // The map works in its display's coordinates; everything
                    // reported over the socket is in the shared one.
                    rect: Rect::new(
                        area.x + geometry.loc.x,
                        area.y + geometry.loc.y,
                        geometry.size.w,
                        geometry.size.h,
                    ),
                    // Neutral means "leave me where the others put me" and
                    // DontCare means "ignore everyone else"; neither reserves
                    // anything, which is what this number is about.
                    exclusive: match state.exclusive_zone {
                        ExclusiveZone::Exclusive(n) => n as i32,
                        ExclusiveZone::Neutral | ExclusiveZone::DontCare => 0,
                    },
                    keyboard: !matches!(state.keyboard_interactivity, KeyboardInteractivity::None),
                });
            }
        }
        out
    }

    /// Brings each window's border strips in line with the frame.
    ///
    /// Done here rather than while rendering because the buffers have to be
    /// mutated, and because their commit counters are what tell damage tracking
    /// a border changed colour. Focus moving changes nothing else about the
    /// elements, so without this the highlight stays where it was.
    fn sync_borders(&mut self) {
        let width = self.config.theme.border_width;
        let focused = self.config.theme.border_focused.clone();
        let unfocused = self.config.theme.border_unfocused.clone();
        // While a window is being carried, the one it would change places with
        // is picked out the way a focused window is. Nothing else is focused at
        // that moment -- the carried window took focus when it was picked up --
        // so this reads as "here", not as a second focused window.
        let onto = self.drag.and_then(|drag| drag.onto);
        let carried = self.dragged();
        let opening = self.config.animation.open_style;
        // Windows on a desktop that is sliding away still have a frame around
        // them, and it has to travel with them: a border left behind at the
        // cell would be a rectangle drawn around nothing.
        for placement in self
            .placements
            .placements
            .iter()
            .chain(self.departing.iter())
        {
            let Some(entry) = self.windows.get_mut(placement.window) else {
                continue;
            };
            // A fullscreen window has no border at all, so it owns no strips.
            let fullscreen = placement.kind == PlacementKind::Fullscreen;
            let visible = !fullscreen && width > 0;
            // Where the window is being drawn this frame, not where it is headed,
            // so the strips travel with it -- and around where it is actually
            // drawn, so that a window leaning or arriving takes its frame with
            // it. The same question the renderer asks, asked the same way, or
            // the strips would be sized for one rectangle and drawn around
            // another.
            let (drawn, _) = crate::motion::drawn(
                entry.rect.now(),
                width,
                fullscreen,
                (Some(placement.window) == carried).then(|| entry.rect.velocity()),
                (opening, entry.open.value()),
            );
            let cell = drawn.frame;
            // Split into pieces if *either* end of the fade is a gradient: a
            // border crossing from a gradient to a flat colour is a gradient all
            // the way until it arrives.
            let graded = !focused.is_solid() || !unfocused.is_solid();
            let segments = if visible {
                crate::render::border_segments(cell, width, graded)
            } else {
                Vec::new()
            };
            entry
                .border
                .resize_with(segments.len(), SolidColorBuffer::default);
            // Focus arrives as a number between the two paints rather than as a
            // choice of one, so the border crosses from one to the other instead
            // of switching. A drop target is picked out outright: it is not
            // becoming focused, it is being pointed at.
            let towards = if Some(placement.window) == onto {
                1.0
            } else {
                entry.focus.value()
            };
            for (buffer, rect) in entry.border.iter_mut().zip(&segments) {
                let color = crate::motion::mix(
                    crate::render::segment_color(&unfocused, cell, *rect),
                    crate::render::segment_color(&focused, cell, *rect),
                    towards,
                );
                buffer.update((rect.w.max(0), rect.h.max(0)), color);
            }
        }
    }

    fn refresh_keyboard_focus(&mut self) {
        self.settle_keyboard_focus();
        // After focus has settled, whatever it settled on: an X11 window that
        // has just taken the keyboard is owed the clipboard again.
        self.offer_selection_to_new_x11_focus();
        // Constraints are only active while their client has keyboard focus.
        // Not done in `focus_changed`: smithay calls that with the keyboard
        // lock held, and checking focus there would deadlock.
        self.settle_pointer_constraint();
    }

    fn settle_keyboard_focus(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // A popup grab owns the keyboard for as long as it lasts; stealing it
        // back on the next reflow would dismiss the menu the user just opened.
        if keyboard.is_grabbed() {
            return;
        }
        // A locked session gives the keyboard to the lock screen and to nothing
        // else. This is the whole guarantee, so it is checked before anything
        // that could outrank it -- and it holds even when the locker has drawn
        // nothing yet, because a keystroke reaching a window behind a
        // half-drawn lock screen is exactly what must not happen.
        if let Some(lock) = &self.session_lock {
            let target = lock
                .keyboard_target()
                .cloned()
                .map(crate::focus::KeyboardFocus::Lock);
            if keyboard.current_focus() != target {
                keyboard.set_focus(self, target, SERIAL_COUNTER.next_serial());
            }
            return;
        }

        // A layer surface that asked for the keyboard outranks the tiling tree
        // -- that is what makes a launcher able to read what is typed into it.
        // The window underneath keeps its place and gets focus back when the
        // layer surface goes away.
        let target = self
            .keyboard_layer()
            .map(crate::focus::KeyboardFocus::Layer)
            .or_else(|| {
                self.placements
                    .focused
                    .and_then(|id| self.windows.window(id))
                    // A window with no surface yet cannot be sent a
                    // keystroke. Only an X11 window is ever in that state:
                    // the window manager hears about it when the client
                    // creates it, and Xwayland gives it a surface a beat
                    // later. It takes focus on the reflow after that.
                    .filter(|window| window.wl_surface().is_some())
                    .cloned()
                    .map(crate::focus::KeyboardFocus::Window)
            });
        if keyboard.current_focus() == target {
            return;
        }
        keyboard.set_focus(self, target, SERIAL_COUNTER.next_serial());
    }

    /// The bounding size of every display together.
    ///
    /// Absolute pointer input is placed against the whole arrangement rather
    /// than one screen, because a pointer crosses between displays.
    pub fn arrangement_size(&self) -> SmithaySize<i32, Logical> {
        let (mut w, mut h) = (0, 0);
        for output in self.layout.outputs() {
            w = w.max(output.logical.right());
            h = h.max(output.logical.bottom());
        }
        SmithaySize::from((w, h))
    }

    /// Releases the frame callbacks of one display's windows.
    ///
    /// Separate from [`Irontile::send_frame_callbacks`] because on real
    /// hardware each display flips independently, and a client should be paced
    /// by the display it is actually on.
    pub fn send_frame_callbacks_for(&self, output: OutputId) {
        let time = self.start_time.elapsed();
        let Some(smithay_output) = self.smithay_output(output) else {
            return;
        };
        // A locked session draws the lock screen and nothing else, so the lock
        // screen is the only thing that was shown and the only thing to tell.
        if self.session_lock.is_some() {
            self.send_lock_frame_callbacks(Some(output), time);
            return;
        }
        for placement in &self.placements.placements {
            if placement.output != output {
                continue;
            }
            if let Some(window) = self.windows.window(placement.window) {
                let out = smithay_output.clone();
                window.send_frame(&out, time, None, |_, _| Some(out.clone()));
            }
        }
        self.send_panel_frame_callbacks(output, time);
    }

    /// Releases the frame callbacks of the panels on a display.
    ///
    /// A toolkit asks for one of these and waits for it before drawing again,
    /// so a panel that never receives one draws exactly once and then stops --
    /// which looks like a client that renders badly rather than a compositor
    /// that never replied. irontile's own bar draws on its own schedule and so
    /// never noticed; everything else does notice.
    fn send_panel_frame_callbacks(&self, output: OutputId, time: std::time::Duration) {
        let Some(entry) = self.outputs.iter().find(|entry| entry.id == output) else {
            return;
        };
        let map = layer_map_for_output(&entry.output);
        for layer in map.layers() {
            let out = entry.output.clone();
            layer.send_frame(&out, time, None, |_, _| Some(out.clone()));
        }
    }

    /// Releases the frame callbacks of the lock screen.
    ///
    /// A locker that animates -- a fade in, a caps-lock indicator, a clock --
    /// asks for a callback and waits for it before drawing again. Never
    /// answering does not merely stop it drawing: a locker that expects one can
    /// spin waiting, which costs a core and starves the compositor's own event
    /// loop, and then input arrives too late for anything to notice somebody
    /// came back. A locker that draws once and waits, as swaylock does, never
    /// shows any of this, which is why it went unnoticed.
    fn send_lock_frame_callbacks(&self, only: Option<OutputId>, time: std::time::Duration) {
        let Some(lock) = &self.session_lock else {
            return;
        };
        for (id, surface) in lock.surfaces() {
            if only.is_some_and(|wanted| wanted != *id) {
                continue;
            }
            let Some(output) = self.smithay_output(*id) else {
                continue;
            };
            let out = output.clone();
            smithay::desktop::utils::send_frames_surface_tree(
                surface.wl_surface(),
                &out,
                time,
                None,
                |_, _| Some(out.clone()),
            );
        }
    }

    /// Which display a client's `wl_output` is, if it is one of ours.
    pub fn output_id_of(
        &self,
        output: &smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) -> Option<OutputId> {
        let found = smithay::output::Output::from_resource(output)?;
        self.outputs
            .iter()
            .find(|entry| entry.output == found)
            .map(|entry| entry.id)
    }

    /// A display's size in its own pixels, which is what a copy of it is
    /// measured in.
    pub fn output_pixels(
        &self,
        id: OutputId,
    ) -> smithay::utils::Size<i32, smithay::utils::Physical> {
        self.arrangement
            .iter()
            .find(|spec| spec.id == id)
            .map(|spec| (spec.physical.w, spec.physical.h).into())
            .unwrap_or_else(|| (0, 0).into())
    }

    /// How many of those pixels there are to a logical one.
    pub fn output_scale(&self, id: OutputId) -> f64 {
        self.arrangement
            .iter()
            .find(|spec| spec.id == id)
            .map(|spec| spec.scale)
            .unwrap_or(1.0)
    }

    /// Logical size of a display.
    pub fn output_size(&self, id: OutputId) -> SmithaySize<i32, Logical> {
        self.layout
            .output(id)
            .map(|o| SmithaySize::from((o.logical.w, o.logical.h)))
            .unwrap_or_else(|| SmithaySize::from((0, 0)))
    }

    /// Releases the frame callbacks of everything that was just drawn, which is
    /// what lets animating clients produce their next buffer.
    pub fn send_frame_callbacks(&self) {
        let time = self.start_time.elapsed();
        if self.session_lock.is_some() {
            self.send_lock_frame_callbacks(None, time);
            return;
        }
        for placement in &self.placements.placements {
            let (Some(window), Some(output)) = (
                self.windows.window(placement.window),
                self.smithay_output(placement.output),
            ) else {
                continue;
            };
            let output = output.clone();
            window.send_frame(&output, time, None, |_, _| Some(output.clone()));
        }
        for entry in &self.outputs {
            self.send_panel_frame_callbacks(entry.id, time);
        }
    }

    /// The surface under a point, topmost first, along with where that surface
    /// starts. Popups are included, which is why this walks windows rather than
    /// testing the placement rectangles directly: a menu sticks out past the
    /// cell its window occupies.
    pub fn surface_under(
        &self,
        point: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        use smithay::wayland::shell::wlr_layer::Layer;

        // A locked session has exactly one thing under the pointer: the lock
        // screen for the display it is on. Everything else is behind it and
        // must stay unreachable, drawn or not.
        if let Some(lock) = &self.session_lock {
            for spec in &self.arrangement {
                let area = spec.logical();
                if !area.contains(irontile_layout::Point::new(point.x as i32, point.y as i32)) {
                    continue;
                }
                let surface = lock.surface_for(spec.id)?;
                let origin = Point::<i32, Logical>::from((area.x, area.y));
                return Some((surface.wl_surface().clone(), origin.to_f64()));
            }
            return None;
        }

        // Panels above the windows, then the windows, then panels below them --
        // the order things are drawn in, which is the order they are under the
        // pointer in. Without the panels a bar receives no pointer events at
        // all: not a click on a desktop button, not the pointer resting on a
        // module, not even an enter.
        if let Some(found) = self.layer_under(point, &[Layer::Overlay, Layer::Top]) {
            return Some(found);
        }

        let mut ordered: Vec<_> = self.placements.placements.iter().collect();
        ordered.sort_by_key(|p| std::cmp::Reverse(p.z));
        for placement in ordered {
            // A placement whose window has gone is one to skip rather than a
            // reason to stop looking: everything behind it is still there.
            let Some(window) = self.windows.window(placement.window) else {
                continue;
            };
            let content = self.content_rect(placement.rect, placement.kind);
            // The same shift the renderer applies, for the same reason: what is
            // drawn at the cell's corner is the window, not the buffer, and the
            // pointer has to be told about a surface in the coordinates that
            // surface was actually put on screen in. Hit testing the buffer
            // instead would miss along one edge and overshoot along the other,
            // by exactly the width of the client's shadows.
            let inset = window.geometry().loc;
            let origin = Point::<i32, Logical>::from((content.x - inset.x, content.y - inset.y));
            let local = point - origin.to_f64();
            if let Some((surface, offset)) =
                window.surface_under(local, smithay::desktop::WindowSurfaceType::ALL)
            {
                return Some((surface, (origin + offset).to_f64()));
            }
        }

        self.layer_under(point, &[Layer::Bottom, Layer::Background])
    }

    /// The layer surface under a point, in the given layers, topmost first.
    fn layer_under(
        &self,
        point: Point<f64, Logical>,
        layers: &[smithay::wayland::shell::wlr_layer::Layer],
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        for spec in &self.arrangement {
            let area = spec.logical();
            if !area.contains(irontile_layout::Point::new(point.x as i32, point.y as i32)) {
                continue;
            }
            let Some(entry) = self.outputs.iter().find(|e| e.id == spec.id) else {
                continue;
            };
            // A layer map works in its own display's coordinates; everything
            // else here is in the one space the displays share.
            let origin = Point::<i32, Logical>::from((area.x, area.y));
            let local = point - origin.to_f64();
            let map = layer_map_for_output(&entry.output);
            for layer in layers {
                let Some(surface) = map.layer_under(*layer, local) else {
                    continue;
                };
                let Some(geometry) = map.layer_geometry(surface) else {
                    continue;
                };
                if let Some((found, offset)) = surface.surface_under(
                    local - geometry.loc.to_f64(),
                    smithay::desktop::WindowSurfaceType::ALL,
                ) {
                    return Some((found, (origin + geometry.loc + offset).to_f64()));
                }
            }
        }
        None
    }

    /// The cell a window currently occupies.
    pub fn cell_of(&self, window: WindowId) -> Option<Rect> {
        self.placements
            .placements
            .iter()
            .find(|p| p.window == window)
            .map(|p| p.rect)
    }

    pub fn window_at(&self, point: Point<f64, Logical>) -> Option<WindowId> {
        let mut ordered: Vec<_> = self.placements.placements.iter().collect();
        ordered.sort_by_key(|p| std::cmp::Reverse(p.z));
        ordered
            .into_iter()
            .find(|p| {
                p.rect
                    .contains(irontile_layout::Point::new(point.x as i32, point.y as i32))
            })
            .map(|p| p.window)
    }

    /// The window edges near a point, for a drag that resizes by grabbing one.
    ///
    /// Only the strip a window's own border and the gap beside it occupy counts,
    /// which is the part of the screen no client has a surface on. Reaching
    /// inside the window instead would be a wider target and a worse trade: the
    /// last few pixels of a window are where scrollbars live, and a compositor
    /// that swallows clicks there breaks every application that has one.
    ///
    /// Either direction may be `None`. Grabbing along an edge resizes in one
    /// axis; grabbing a corner resizes in both.
    pub fn edges_near(
        &self,
        point: Point<f64, Logical>,
        grip: i32,
    ) -> Option<(WindowId, Option<Direction>, Option<Direction>)> {
        let (x, y) = (point.x as i32, point.y as i32);
        let mut ordered: Vec<_> = self.placements.placements.iter().collect();
        ordered.sort_by_key(|p| std::cmp::Reverse(p.z));

        for placement in ordered {
            // A fullscreen window has no edge to grab: there is nothing beside
            // it to give the space to.
            if placement.kind == PlacementKind::Fullscreen {
                continue;
            }
            let cell = placement.rect;
            let near = |a: i32, b: i32| (a - b).abs() <= grip;
            let within = x >= cell.x - grip
                && x <= cell.x + cell.w + grip
                && y >= cell.y - grip
                && y <= cell.y + cell.h + grip;
            if !within {
                continue;
            }

            let horizontal = if near(x, cell.x) {
                Some(Direction::Left)
            } else if near(x, cell.x + cell.w) {
                Some(Direction::Right)
            } else {
                None
            };
            let vertical = if near(y, cell.y) {
                Some(Direction::Up)
            } else if near(y, cell.y + cell.h) {
                Some(Direction::Down)
            } else {
                None
            };
            if horizontal.is_some() || vertical.is_some() {
                return Some((placement.window, horizontal, vertical));
            }
        }
        None
    }

    /// Gives the seat its keyboard, with the configured keymap.
    ///
    /// A keymap that will not compile falls back to the default rather than
    /// refusing to start. A mistyped xkb option is a plausible thing to have in
    /// a file, and on real hardware a compositor that will not start over one
    /// leaves no session to fix it from.
    pub fn add_keyboard(&mut self) -> anyhow::Result<()> {
        use anyhow::Context as _;
        let keyboard = self.config.input.keyboard.clone();
        match self
            .seat
            .add_keyboard(keyboard.xkb(), REPEAT_DELAY_MS, REPEAT_RATE_HZ)
        {
            Ok(_) => Ok(()),
            Err(err) => {
                tracing::error!(
                    %err,
                    layout = keyboard.layout,
                    options = keyboard.options,
                    "the configured keymap would not compile; using the default"
                );
                self.seat
                    .add_keyboard(Default::default(), REPEAT_DELAY_MS, REPEAT_RATE_HZ)
                    .map(|_| ())
                    .context("failed to create a keyboard")
            }
        }
    }

    /// Whether to draw a frame now, and records that one was drawn.
    ///
    /// The flag is the fast path and the elapsed time is the backstop: if
    /// something changes the screen without saying so, the mistake costs a
    /// second of staleness rather than a frame that never arrives. Cheap
    /// insurance against exactly the bug that made this render unconditionally
    /// in the first place.
    pub fn should_render(&mut self) -> bool {
        if !render_now(self.redraw, self.last_render.elapsed()) {
            return false;
        }
        self.redraw = false;
        self.last_render = Instant::now();
        true
    }

    /// Somebody is there.
    ///
    /// Holds the displays on, and brings them back if they had gone. Called
    /// for input rather than for anything the compositor does to itself: a
    /// script driving the control socket, or a client redrawing in a loop, is
    /// not a reason to light the room.
    pub fn stir_displays(&mut self) {
        if self.blanking.stir(std::time::Instant::now()) {
            crate::backend::session::wake(self);
        }
    }

    /// Asks the clock whether the displays should be off by now.
    ///
    /// Polled from the event loop rather than scheduled on a timer. The loop
    /// already wakes every sixteen milliseconds, so the timeout costs one
    /// subtraction a frame, and a timer would be a second thing to keep in
    /// step with reloads, inhibitors and virtual terminal switches.
    pub fn tick_displays(&mut self) {
        // Something copying the screen counts as somebody being there, and for
        // a better reason than an inhibitor does: a display that is off is not
        // composited at all, so a recording of one would be a recording of
        // nothing. A screen share does not stop because nobody typed.
        let wanted = self.idle_inhibited || self.screencopy.capturing();
        if self.blanking.poll(std::time::Instant::now(), wanted) != crate::power::Next::Off {
            return;
        }
        if crate::backend::session::blank(self) {
            self.blanking.went_off();
        }
    }

    /// Tells the X server what is on a Wayland client's clipboard.
    ///
    /// `None` gives the ownership up rather than leaving it pointing at a
    /// source that no longer exists.
    fn announce_to_x11(&mut self, ty: SelectionTarget, mimes: Option<Vec<String>>) {
        let Some(wm) = self.xwayland.as_mut().and_then(|x| x.wm.as_mut()) else {
            return;
        };
        if let Err(err) = wm.new_selection(ty, mimes) {
            tracing::warn!(%err, ?ty, "could not hand a Wayland selection to the X server");
        }
    }

    /// Offers the Wayland clipboard to the X server again when an X11 window
    /// takes the keyboard.
    ///
    /// Some X11 clients read the clipboard when they are *told* it changed
    /// rather than when somebody pastes -- Wine above all. The telling happens
    /// when a Wayland client copies, which is necessarily while that Wayland
    /// client has focus, and at that moment `allow_selection_access` refuses
    /// them: so they read nothing and cache an empty clipboard, and pasting
    /// later produces nothing with no indication why. Announcing it again once
    /// an X11 window is focused gives them a second notification at a moment
    /// they are allowed to act on. Hyprland does the same thing for the same
    /// reason.
    ///
    /// Only on the way in. Re-announcing on every pass would reset the X
    /// selection owner continuously, and a client that watches ownership would
    /// see a storm of changes that mean nothing.
    fn offer_selection_to_new_x11_focus(&mut self) {
        let has_focus = self.focused_x11_xwm().is_some();
        let took_focus = has_focus && !self.x11_had_focus;
        self.x11_had_focus = has_focus;
        if !took_focus {
            return;
        }
        for ty in [SelectionTarget::Clipboard, SelectionTarget::Primary] {
            if let Some(mimes) = self.wayland_selection.get(ty) {
                self.announce_to_x11(ty, Some(mimes));
            }
        }
    }

    /// Asks for the screen to be drawn again.
    pub fn queue_redraw(&mut self) {
        self.redraw = true;
    }

    /// Moves every animation on by however long it has been, and asks for
    /// another frame if any of them are still going.
    ///
    /// Safe to call as often as anything likes: the step is measured from the
    /// clock rather than assumed to be one frame, so calling it twice in quick
    /// succession advances by two small steps instead of two whole ones. That is
    /// what lets both the event loop and each display's vblank drive it -- the
    /// loop starts a transition promptly, and the vblanks then carry it at
    /// whatever the display's actual refresh rate is rather than at the loop's
    /// sixteen milliseconds.
    pub fn advance(&mut self) -> bool {
        let elapsed = self.last_advance.elapsed();
        self.last_advance = Instant::now();
        // A step longer than this is a compositor that was busy elsewhere --
        // waking from suspend, a long reload -- and charging an animation for
        // the whole gap makes it lurch. Nothing needs more than a frame's worth
        // of progress at once.
        const LONGEST: Duration = Duration::from_millis(100);
        let dt = self.config.animation.dt(elapsed.min(LONGEST));
        let motion = self.config.animation.layout;
        // A window being carried by the pointer is on a different spring from
        // one settling into a cell.
        let carried = self.dragged();
        let drag = self.config.animation.drag;

        let focus = self.config.animation.focus;
        let opening = self.config.animation.open;
        let mut moving = false;
        for (id, entry) in self.windows.entries_mut_with_ids() {
            let motion = if Some(id) == carried { &drag } else { &motion };
            moving |= entry.rect.step(motion, dt);
            moving |= entry.focus.step(&focus, dt);
            moving |= entry.open.step(&opening, dt);
        }
        // Each display's desktops, which move as one rather than as a crowd.
        let sliding = self.config.animation.workspace;
        for entry in &mut self.outputs {
            moving |= entry.slide.step(&sliding, dt);
        }

        // A desktop that has finished leaving has left. Its windows are kept
        // until the strip has carried them off the side, and dropped the moment
        // it has, so a desktop nobody is looking at costs nothing. The question
        // is asked of the display now rather than of each window: it is the
        // display that is moving.
        if !self.departing.is_empty() {
            let outputs = &self.outputs;
            let windows = &self.windows;
            self.departing.retain(|placement| {
                windows.get(placement.window).is_some()
                    && outputs
                        .iter()
                        .find(|entry| entry.id == placement.output)
                        .is_some_and(|entry| entry.slide.moving())
            });
        }
        if moving {
            // The strips around a window are sized from its rectangle, so they
            // have to be resized as it travels or the frame would sit at the
            // destination while the window slid towards it.
            self.sync_borders();
            self.redraw = true;
        }
        moving
    }

    /// Puts every animation at its destination at once.
    ///
    /// For the moments when animating would be wrong rather than merely
    /// unwanted: the session being taken away by a VT switch, and coming back
    /// from one. Resuming a half-finished slide from before the session went
    /// away would draw a frame of somewhere the desktop no longer is.
    pub fn finish_animations(&mut self) {
        // Whatever was on its way off the side is simply gone: there is nothing
        // for it to finish arriving at, and the strip is put where it belongs.
        self.departing.clear();
        for entry in &mut self.outputs {
            entry.slide.finish();
        }
        for placement in &self.placements.placements {
            let rect = placement.rect;
            if let Some(entry) = self.windows.get_mut(placement.window) {
                entry.rect.snap(rect);
            }
        }
        self.last_advance = Instant::now();
        self.sync_borders();
        self.redraw = true;
    }

    /// Sets up the desktops that are changing on each display.
    ///
    /// Called with the frame that is about to be applied, while `self.placements`
    /// still holds the one being replaced: what leaves and what arrives is the
    /// difference between the two, and both are needed at once.
    ///
    /// A window that leaves because its desktop went away is not the same as one
    /// that leaves because it was closed or sent elsewhere, and only the first
    /// should travel. So the question asked here is about the *display* -- is it
    /// showing a different desktop than it was -- rather than about any window.
    fn begin_slides(&mut self, next: &Frame) {
        // Reaped here as well as when they settle: a window whose desktop came
        // straight back is not leaving any more, and one that was closed while
        // it left has nothing to draw.
        self.departing
            .retain(|p| !next.placements.iter().any(|q| q.window == p.window));

        if !self.config.animation.enabled || self.session_lock.is_some() {
            self.departing.clear();
            for output in self.layout.outputs() {
                if let Some(ws) = self.layout.active_workspace(output.id) {
                    self.showing.insert(output.id, ws);
                }
            }
            return;
        }

        let outputs: Vec<(OutputId, i32)> = self
            .layout
            .outputs()
            .iter()
            .map(|output| (output.id, output.logical.w))
            .collect();
        for (id, width) in outputs {
            let Some(now) = self.layout.active_workspace(id) else {
                continue;
            };
            let Some(was) = self.showing.insert(id, now) else {
                // The first frame on this display. Nothing was showing, so
                // nothing is leaving.
                continue;
            };
            if was == now {
                continue;
            }
            // A gap between the two desktops, so they are never both partly on
            // screen with no seam to tell them apart.
            let span = width + self.config.theme.border_width.max(8) * 4;
            let (_leaves, arrives) =
                crate::motion::slide(self.desktop_order(was), self.desktop_order(now), span);

            // The display slides; the windows on it do not. Nothing here touches
            // a single window's rectangle, which is the whole point: a desktop
            // is a rigid thing, so moving it is one number. With a number each,
            // the band holds together only while every window happens to start
            // at rest, and one that was still settling when the desktop changed
            // falls a dozen pixels out of step with its neighbours.
            //
            // It also means a window may go on resizing while the desktop
            // slides, which is right, and was not possible when the two were
            // fighting over the same rectangle.
            if let Some(entry) = self.outputs.iter_mut().find(|entry| entry.id == id) {
                entry.slide.start(arrives as f32);
            }

            // What was on this display and is no longer anywhere is still drawn,
            // until the strip has carried it off the side.
            let leaving: Vec<irontile_layout::Placement> = self
                .placements
                .placements
                .iter()
                .filter(|p| p.output == id && p.workspace == was)
                .filter(|p| !next.placements.iter().any(|q| q.window == p.window))
                .copied()
                .collect();
            self.departing.extend(leaving);
        }
    }

    /// The window the pointer is carrying, if it is carrying one.
    ///
    /// Only a move: dragging an edge is a resize, and a window being resized is
    /// not being thrown anywhere. Leaning into a deliberate resize would make
    /// the edge under the pointer stop matching the pointer.
    pub fn dragged(&self) -> Option<WindowId> {
        self.drag
            .filter(|drag| matches!(drag.kind, DragKind::Move | DragKind::Carry))
            .map(|drag| drag.window)
    }

    /// Where a desktop sits in the order they are shown in.
    fn desktop_order(&self, ws: WorkspaceId) -> u32 {
        crate::motion::order(
            self.layout
                .workspace(ws)
                .and_then(|workspace| workspace.name.as_deref()),
        )
    }

    /// Tells each window where it is going, so the renderer can take it there.
    ///
    /// A window's first placement is taken as fact rather than as a journey; see
    /// [`crate::motion::AnimatedRect`]. With animation switched off, or while the
    /// session is locked, every placement is a fact.
    fn sync_motion(&mut self) {
        let animate = self.config.animation.enabled && self.session_lock.is_none();
        // A window being carried is following a hand, not a cell. The tree goes
        // on saying where it belongs -- which is how it knows where to spring
        // back to -- but until it is let go, that is not where it is drawn.
        let carried = self
            .drag
            .filter(|drag| matches!(drag.kind, DragKind::Carry))
            .map(|drag| drag.window);
        for placement in &self.placements.placements {
            if Some(placement.window) == carried {
                continue;
            }
            let rect = placement.rect;
            let Some(entry) = self.windows.get_mut(placement.window) else {
                continue;
            };
            let focused = if placement.focused { 1.0 } else { 0.0 };
            // The first time the tree says where a window goes is the window
            // arriving. Asked before the rectangle is told, because telling it
            // is what marks it as placed.
            let arriving = !entry.rect.placed();
            if animate {
                entry.rect.retarget(rect);
                entry.focus.retarget(focused);
                if arriving {
                    entry.open.snap(0.0);
                    entry.open.retarget(1.0);
                }
            } else {
                entry.rect.snap(rect);
                entry.focus.snap(focused);
                entry.open.snap(1.0);
            }
        }
    }

    /// Works out whether anything on screen is asking to stay awake.
    ///
    /// An inhibitor counts only while its surface is placed: a window on a
    /// desktop that is not being shown is not playing anything anybody is
    /// watching, and the protocol leaves it to the compositor to say so.
    /// Dropped inhibitors are forgotten here rather than tracked, because a
    /// client that dies without tidying up would otherwise hold the screen on
    /// for the rest of the session.
    pub fn refresh_idle_inhibit(&mut self) {
        self.idle_inhibitors.retain(|surface| surface.alive());
        let awake = self.idle_inhibitors.iter().any(|surface| {
            self.windows
                .find(surface)
                .is_some_and(|(id, _)| self.placements.placements.iter().any(|p| p.window == id))
        });
        self.idle_inhibited = awake;
        self.idle_notifier.set_is_inhibited(awake);
    }

    /// The topmost floating window under a point.
    ///
    /// Tiled windows are deliberately not returned: a drag would move one and
    /// the next reflow would put it straight back.
    pub fn floating_at(&self, point: Point<f64, Logical>) -> Option<WindowId> {
        let at = LayoutPoint::new(point.x as i32, point.y as i32);
        let mut ordered: Vec<_> = self.placements.placements.iter().collect();
        ordered.sort_by_key(|p| std::cmp::Reverse(p.z));
        ordered
            .into_iter()
            .find(|p| p.kind == PlacementKind::Floating && p.rect.contains(at))
            .map(|p| p.window)
    }

    pub fn close_focused(&mut self) {
        let Some(id) = self.layout.focused_window() else {
            return;
        };
        let Some(window) = self.windows.window(id) else {
            return;
        };
        match window.underlying_surface() {
            smithay::desktop::WindowSurface::Wayland(toplevel) => toplevel.send_close(),
            // The same request under an older name: X11 calls it
            // WM_DELETE_WINDOW, and a client that does not answer it is killed
            // by smithay rather than left on screen. Without this branch the
            // binding that closes a window silently does nothing for every X11
            // program, which reads as the key not working.
            smithay::desktop::WindowSurface::X11(surface) => {
                if let Err(err) = surface.close() {
                    tracing::warn!(%err, "could not ask an X11 window to close");
                }
            }
        }
    }

    /// Sends the desktop currently on screen to the display in `dir`.
    ///
    /// With one display this does nothing, but it is the same call a
    /// multi-display session makes, so the binding does not have to change when
    /// a second monitor appears.
    pub fn send_workspace_to_output(&mut self, dir: Direction) -> Vec<Event> {
        let Some(from) = self.layout.focused_output() else {
            return Vec::new();
        };
        let Some(to) = self.layout.output_in_direction(from, dir) else {
            return Vec::new();
        };
        let Some(ws) = self.layout.active_workspace(from) else {
            return Vec::new();
        };
        self.apply(Command::ShowWorkspace {
            workspace: ws,
            output: Some(to),
        })
    }

    /// Launches whatever the configuration says to launch at startup.
    pub fn run_startup_commands(&self) {
        for argv in &self.config.startup {
            self.spawn(argv);
        }
    }

    pub fn spawn(&self, argv: &[String]) {
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let mut command = std::process::Command::new(program);
        command.args(args);
        command.env("WAYLAND_DISPLAY", &self.socket_name);
        command.env(
            "IRONTILE_SOCKET",
            irontile_ipc::socket_path(&self.socket_name),
        );
        // Clients predating `wp_cursor_shape_v1` load the theme themselves from
        // these. Without them a client picks a different theme than the one the
        // compositor draws, and the pointer changes appearance depending on
        // which window it happens to be over.
        if !self.cursor.theme_name().is_empty() {
            command.env("XCURSOR_THEME", self.cursor.theme_name());
        }
        command.env("XCURSOR_SIZE", self.cursor.base_size().to_string());
        // Our own X server if there is one, and otherwise nothing: a child must
        // not inherit the display of the compositor irontile is nested inside,
        // or an X11 client would open its window over there.
        match self.xwayland.as_ref().and_then(|x| x.display_name()) {
            Some(display) => {
                command.env("DISPLAY", display);
            }
            None => {
                command.env_remove("DISPLAY");
            }
        }
        // Anything already finished is cleared out first. A process nobody
        // waits on stays in the table as a zombie, and a binding that repeats
        // -- a volume key held down -- starts one every forty milliseconds.
        // Left alone they accumulate until the process table is full, and then
        // nothing can be spawned at all: the binding that worked this morning
        // silently does nothing, which is a miserable thing to debug.
        let mut children = self.children.borrow_mut();
        children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        match command.spawn() {
            Ok(child) => {
                children.push(child);
                tracing::info!(program, "spawned");
            }
            Err(err) => tracing::warn!(program, %err, "failed to spawn"),
        }
    }

    /// What the control socket reports for `windows`.
    pub fn window_infos(&self) -> Vec<irontile_ipc::WindowInfo> {
        let focused = self.layout.focused_window();
        self.layout
            .workspaces()
            .flat_map(|ws| {
                let output = self.layout.output_showing(ws.id);
                ws.windows()
                    .into_iter()
                    .map(move |window| (window, ws.id, output))
            })
            .map(|(window, workspace, output)| {
                let (title, app_id) = self.window_names(window);
                irontile_ipc::WindowInfo {
                    id: window,
                    title,
                    app_id,
                    workspace,
                    output,
                    focused: focused == Some(window),
                }
            })
            .collect()
    }

    /// What a window calls itself, if it has said.
    pub fn window_names(&self, window: WindowId) -> (Option<String>, Option<String>) {
        let Some(window) = self.windows.window(window) else {
            return (None, None);
        };
        match window.underlying_surface() {
            smithay::desktop::WindowSurface::Wayland(toplevel) => {
                smithay::wayland::compositor::with_states(toplevel.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
                        .map(|data| {
                            let attrs = data.lock().unwrap();
                            (attrs.title.clone(), attrs.app_id.clone())
                        })
                        .unwrap_or((None, None))
                })
            }
            // X11 calls these WM_NAME and the class half of WM_CLASS. They are
            // the same two facts under older names, and reporting them as
            // title and app id is what lets a script treat an X11 window like
            // any other rather than having to know which it is.
            smithay::desktop::WindowSurface::X11(surface) => {
                let empty_is_nothing = |text: String| (!text.is_empty()).then_some(text);
                (
                    empty_is_nothing(surface.title()),
                    empty_is_nothing(surface.class()),
                )
            }
        }
    }

    /// What the control socket reports for `workspaces`.
    pub fn workspace_summaries(&self) -> Vec<irontile_ipc::WorkspaceSummary> {
        let focused = self.layout.focused_workspace();
        self.layout
            .workspaces()
            .map(|ws| irontile_ipc::WorkspaceSummary {
                id: ws.id,
                name: ws.name.clone(),
                output: self.layout.output_showing(ws.id),
                focused: Some(ws.id) == focused,
                windows: ws.windows(),
            })
            .collect()
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// What connected, taken from the socket when it arrived.
    ///
    /// Asked for at that moment because there is no later one: by the time a
    /// client is reported gone the socket has gone with it, and a protocol
    /// error that names an interface and an object id but not a program leaves
    /// the reader guessing which of half a dozen candidates misbehaved.
    pub who: Option<String>,
}

impl ClientState {
    /// Names whatever is on the other end of a socket, as `swaync[1234]`.
    ///
    /// Best effort throughout: a client that has already exited, or one this
    /// process may not look at, is simply unnamed rather than an error. This
    /// only ever decorates a log line.
    pub fn named(stream: &std::os::unix::net::UnixStream) -> ClientState {
        // rustix rather than `UnixStream::peer_cred`, which is still unstable.
        let who = rustix::net::sockopt::socket_peercred(stream)
            .ok()
            .map(|cred| {
                let pid = cred.pid.as_raw_nonzero();
                match std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                    Ok(comm) => format!("{}[{pid}]", comm.trim()),
                    Err(_) => format!("pid {pid}"),
                }
            });
        ClientState {
            who,
            ..ClientState::default()
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, id: ClientId) {
        tracing::debug!(?id, "client connected");
    }

    /// Why a client went away, which is otherwise invisible from this side.
    ///
    /// A client that is gone explains everything it used to do that no longer
    /// happens, and a protocol error says whose fault that was: the compositor
    /// disconnects a client it thinks has misbehaved, and from the outside that
    /// is indistinguishable from the client simply never coming back.
    fn disconnected(&self, id: ClientId, reason: DisconnectReason) {
        let who = self.who.as_deref().unwrap_or("unknown");
        match reason {
            DisconnectReason::ConnectionClosed => {
                tracing::debug!(?id, who, "client disconnected");
            }
            other => tracing::warn!(?id, who, ?other, "client dropped"),
        }
    }
}

impl CompositorHandler for Irontile {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    /// Where a client's surface bookkeeping lives.
    ///
    /// Two kinds of client reach here. Ours carry [`ClientState`], made when
    /// the connection was accepted; Xwayland carries smithay's own, because
    /// smithay makes that connection itself when it starts the server. Asking
    /// only for ours is a panic the first time an X11 program draws anything.
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &state.compositor_state;
        }
        &client
            .get_data::<ClientState>()
            .expect("every client is one of the two kinds")
            .compositor_state
    }

    /// Every surface gets a hook, before it has any role at all.
    ///
    /// It is here for one thing: smithay checks a layer surface's size and
    /// anchors in a pre-commit hook of its own, and that hook keeps running
    /// after the layer surface has been destroyed -- by which point smithay has
    /// reset the state it checks to zeroes, which is exactly what the check
    /// rejects. A client that destroys its layer surface and then unmaps the
    /// surface underneath, which is the ordinary way to take a notification off
    /// the screen, is killed for a protocol error it did not commit. That is
    /// what has been killing swaync a few times a day.
    ///
    /// Hooks run in the order they were added, so this one has to be added
    /// before smithay's, and the only moment guaranteed to be earlier is when
    /// the surface itself appears. It repairs the state smithay is about to
    /// look at, and only for surfaces whose layer surface is known to be gone.
    ///
    /// Fixed upstream -- smithay's own hook now returns early when the layer
    /// surface is no longer alive -- but not in a release. Remove this when
    /// that lands in one.
    fn new_surface(&mut self, surface: &WlSurface) {
        smithay::wayland::compositor::add_pre_commit_hook::<Self, _>(
            surface,
            |state: &mut Self, _dh, surface: &WlSurface| {
                if !state.layer_gone.contains(surface) {
                    return;
                }
                smithay::wayland::compositor::with_states(surface, |states| {
                    use smithay::wayland::shell::wlr_layer::LayerSurfaceCachedState;
                    let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                    let pending = cached.pending();
                    // Any size that is not zero passes the check. Nothing will
                    // be drawn at it: the role is gone and the surface is on
                    // its way out.
                    if pending.size.w == 0 {
                        pending.size.w = 1;
                    }
                    if pending.size.h == 0 {
                        pending.size.h = 1;
                    }
                });
            },
        );
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.layer_gone.remove(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        smithay::backend::renderer::utils::on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        // Any client drawing anything -- a window, a panel, a cursor, a popup,
        // a lock screen -- is a reason to draw. Set here rather than in each of
        // the branches below, because a commit that changes nothing else still
        // changes the pixels that surface contributes.
        self.redraw = true;

        // A lock screen is only locked once every display is covered by a
        // surface that has actually drawn something. Confirming on the
        // configure instead would say the session is locked while a display
        // still shows what was on it.
        if self
            .session_lock
            .as_ref()
            .is_some_and(|lock| lock.owns(surface))
        {
            let outputs: Vec<_> = self.arrangement.iter().map(|spec| spec.id).collect();
            if has_buffer(surface)
                && let Some(lock) = &mut self.session_lock
                && lock.covers(&outputs)
                && lock.confirm()
            {
                tracing::info!("the session is locked");
            }
            self.dirty = true;
            return;
        }

        if let Some(layer) = self.layer_for_surface(surface) {
            // A layer surface must be configured before it may attach a
            // buffer, and re-arranged after, since its size or exclusive zone
            // may have changed what is left for everything else.
            //
            // With no buffer attached this is either the surface's first commit
            // or one that has just unmapped itself, and layer-shell says a
            // surface returns to its initial state when it unmaps: it may not
            // attach another buffer until it is configured again. Leaving that
            // to `send_pending_configure` means nothing is sent, because
            // nothing about the configuration changed -- and a panel that hides
            // itself then waits for ever to be allowed back. Once it is mapped
            // the opposite applies: a configure on every commit tells a client
            // to redraw because it just drew.
            if has_buffer(surface) {
                layer.layer_surface().send_pending_configure();
            } else {
                layer.layer_surface().send_configure();
            }
            self.refresh_layers();
            return;
        }

        let Some((id, window)) = self.windows.find(surface) else {
            return;
        };
        window.on_commit();

        // Whether the *window* has anything to show, which is not the same
        // question as whether the surface that just committed does. `find`
        // walks up from subsurfaces and popups, so the committed surface is
        // frequently a child -- and a child with no buffer says nothing at all
        // about the window it belongs to. Asking the child was enough to make a
        // browser's window vanish on a click, because that is when it commits
        // one.
        // The window's own surface, not its toplevel: an X11 window has no
        // toplevel, and asking for one would say every one of them has
        // nothing to show -- which is a window that is placed, focused and
        // never drawn.
        let own = window.wl_surface().map(|surface| surface.into_owned());
        let shown = own.as_ref().is_some_and(has_buffer);

        if self.windows.is_unmapped(id) {
            if shown && self.windows.mark_mapped(id) {
                // A window that unmapped and came back was taken out of the
                // tree and needs a cell again. One that has simply never drawn
                // has had a cell since it appeared, and this is only the point
                // at which it starts being drawn in.
                if !self.windows.in_tree(id) {
                    self.windows.set_in_tree(id, true);
                    self.apply(Command::AddWindow {
                        window: id,
                        workspace: None,
                        target: InsertTarget::default(),
                    });
                }
                self.dirty = true;
            }
            return;
        }

        // A null buffer is how xdg-shell says a window is no longer on screen.
        // The toplevel lives on and may map again, so this is not a destroy --
        // but it has nothing to draw, and a cell held by something that draws
        // nothing is an invisible window squeezing the real ones.
        if !shown {
            if self.windows.mark_unmapped(id) {
                self.windows.set_in_tree(id, false);
                self.apply(Command::RemoveWindow { window: id });
                self.dirty = true;
            }
            return;
        }

        // A mapped client may have committed a size of its own; re-running the
        // layout puts it back in the cell the tree assigned it.
        self.dirty = true;
    }
}

impl BufferHandler for Irontile {
    fn buffer_destroyed(
        &mut self,
        _buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    ) {
    }
}

impl DmabufHandler for Irontile {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self.backend.import_dmabuf(&dmabuf) {
            let _ = notifier.successful::<Irontile>();
        } else {
            // Refusing is what lets the client fall back to shared memory
            // instead of drawing into a buffer that will never be shown.
            notifier.failed();
        }
    }
}

impl ShmHandler for Irontile {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for Irontile {
    type KeyboardFocus = crate::focus::KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    /// Focus moved, so hand both selections to whoever has it now.
    ///
    /// A clipboard is only ever offered to the client the seat believes is
    /// focused. Leaving this empty does not look like a broken clipboard from
    /// the compositor's side -- a client can still *set* the selection, and
    /// copying appears to work -- but the offer that carries it is sent to the
    /// focused client and nobody was ever named, so every paste everywhere
    /// came back with nothing.
    ///
    /// Done here rather than beside each of the three places focus is set:
    /// smithay calls this for all of them, and a clipboard that depends on
    /// remembering to say so at every call site is one that breaks again the
    /// next time focus moves somewhere new.
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Self::KeyboardFocus>) {
        use smithay::reexports::wayland_server::Resource as _;

        let client = focused
            .and_then(|focus| focus.surface())
            .and_then(|surface| self.display_handle.get_client(surface.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client.clone());
        // The middle-click selection travels the same way and is just as
        // invisible when it does not.
        set_primary_focus(&self.display_handle, seat, client);
    }

    /// A client asked the pointer to look like something.
    ///
    /// Remembered rather than acted on: what it should look like is only needed
    /// when a frame is actually being drawn.
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        self.cursor_status = image;
        self.redraw = true;
    }
}

impl XdgActivationHandler for Irontile {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    /// A client has asked for a window to be focused.
    ///
    /// Honoured, including across desktops: the layout engine shows the
    /// desktop the window is on before focusing it, which is what somebody
    /// opening a link from a terminal means by it. The alternative -- marking
    /// the window and waiting to be asked -- needs somewhere to show the mark,
    /// and there is nowhere yet.
    ///
    /// The token goes afterwards. A token is meant for one activation, and the
    /// pool would otherwise grow for as long as the session lasts.
    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        match self.windows.id_of(&surface) {
            Some(window) => {
                tracing::debug!(app_id = ?data.app_id, "activating a window");
                self.apply(Command::FocusWindow { window });
            }
            // A surface that is not a managed window: a layer surface, or a
            // window that closed between asking and being answered. Neither is
            // a fault, and neither is something to focus.
            None => tracing::debug!(app_id = ?data.app_id, "activation named no window"),
        }
        self.xdg_activation_state.remove_token(&token);
    }
}

impl smithay::wayland::output::OutputHandler for Irontile {}

impl smithay::wayland::idle_notify::IdleNotifierHandler for Irontile {
    fn idle_notifier_state(
        &mut self,
    ) -> &mut smithay::wayland::idle_notify::IdleNotifierState<Irontile> {
        &mut self.idle_notifier
    }
}

impl smithay::wayland::idle_inhibit::IdleInhibitHandler for Irontile {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle_inhibitors.insert(surface);
        self.refresh_idle_inhibit();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.idle_inhibitors.remove(&surface);
        self.refresh_idle_inhibit();
    }
}

impl SelectionHandler for Irontile {
    type SelectionUserData = ();

    /// A Wayland client has taken the selection; tell the X server.
    ///
    /// The other half of the clipboard, and the half that was missing. An X11
    /// client does not ask the compositor for the clipboard, it asks the X
    /// server who owns `CLIPBOARD` -- so unless something claims that
    /// ownership on the Wayland client's behalf, there is nothing on the X
    /// side to convert and a paste into an X11 program finds an empty
    /// selection. The thing that can claim it is the window manager, and this
    /// is the only place that knows a Wayland client just copied something.
    ///
    /// `None` means the selection was given up rather than replaced, which is
    /// passed along as such: the ownership is dropped instead of being left
    /// pointing at a source that no longer exists.
    ///
    /// Clients that read the clipboard when they are *told* it changed rather
    /// than when somebody pastes -- Wine, mostly -- are a known gap. They are
    /// notified here, while focus is still on the Wayland window that copied,
    /// so `allow_selection_access` refuses them and they cache an empty
    /// clipboard. The fix is to announce again when focus moves into an X11
    /// window, which is what Hyprland does; it is not done yet.
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        let mimes = source.map(|source| source.mime_types());
        // Kept so the same offer can be made again when an X11 window takes
        // the keyboard, which is when a client that reads on notification is
        // finally allowed to read it.
        self.wayland_selection.set(ty, mimes.clone());
        self.announce_to_x11(ty, mimes);
    }

    /// A Wayland client is pasting something an X11 client owns.
    ///
    /// Everything on the Wayland side of a selection serves itself: the client
    /// that copied is handed the pipe and writes into it. A selection owned by
    /// an X11 client has no such client to ask -- as far as Wayland is
    /// concerned the compositor itself owns it -- so the pipe arrives here, and
    /// the only thing that knows how to fill it is the X11 window manager.
    ///
    /// Leaving this to the default is not a clipboard that fails loudly. The
    /// types are advertised, the paste is offered and accepted, and the pipe is
    /// then dropped unwritten: every paste out of an X11 program came back
    /// empty, and nothing anywhere said why. Copying a password out of
    /// 1Password put the right mime types on the clipboard and one byte of
    /// nothing behind them.
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<Self>,
        _user_data: &(),
    ) {
        let loop_handle = self.loop_handle.clone();
        let Some(wm) = self.xwayland.as_mut().and_then(|x| x.wm.as_mut()) else {
            // No X server, so nothing can have owned an X11 selection. The pipe
            // is dropped, which is the same empty paste as before -- but there
            // was never anything to put in it.
            return;
        };
        if let Err(err) = wm.send_selection(ty, mime_type, fd, loop_handle) {
            tracing::warn!(%err, "could not hand an X11 selection to a Wayland client");
        }
    }
}

impl DataDeviceHandler for Irontile {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

/// The cursor-shape protocol covers tablet tools as well as pointers, so it
/// requires this even on a compositor with no tablet support of its own.
impl smithay::wayland::tablet_manager::TabletSeatHandler for Irontile {}

impl FractionalScaleHandler for Irontile {
    /// A client asked what scale its surface is being shown at.
    ///
    /// Answering immediately matters: a client that gets no reply falls back to
    /// the whole-number scale from `wl_output`, renders at that, and is then
    /// resampled to the real one.
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.scale_for_surface(&surface);
        smithay::wayland::compositor::with_states(&surface, |states| {
            with_fractional_scale(states, |fractional| {
                fractional.set_preferred_scale(scale);
            });
        });
    }
}

impl PrimarySelectionHandler for Irontile {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

/// The wlroots spelling, which is what everything in use today asks for first.
impl WlrDataControlHandler for Irontile {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.wlr_data_control_state
    }
}

/// The standardised spelling that replaces it. Both are offered because a
/// client binds whichever it finds, and the old one will be around for years.
impl ExtDataControlHandler for Irontile {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.ext_data_control_state
    }
}

impl ClientDndGrabHandler for Irontile {}

impl ServerDndGrabHandler for Irontile {
    fn send(&mut self, _mime: String, _fd: std::os::unix::io::OwnedFd, _seat: Seat<Self>) {}
}

delegate_compositor!(Irontile);
smithay::delegate_dmabuf!(Irontile);
smithay::delegate_fractional_scale!(Irontile);
smithay::delegate_idle_notify!(Irontile);
smithay::delegate_idle_inhibit!(Irontile);
smithay::delegate_viewporter!(Irontile);
smithay::delegate_primary_selection!(Irontile);
smithay::delegate_xdg_activation!(Irontile);
smithay::delegate_data_control!(Irontile);
smithay::delegate_ext_data_control!(Irontile);
smithay::delegate_cursor_shape!(Irontile);
delegate_shm!(Irontile);
delegate_seat!(Irontile);
delegate_data_device!(Irontile);
delegate_output!(Irontile);

/// Whether a surface has committed a buffer, and so has something to show.
/// Whether a frame is due: because something asked, or because it has been too
/// long since the last one.
fn render_now(asked: bool, since: Duration) -> bool {
    asked || since >= RENDER_BACKSTOP
}

pub fn has_buffer(surface: &WlSurface) -> bool {
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
        state.buffer().is_some()
    })
    .unwrap_or(false)
}

/// Maps a configured orientation onto the one smithay understands.
fn transform_of(transform: crate::config::OutputTransform) -> smithay::utils::Transform {
    use crate::config::OutputTransform as T;
    use smithay::utils::Transform as S;
    match transform {
        T::Normal => S::Normal,
        T::Rotate90 => S::_90,
        T::Rotate180 => S::_180,
        T::Rotate270 => S::_270,
        T::Flipped => S::Flipped,
        T::Flipped90 => S::Flipped90,
        T::Flipped180 => S::Flipped180,
        T::Flipped270 => S::Flipped270,
    }
}

fn display_scale(output: &Output) -> f64 {
    output.current_scale().fractional_scale()
}

#[cfg(test)]
mod tests {
    use super::{RENDER_BACKSTOP, render_now};
    use std::time::Duration;

    #[test]
    fn a_frame_is_drawn_when_something_asked_for_one() {
        assert!(render_now(true, Duration::ZERO));
    }

    #[test]
    fn a_screen_standing_still_is_not_redrawn() {
        // The whole point: sixty times a second over a static screen cost
        // several percent of a core.
        assert!(!render_now(false, Duration::ZERO));
        assert!(!render_now(
            false,
            RENDER_BACKSTOP - Duration::from_millis(1)
        ));
    }

    #[test]
    fn a_frame_nobody_asked_for_still_arrives_eventually() {
        // The backstop. Something that changes the screen without saying so is
        // a bug, and this is what decides whether that bug costs a second of
        // staleness or a session that never draws again.
        assert!(render_now(false, RENDER_BACKSTOP));
        assert!(render_now(false, RENDER_BACKSTOP * 2));
    }
}

#[cfg(test)]
mod carrying {
    use super::{Drag, DragKind, WindowId, swap_on_release};
    use smithay::utils::Point;

    fn drag(kind: DragKind, window: u64, onto: Option<u64>) -> Drag {
        Drag {
            window: WindowId(window),
            last: Point::from((0.0, 0.0)),
            kind,
            onto: onto.map(WindowId),
        }
    }

    #[test]
    fn a_window_dropped_on_another_changes_places_with_it() {
        let held = drag(DragKind::Carry, 1, Some(4));
        assert_eq!(swap_on_release(held), Some((WindowId(1), WindowId(4))));
    }

    #[test]
    fn a_window_dropped_over_nothing_goes_back_where_it_came_from() {
        // No command at all: the tree never stopped saying where it belongs, so
        // letting go is enough to send it back.
        assert_eq!(swap_on_release(drag(DragKind::Carry, 1, None)), None);
    }

    #[test]
    fn a_window_dropped_on_itself_is_not_a_rearrangement() {
        // What picking a window up and putting it straight down looks like. A
        // swap with itself would still be a layout change, and a layout change
        // is a thing that can be undone and reported.
        assert_eq!(swap_on_release(drag(DragKind::Carry, 7, Some(7))), None);
    }

    #[test]
    fn dragging_a_floating_window_or_an_edge_swaps_nothing() {
        // A floating window keeps wherever it was put, and a resize is not a
        // move at all. Neither should rearrange the tree on release.
        assert_eq!(swap_on_release(drag(DragKind::Move, 1, Some(4))), None);
        let resize = DragKind::Resize {
            horizontal: None,
            vertical: None,
        };
        assert_eq!(swap_on_release(drag(resize, 1, Some(4))), None);
    }
}
