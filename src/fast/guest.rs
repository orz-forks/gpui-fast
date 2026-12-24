// Added for parasol (PAR-46).
//! Raw input, and lending of the cursor, the pointer lock and the text input,
//! for a Wayland server that runs in this process and shows its clients'
//! surfaces in GPUI's windows.
//!
//! GPUI stays the judge of who an event is for: a listener hears of each event
//! once GPUI is done with it, with whether it went to a window, and what in
//! that window took it can read the event itself with [`current`].
//!
//! For the main thread only, as the state is thread-local. Everything answers
//! `None` or `false` on X11, when headless, before the connection is made, and
//! while the client state is borrowed, as it is when the desktop portal
//! reports a changed appearance.

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

use gpui::{AnyWindowHandle, Bounds, Pixels, Point};
use wayland_backend::{client::ObjectId, protocol::WEnum};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, delegate_noop,
    protocol::{
        wl_keyboard,
        wl_pointer::{self, Axis, AxisSource},
        wl_region::WlRegion,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape,
        pointer_constraints::zv1::client::{
            zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
            zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
            zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
        },
        relative_pointer::zv1::client::{
            zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
            zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
        },
        text_input::zv3::client::zwp_text_input_v3::{
            self, ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
        },
    },
    xdg::shell::client::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel},
};
use xkbcommon::xkb;

use crate::linux::{WaylandClientState, WaylandClientStatePtr};

/// An event of GPUI's `wl_keyboard`, `wl_pointer` or `zwp_text_input_v3` as it
/// came, or of the objects this module makes on GPUI's pointer.
///
/// A seat that loses its keyboard or pointer says nothing of the surface it
/// was on. The leave comes all the same, with serial 0.
#[derive(Clone, Debug)]
pub enum RawEvent {
    /// The text is [`keymap`]'s.
    Keymap,
    RepeatInfo {
        rate: i32,
        delay: i32,
    },
    KeyboardEnter {
        serial: u32,
        surface: WlSurface,
        keys: Vec<u32>,
    },
    KeyboardLeave {
        serial: u32,
        surface: WlSurface,
    },
    Key {
        serial: u32,
        time: u32,
        key: u32,
        pressed: bool,
    },
    Modifiers {
        serial: u32,
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
    PointerEnter {
        serial: u32,
        surface: WlSurface,
        x: f64,
        y: f64,
    },
    PointerLeave {
        serial: u32,
        surface: WlSurface,
    },
    Motion {
        time: u32,
        x: f64,
        y: f64,
    },
    Button {
        serial: u32,
        time: u32,
        button: u32,
        pressed: bool,
    },
    Axis {
        time: u32,
        axis: Axis,
        value: f64,
    },
    AxisSource(AxisSource),
    AxisStop {
        time: u32,
        axis: Axis,
    },
    AxisDiscrete {
        axis: Axis,
        steps: i32,
    },
    AxisValue120 {
        axis: Axis,
        value: i32,
    },
    AxisRelativeDirection {
        axis: Axis,
        inverted: bool,
    },
    PointerFrame,
    RelativeMotion {
        /// In microseconds.
        time: u64,
        dx: f64,
        dy: f64,
        dx_raw: f64,
        dy_raw: f64,
    },
    PointerLocked,
    PointerUnlocked,
    PointerConfined,
    PointerUnconfined,
    TextInputEnter {
        surface: WlSurface,
    },
    TextInputLeave {
        surface: WlSurface,
    },
    Preedit {
        text: Option<String>,
        begin: i32,
        end: i32,
    },
    CommitString {
        text: Option<String>,
    },
    DeleteSurrounding {
        before: u32,
        after: u32,
    },
    TextInputDone {
        /// The number of the commit it answers, as [`commit_text_input`]
        /// gives them.
        serial: u32,
        /// Whether that is the last commit made on the object, GPUI's
        /// included.
        current: bool,
    },
}

/// The Wayland objects of a window.
pub struct Shell {
    pub surface: WlSurface,
    pub xdg_surface: XdgSurface,
    pub xdg_toplevel: XdgToplevel,
    /// Popup anchors count from its origin, in surface coordinates.
    pub geometry: Bounds<Pixels>,
}

pub enum Cursor<'a> {
    Shape(Shape),
    Surface {
        surface: &'a WlSurface,
        hotspot: (i32, i32),
    },
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Constraint {
    Lock,
    Confine,
}

/// What [`commit_text_input`] sends. A field that is `None` sends nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextInputState {
    /// Whether to send `enable` or `disable`. An `enable` resets the rest.
    pub enabled: Option<bool>,
    /// The text, the cursor and the anchor, in bytes.
    pub surrounding: Option<(String, i32, i32)>,
    pub change_cause: Option<ChangeCause>,
    pub content_type: Option<(ContentHint, ContentPurpose)>,
    /// `x`, `y`, `width` and `height` on the surface with the keyboard.
    pub cursor_rectangle: Option<(i32, i32, i32, i32)>,
}

#[derive(Default)]
struct Guest {
    listener: Option<Rc<dyn Fn(&RawEvent, bool)>>,
    client: Weak<RefCell<WaylandClientState>>,
    /// The event GPUI is handling, and whether it went to a window.
    current: Option<(RawEvent, bool)>,
    /// What to tell of devices the seat lost, once GPUI is done with that.
    lost: Vec<RawEvent>,
    keyboard: Option<WlSurface>,
    pointer: Option<(u32, WlSurface)>,
    cursor_held: bool,
    constraint: Option<ActiveConstraint>,
    /// The windows' surfaces whose last lock had a cursor hint.
    hinted: Vec<ObjectId>,
    relative_pointer: Option<ZwpRelativePointerV1>,
    wants_relative_motion: bool,
    text_input_taken: bool,
    /// Events of the text input whose `done` tells who they are for.
    text_input_waiting: Vec<zwp_text_input_v3::Event>,
    drag_surfaces: Vec<ObjectId>,
}

thread_local! {
    static GUEST: RefCell<Guest> = RefCell::default();
}

impl Guest {
    /// Forgets that a lock on `surface` had a hint. Returns whether one had.
    fn take_hinted(&mut self, surface: &ObjectId) -> bool {
        let before = self.hinted.len();
        self.hinted.retain(|hinted| hinted != surface);
        self.hinted.len() != before
    }
}

struct ActiveConstraint {
    /// The window's surface it is on.
    surface: WlSurface,
    object: ConstraintObject,
    /// Whether it was given a region or a cursor hint, which are state of the
    /// surface and take effect with its commits.
    uncommitted: bool,
}

enum ConstraintObject {
    Lock(ZwpLockedPointerV1),
    Confine(ZwpConfinedPointerV1),
}

impl ActiveConstraint {
    fn end(self) -> RawEvent {
        // KWin looks at the committed hint as the lock goes, and never again.
        // A region left pending would hold the pointer after the next commit,
        // with no object to let go of it.
        if self.uncommitted && self.surface.is_alive() {
            self.surface.commit();
        }
        match self.object {
            ConstraintObject::Lock(lock) => {
                lock.destroy();
                RawEvent::PointerUnlocked
            }
            ConstraintObject::Confine(confinement) => {
                confinement.destroy();
                RawEvent::PointerUnconfined
            }
        }
    }
}

fn with_client<R>(run: impl FnOnce(&mut WaylandClientState) -> R) -> Option<R> {
    let client = GUEST.with_borrow(|guest| guest.client.upgrade())?;
    let mut state = client.try_borrow_mut().ok()?;
    Some(run(&mut state))
}

/// Calls `listener` once for each event, after GPUI handled it, with whether
/// GPUI handed it, or what it made of it, to one of its windows. Neither
/// GPUI's client state nor the `App` is borrowed then. There is one listener:
/// a new one takes the place of the last.
pub fn listen(listener: impl Fn(&RawEvent, bool) + 'static) {
    GUEST.with_borrow_mut(|guest| guest.listener = Some(Rc::new(listener)));
}

/// The event GPUI is handling. `None` in a key repeat, in a simulated
/// keystroke, outside event handling, and without a listener.
pub fn current() -> Option<RawEvent> {
    GUEST.with_borrow(|guest| guest.current.as_ref().map(|(event, _)| event.clone()))
}

/// The keymap of the host's keyboard, as XKB text v1.
pub fn keymap() -> Option<String> {
    with_client(|state| {
        let keymap = state.keymap_state.as_ref()?.get_keymap();
        Some(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
    })?
}

/// A program took the key just pressed: ends GPUI's repeat of it and its
/// compose sequence. The program repeats and composes by itself.
pub fn key_taken() {
    with_client(|state| {
        state.repeat.stop();
        if let Some(compose) = &mut state.compose_state {
            compose.reset();
        }
        state.pre_edit_text = None;
    });
}

/// `window`'s objects, if it is a toplevel.
pub fn shell(window: AnyWindowHandle) -> Option<Shell> {
    let window = with_client(|state| {
        state
            .windows
            .values()
            .find(|candidate| candidate.handle() == window)
            .cloned()
    })??;
    Some(Shell {
        surface: window.surface(),
        xdg_surface: window.xdg_surface()?,
        xdg_toplevel: window.toplevel()?,
        geometry: window.window_geometry(),
    })
}

/// Sets the cursor if `enter` is the serial of the enter that brought the
/// pointer where it is, and keeps GPUI from setting or hiding it until the
/// pointer's next enter or leave. False for a shape where the compositor has
/// no `wp_cursor_shape_manager_v1`.
pub fn set_cursor(enter: u32, cursor: Cursor<'_>) -> bool {
    let entered = GUEST.with_borrow(|guest| guest.pointer.as_ref().map(|(serial, _)| *serial));
    if entered != Some(enter) {
        return false;
    }
    let set = with_client(|state| {
        let Some(pointer) = &state.wl_pointer else {
            return false;
        };
        match cursor {
            Cursor::Shape(shape) => {
                let Some(device) = &state.cursor_shape_device else {
                    return false;
                };
                device.set_shape(enter, supported_shape(shape, device.version()));
            }
            Cursor::Surface { surface, hotspot } => {
                pointer.set_cursor(enter, Some(surface), hotspot.0, hotspot.1);
            }
            Cursor::Hidden => pointer.set_cursor(enter, None, 0, 0),
        }
        // GPUI would show its own again at the next motion.
        state.cursor_hidden_window = None;
        true
    })
    .unwrap_or(false);
    if set {
        GUEST.with_borrow_mut(|guest| guest.cursor_held = true);
    }
    set
}

/// A shape newer than the device is a protocol error, which would end GPUI's
/// connection.
fn supported_shape(shape: Shape, version: u32) -> Shape {
    match shape {
        Shape::DndAsk if version < 2 => Shape::Default,
        Shape::AllResize if version < 2 => Shape::AllScroll,
        shape => shape,
    }
}

/// Locks or confines the pointer on the window's surface, within `region`, in
/// window coordinates. It holds while the window has the keyboard and the
/// pointer is inside, which [`RawEvent`] tells. KWin does not look again as the
/// pointer moves into the region, only at the window's next commit. There is
/// one at a time: a new one ends the last, whether it succeeds or not. A seat
/// that loses its pointer ends it as well, and it has to be asked for again at
/// the next [`RawEvent::PointerEnter`].
pub fn constrain_pointer(
    window: AnyWindowHandle,
    kind: Constraint,
    region: &[Bounds<Pixels>],
) -> bool {
    release_pointer();
    let Some(surface) = shell(window).map(|shell| shell.surface) else {
        return false;
    };
    let object = with_client(|state| {
        let globals = &state.globals;
        let constraints = globals.pointer_constraints.as_ref()?;
        let pointer = state.wl_pointer.as_ref()?;
        let region = make_region(state, region);
        let qh = &globals.qh;
        // While a frame of the window waits for the GPU, KWin puts the end of
        // the last constraint and the start of this one off to that frame. It
        // would then see no change, and never say that this one holds.
        surface.commit();
        // Persistent, so that a window that gets the keyboard back has its
        // pointer locked without asking again.
        let lifetime = Lifetime::Persistent;
        let object = match kind {
            Constraint::Lock => ConstraintObject::Lock(constraints.lock_pointer(
                &surface,
                pointer,
                Some(&region),
                lifetime,
                qh,
                (),
            )),
            Constraint::Confine => ConstraintObject::Confine(constraints.confine_pointer(
                &surface,
                pointer,
                Some(&region),
                lifetime,
                qh,
                (),
            )),
        };
        region.destroy();
        if let ConstraintObject::Lock(lock) = &object {
            forget_hint(&surface, lock);
        }
        Some(object)
    })
    .flatten();
    let Some(object) = object else {
        return false;
    };
    GUEST.with_borrow_mut(|guest| {
        guest.constraint = Some(ActiveConstraint {
            surface,
            object,
            uncommitted: false,
        });
    });
    true
}

/// KWin keeps the hint of a lock with the surface, and while a frame waits for
/// the GPU, a new lock does not reset it: the pointer would come back where the
/// last one wanted it. KWin takes a negative one for none. Another compositor
/// may not, so it is sent only where there is a hint to forget.
fn forget_hint(surface: &WlSurface, lock: &ZwpLockedPointerV1) {
    GUEST.with_borrow_mut(|guest| {
        if guest.take_hinted(&surface.id()) {
            lock.set_cursor_position_hint(-1., -1.);
        }
    });
}

/// Takes effect with GPUI's next commit.
pub fn set_constraint_region(region: &[Bounds<Pixels>]) {
    with_client(|state| {
        let region = make_region(state, region);
        GUEST.with_borrow_mut(|guest| {
            let Some(constraint) = &mut guest.constraint else {
                return;
            };
            constraint.uncommitted = true;
            match &constraint.object {
                ConstraintObject::Lock(lock) => lock.set_region(Some(&region)),
                ConstraintObject::Confine(confinement) => confinement.set_region(Some(&region)),
            }
        });
        region.destroy();
    });
}

fn make_region(state: &WaylandClientState, rectangles: &[Bounds<Pixels>]) -> WlRegion {
    let region = state
        .globals
        .compositor
        .create_region(&state.globals.qh, ());
    for (x, y, width, height) in region_rectangles(rectangles) {
        region.add(x, y, width, height);
    }
    region
}

/// The whole pixels in `rectangles`. An empty region would stand for the whole
/// window, so nothing becomes a pixel beside it.
fn region_rectangles(rectangles: &[Bounds<Pixels>]) -> Vec<(i32, i32, i32, i32)> {
    let mut whole: Vec<_> = rectangles
        .iter()
        .filter_map(|rectangle| {
            let left = rectangle.left().as_f32().ceil() as i32;
            let top = rectangle.top().as_f32().ceil() as i32;
            let right = rectangle.right().as_f32().floor() as i32;
            let bottom = rectangle.bottom().as_f32().floor() as i32;
            (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
        })
        .collect();
    if whole.is_empty() {
        whole.push((-1, -1, 1, 1));
    }
    whole
}

/// Where the pointer reappears when the lock ends, in window coordinates.
pub fn set_cursor_hint(position: Point<Pixels>) {
    GUEST.with_borrow_mut(|guest| {
        if let Some(ActiveConstraint {
            surface,
            object: ConstraintObject::Lock(lock),
            uncommitted,
        }) = &mut guest.constraint
        {
            *uncommitted = true;
            let surface = surface.id();
            if !guest.hinted.contains(&surface) {
                guest.hinted.push(surface);
            }
            lock.set_cursor_position_hint(position.x.as_f32().into(), position.y.as_f32().into());
        }
    });
}

/// Ends the lock or confinement. No event tells of it.
pub fn release_pointer() {
    let constraint = GUEST.with_borrow_mut(|guest| guest.constraint.take());
    if let Some(constraint) = constraint {
        constraint.end();
    }
}

/// `RelativeMotion` events come while this is true.
pub fn want_relative_motion(want: bool) {
    GUEST.with_borrow_mut(|guest| guest.wants_relative_motion = want);
    if want {
        with_client(|state| make_relative_pointer(state));
    } else {
        destroy_relative_pointer();
    }
}

fn make_relative_pointer(state: &WaylandClientState) {
    let (Some(manager), Some(pointer)) = (&state.globals.relative_pointers, &state.wl_pointer)
    else {
        return;
    };
    GUEST.with_borrow_mut(|guest| {
        if guest.wants_relative_motion && guest.relative_pointer.is_none() {
            let relative_pointer = manager.get_relative_pointer(pointer, &state.globals.qh, ());
            guest.relative_pointer = Some(relative_pointer);
        }
    });
}

fn destroy_relative_pointer() {
    let relative_pointer = GUEST.with_borrow_mut(|guest| guest.relative_pointer.take());
    if let Some(relative_pointer) = relative_pointer {
        relative_pointer.destroy();
    }
}

/// While taken, GPUI neither enables, disables, moves nor reads the text
/// input. Giving it back disables it; GPUI enables it again when a field of
/// its own has focus.
pub fn take_text_input(taken: bool) {
    with_client(|state| {
        let before =
            GUEST.with_borrow_mut(|guest| std::mem::replace(&mut guest.text_input_taken, taken));
        if before == taken {
            return;
        }
        GUEST.with_borrow_mut(|guest| guest.text_input_waiting.clear());
        if let Some(text_input) = &state.text_input
            && (before || state.ime_enabled == Some(true))
        {
            text_input.disable();
            commit(text_input);
            if !taken {
                given_back(text_input);
            }
        }
        state.composing = false;
        state.pre_edit_text = None;
        state.ime_pre_edit = None;
        state.ime_pre_edit_range = None;
        state.last_ime_cursor_rectangle = None;
        state.ime_enabled = before.then_some(false);
    });
}

/// Sends `state` and a commit, and returns the number of that commit. GPUI's
/// own are counted too, so an answer to a commit from before the text input was
/// taken has a lower number than the first one made here. `None` when the text
/// input is GPUI's or missing.
pub fn commit_text_input(state: &TextInputState) -> Option<u32> {
    if !text_input_taken() {
        return None;
    }
    with_client(|client| {
        let text_input = client.text_input.as_ref()?;
        match state.enabled {
            Some(true) => text_input.enable(),
            Some(false) => text_input.disable(),
            None => {}
        }
        if let Some((text, cursor, anchor)) = &state.surrounding {
            text_input.set_surrounding_text(text.clone(), *cursor, *anchor);
        }
        if let Some(cause) = state.change_cause {
            text_input.set_text_change_cause(cause);
        }
        if let Some((hint, purpose)) = state.content_type {
            text_input.set_content_type(hint, purpose);
        }
        if let Some((x, y, width, height)) = state.cursor_rectangle {
            text_input.set_cursor_rectangle(x, y, width, height);
        }
        commit(text_input);
        Some(commits(text_input))
    })
    .flatten()
}

/// While taken, GPUI gives up the offer of a drag that enters `surface`, a
/// native surface of one of its windows, except of a drag of its own that
/// carries a value of this application. Over surfaces that are not GPUI's it
/// gives them up as long as there is a listener.
pub fn take_drags(surface: &WlSurface, taken: bool) {
    let id = surface.id();
    GUEST.with_borrow_mut(|guest| {
        guest.drag_surfaces.retain(|surface| *surface != id);
        if taken {
            guest.drag_surfaces.push(id);
        }
    });
}

/// Held while GPUI destroys a surface.
static SURFACES: Mutex<()> = Mutex::new(());

/// Runs `run` while GPUI destroys none of its surfaces: for another thread that
/// reads events of its own queue on GPUI's connection.
///
/// The compositor names GPUI's surfaces in some of them, such as the `enter` of
/// a `wl_data_device`. The bindings read what such an object holds under the
/// lock of the backend the queue is of, and free it under that of GPUI's.
///
/// NB: Nothing in it may wait for the main thread.
pub fn keep_surfaces(run: &mut dyn FnMut()) {
    let _surfaces = SURFACES.lock().unwrap_or_else(PoisonError::into_inner);
    run();
}

/// How GPUI destroys what the pointer may be on.
pub(crate) fn destroy_surface(surface: &WlSurface) {
    keep_surfaces(&mut || surface.destroy());
}

// What the Wayland client calls.

/// The first local of a `Dispatch::event`, so that it is dropped last, when
/// the client state is no longer borrowed: that is when the listener is
/// called.
#[must_use]
pub(crate) struct Handling(());

impl Drop for Handling {
    fn drop(&mut self) {
        let (listener, current, lost) = GUEST.with_borrow_mut(|guest| {
            (
                guest.listener.clone(),
                guest.current.take(),
                std::mem::take(&mut guest.lost),
            )
        });
        if std::thread::panicking() {
            return;
        }
        let Some(listener) = listener else {
            return;
        };
        if let Some((event, dispatched)) = current {
            listener(&event, dispatched);
        }
        for event in lost {
            listener(&event, false);
        }
    }
}

fn handling(event: Option<RawEvent>) -> Handling {
    GUEST.with_borrow_mut(|guest| {
        match &event {
            Some(RawEvent::KeyboardEnter { surface, .. }) => {
                guest.keyboard = Some(surface.clone());
            }
            Some(RawEvent::KeyboardLeave { .. }) => guest.keyboard = None,
            Some(RawEvent::PointerEnter {
                serial, surface, ..
            }) => {
                guest.pointer = Some((*serial, surface.clone()));
                guest.cursor_held = false;
            }
            Some(RawEvent::PointerLeave { .. }) => {
                guest.pointer = None;
                guest.cursor_held = false;
            }
            _ => {}
        }
        guest.current = event
            .filter(|_| guest.listener.is_some())
            .map(|event| (event, false));
    });
    Handling(())
}

pub(crate) fn seat() -> Handling {
    handling(None)
}

pub(crate) fn keyboard(event: &wl_keyboard::Event) -> Handling {
    use wl_keyboard::{Event, KeyState};
    handling(match event {
        Event::Keymap { .. } => Some(RawEvent::Keymap),
        Event::RepeatInfo { rate, delay } => Some(RawEvent::RepeatInfo {
            rate: *rate,
            delay: *delay,
        }),
        Event::Enter {
            serial,
            surface,
            keys,
        } => Some(RawEvent::KeyboardEnter {
            serial: *serial,
            surface: surface.clone(),
            keys: keys
                .chunks_exact(4)
                .map(|key| u32::from_ne_bytes([key[0], key[1], key[2], key[3]]))
                .collect(),
        }),
        Event::Leave { serial, surface } => Some(RawEvent::KeyboardLeave {
            serial: *serial,
            surface: surface.clone(),
        }),
        Event::Key {
            serial,
            time,
            key,
            state: WEnum::Value(state @ (KeyState::Pressed | KeyState::Released)),
        } => Some(RawEvent::Key {
            serial: *serial,
            time: *time,
            key: *key,
            pressed: *state == KeyState::Pressed,
        }),
        Event::Modifiers {
            serial,
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
        } => Some(RawEvent::Modifiers {
            serial: *serial,
            depressed: *mods_depressed,
            latched: *mods_latched,
            locked: *mods_locked,
            group: *group,
        }),
        _ => None,
    })
}

pub(crate) fn pointer(event: &wl_pointer::Event) -> Handling {
    use wl_pointer::{AxisRelativeDirection, ButtonState, Event};
    handling(match event {
        Event::Enter {
            serial,
            surface,
            surface_x,
            surface_y,
        } => Some(RawEvent::PointerEnter {
            serial: *serial,
            surface: surface.clone(),
            x: *surface_x,
            y: *surface_y,
        }),
        Event::Leave { serial, surface } => Some(RawEvent::PointerLeave {
            serial: *serial,
            surface: surface.clone(),
        }),
        Event::Motion {
            time,
            surface_x,
            surface_y,
        } => Some(RawEvent::Motion {
            time: *time,
            x: *surface_x,
            y: *surface_y,
        }),
        Event::Button {
            serial,
            time,
            button,
            state: WEnum::Value(state),
        } => Some(RawEvent::Button {
            serial: *serial,
            time: *time,
            button: *button,
            pressed: *state == ButtonState::Pressed,
        }),
        Event::Axis {
            time,
            axis: WEnum::Value(axis),
            value,
        } => Some(RawEvent::Axis {
            time: *time,
            axis: *axis,
            value: *value,
        }),
        Event::AxisSource {
            axis_source: WEnum::Value(source),
        } => Some(RawEvent::AxisSource(*source)),
        Event::AxisStop {
            time,
            axis: WEnum::Value(axis),
        } => Some(RawEvent::AxisStop {
            time: *time,
            axis: *axis,
        }),
        Event::AxisDiscrete {
            axis: WEnum::Value(axis),
            discrete,
        } => Some(RawEvent::AxisDiscrete {
            axis: *axis,
            steps: *discrete,
        }),
        Event::AxisValue120 {
            axis: WEnum::Value(axis),
            value120,
        } => Some(RawEvent::AxisValue120 {
            axis: *axis,
            value: *value120,
        }),
        Event::AxisRelativeDirection {
            axis: WEnum::Value(axis),
            direction: WEnum::Value(direction),
        } => Some(RawEvent::AxisRelativeDirection {
            axis: *axis,
            inverted: *direction == AxisRelativeDirection::Inverted,
        }),
        Event::Frame => Some(RawEvent::PointerFrame),
        _ => None,
    })
}

pub(crate) fn text_input(
    text_input: &ZwpTextInputV3,
    event: &zwp_text_input_v3::Event,
) -> Handling {
    use zwp_text_input_v3::Event;
    handling(match event {
        Event::Enter { surface } => Some(RawEvent::TextInputEnter {
            surface: surface.clone(),
        }),
        Event::Leave { surface } => Some(RawEvent::TextInputLeave {
            surface: surface.clone(),
        }),
        Event::PreeditString {
            text,
            cursor_begin,
            cursor_end,
        } => Some(RawEvent::Preedit {
            text: text.clone(),
            begin: *cursor_begin,
            end: *cursor_end,
        }),
        Event::CommitString { text } => Some(RawEvent::CommitString { text: text.clone() }),
        Event::DeleteSurroundingText {
            before_length,
            after_length,
        } => Some(RawEvent::DeleteSurrounding {
            before: *before_length,
            after: *after_length,
        }),
        Event::Done { serial } => Some(RawEvent::TextInputDone {
            serial: *serial,
            current: commits(text_input) == *serial,
        }),
        _ => None,
    })
}

/// What GPUI is to handle now that `event` came.
///
/// While the compositor has not read yet that GPUI got the text input back, it
/// answers for the field that had it before, and only the `done` tells. Until
/// then the text waits for its `done`, and goes with one that is too old.
pub(crate) fn for_gpui(
    text_input: &ZwpTextInputV3,
    event: zwp_text_input_v3::Event,
) -> Vec<zwp_text_input_v3::Event> {
    use zwp_text_input_v3::Event;
    let Some(commits) = text_input.data::<TextInputCommits>() else {
        return vec![event];
    };
    GUEST.with_borrow_mut(|guest| {
        let waiting = &mut guest.text_input_waiting;
        match event {
            Event::Done { serial } => {
                commits.answered.store(serial, Ordering::Relaxed);
                let mut events = std::mem::take(waiting);
                if commits.are_answered_for_gpui() || guest.text_input_taken {
                    events.push(event);
                    events
                } else {
                    Vec::new()
                }
            }
            Event::Enter { .. } | Event::Leave { .. } => {
                waiting.clear();
                vec![event]
            }
            _ if commits.are_answered_for_gpui() || guest.text_input_taken => vec![event],
            _ => {
                waiting.push(event);
                Vec::new()
            }
        }
    })
}

/// GPUI gives the event being handled to a window.
pub(crate) fn note_dispatched() {
    GUEST.with_borrow_mut(|guest| {
        if let Some((_, dispatched)) = &mut guest.current {
            *dispatched = true;
        }
    });
}

pub(crate) fn connected(client: &Rc<RefCell<WaylandClientState>>) {
    GUEST.with_borrow_mut(|guest| guest.client = Rc::downgrade(client));
}

/// The client is being dropped, and its objects with it. A listener stays, for
/// the next connection.
pub(crate) fn disconnected() {
    let listener = GUEST.with_borrow_mut(|guest| guest.listener.take());
    pointer_lost();
    GUEST.set(Guest {
        listener,
        ..Guest::default()
    });
}

pub(crate) fn keyboard_lost() {
    GUEST.with_borrow_mut(|guest| {
        if let Some(surface) = guest.keyboard.take() {
            guest
                .lost
                .push(RawEvent::KeyboardLeave { serial: 0, surface });
        }
    });
}

/// The pointer is about to be released, and with it what this module made on
/// it goes.
pub(crate) fn pointer_lost() {
    destroy_relative_pointer();
    GUEST.with_borrow_mut(|guest| {
        if let Some(constraint) = guest.constraint.take() {
            let ended = constraint.end();
            guest.lost.push(ended);
        }
        if let Some((_, surface)) = guest.pointer.take() {
            guest.cursor_held = false;
            guest
                .lost
                .push(RawEvent::PointerLeave { serial: 0, surface });
        }
    });
}

pub(crate) fn pointer_made(state: &WaylandClientState) {
    make_relative_pointer(state);
}

pub(crate) fn window_closed(surface: &ObjectId) {
    let constraint = GUEST.with_borrow_mut(|guest| {
        guest.take_hinted(surface);
        guest
            .constraint
            .take_if(|constraint| constraint.surface.id() == *surface)
    });
    if let Some(constraint) = constraint {
        constraint.end();
    }
}

pub(crate) fn cursor_held() -> bool {
    GUEST.with_borrow(|guest| guest.cursor_held)
}

pub(crate) fn text_input_taken() -> bool {
    GUEST.with_borrow(|guest| guest.text_input_taken)
}

/// Whether someone else in this process answers the drags over `surface`.
/// `is_foreign`: it is none of GPUI's surfaces.
pub(crate) fn drags_taken(surface: &ObjectId, is_foreign: bool) -> bool {
    GUEST.with_borrow(|guest| {
        guest.drag_surfaces.contains(surface) || is_foreign && guest.listener.is_some()
    })
}

/// The commits of a text input, which the serial of its `done` counts. The
/// object's own data, so that a new object starts from zero.
#[derive(Default)]
pub(crate) struct TextInputCommits {
    made: AtomicU32,
    /// How many there were as GPUI got it back.
    before_gpui: AtomicU32,
    /// The serial of the last `done`.
    answered: AtomicU32,
}

impl TextInputCommits {
    fn are_answered_for_gpui(&self) -> bool {
        let answered = self.answered.load(Ordering::Relaxed);
        let before = self.before_gpui.load(Ordering::Relaxed);
        // The numbers begin again after the last one.
        answered.wrapping_sub(before) <= u32::MAX / 2
    }
}

/// Every commit on the text input goes through here.
pub(crate) fn commit(text_input: &ZwpTextInputV3) {
    if let Some(commits) = text_input.data::<TextInputCommits>() {
        commits.made.fetch_add(1, Ordering::Relaxed);
    }
    text_input.commit();
}

/// The last commit was the one that took it from the field it was lent to.
fn given_back(text_input: &ZwpTextInputV3) {
    if let Some(commits) = text_input.data::<TextInputCommits>() {
        let made = commits.made.load(Ordering::Relaxed);
        commits.before_gpui.store(made, Ordering::Relaxed);
    }
}

fn commits(text_input: &ZwpTextInputV3) -> u32 {
    text_input
        .data::<TextInputCommits>()
        .map_or(0, |commits| commits.made.load(Ordering::Relaxed))
}

delegate_noop!(WaylandClientStatePtr: ignore ZwpPointerConstraintsV1);
delegate_noop!(WaylandClientStatePtr: ignore ZwpRelativePointerManagerV1);

// An event read in one go with the one that led to the object's end still
// comes after it.

impl Dispatch<ZwpLockedPointerV1, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        object: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !object.is_alive() {
            return;
        }
        let _guest = handling(match event {
            zwp_locked_pointer_v1::Event::Locked => Some(RawEvent::PointerLocked),
            zwp_locked_pointer_v1::Event::Unlocked => Some(RawEvent::PointerUnlocked),
            _ => None,
        });
    }
}

impl Dispatch<ZwpConfinedPointerV1, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        object: &ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !object.is_alive() {
            return;
        }
        let _guest = handling(match event {
            zwp_confined_pointer_v1::Event::Confined => Some(RawEvent::PointerConfined),
            zwp_confined_pointer_v1::Event::Unconfined => Some(RawEvent::PointerUnconfined),
            _ => None,
        });
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        object: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !object.is_alive() {
            return;
        }
        let _guest = handling(match event {
            zwp_relative_pointer_v1::Event::RelativeMotion {
                utime_hi,
                utime_lo,
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            } => Some(RawEvent::RelativeMotion {
                time: u64::from(utime_hi) << 32 | u64::from(utime_lo),
                dx,
                dy,
                dx_raw: dx_unaccel,
                dy_raw: dy_unaccel,
            }),
            _ => None,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        io::Write as _,
        os::unix::net::UnixStream,
        panic::{AssertUnwindSafe, catch_unwind},
        rc::Rc,
    };

    use super::*;
    use wayland_client::{
        EventQueue,
        protocol::wl_registry::{self, WlRegistry},
        protocol::wl_seat::{self, WlSeat},
    };
    use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::{
        self, ZwpTextInputManagerV3,
    };

    /// Hears what the listener is told, from the test's own guest state.
    fn heard() -> Rc<RefCell<Vec<(String, bool)>>> {
        let heard: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
        listen({
            let heard = heard.clone();
            move |event, dispatched| {
                assert!(current().is_none(), "the event is handled by now");
                heard.borrow_mut().push((format!("{event:?}"), dispatched));
            }
        });
        heard
    }

    fn key(key: u32) -> wl_keyboard::Event {
        wl_keyboard::Event::Key {
            serial: 7,
            time: 1000,
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
        }
    }

    #[test]
    fn an_event_can_be_read_while_it_is_handled() {
        let heard = heard();
        {
            let _guest = keyboard(&key(30));
            let Some(RawEvent::Key { serial, key, .. }) = current() else {
                panic!("the key is being handled");
            };
            assert_eq!((serial, key), (7, 30));
            assert!(heard.borrow().is_empty(), "GPUI is not done with it");
            note_dispatched();
        }
        assert!(current().is_none());
        {
            let _guest = pointer(&wl_pointer::Event::Frame);
        }
        let heard = heard.borrow();
        assert_eq!(heard.len(), 2);
        assert!(heard[0].0.starts_with("Key {"));
        assert!(heard[0].1, "GPUI gave the key to a window");
        assert_eq!(heard[1], ("PointerFrame".to_owned(), false));
    }

    #[test]
    fn nothing_is_current_without_a_listener() {
        let _guest = keyboard(&key(30));
        assert!(current().is_none());
        // Outside an event, or without a listener, there is nothing to note.
        note_dispatched();
    }

    #[test]
    fn a_panic_while_handling_leaves_nothing_behind() {
        let heard = heard();
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _guest = keyboard(&key(30));
            panic!("in GPUI");
        }));
        std::panic::set_hook(hook);
        assert!(result.is_err());
        assert!(current().is_none());
        assert!(
            heard.borrow().is_empty(),
            "the listener is not called while unwinding"
        );
    }

    #[test]
    fn an_event_without_a_meaning_is_not_told() {
        let heard = heard();
        {
            let _guest = pointer(&wl_pointer::Event::Axis {
                time: 0,
                axis: WEnum::Unknown(9),
                value: 1.,
            });
            assert!(current().is_none());
        }
        assert!(heard.borrow().is_empty());
    }

    #[test]
    fn without_a_client_nothing_can_be_done() {
        assert!(keymap().is_none());
        assert!(!set_cursor(0, Cursor::Hidden));
        assert!(commit_text_input(&TextInputState::default()).is_none());
        key_taken();
        take_text_input(true);
        assert!(!text_input_taken(), "it was not taken from anyone");
        want_relative_motion(true);
        want_relative_motion(false);
        release_pointer();
    }

    #[test]
    fn an_empty_region_is_nowhere() {
        use gpui::{point, px, size};
        let rectangle =
            |x, y, width, height| Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
        assert_eq!(region_rectangles(&[]), [(-1, -1, 1, 1)]);
        assert_eq!(
            region_rectangles(&[rectangle(10.2, 10., 0.7, 40.)]),
            [(-1, -1, 1, 1)]
        );
        assert_eq!(
            region_rectangles(&[rectangle(10.5, 20., 99.6, 40.), rectangle(0., 0., 0., 5.)]),
            [(11, 20, 99, 40)]
        );
    }

    #[test]
    fn a_shape_the_device_does_not_know_becomes_one_it_does() {
        assert_eq!(supported_shape(Shape::DndAsk, 1), Shape::Default);
        assert_eq!(supported_shape(Shape::AllResize, 1), Shape::AllScroll);
        assert_eq!(supported_shape(Shape::AllResize, 2), Shape::AllResize);
        assert_eq!(supported_shape(Shape::Text, 1), Shape::Text);
    }

    struct State;

    delegate_noop!(State: ignore WlSeat);
    delegate_noop!(State: ignore WlSurface);
    delegate_noop!(State: ignore ZwpTextInputManagerV3);

    impl Dispatch<WlRegistry, ()> for State {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    thread_local! {
        /// The text input's events that were GPUI's to handle.
        static HANDLED: RefCell<Vec<String>> = RefCell::default();
    }

    impl Dispatch<ZwpTextInputV3, TextInputCommits> for State {
        fn event(
            _: &mut Self,
            object: &ZwpTextInputV3,
            event: zwp_text_input_v3::Event,
            _: &TextInputCommits,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let _guest = text_input(object, &event);
            let events = for_gpui(object, event);
            HANDLED.with_borrow_mut(|handled| {
                handled.extend(events.iter().map(|event| match event {
                    zwp_text_input_v3::Event::CommitString { text } => format!("{text:?}"),
                    zwp_text_input_v3::Event::Done { serial } => format!("done {serial}"),
                    event => format!("{event:?}"),
                }));
            });
        }
    }

    fn handled() -> Vec<String> {
        HANDLED.take()
    }

    /// An event of `object`, as a compositor sends it.
    fn send(server: &mut UnixStream, object: &ZwpTextInputV3, event: u32, arguments: &[u32]) {
        let length = 8 + 4 * arguments.len() as u32;
        let head = [object.id().protocol_id(), length << 16 | event];
        for word in head.iter().chain(arguments) {
            server.write_all(&word.to_ne_bytes()).unwrap();
        }
    }

    fn send_done(server: &mut UnixStream, object: &ZwpTextInputV3, serial: u32) {
        send(server, object, 5, &[serial]);
    }

    /// `commit_string` with a text of up to three bytes.
    fn send_text(server: &mut UnixStream, object: &ZwpTextInputV3, text: &str) {
        let mut padded = [0; 4];
        padded[..text.len()].copy_from_slice(text.as_bytes());
        let length = text.len() as u32 + 1;
        send(server, object, 3, &[length, u32::from_ne_bytes(padded)]);
    }

    fn receive(queue: &mut EventQueue<State>) {
        queue.prepare_read().unwrap().read().unwrap();
        queue.dispatch_pending(&mut State).unwrap();
    }

    struct Session {
        server: UnixStream,
        connection: Connection,
        queue: EventQueue<State>,
        seat: WlSeat,
        manager: ZwpTextInputManagerV3,
        surface: WlSurface,
    }

    fn session() -> Session {
        let (client, server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let queue = connection.new_event_queue::<State>();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        Session {
            seat: registry.bind(1, wl_seat::EVT_NAME_SINCE, &qh, ()),
            manager: registry.bind(2, zwp_text_input_manager_v3::REQ_DESTROY_SINCE, &qh, ()),
            surface: registry.bind(3, 1, &qh, ()),
            server,
            connection,
            queue,
        }
    }

    #[test]
    fn a_done_answers_the_last_commit_on_its_object() {
        let heard = heard();
        let Session {
            mut server,
            connection,
            mut queue,
            seat,
            manager,
            ..
        } = session();
        let qh = queue.handle();
        let first = manager.get_text_input(&seat, &qh, TextInputCommits::default());

        commit(&first);
        commit(&first);
        connection.flush().unwrap();
        send_done(&mut server, &first, 1);
        send_done(&mut server, &first, 2);
        receive(&mut queue);

        // A seat made again has a new object, which counts from zero.
        first.destroy();
        let second = manager.get_text_input(&seat, &qh, TextInputCommits::default());
        commit(&second);
        connection.flush().unwrap();
        send_done(&mut server, &second, 1);
        receive(&mut queue);

        let told: Vec<_> = heard
            .borrow()
            .iter()
            .map(|(event, _)| event.clone())
            .collect();
        assert_eq!(
            told,
            [
                "TextInputDone { serial: 1, current: false }",
                "TextInputDone { serial: 2, current: true }",
                "TextInputDone { serial: 1, current: true }",
            ]
        );
    }

    #[test]
    fn a_text_for_the_field_before_does_not_come_to_gpui() {
        let Session {
            mut server,
            connection,
            mut queue,
            seat,
            manager,
            ..
        } = session();
        let object = manager.get_text_input(&seat, &queue.handle(), TextInputCommits::default());
        let mut answer = |text: &str, serial| {
            send_text(&mut server, &object, text);
            send_done(&mut server, &object, serial);
            receive(&mut queue);
            handled()
        };
        commit(&object);
        connection.flush().unwrap();
        assert_eq!(answer("a", 1), ["Some(\"a\")", "done 1"]);

        // It was lent, described once, and given back.
        GUEST.with_borrow_mut(|guest| guest.text_input_taken = true);
        commit(&object);
        commit(&object);
        GUEST.with_borrow_mut(|guest| guest.text_input_taken = false);
        commit(&object);
        given_back(&object);
        commit(&object);
        connection.flush().unwrap();
        assert!(answer("b", 1).is_empty());
        assert!(answer("c", 3).is_empty());
        // A compositor need not answer each commit.
        assert_eq!(answer("d", 5), ["Some(\"d\")", "done 5"]);
        assert_eq!(answer("e", 5), ["Some(\"e\")", "done 5"]);
    }

    #[test]
    fn a_text_that_waits_goes_with_the_window() {
        let Session {
            mut server,
            connection,
            mut queue,
            seat,
            manager,
            surface,
        } = session();
        let object = manager.get_text_input(&seat, &queue.handle(), TextInputCommits::default());
        commit(&object);
        given_back(&object);
        connection.flush().unwrap();
        send_text(&mut server, &object, "a");
        const LEAVE: u32 = 1;
        send(&mut server, &object, LEAVE, &[surface.id().protocol_id()]);
        send_done(&mut server, &object, 1);
        receive(&mut queue);
        let handled = handled();
        assert_eq!(handled.last().unwrap(), "done 1");
        assert!(
            !handled.iter().any(|event| event.contains("\"a\"")),
            "{handled:?}"
        );
    }

    #[test]
    fn the_numbers_of_commits_begin_again() {
        let commits = TextInputCommits::default();
        assert!(commits.are_answered_for_gpui());
        commits.before_gpui.store(1, Ordering::Relaxed);
        commits.answered.store(u32::MAX, Ordering::Relaxed);
        assert!(!commits.are_answered_for_gpui());
        commits.answered.store(1, Ordering::Relaxed);
        assert!(commits.are_answered_for_gpui());
        commits.before_gpui.store(u32::MAX, Ordering::Relaxed);
        assert!(commits.are_answered_for_gpui());
    }
}
