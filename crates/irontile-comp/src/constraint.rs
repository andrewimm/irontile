//! Pointer locks and confinement, and the relative motion that goes with them.
//!
//! Used by programs that capture the mouse, like VMs and games. Xwayland also
//! uses these to implement X11 pointer grabs and warps.
//!
//! A constraint is only activated while the pointer is over its surface and
//! that surface's client has keyboard focus. So moving the pointer across a
//! window doesn't capture it, and switching focus with a key binding always
//! releases it.

use smithay::input::pointer::PointerHandle;
use smithay::reexports::wayland_server::Resource as _;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};
use smithay::wayland::compositor::RegionAttributes;
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
};
use smithay::wayland::seat::WaylandFocus as _;

use crate::state::Irontile;

/// What an active constraint does to the pointer right now.
#[derive(Debug, Clone)]
pub enum Held {
    /// Free to move.
    Free,
    /// Not moving at all: only relative motion is reported.
    Locked,
    /// Can move, but only within this surface (and region, if set).
    Confined {
        surface: WlSurface,
        origin: Point<f64, Logical>,
        region: Option<RegionAttributes>,
        /// The owning client's scale, which the region is written in.
        scale: f64,
    },
}

/// Whether a surface-local point is inside a constraint's region. No region
/// means the whole surface.
///
/// Regions are in client coordinates, which differ from ours when the client
/// has a client scale (Xwayland with `native_resolution`). smithay converts
/// pointer positions for such clients but not regions.
pub fn region_contains(
    region: Option<&RegionAttributes>,
    local: Point<f64, Logical>,
    scale: f64,
) -> bool {
    region.is_none_or(|region| region.contains(local.upscale(scale).to_i32_round()))
}

impl Irontile {
    /// The client scale of the surface's client (1 except for Xwayland with
    /// `native_resolution`).
    fn client_scale_of(&self, surface: &WlSurface) -> f64 {
        use smithay::wayland::compositor::CompositorHandler as _;
        surface
            .client()
            .map(|client| self.client_compositor_state(&client).client_scale())
            .unwrap_or(1.0)
    }

    /// Whether the keyboard is with the client that owns this surface.
    fn keyboard_is_with(&self, surface: &WlSurface) -> bool {
        self.seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .is_some_and(|focus| focus.same_client_as(&surface.id()))
    }

    /// The active constraint under the pointer, if any. Per the protocol, a
    /// constraint with a region only applies while the pointer is inside it.
    pub fn pointer_held(&self, pointer: &PointerHandle<Self>) -> Held {
        let location = pointer.current_location();
        let Some((surface, origin)) = self.surface_under(location) else {
            return Held::Free;
        };
        let scale = self.client_scale_of(&surface);
        with_pointer_constraint(&surface, pointer, |constraint| {
            let Some(constraint) = constraint else {
                return Held::Free;
            };
            if !constraint.is_active() {
                return Held::Free;
            }
            if !region_contains(constraint.region(), location - origin, scale) {
                return Held::Free;
            }
            match &*constraint {
                PointerConstraint::Locked(_) => Held::Locked,
                PointerConstraint::Confined(confined) => Held::Confined {
                    surface: surface.clone(),
                    origin,
                    region: confined.region().cloned(),
                    scale,
                },
            }
        })
    }

    /// Activates or deactivates the constraint on the focused surface to match
    /// the current pointer and keyboard focus.
    ///
    /// Called after pointer motion, on new constraints, and on keyboard focus
    /// changes. smithay deactivates constraints itself on pointer leave.
    pub fn settle_pointer_constraint(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(surface) = pointer.current_focus() else {
            return;
        };
        let location = pointer.current_location();
        let origin = self
            .surface_under(location)
            .filter(|(under, _)| *under == surface)
            .map(|(_, origin)| origin);
        let allowed = self.drag.is_none() && self.keyboard_is_with(&surface);
        let scale = self.client_scale_of(&surface);
        with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            if !allowed {
                if constraint.is_active() {
                    constraint.deactivate();
                }
                return;
            }
            if constraint.is_active() {
                return;
            }
            // Pointer focus can lag behind what's under the pointer. Without
            // the surface origin we can't test the region; retry on next motion.
            let Some(origin) = origin else {
                return;
            };
            if region_contains(constraint.region(), location - origin, scale) {
                constraint.activate();
            }
        });
    }
}

impl PointerConstraintsHandler for Irontile {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        // Usually requested on click with the pointer already over the surface,
        // so try to activate right away.
        self.settle_pointer_constraint();
    }

    /// Moves the (hidden) pointer to where a locked client draws its cursor,
    /// so it reappears there when the lock ends.
    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let locked = with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|c| c.is_active() && matches!(&*c, PointerConstraint::Locked(_)))
        });
        if !locked {
            return;
        }
        let Some((under, origin)) = self.surface_under(pointer.current_location()) else {
            return;
        };
        if under != *surface {
            return;
        }
        // The hint is in client coordinates.
        pointer.set_location(origin + location.downscale(self.client_scale_of(surface)));
        self.redraw = true;
    }
}

smithay::delegate_pointer_constraints!(Irontile);
smithay::delegate_relative_pointer!(Irontile);
