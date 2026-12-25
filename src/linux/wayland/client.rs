// Modified by Longbridge for gpui-fast.
// Modified for parasol: pointer frames without axis_source scroll too (PAR-14).
// Modified for parasol: key repeat waits for the compositor (PAR-31).
// Modified for parasol: seat devices follow their capability, the text input the seat (PAR-33).
// Modified for parasol: drags of a value within the application, with a picture (PAR-4).
// Modified for parasol: images are written to the clipboard (PAR-56).
// Modified for parasol: raw input, and lending of the cursor and the text input (PAR-46).
use std::{
    cell::{RefCell, RefMut},
    fs::File,
    hash::Hash,
    io::Write as _,
    ops::Range,
    os::{
        fd::{AsFd as _, AsRawFd, BorrowedFd, FromRawFd as _, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use ashpd::WindowIdentifier;
use calloop::{
    LoopHandle, RegistrationToken,
    ping::Ping,
    timer::{TimeoutAction, Timer},
};
use filedescriptor::Pipe;
use gpui_util::{ResultExt as _, collections::FxHashMap};
use http_client::Url;
use smallvec::SmallVec;
use wayland_backend::client::ObjectId;
use wayland_backend::protocol::WEnum;
use wayland_client::event_created_child;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_output, wl_region,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_display, wl_keyboard, wl_pointer, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1, ext_background_effect_surface_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1;
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1, zwp_pointer_gestures_v1,
};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::{
    self, ZwpPrimarySelectionOfferV1,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ContentHint, ContentPurpose,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols::xdg::system_bell::v1::client::xdg_system_bell_v1;
use wayland_protocols::{
    wp::cursor_shape::v1::client::{wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1},
    xdg::dialog::v1::client::xdg_wm_dialog_v1::{self, XdgWmDialogV1},
};
use wayland_protocols::{
    wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
    xdg::dialog::v1::client::xdg_dialog_v1::XdgDialogV1,
};
use wayland_protocols_plasma::blur::client::{org_kde_kwin_blur, org_kde_kwin_blur_manager};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb::ffi::XKB_KEYMAP_FORMAT_TEXT_V1;
use xkbcommon::xkb::{self, KEYMAP_COMPILE_NO_FLAGS, Keycode};

use super::{
    display::{WaylandDisplay, refresh_interval_from_millihertz},
    window::{ImeInput, WaylandWindowStatePtr},
};

use crate::fast::guest::TextInputCommits;
use crate::linux::{
    DOUBLE_CLICK_INTERVAL, LinuxCommon, LinuxKeyboardLayout, PIPE_READ_TIMEOUT, SCROLL_LINES,
    capslock_from_xkb, cursor_style_to_icon_names, get_xkb_compose_state, is_within_click_distance,
    keystroke_from_xkb, keystroke_underlying_dead_key, modifiers_from_xkb, new_xkb_context,
    open_uri_internal, read_fd_with_timeout, reveal_path_internal,
    wayland::{
        clipboard::{
            Clipboard, DRAGGED_VALUE_MIME_TYPE, DataOffer, FILE_LIST_MIME_TYPE, ReceiveData,
            TEXT_MIME_TYPES,
        },
        cursor::Cursor,
        serial::{ActivationContext, Serial, SerialKind, SerialTracker},
        to_shape,
        window::WaylandWindow,
    },
    xdg_desktop_portal::{Event as XDPEvent, XDPEventSource},
};
use gpui::{
    AnyWindowHandle, Bounds, Capslock, CursorStyle, DevicePixels, DragImage, ExternalDragPayload,
    ExternalDragResult, FileDragPaths, FileDropEvent, ForegroundExecutor, GraphicalEnvironment,
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection,
    NotDroppedReason, Pixels, PlatformDisplay, PlatformFrameSignal, PlatformInput,
    PlatformKeyboardLayout, PlatformWindow, Point, ScrollDelta, ScrollEvent, ScrollSource,
    SharedString, Size, TouchPhase, WindowButtonLayout, WindowKind, WindowParams, point, px, size,
};
use gpui_renderer_wgpu::{CompositorGpuHint, GpuContext};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};

/// Used to convert evdev scancode to xkb scancode
const MIN_KEYCODE: u32 = 8;

const UNKNOWN_KEYBOARD_LAYOUT_NAME: SharedString = SharedString::new_static("unknown");
const XDG_ACTIVATION_TOKEN_ENV_VAR: &str = "XDG_ACTIVATION_TOKEN";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImeCursorRectangle {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl From<Bounds<Pixels>> for ImeCursorRectangle {
    fn from(bounds: Bounds<Pixels>) -> Self {
        Self {
            x: bounds.origin.x.as_f32() as i32,
            y: bounds.origin.y.as_f32() as i32,
            width: bounds.size.width.as_f32() as i32,
            height: bounds.size.height.as_f32() as i32,
        }
    }
}

trait ImeCursorRectangleSink {
    fn set_ime_cursor_rectangle(&self, x: i32, y: i32, width: i32, height: i32);
    fn commit_ime_state(&self);
}

impl ImeCursorRectangleSink for zwp_text_input_v3::ZwpTextInputV3 {
    fn set_ime_cursor_rectangle(&self, x: i32, y: i32, width: i32, height: i32) {
        self.set_cursor_rectangle(x, y, width, height);
    }

    fn commit_ime_state(&self) {
        crate::fast::guest::commit(self);
    }
}

fn set_ime_cursor_rectangle(
    text_input: &impl ImeCursorRectangleSink,
    cursor_rectangle: ImeCursorRectangle,
) {
    text_input.set_ime_cursor_rectangle(
        cursor_rectangle.x,
        cursor_rectangle.y,
        cursor_rectangle.width,
        cursor_rectangle.height,
    );
}

fn update_ime_cursor_rectangle(
    text_input: &impl ImeCursorRectangleSink,
    last_ime_cursor_rectangle: &mut Option<ImeCursorRectangle>,
    bounds: Bounds<Pixels>,
) {
    let cursor_rectangle = ImeCursorRectangle::from(bounds);
    if *last_ime_cursor_rectangle == Some(cursor_rectangle) {
        return;
    }

    *last_ime_cursor_rectangle = Some(cursor_rectangle);
    set_ime_cursor_rectangle(text_input, cursor_rectangle);
    text_input.commit_ime_state();
}

fn set_ime_cursor_rectangle_after_done(
    text_input: &impl ImeCursorRectangleSink,
    last_ime_cursor_rectangle: &mut Option<ImeCursorRectangle>,
    bounds: Bounds<Pixels>,
    should_commit: bool,
) {
    if should_commit {
        update_ime_cursor_rectangle(text_input, last_ime_cursor_rectangle, bounds);
    } else {
        set_ime_cursor_rectangle(text_input, ImeCursorRectangle::from(bounds));
    }
}

/// Pacing for retry ticks: a fixed 60Hz interval. Retries only occur for throttled or
/// failed-present frames, so matching the output's actual refresh rate wouldn't be observable.
const FRAME_RETRY_INTERVAL: Duration = Duration::from_micros(16_667);

pub(crate) fn take_startup_activation_token_from_environment() -> Option<String> {
    let token = std::env::var(XDG_ACTIVATION_TOKEN_ENV_VAR)
        .ok()
        .filter(|token| !token.is_empty());
    // Per the xdg-activation spec, so that programs we launch don't inherit the token.
    // SAFETY: `LinuxPlatform::new` calls this before it starts any threads.
    unsafe { std::env::remove_var(XDG_ACTIVATION_TOKEN_ENV_VAR) };
    token
}

/// Takes the Wayland connection that `WAYLAND_SOCKET` hands to this process, as libwayland does.
pub(crate) fn take_wayland_socket_from_environment() -> Option<UnixStream> {
    const WAYLAND_SOCKET_ENV_VAR: &str = "WAYLAND_SOCKET";
    let value = std::env::var_os(WAYLAND_SOCKET_ENV_VAR)?;
    // Removed so that programs we launch don't inherit it, as libwayland does.
    // SAFETY: `LinuxPlatform::new` calls this before it starts any threads.
    unsafe { std::env::remove_var(WAYLAND_SOCKET_ENV_VAR) };
    let Some(fd) = value
        .to_str()
        .and_then(|value| value.parse::<RawFd>().ok())
        .filter(|fd| *fd >= 0)
    else {
        log::error!("ignoring WAYLAND_SOCKET={value:?}, which is not a file descriptor");
        return None;
    };
    // SAFETY: the process that started us passes this descriptor for us to own. It is inherited
    // across exec, so mark it close-on-exec to keep it from programs we launch.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == -1 {
            log::error!(
                "ignoring WAYLAND_SOCKET={fd}: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(UnixStream::from_raw_fd(fd))
    }
}

#[derive(Clone)]
pub(crate) struct Globals {
    pub(crate) qh: QueueHandle<WaylandClientStatePtr>,
    pub(crate) activation: Option<xdg_activation_v1::XdgActivationV1>,
    pub(crate) compositor: wl_compositor::WlCompositor,
    pub(crate) fast_subcompositor:
        Option<wayland_client::protocol::wl_subcompositor::WlSubcompositor>,
    pub(crate) cursor_shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    pub(crate) data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub(crate) primary_selection_manager:
        Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    pub(crate) wm_base: xdg_wm_base::XdgWmBase,
    pub(crate) shm: wl_shm::WlShm,
    pub(crate) seat: wl_seat::WlSeat,
    pub(crate) viewporter: Option<wp_viewporter::WpViewporter>,
    pub(crate) fractional_scale_manager:
        Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub(crate) decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub(crate) kde_blur_manager: Option<org_kde_kwin_blur_manager::OrgKdeKwinBlurManager>,
    pub(crate) background_effects_manager:
        Option<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1>,
    pub(crate) text_input_manager: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    pub(crate) gesture_manager: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1>,
    pub(crate) pointer_constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    pub(crate) relative_pointers:
        Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    pub(crate) dialog: Option<xdg_wm_dialog_v1::XdgWmDialogV1>,
    pub(crate) system_bell: Option<xdg_system_bell_v1::XdgSystemBellV1>,
    pub(crate) executor: ForegroundExecutor,
    pub(crate) frame_ping: Ping,
}

impl Globals {
    fn new(
        globals: GlobalList,
        executor: ForegroundExecutor,
        qh: QueueHandle<WaylandClientStatePtr>,
        seat: wl_seat::WlSeat,
        frame_ping: Ping,
    ) -> anyhow::Result<Self> {
        let dialog_v = XdgWmDialogV1::interface().version;
        Ok(Globals {
            activation: globals.bind(&qh, 1..=1, ()).ok(),
            compositor: globals
                .bind(
                    &qh,
                    wl_surface::REQ_SET_BUFFER_SCALE_SINCE
                        ..=wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE,
                    (),
                )
                .context("Wayland compositor does not provide a compatible wl_compositor")?,
            cursor_shape_manager: globals.bind(&qh, 1..=1, ()).ok(),
            data_device_manager: globals
                .bind(
                    &qh,
                    WL_DATA_DEVICE_MANAGER_VERSION..=WL_DATA_DEVICE_MANAGER_VERSION,
                    (),
                )
                .ok(),
            primary_selection_manager: globals.bind(&qh, 1..=1, ()).ok(),
            shm: globals
                .bind(&qh, 1..=1, ())
                .context("Wayland compositor does not provide wl_shm")?,
            seat,
            // Accept any xdg_wm_base version up to 6, which added the `suspended`
            // toplevel state; older compositors bind at their own version.
            wm_base: globals
                .bind(&qh, 1..=6, ())
                .context("Wayland compositor does not provide xdg_wm_base")?,
            viewporter: globals.bind(&qh, 1..=1, ()).ok(),
            fast_subcompositor: globals.bind(&qh, 1..=1, ()).ok(),
            fractional_scale_manager: globals.bind(&qh, 1..=1, ()).ok(),
            decoration_manager: globals.bind(&qh, 1..=1, ()).ok(),
            layer_shell: globals.bind(&qh, 1..=5, ()).ok(),
            kde_blur_manager: globals.bind(&qh, 1..=1, ()).ok(),
            background_effects_manager: globals.bind(&qh, 1..=1, ()).ok(),
            text_input_manager: globals.bind(&qh, 1..=1, ()).ok(),
            gesture_manager: globals.bind(&qh, 1..=3, ()).ok(),
            pointer_constraints: globals.bind(&qh, 1..=1, ()).ok(),
            relative_pointers: globals.bind(&qh, 1..=1, ()).ok(),
            dialog: globals.bind(&qh, dialog_v..=dialog_v, ()).ok(),
            system_bell: globals.bind(&qh, 1..=1, ()).ok(),
            executor,
            qh,
            frame_ping,
        })
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
struct InProgressOutput {
    name: Option<String>,
    scale: Option<i32>,
    position: Option<Point<DevicePixels>>,
    size: Option<Size<DevicePixels>>,
    subpixel: Option<wl_output::Subpixel>,
    refresh_interval: Option<Duration>,
}

impl InProgressOutput {
    fn complete(&self) -> Option<Output> {
        if let Some((position, size)) = self.position.zip(self.size) {
            let scale = self.scale.unwrap_or(1);
            Some(Output {
                name: self.name.clone(),
                scale,
                bounds: Bounds::new(position, size),
                subpixel: self.subpixel,
                refresh_interval: self.refresh_interval,
            })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct Output {
    pub(super) name: Option<String>,
    pub(super) scale: i32,
    pub(super) bounds: Bounds<DevicePixels>,
    pub(super) subpixel: Option<wl_output::Subpixel>,
    pub(super) refresh_interval: Option<Duration>,
}

pub(crate) struct WaylandClientState {
    serial_tracker: SerialTracker,
    pub(crate) globals: Globals,
    wl_display: wl_display::WlDisplay,
    pub(super) gpu_context: GpuContext,
    pub(super) compositor_gpu: Option<CompositorGpuHint>,
    wl_seat: wl_seat::WlSeat, // TODO: Multi seat support
    seat_capabilities: wl_seat::Capability,
    pub(crate) wl_pointer: Option<wl_pointer::WlPointer>,
    pinch_gesture: Option<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1>,
    pinch_scale: f32,
    wl_keyboard: Option<wl_keyboard::WlKeyboard>,
    pub(crate) cursor_shape_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    data_device: Option<wl_data_device::WlDataDevice>,
    primary_selection: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    pub(crate) text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    pub(crate) pre_edit_text: Option<String>,
    pub(crate) ime_pre_edit: Option<String>,
    pub(crate) ime_pre_edit_range: Option<Range<usize>>,
    pub(crate) composing: bool,
    pub(crate) last_ime_cursor_rectangle: Option<ImeCursorRectangle>,
    // Surface to Window mapping
    pub(crate) windows: FxHashMap<ObjectId, WaylandWindowStatePtr>,
    pub(crate) fast_composition_input_surfaces: crate::fast::composition::wayland::InputSurfaces,
    // Output to scale mapping
    outputs: FxHashMap<ObjectId, Output>,
    // Kept after each `done`, since outputs only resend the properties that
    // changed before the next one.
    in_progress_outputs: FxHashMap<ObjectId, InProgressOutput>,
    wl_outputs: FxHashMap<ObjectId, wl_output::WlOutput>,
    // Registry global names of the outputs, for `global_remove`.
    output_globals: FxHashMap<u32, ObjectId>,
    keyboard_layout: LinuxKeyboardLayout,
    pub(crate) keymap_state: Option<xkb::State>,
    pub(crate) compose_state: Option<xkb::compose::State>,
    drag: DragState,
    external_drag: Option<ExternalDrag>,
    click: ClickState,
    pub(crate) repeat: KeyRepeat,
    pub(crate) modifiers: Modifiers,
    pub(super) capslock: Capslock,
    pub(super) mouse_location: Option<Point<Pixels>>,
    continuous_scroll_delta: Option<Point<Pixels>>,
    discrete_scroll_delta: Option<Point<f32>>,
    pub(crate) fast_wheel: crate::fast::wayland_wheel::WheelScroll,
    pub(crate) vertical_modifier: f32,
    pub(crate) horizontal_modifier: f32,
    pub(crate) scroll_event_received: bool,
    enter_token: Option<()>,
    button_pressed: Option<MouseButton>,
    mouse_focused_window: Option<WaylandWindowStatePtr>,
    keyboard_focused_window: Option<WaylandWindowStatePtr>,
    loop_handle: LoopHandle<'static, ()>,
    cursor_style: Option<CursorStyle>,
    pub(crate) cursor_hidden_window: Option<WaylandWindowStatePtr>,
    clipboard: Clipboard,
    data_offers: Vec<DataOffer<WlDataOffer>>,
    primary_data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
    cursor: Cursor,
    startup_activation_token: Option<String>,
    /// The environment this connection was made in, without its activation token.
    graphical_environment: GraphicalEnvironment,
    /// Long-lived sources this client registered on the loop, removed when it drops.
    registrations: Vec<RegistrationToken>,
    common: Rc<RefCell<LinuxCommon>>,
    pub(crate) ime_enabled: Option<bool>,
    held_key: crate::fast::held_key::HeldKey,
}

struct DragState<DataOffer = wl_data_offer::WlDataOffer, Window = WaylandWindowStatePtr> {
    data_offer: Option<DataOffer>,
    window: Option<Window>,
    /// The surface of the window the drag is over, which its positions are relative to.
    surface: Option<ObjectId>,
    position: Point<Pixels>,
    uri_read_generation: u64,
}

impl<DataOffer, Window> DragState<DataOffer, Window> {
    fn begin_uri_read(&mut self) -> u64 {
        self.invalidate_uri_read();
        self.uri_read_generation
    }

    fn invalidate_uri_read(&mut self) {
        self.uri_read_generation = self.uri_read_generation.wrapping_add(1);
    }

    fn is_uri_read_current(&self, generation: u64) -> bool {
        self.uri_read_generation == generation
    }
}

trait FileDragDataOffer {
    fn refuse(&self, serial: u32);
    fn finish(&self);
    fn destroy(&self);
}

impl FileDragDataOffer for wl_data_offer::WlDataOffer {
    fn refuse(&self, serial: u32) {
        self.accept(serial, None);
    }

    fn finish(&self) {
        wl_data_offer::WlDataOffer::finish(self);
    }

    fn destroy(&self) {
        wl_data_offer::WlDataOffer::destroy(self);
    }
}

impl<DataOffer, Window> DragState<DataOffer, Window>
where
    DataOffer: FileDragDataOffer + Clone,
    Window: Clone,
{
    /// Refuses the offer that entered with `serial`, and holds on to it until the drag leaves:
    /// some compositors (wlroots) cancel the drag when it is destroyed before.
    fn refuse(&mut self, data_offer: DataOffer, serial: u32) {
        self.release();
        data_offer.refuse(serial);
        self.data_offer = Some(data_offer);
    }

    /// Refuses an offer that turned out to have no files.
    fn refuse_uri_read(&mut self, generation: u64, data_offer: DataOffer, serial: u32) {
        if self.is_uri_read_current(generation) {
            self.refuse(data_offer, serial);
        } else {
            data_offer.destroy();
        }
    }

    /// Lets go of the offer, and of the window it was over.
    fn release(&mut self) -> Option<Window> {
        self.invalidate_uri_read();
        if let Some(data_offer) = self.data_offer.take() {
            data_offer.destroy();
        }
        self.window.take()
    }

    fn handle_leave(&mut self) -> Option<(Window, PlatformInput)> {
        let window = self.release()?;
        Some((window, PlatformInput::FileDrop(FileDropEvent::Exited {})))
    }

    /// `outbound` is the drag this application started, if one is under way.
    fn handle_drop(
        &mut self,
        outbound: Option<&mut ExternalDragProgress>,
    ) -> Option<(Window, PlatformInput)> {
        // An offer no window took was not accepted, and must not be finished.
        if let (Some(_), Some(data_offer)) = (&self.window, &self.data_offer) {
            data_offer.finish();
        }
        let window = self.release()?;
        if let Some(outbound) = outbound {
            outbound.dropped_on_own_window = true;
        }
        Some((
            window,
            PlatformInput::FileDrop(FileDropEvent::Submit {
                position: self.position,
            }),
        ))
    }

    /// Reports a release over the window that came without `drop`, because the compositor did
    /// not have this client's acceptance yet. `finish` would be a protocol error then.
    fn handle_unaccepted_drop(&mut self) -> Option<(Window, PlatformInput)> {
        let window = self.release()?;
        Some((
            window,
            PlatformInput::FileDrop(FileDropEvent::Submit {
                position: self.position,
            }),
        ))
    }

    /// Applies an event of the data source of an outbound drag. Returns the input for the
    /// window the drag is over, if the event has any, and the drag's result once it is known.
    fn handle_source_event(
        &mut self,
        drag: &mut ExternalDragProgress,
        event: &wl_data_source::Event,
    ) -> (Option<(Window, PlatformInput)>, Option<ExternalDragResult>) {
        match event {
            wl_data_source::Event::Target { mime_type } => {
                // KWin sends an empty string where the protocol has a null one.
                drag.target_accepted = mime_type
                    .as_ref()
                    .is_some_and(|mime_type| !mime_type.is_empty());
                (None, None)
            }
            wl_data_source::Event::Action { dnd_action } => {
                drag.action_selected =
                    matches!(dnd_action, WEnum::Value(action) if !action.is_empty());
                (None, None)
            }
            // The release decides where a dragged value goes. The events after it can't: a
            // desktop that takes any type ends the drag with `dnd_finished`, as a drop on one
            // of our windows does.
            wl_data_source::Event::DndDropPerformed if drag.dragged_value_payload => {
                let input = self.handle_unaccepted_drop();
                let result = if input.is_some() || drag.dropped_on_own_window {
                    ExternalDragResult::Dropped
                } else {
                    ExternalDragResult::NotDropped {
                        reason: Some(NotDroppedReason::NoTarget),
                    }
                };
                (input, Some(result))
            }
            wl_data_source::Event::DndDropPerformed => {
                drag.released_without_target = !(drag.target_accepted && drag.action_selected);
                (None, None)
            }
            wl_data_source::Event::DndFinished => (None, Some(ExternalDragResult::Dropped)),
            wl_data_source::Event::Cancelled => {
                let reason = drag
                    .released_without_target
                    .then_some(NotDroppedReason::NoTarget);
                (None, Some(ExternalDragResult::NotDropped { reason }))
            }
            _ => (None, None),
        }
    }

    fn handle_dragged_value_enter(
        &mut self,
        data_offer: DataOffer,
        window: Window,
        position: Point<Pixels>,
    ) -> Option<(Window, PlatformInput)> {
        let generation = self.begin_uri_read();
        self.complete_uri_read(
            generation,
            data_offer,
            window,
            position,
            gpui::ExternalPaths::default(),
        )
    }

    fn complete_uri_read(
        &mut self,
        generation: u64,
        data_offer: DataOffer,
        window: Window,
        position: Point<Pixels>,
        paths: gpui::ExternalPaths,
    ) -> Option<(Window, PlatformInput)> {
        if !self.is_uri_read_current(generation) {
            data_offer.destroy();
            return None;
        }

        self.data_offer = Some(data_offer);
        self.window = Some(window.clone());
        self.position = position;
        Some((
            window,
            PlatformInput::FileDrop(FileDropEvent::Entered { position, paths }),
        ))
    }
}

/// Keeps `offer` until an event says whether it is the clipboard's or a drag's, beside the
/// clipboard's present one. Returns the offer it pushes out.
fn keep_offer<T: ReceiveData>(offers: &mut Vec<DataOffer<T>>, offer: T) -> Option<T> {
    offers.push(DataOffer::new(offer));
    (offers.len() > 2).then(|| offers.remove(0).inner)
}

/// Takes a drag's offer out. There is one for each surface a drag enters, and left there they
/// would push the clipboard's out.
fn take_offer<T: ReceiveData + PartialEq>(
    offers: &mut Vec<DataOffer<T>>,
    offer: &T,
) -> Option<DataOffer<T>> {
    let index = offers.iter().position(|kept| kept.inner == *offer)?;
    Some(offers.remove(index))
}

/// Gives `window` the `input` that ends a drag over it, then takes the pointer out of it. The
/// drag's moves hovered what they passed, and the pointer had left when the drag began, so no
/// `wl_pointer.leave` clears that. After a drop it enters again where it is.
fn end_drag_over(
    state: RefMut<WaylandClientState>,
    window: WaylandWindowStatePtr,
    input: PlatformInput,
) {
    let exit = MouseExitEvent {
        position: state.drag.position,
        pressed_button: None,
        modifiers: state.modifiers,
    };
    drop(state);
    window.handle_input(input);
    window.handle_input(PlatformInput::MouseExited(exit));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataSourceKind {
    Clipboard,
    Drag,
}

pub(crate) struct ExternalDrag {
    source: wl_data_source::WlDataSource,
    bytes: Vec<u8>,
    /// The window it started in, until that closes.
    window: Option<WaylandWindowStatePtr>,
    progress: ExternalDragProgress,
    icon: Option<DragIcon>,
}

/// The picture under the pointer during an outbound drag: a drag-and-drop icon surface showing
/// a [`DragImage`]. Dropping it takes the picture away.
struct DragIcon {
    surface: wl_surface::WlSurface,
    viewport: Option<wp_viewport::WpViewport>,
    buffer: wl_buffer::WlBuffer,
    size: Size<DevicePixels>,
    /// Where the icon's top-left corner is from the pointer, in surface coordinates.
    offset: Point<i32>,
}

impl DragIcon {
    fn new(globals: &Globals, image: &DragImage, scale_factor: f32) -> Option<Self> {
        let logical_size = image.size().map(|length| length.round());
        let image =
            DragImage::new(image.image().clone(), logical_size).offset(image.offset_from_pointer());
        let surface_scale = match globals.viewporter {
            Some(_) => 1,
            None => scale_factor.ceil().max(1.) as i32,
        };
        // With a viewport the picture has the window's own scale. Without one the buffer's
        // scale is a whole number, which its size has to be a multiple of.
        let (size, pixels) = image.premultiplied_bgra(match globals.viewporter {
            Some(_) => scale_factor,
            None => surface_scale as f32,
        })?;
        let file = shm_file(&pixels).context("drag image").log_err()?;
        let pool = globals
            .shm
            .create_pool(file.as_fd(), pixels.len() as i32, &globals.qh, ());
        // `Argb8888` is little-endian: BGRA in memory, with premultiplied alpha, as `pixels` is.
        let buffer = pool.create_buffer(
            0,
            size.width.0,
            size.height.0,
            size.width.0 * 4,
            wl_shm::Format::Argb8888,
            &globals.qh,
            (),
        );
        // The buffer keeps the memory; the pool and the file aren't needed once it's made.
        pool.destroy();
        let surface = globals.compositor.create_surface(&globals.qh, ());
        surface.set_buffer_scale(surface_scale);
        let viewport = globals.viewporter.as_ref().map(|viewporter| {
            let viewport = viewporter.get_viewport(&surface, &globals.qh, ());
            let destination = logical_size.map(|length| (length.as_f32() as i32).max(1));
            viewport.set_destination(destination.width, destination.height);
            viewport
        });
        let offset = image
            .offset_from_pointer()
            .map(|length| length.round().as_f32() as i32);
        Some(Self {
            surface,
            viewport,
            buffer,
            size,
            offset,
        })
    }

    /// Shows the picture, once the surface is the drag's icon. The icon's top-left corner
    /// starts at the pointer, and the offset moves it from there. Only this commit may carry
    /// one: the compositor adds up the offsets of every commit.
    fn show(&self) {
        let Point { x, y } = self.offset;
        if self.surface.version() >= 5 {
            self.surface.attach(Some(&self.buffer), 0, 0);
            self.surface.offset(x, y);
        } else {
            self.surface.attach(Some(&self.buffer), x, y);
        }
        if self.surface.version() >= 4 {
            self.surface
                .damage_buffer(0, 0, self.size.width.0, self.size.height.0);
        } else {
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        }
        self.surface.commit();
    }
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.surface.destroy();
        self.buffer.destroy();
    }
}

/// An anonymous file in memory holding `bytes`, to share with the compositor.
fn shm_file(bytes: &[u8]) -> anyhow::Result<File> {
    // SAFETY: The name is a nul-terminated string; the call returns a new descriptor or -1.
    let fd = unsafe { libc::memfd_create(c"gpui-drag-image".as_ptr(), libc::MFD_CLOEXEC) };
    anyhow::ensure!(
        fd >= 0,
        "memfd_create failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `fd` was just created, and nothing else owns it.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    Ok(file)
}

/// What the compositor has said of an outbound drag.
#[derive(Default)]
struct ExternalDragProgress {
    dragged_value_payload: bool,
    target_accepted: bool,
    action_selected: bool,
    dropped_on_own_window: bool,
    released_without_target: bool,
}

fn file_uri_list(paths: &FileDragPaths) -> String {
    paths
        .entries()
        .iter()
        .filter_map(|(path, _)| Url::from_file_path(path).ok())
        .fold(String::new(), |mut list, url| {
            list.push_str(url.as_str());
            list.push_str("\r\n");
            list
        })
}

struct ClickState {
    last_mouse_button: Option<MouseButton>,
    last_click: Instant,
    last_location: Point<Pixels>,
    current_count: usize,
}

pub(crate) struct KeyRepeat {
    characters_per_second: u32,
    delay: Duration,
    current_id: u64,
    current_keycode: Option<xkb::Keycode>,
    /// The press being repeated, as its repeats send it.
    held: Option<KeyDownEvent>,
}

impl KeyRepeat {
    /// Starts repeating a new press. Returns its id and how long until the
    /// first repeat, or `None` when keys do not repeat.
    fn press(&mut self, keycode: xkb::Keycode, event: KeyDownEvent) -> Option<(u64, Duration)> {
        self.current_id += 1;
        self.current_keycode = Some(keycode);
        self.held = Some(KeyDownEvent {
            is_held: true,
            ..event
        });
        (self.characters_per_second > 0).then_some((self.current_id, self.delay))
    }

    fn release(&mut self, keycode: xkb::Keycode) {
        if self.current_keycode == Some(keycode) {
            self.current_keycode = None;
            self.held = None;
        }
    }

    pub(crate) fn stop(&mut self) {
        self.current_id += 1;
        self.current_keycode = None;
        self.held = None;
    }

    fn is_repeating(&self, id: u64) -> bool {
        id == self.current_id && self.current_keycode.is_some()
    }

    /// The repeat of press `id` that was due at `due`, now that the compositor
    /// has answered, and when the one after it is due.
    fn confirm(&self, id: u64, due: Instant, now: Instant) -> Option<(KeyDownEvent, Instant)> {
        if !self.is_repeating(id) || self.characters_per_second == 0 {
            return None;
        }
        let event = self.held.clone()?;
        let interval = Duration::from_secs(1) / self.characters_per_second;
        // No catching up: the repeats missed while the sync was unanswered
        // would otherwise all go out at once.
        let next = due + interval;
        let next = if next > now { next } else { now + interval };
        Some((event, next))
    }
}

/// User data of the `wl_display.sync` sent before a repeat of press `id`.
pub(crate) struct KeyRepeatSync {
    id: u64,
    due: Instant,
}

/// Repeats press `id` at `due`, once the compositor has answered a sync sent
/// then.
fn schedule_key_repeat(
    this: &WaylandClientStatePtr,
    state: &mut WaylandClientState,
    id: u64,
    due: Instant,
) {
    let this = this.clone();
    state
        .loop_handle
        .insert_source(Timer::from_deadline(due), move |_, _, _| {
            let Some(client) = this.0.upgrade() else {
                return TimeoutAction::Drop;
            };
            let state = client.borrow();
            if state.repeat.is_repeating(id) && state.keyboard_focused_window.is_some() {
                // The compositor may still owe us this key's release. It
                // answers the sync only after the events it sent before, so
                // the repeat waits for the answer.
                state
                    .wl_display
                    .sync(&state.globals.qh, KeyRepeatSync { id, due });
            }
            TimeoutAction::Drop
        })
        .unwrap();
}

pub(crate) enum PendingActivation {
    /// URI to open in the web browser.
    Uri(String),
    /// Path to open in the file explorer.
    Path(PathBuf),
    /// A window from ourselves to raise.
    Window(ObjectId),
}

impl WaylandClientState {
    fn consume_startup_activation_token(&mut self, surface: &wl_surface::WlSurface) {
        let Some(startup_activation_token) = self.startup_activation_token.take() else {
            return;
        };
        let Some(activation) = self.globals.activation.as_ref() else {
            return;
        };
        activation.activate(startup_activation_token, surface);
    }
}

/// This struct is required to conform to Rust's orphan rules, so we can dispatch on the state but hand the
/// window to GPUI.
#[derive(Clone)]
pub(crate) struct WaylandClientStatePtr(Weak<RefCell<WaylandClientState>>);

impl WaylandClientStatePtr {
    pub(crate) fn get_client(&self) -> Rc<RefCell<WaylandClientState>> {
        self.0
            .upgrade()
            .expect("The pointer should always be valid when dispatching in wayland")
    }

    /// Reports that the outputs may have changed. The client state and
    /// `LinuxCommon` must not be borrowed, since GPUI reads the displays while
    /// handling it.
    fn report_displays_changed(&self) {
        let common = self.get_client().borrow().common.clone();
        let callback = common.borrow_mut().callbacks.displays_changed.take();
        if let Some(mut callback) = callback {
            callback();
            common
                .borrow_mut()
                .callbacks
                .displays_changed
                .get_or_insert(callback);
        }
    }

    /// Returns the client, or `None` if it was dropped, for example by a switch to headless mode.
    pub(super) fn try_get_client(&self) -> Option<Rc<RefCell<WaylandClientState>>> {
        self.0.upgrade()
    }

    /// The only output, when exactly one is connected.
    pub(super) fn sole_output(&self) -> Option<(ObjectId, Output)> {
        let client = self.try_get_client()?;
        let state = client.try_borrow().ok()?;
        let mut outputs = state.outputs.iter();
        let (id, output) = outputs.next()?;
        if outputs.next().is_some() {
            return None;
        }
        Some((id.clone(), output.clone()))
    }

    fn dispatch_scheduled_frames(&self) {
        let Some(client) = self.0.upgrade() else {
            return;
        };
        // Release the client borrow before ticking: the tick re-enters GPUI, which can
        // borrow the client again (e.g. IME updates).
        let windows = client
            .borrow()
            .windows
            .values()
            .cloned()
            .collect::<Vec<WaylandWindowStatePtr>>();
        for window in windows {
            window.scheduled_frame_fired();
        }
    }

    /// Queue a retry tick for `surface_id` one refresh interval from now. An immediate
    /// retry would spin against the frame-rate throttle that deferred the draw in the
    /// first place.
    pub(super) fn schedule_frame_retry(&self, surface_id: &ObjectId) {
        let client = self.get_client();
        let state = client.borrow();
        let surface_id = surface_id.clone();
        let this = self.clone();
        if let Err(err) = state.loop_handle.insert_source(
            Timer::from_duration(FRAME_RETRY_INTERVAL),
            move |deadline, _, _| {
                let Some(client) = this.0.upgrade() else {
                    return TimeoutAction::Drop;
                };
                let window = get_window(&mut client.borrow_mut(), &surface_id);
                if let Some(window) = window {
                    window.retry_timer_fired(deadline);
                }
                TimeoutAction::Drop
            },
        ) {
            log::error!("Failed to schedule frame retry: {err}");
        }
    }

    pub(super) fn get_serial(&self, kind: SerialKind) -> Serial {
        self.0.upgrade().unwrap().borrow().serial_tracker.get(kind)
    }

    pub(super) fn activation_context(&self) -> Option<ActivationContext> {
        self.0
            .upgrade()?
            .borrow()
            .serial_tracker
            .activation_context()
    }

    /// `scale_factor` is the window's, for the picture of the drag.
    pub(super) fn start_external_drag(
        &self,
        surface: &wl_surface::WlSurface,
        payload: &ExternalDragPayload,
        scale_factor: f32,
    ) -> bool {
        let client = self.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = get_window(&mut state, &surface.id()) else {
            return false;
        };

        // A compositor may ignore a drag that began after its button was released, and never
        // report its end (Mutter). A file drag's target may still be reading.
        if let Some(stale) = state
            .external_drag
            .take_if(|drag| drag.progress.dragged_value_payload)
        {
            stale.source.destroy();
        }

        let (Some(data_device_manager), Some(data_device)) = (
            state.globals.data_device_manager.as_ref(),
            state.data_device.as_ref(),
        ) else {
            return false;
        };

        let (mime_type, actions, bytes, image) = match payload {
            ExternalDragPayload::Files(paths) => {
                let uri_list = file_uri_list(paths);
                if uri_list.is_empty() {
                    return false;
                }
                (
                    FILE_LIST_MIME_TYPE,
                    DndAction::Copy | DndAction::Move,
                    uri_list.into_bytes(),
                    paths.image(),
                )
            }
            ExternalDragPayload::DraggedValue { image } => (
                DRAGGED_VALUE_MIME_TYPE,
                DndAction::Move,
                Vec::new(),
                image.as_ref(),
            ),
        };

        let serial = state.serial_tracker.get(SerialKind::MousePress);
        let source =
            data_device_manager.create_data_source(&state.globals.qh, DataSourceKind::Drag);
        source.offer(mime_type.to_string());
        source.set_actions(actions);
        let icon = image.and_then(|image| DragIcon::new(&state.globals, image, scale_factor));
        data_device.start_drag(
            Some(&source),
            surface,
            icon.as_ref().map(|icon| &icon.surface),
            serial.as_raw(),
        );
        if let Some(icon) = &icon {
            icon.show();
        }

        state.external_drag = Some(ExternalDrag {
            source,
            bytes,
            window: Some(window),
            progress: ExternalDragProgress {
                dragged_value_payload: matches!(payload, ExternalDragPayload::DraggedValue { .. }),
                ..Default::default()
            },
            icon,
        });
        true
    }

    pub(super) fn enable_ime(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        state.ime_enabled = Some(true);
        state.last_ime_cursor_rectangle = None;
        let Some(text_input) = state.text_input.take() else {
            return;
        };

        text_input.enable();
        text_input.set_content_type(ContentHint::None, ContentPurpose::Normal);
        let mut cursor_rectangle = None;
        if let Some(window) = state.keyboard_focused_window.clone() {
            drop(state);
            if let Some(area) = window.get_ime_area() {
                let area = ImeCursorRectangle::from(area);
                set_ime_cursor_rectangle(&text_input, area);
                cursor_rectangle = Some(area);
            }
            state = client.borrow_mut();
        }
        crate::fast::guest::commit(&text_input);
        state.last_ime_cursor_rectangle = cursor_rectangle;
        state.text_input = Some(text_input);
    }

    pub(super) fn disable_ime(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        state.ime_enabled = Some(false);
        state.composing = false;
        if let Some(text_input) = &state.text_input {
            text_input.disable();
            crate::fast::guest::commit(text_input);
        }
    }

    /// Whether the text input stays on until the key that is down comes up.
    pub(super) fn ime_waits_for_key(&self) -> bool {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        state.ime_enabled == Some(true) && !state.composing && state.held_key.wait()
    }

    pub(super) fn ime_enabled(&self) -> Option<bool> {
        let client = self.get_client();
        client.borrow().ime_enabled
    }

    pub(super) fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        if crate::fast::guest::text_input_taken() {
            return;
        }
        let client = self.get_client();
        let mut state = client.borrow_mut();
        if state.pre_edit_text.is_some() {
            return;
        }
        let Some(text_input) = state.text_input.clone() else {
            return;
        };
        update_ime_cursor_rectangle(&text_input, &mut state.last_ime_cursor_rectangle, bounds);
    }

    fn handle_keyboard_layout_change(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let changed = if let Some(keymap_state) = &state.keymap_state {
            let layout_idx = keymap_state.serialize_layout(xkbcommon::xkb::STATE_LAYOUT_EFFECTIVE);
            let keymap = keymap_state.get_keymap();
            let layout_name = keymap.layout_get_name(layout_idx);
            let changed = layout_name != state.keyboard_layout.name();
            if changed {
                state.keyboard_layout = LinuxKeyboardLayout::new(layout_name.to_string().into());
            }
            changed
        } else {
            let changed = &UNKNOWN_KEYBOARD_LAYOUT_NAME != state.keyboard_layout.name();
            if changed {
                state.keyboard_layout = LinuxKeyboardLayout::new(UNKNOWN_KEYBOARD_LAYOUT_NAME);
            }
            changed
        };

        let callback = changed
            .then(|| {
                state
                    .common
                    .borrow_mut()
                    .callbacks
                    .keyboard_layout_change
                    .take()
            })
            .flatten();
        if let Some(mut callback) = callback {
            drop(state);
            callback();
            state = client.borrow_mut();
            state.common.borrow_mut().callbacks.keyboard_layout_change = Some(callback);
        }
    }

    pub(super) fn drop_window(&self, surface_id: &ObjectId) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let closed_window = state.windows.remove(surface_id).unwrap();
        crate::fast::guest::window_closed(surface_id);
        crate::fast::composition::wayland::forget_input_surfaces(&mut state, &closed_window);
        if let Some(window) = state.mouse_focused_window.take()
            && !window.ptr_eq(&closed_window)
        {
            state.mouse_focused_window = Some(window);
        }
        if let Some(window) = state.keyboard_focused_window.take()
            && !window.ptr_eq(&closed_window)
        {
            state.keyboard_focused_window = Some(window);
        }
        if let Some(window) = state.cursor_hidden_window.take()
            && !window.ptr_eq(&closed_window)
        {
            state.cursor_hidden_window = Some(window);
        }
        let closed = |window: &Option<WaylandWindowStatePtr>| {
            window
                .as_ref()
                .is_some_and(|window| window.ptr_eq(&closed_window))
        };
        if closed(&state.drag.window) {
            state.drag.release();
        }
        if let Some(mut external_drag) = state.external_drag.take() {
            if !closed(&external_drag.window) {
                state.external_drag = Some(external_drag);
            } else if external_drag.progress.dragged_value_payload {
                // The value went with the window. Without its source the compositor ends the
                // drag, and tells the window it is over.
                external_drag.source.destroy();
            } else {
                // The files are still there for the target to take.
                external_drag.window = None;
                state.external_drag = Some(external_drag);
            }
        }
    }
}

impl WaylandClientState {
    fn hide_cursor_until_mouse_moves(&mut self) {
        if self.cursor_hidden_window.is_some() || crate::fast::guest::cursor_held() {
            return;
        }
        let Some(focused_window) = self.mouse_focused_window.clone() else {
            // No surface to apply the hidden cursor to.
            return;
        };
        let Some(wl_pointer) = self.wl_pointer.clone() else {
            // Seat lost its pointer capability; nothing to hide.
            return;
        };
        let serial = self.serial_tracker.get(SerialKind::MouseEnter);
        wl_pointer.set_cursor(serial.as_raw(), None, 0, 0);
        self.cursor_hidden_window = Some(focused_window);
    }

    fn restore_cursor_after_hide(&mut self) {
        if self.cursor_hidden_window.take().is_none() {
            return;
        }
        let Some(style) = self.cursor_style else {
            return;
        };
        let serial = self.serial_tracker.get(SerialKind::MouseEnter);
        if let Some(cursor_shape_device) = &self.cursor_shape_device {
            cursor_shape_device.set_shape(serial.as_raw(), to_shape(style));
            return;
        }
        let Some(focused_window) = self.mouse_focused_window.clone() else {
            log::warn!(
                "wayland: no focused surface to restore cursor style {:?} after hide; cursor may stay invisible",
                style
            );
            return;
        };
        let Some(wl_pointer) = self.wl_pointer.clone() else {
            log::warn!(
                "wayland: no wl_pointer to restore cursor style {:?} after hide; cursor may stay invisible",
                style
            );
            return;
        };
        let scale = focused_window.primary_output_scale();
        self.cursor.set_icon(
            &wl_pointer,
            serial.as_raw(),
            cursor_style_to_icon_names(style),
            scale,
        );
    }

    fn add_keyboard(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<WaylandClientStatePtr>) {
        self.wl_keyboard = Some(seat.get_keyboard(qh, ()));
    }

    fn remove_keyboard(&mut self) {
        if let Some(wl_keyboard) = self.wl_keyboard.take() {
            wl_keyboard.release();
            crate::fast::guest::keyboard_lost();
            // The events still on their way to the released keyboard are
            // dropped, the held key's release among them.
            self.repeat.stop();
            self.held_key.give_up();
        }
    }

    fn add_pointer(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<WaylandClientStatePtr>) {
        let pointer = seat.get_pointer(qh, ());

        self.cursor_shape_device = self
            .globals
            .cursor_shape_manager
            .as_ref()
            .map(|cursor_shape_manager| cursor_shape_manager.get_pointer(&pointer, qh, ()));

        self.pinch_gesture = self.globals.gesture_manager.as_ref().map(
            |gesture_manager: &zwp_pointer_gestures_v1::ZwpPointerGesturesV1| {
                gesture_manager.get_pinch_gesture(&pointer, qh, ())
            },
        );

        self.wl_pointer = Some(pointer);
        crate::fast::guest::pointer_made(self);
    }

    fn remove_pointer(&mut self) -> Option<(WaylandWindowStatePtr, PlatformInput)> {
        crate::fast::guest::pointer_lost();
        if let Some(pinch_gesture) = self.pinch_gesture.take()
            && pinch_gesture.version() >= zwp_pointer_gesture_pinch_v1::REQ_DESTROY_SINCE
        {
            pinch_gesture.destroy();
        }
        if let Some(cursor_shape_device) = self.cursor_shape_device.take() {
            cursor_shape_device.destroy();
        }
        if let Some(wl_pointer) = self.wl_pointer.take() {
            wl_pointer.release();
        }
        // KWin takes the pointer capability away without a leave first, and
        // set_cursor_style reaches for the wl_pointer while a window thinks
        // the pointer is over it.
        self.pointer_left()
    }

    fn pointer_left(&mut self) -> Option<(WaylandWindowStatePtr, PlatformInput)> {
        let window = self.mouse_focused_window.take()?;
        let input = PlatformInput::MouseExited(MouseExitEvent {
            position: self.mouse_location.unwrap(),
            pressed_button: self.button_pressed,
            modifiers: self.modifiers,
        });
        self.mouse_location = None;
        self.button_pressed = None;
        self.cursor_hidden_window = None;
        Some((window, input))
    }

    fn destroy_text_input(&mut self) {
        if let Some(text_input) = self.text_input.take() {
            text_input.destroy();
            self.ime_pre_edit = None;
            self.ime_pre_edit_range = None;
            self.composing = false;
        }
    }
}

/// A connection to the Wayland compositor.
///
/// Not `Clone`: dropping it tears down the connection and its event-loop sources.
pub(crate) struct WaylandConnection(Rc<RefCell<WaylandClientState>>);

impl Drop for WaylandConnection {
    fn drop(&mut self) {
        let (loop_handle, registrations) = {
            let mut state = self.0.borrow_mut();
            (
                state.loop_handle.clone(),
                std::mem::take(&mut state.registrations),
            )
        };
        for token in registrations {
            loop_handle.remove(token);
        }

        let mut state = self.0.borrow_mut();
        state.windows.clear();
        crate::fast::guest::disconnected();

        if let Some(wl_pointer) = &state.wl_pointer {
            wl_pointer.release();
        }
        if let Some(cursor_shape_device) = &state.cursor_shape_device {
            cursor_shape_device.destroy();
        }
        if let Some(data_device) = &state.data_device {
            data_device.release();
        }
        if let Some(text_input) = &state.text_input {
            text_input.destroy();
        }
    }
}

const WL_DATA_DEVICE_MANAGER_VERSION: u32 = 3;

/// Returns the path of the socket that `WAYLAND_DISPLAY` names, as libwayland resolves it.
fn wayland_socket_path(environment: &GraphicalEnvironment) -> anyhow::Result<PathBuf> {
    let display = environment
        .wayland_display
        .as_ref()
        .filter(|display| !display.is_empty())
        .context("WAYLAND_DISPLAY is not set")?;
    let display = PathBuf::from(display);
    let socket_path = if display.is_absolute() {
        display
    } else {
        let runtime_directory = environment
            .xdg_runtime_dir
            .as_ref()
            .filter(|directory| !directory.is_empty())
            .context("XDG_RUNTIME_DIR is not set")?;
        PathBuf::from(runtime_directory).join(display)
    };
    Ok(socket_path)
}

fn wl_seat_version(version: u32) -> anyhow::Result<u32> {
    // We rely on the wl_pointer.frame event
    const WL_SEAT_MIN_VERSION: u32 = 5;
    const WL_SEAT_MAX_VERSION: u32 = 9;

    if version < WL_SEAT_MIN_VERSION {
        anyhow::bail!(
            "wl_seat below required version: {} < {}",
            version,
            WL_SEAT_MIN_VERSION
        );
    }

    Ok(version.clamp(WL_SEAT_MIN_VERSION, WL_SEAT_MAX_VERSION))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapabilityChange {
    Gained,
    Lost,
    Unchanged,
}

fn capability_change(
    old: wl_seat::Capability,
    new: wl_seat::Capability,
    capability: wl_seat::Capability,
) -> CapabilityChange {
    match (old.contains(capability), new.contains(capability)) {
        (false, true) => CapabilityChange::Gained,
        (true, false) => CapabilityChange::Lost,
        _ => CapabilityChange::Unchanged,
    }
}

fn wl_output_version(version: u32) -> anyhow::Result<u32> {
    const WL_OUTPUT_MIN_VERSION: u32 = 2;
    const WL_OUTPUT_MAX_VERSION: u32 = 4;

    if version < WL_OUTPUT_MIN_VERSION {
        anyhow::bail!(
            "wl_output below required version: {} < {}",
            version,
            WL_OUTPUT_MIN_VERSION
        );
    }

    Ok(version.clamp(WL_OUTPUT_MIN_VERSION, WL_OUTPUT_MAX_VERSION))
}

impl WaylandConnection {
    /// Connects to the Wayland compositor `environment` names, or through `inherited_socket` when
    /// given, and registers its event sources on `handle`.
    ///
    /// Dropping the connection removes its sources, leaving the loop and `common` usable without
    /// Wayland.
    pub(crate) fn attach(
        handle: LoopHandle<'static, ()>,
        common: Rc<RefCell<LinuxCommon>>,
        environment: &GraphicalEnvironment,
        inherited_socket: Option<UnixStream>,
        activation_token: Option<String>,
    ) -> anyhow::Result<Self> {
        let stream = match inherited_socket {
            Some(stream) => stream,
            None => {
                let socket_path = wayland_socket_path(environment)?;
                UnixStream::connect(&socket_path).with_context(|| {
                    format!(
                        "failed to connect to Wayland compositor at {}",
                        socket_path.display()
                    )
                })?
            }
        };
        let conn =
            Connection::from_socket(stream).context("failed to connect to Wayland compositor")?;
        let (globals, mut event_queue) = registry_queue_init::<WaylandClientStatePtr>(&conn)
            .context("failed to initialize Wayland registry")?;
        let qh = event_queue.handle();

        let mut seat: Option<wl_seat::WlSeat> = None;
        #[allow(clippy::mutable_key_type)]
        let mut in_progress_outputs = FxHashMap::default();
        #[allow(clippy::mutable_key_type)]
        let mut wl_outputs: FxHashMap<ObjectId, wl_output::WlOutput> = FxHashMap::default();
        let mut output_globals: FxHashMap<u32, ObjectId> = FxHashMap::default();
        globals.contents().with_list(|list| -> anyhow::Result<()> {
            for global in list {
                match &global.interface[..] {
                    "wl_seat" => {
                        seat = Some(globals.registry().bind::<wl_seat::WlSeat, _, _>(
                            global.name,
                            wl_seat_version(global.version)?,
                            &qh,
                            (),
                        ));
                    }
                    "wl_output" => {
                        let output = globals.registry().bind::<wl_output::WlOutput, _, _>(
                            global.name,
                            wl_output_version(global.version)?,
                            &qh,
                            (),
                        );
                        in_progress_outputs.insert(output.id(), InProgressOutput::default());
                        output_globals.insert(global.name, output.id());
                        wl_outputs.insert(output.id(), output);
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;

        let compositor_gpu = detect_compositor_gpu();
        let gpu_context = Rc::new(RefCell::new(None));

        let (frame_ping, frame_ping_source) =
            calloop::ping::make_ping().context("failed to create Wayland frame ping")?;
        let seat = seat.context("Wayland compositor does not provide wl_seat")?;
        let foreground_executor = common.borrow().foreground_executor.clone();
        let background_executor = foreground_executor.background_executor();
        let globals = Globals::new(
            globals,
            foreground_executor,
            qh.clone(),
            seat.clone(),
            frame_ping,
        )
        .context("failed to bind required Wayland globals")?;

        let data_device = globals
            .data_device_manager
            .as_ref()
            .map(|data_device_manager| data_device_manager.get_data_device(&seat, &qh, ()));

        let primary_selection = globals
            .primary_selection_manager
            .as_ref()
            .map(|primary_selection_manager| primary_selection_manager.get_device(&seat, &qh, ()));

        // The text input follows the seat, not its keyboard: destroying it
        // makes KWin drop the input method's context, and with it the keys
        // fcitx5 has not forwarded yet.
        let text_input = globals
            .text_input_manager
            .as_ref()
            .map(|text_input_manager| {
                text_input_manager.get_text_input(&seat, &qh, TextInputCommits::default())
            });

        let cursor = Cursor::new(&conn, &globals, 24);

        let state = Rc::new(RefCell::new(WaylandClientState {
            serial_tracker: SerialTracker::new(),
            globals,
            wl_display: conn.display(),
            gpu_context,
            compositor_gpu,
            wl_seat: seat,
            seat_capabilities: wl_seat::Capability::empty(),
            wl_pointer: None,
            wl_keyboard: None,
            pinch_gesture: None,
            pinch_scale: 1.0,
            cursor_shape_device: None,
            data_device,
            primary_selection,
            text_input,
            pre_edit_text: None,
            ime_pre_edit: None,
            ime_pre_edit_range: None,
            composing: false,
            last_ime_cursor_rectangle: None,
            outputs: FxHashMap::default(),
            in_progress_outputs,
            output_globals,
            wl_outputs,
            windows: FxHashMap::default(),
            fast_composition_input_surfaces:
                crate::fast::composition::wayland::InputSurfaces::default(),
            common,
            keyboard_layout: LinuxKeyboardLayout::new(UNKNOWN_KEYBOARD_LAYOUT_NAME),
            keymap_state: None,
            compose_state: None,
            drag: DragState {
                data_offer: None,
                window: None,
                surface: None,
                position: Point::default(),
                uri_read_generation: 0,
            },
            external_drag: None,
            click: ClickState {
                last_click: Instant::now(),
                last_mouse_button: None,
                last_location: Point::default(),
                current_count: 0,
            },
            repeat: KeyRepeat {
                characters_per_second: 16,
                delay: Duration::from_millis(500),
                current_id: 0,
                current_keycode: None,
                held: None,
            },
            modifiers: Modifiers {
                shift: false,
                control: false,
                alt: false,
                function: false,
                platform: false,
            },
            capslock: Capslock { on: false },
            scroll_event_received: false,
            mouse_location: None,
            continuous_scroll_delta: None,
            discrete_scroll_delta: None,
            fast_wheel: crate::fast::wayland_wheel::WheelScroll::default(),
            vertical_modifier: -1.0,
            horizontal_modifier: -1.0,
            button_pressed: None,
            mouse_focused_window: None,
            keyboard_focused_window: None,
            loop_handle: handle.clone(),
            enter_token: None,
            cursor_style: None,
            cursor_hidden_window: None,
            clipboard: Clipboard::new(conn.clone(), handle.clone()),
            data_offers: Vec::new(),
            primary_data_offer: None,
            cursor,
            startup_activation_token: activation_token,
            graphical_environment: GraphicalEnvironment {
                activation_token: None,
                ..environment.clone()
            },
            registrations: Vec::new(),
            ime_enabled: None,
            held_key: Default::default(),
        }));

        // From here on, `Drop` removes whatever was registered if a later step fails.
        let client = Self(state);
        let pointer = WaylandClientStatePtr(Rc::downgrade(&client.0));

        client.register_source(
            handle.insert_source(frame_ping_source, {
                let client = pointer.clone();
                move |_, _, _| client.dispatch_scheduled_frames()
            }),
            "failed to register Wayland frame source",
        )?;

        client.register_source(
            handle.insert_source(XDPEventSource::new(&background_executor), {
                let client = pointer.clone();
                move |event, _, _| match event {
                    XDPEvent::WindowAppearance(appearance) => {
                        if let Some(client) = client.0.upgrade() {
                            let mut client = client.borrow_mut();

                            client.common.borrow_mut().appearance = appearance;

                            for window in client.windows.values_mut() {
                                window.set_appearance(appearance);
                            }
                        }
                    }
                    XDPEvent::ButtonLayout(layout_str) => {
                        if let Some(client) = client.0.upgrade() {
                            let layout = WindowButtonLayout::parse(&layout_str)
                                .log_err()
                                .unwrap_or_else(WindowButtonLayout::linux_default);
                            let mut client = client.borrow_mut();
                            client.common.borrow_mut().button_layout = layout;

                            for window in client.windows.values_mut() {
                                window.set_button_layout();
                            }
                        }
                    }
                    XDPEvent::CursorTheme(theme) => {
                        if let Some(client) = client.0.upgrade() {
                            let mut client = client.borrow_mut();
                            client.cursor.set_theme(theme);
                        }
                    }
                    XDPEvent::CursorSize(size) => {
                        if let Some(client) = client.0.upgrade() {
                            let mut client = client.borrow_mut();
                            client.cursor.set_size(size);
                        }
                    }
                    XDPEvent::TextScaleFactor(scale) => {
                        if let Some(client) = client.0.upgrade() {
                            let common = client.borrow().common.clone();
                            let callback = {
                                let mut common = common.borrow_mut();
                                if common.text_scale_factor == scale {
                                    None
                                } else {
                                    common.text_scale_factor = scale;
                                    common.callbacks.text_scale_factor_change.take()
                                }
                            };
                            if let Some(mut callback) = callback {
                                callback();
                                let mut common = common.borrow_mut();
                                if common.callbacks.text_scale_factor_change.is_none() {
                                    common.callbacks.text_scale_factor_change = Some(callback);
                                }
                            }
                        }
                    }
                }
            }),
            "failed to register desktop portal source",
        )?;

        // Receive the outputs' descriptions now, so displays are known before
        // the app's first windows open.
        let mut pointer = pointer;
        event_queue
            .roundtrip(&mut pointer)
            .context("failed to receive initial Wayland state")
            .log_err();
        // Not before the round trip: it can come while the `App` is borrowed.
        crate::fast::guest::connected(&client.0);

        client.register_source(
            crate::fast::wayland_connection::insert_source(&handle, conn, event_queue, pointer),
            "failed to register Wayland connection source",
        )?;

        Ok(client)
    }

    fn register_source<E: std::fmt::Display>(
        &self,
        result: Result<RegistrationToken, E>,
        description: &str,
    ) -> anyhow::Result<()> {
        let token = result.map_err(|error| anyhow::anyhow!("{description}: {error}"))?;
        self.0.borrow_mut().registrations.push(token);
        Ok(())
    }

    pub(crate) fn has_windows(&self) -> bool {
        !self.0.borrow().windows.is_empty()
    }

    pub(crate) fn graphical_environment(&self) -> GraphicalEnvironment {
        self.0.borrow().graphical_environment.clone()
    }
}

impl WaylandConnection {
    pub(crate) fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(self.0.borrow().keyboard_layout.clone())
    }

    pub(crate) fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.0
            .borrow()
            .outputs
            .iter()
            .map(|(id, output)| {
                Rc::new(WaylandDisplay {
                    id: id.clone(),
                    name: output.name.clone(),
                    bounds: output.bounds.to_pixels(output.scale as f32),
                    refresh_interval: output.refresh_interval,
                }) as Rc<dyn PlatformDisplay>
            })
            .collect()
    }

    pub(crate) fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        None
    }

    pub(crate) fn open_window(
        &self,
        handle: AnyWindowHandle,
        params: WindowParams,
    ) -> anyhow::Result<Box<dyn PlatformWindow>> {
        let mut state = self.0.borrow_mut();

        // Popups name their parent explicitly. Other kinds are parented to the focused window.
        let (parent, popup_grab) = match &params.kind {
            WindowKind::AnchoredPopup(options) => {
                let parent = state
                    .windows
                    .values()
                    .find(|window| window.handle() == options.parent)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("popup parent window not found"))?;
                // A popup grab must reference a press event or the compositor declines it and
                // immediately dismisses the popup, so use the most recent press serial, or no
                // grab before any press.
                let popup_grab = options.grab.then(|| {
                    let serial = state
                        .serial_tracker
                        .get(SerialKind::MousePress)
                        .as_raw()
                        .max(state.serial_tracker.get(SerialKind::KeyPress).as_raw());
                    (serial != 0).then(|| (serial, state.wl_seat.clone()))
                });
                (Some(parent), popup_grab.flatten())
            }
            _ => (state.keyboard_focused_window.clone(), None),
        };

        let target_output = params.display_id.and_then(|display_id| {
            let target_protocol_id: u64 = display_id.into();
            state
                .wl_outputs
                .iter()
                .find(|(id, _)| id.protocol_id() as u64 == target_protocol_id)
                .map(|(_, output)| output.clone())
        });

        let appearance = state.common.borrow().appearance;
        let compositor_gpu = state.compositor_gpu.take();

        let (window, surface_id) = WaylandWindow::new(
            handle,
            state.globals.clone(),
            state.gpu_context.clone(),
            compositor_gpu,
            WaylandClientStatePtr(Rc::downgrade(&self.0)),
            params,
            appearance,
            parent,
            popup_grab,
            target_output,
        )?;

        if window.0.toplevel().is_some() {
            state.consume_startup_activation_token(&window.0.surface());
        }
        state.windows.insert(surface_id, window.0.clone());

        Ok(Box::new(window))
    }

    pub(crate) fn set_cursor_style(&self, style: CursorStyle) {
        let mut state = self.0.borrow_mut();

        let need_update = state.cursor_style != Some(style)
            && (state.mouse_focused_window.is_none()
                || state
                    .mouse_focused_window
                    .as_ref()
                    .is_some_and(|w| !w.is_blocked()));

        if !need_update {
            return;
        }

        state.cursor_style = Some(style);

        // Don't clobber the invisible cursor; restore reads back from `cursor_style`.
        if state.cursor_hidden_window.is_some() || crate::fast::guest::cursor_held() {
            return;
        }

        let serial = state.serial_tracker.get(SerialKind::MouseEnter);
        if let Some(cursor_shape_device) = &state.cursor_shape_device {
            cursor_shape_device.set_shape(serial.as_raw(), to_shape(style));
        } else if let Some(focused_window) = &state.mouse_focused_window {
            // cursor-shape-v1 isn't supported, set the cursor using a surface.
            let wl_pointer = state
                .wl_pointer
                .clone()
                .expect("window is focused by pointer");
            let scale = focused_window.primary_output_scale();
            state.cursor.set_icon(
                &wl_pointer,
                serial.as_raw(),
                cursor_style_to_icon_names(style),
                scale,
            );
        }
    }

    pub(crate) fn hide_cursor_until_mouse_moves(&self) {
        self.0.borrow_mut().hide_cursor_until_mouse_moves();
    }

    pub(crate) fn is_cursor_visible(&self) -> bool {
        self.0.borrow().cursor_hidden_window.is_none()
    }

    pub(crate) fn open_uri(&self, uri: &str) {
        let state = self.0.borrow();
        if let (Some(activation), Some(context)) = (
            state.globals.activation.clone(),
            state.serial_tracker.activation_context(),
        ) {
            let token = activation
                .get_activation_token(&state.globals.qh, PendingActivation::Uri(uri.to_string()));
            token.set_serial(context.serial.as_raw(), &state.wl_seat);
            token.set_surface(&context.requesting_surface);
            token.commit();
        } else {
            let executor = state
                .common
                .borrow()
                .foreground_executor
                .background_executor();
            open_uri_internal(executor, uri, None, state.graphical_environment.clone());
        }
    }

    pub(crate) fn reveal_path(&self, path: PathBuf) {
        let state = self.0.borrow();
        if let (Some(activation), Some(context)) = (
            state.globals.activation.clone(),
            state.serial_tracker.activation_context(),
        ) {
            let token =
                activation.get_activation_token(&state.globals.qh, PendingActivation::Path(path));
            token.set_serial(context.serial.as_raw(), &state.wl_seat);
            token.set_surface(&context.requesting_surface);
            token.commit();
        } else {
            let executor = state
                .common
                .borrow()
                .foreground_executor
                .background_executor();
            reveal_path_internal(executor, path, None, state.graphical_environment.clone());
        }
    }

    pub(crate) fn write_to_primary(&self, item: gpui::ClipboardItem) {
        let mut state = self.0.borrow_mut();
        let (Some(primary_selection_manager), Some(primary_selection)) = (
            state.globals.primary_selection_manager.clone(),
            state.primary_selection.clone(),
        ) else {
            return;
        };
        if state.mouse_focused_window.is_some() || state.keyboard_focused_window.is_some() {
            state.clipboard.set_primary(item);
            let Some(serial) = state.serial_tracker.selection_serial() else {
                log::warn!(
                    "Skipping Wayland primary selection ownership request because no keyboard or pointer press serial has been received"
                );
                return;
            };
            let data_source = primary_selection_manager.create_source(&state.globals.qh, ());
            for mime_type in TEXT_MIME_TYPES {
                data_source.offer(mime_type.to_string());
            }
            data_source.offer(state.clipboard.self_mime());
            primary_selection.set_selection(Some(&data_source), serial.as_raw());
        }
    }

    pub(crate) fn write_to_clipboard(&self, item: gpui::ClipboardItem) {
        let mut state = self.0.borrow_mut();
        let (Some(data_device_manager), Some(data_device)) = (
            state.globals.data_device_manager.clone(),
            state.data_device.clone(),
        ) else {
            return;
        };
        if state.mouse_focused_window.is_some() || state.keyboard_focused_window.is_some() {
            let mime_types = Clipboard::mime_types(&item);
            state.clipboard.set(item);
            let Some(serial) = state.serial_tracker.selection_serial() else {
                log::warn!(
                    "Skipping Wayland clipboard ownership request because no keyboard or pointer press serial has been received"
                );
                return;
            };
            let data_source = data_device_manager
                .create_data_source(&state.globals.qh, DataSourceKind::Clipboard);
            for mime_type in mime_types {
                data_source.offer(mime_type);
            }
            data_source.offer(state.clipboard.self_mime());
            data_device.set_selection(Some(&data_source), serial.as_raw());
        }
    }

    pub(crate) fn read_from_primary(&self) -> Option<gpui::ClipboardItem> {
        self.0.borrow_mut().clipboard.read_primary()
    }

    pub(crate) fn read_from_clipboard(&self) -> Option<gpui::ClipboardItem> {
        self.0.borrow_mut().clipboard.read()
    }

    pub(crate) fn active_window(&self) -> Option<AnyWindowHandle> {
        self.0
            .borrow_mut()
            .keyboard_focused_window
            .as_ref()
            .map(|window| window.handle())
    }

    pub(crate) fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        None
    }

    pub(crate) fn compositor_name(&self) -> &'static str {
        "Wayland"
    }

    pub(crate) fn window_identifier(
        &self,
    ) -> impl Future<Output = Option<WindowIdentifier>> + Send + 'static {
        async fn inner(surface: Option<wl_surface::WlSurface>) -> Option<WindowIdentifier> {
            if let Some(surface) = surface {
                ashpd::WindowIdentifier::from_wayland(&surface).await
            } else {
                None
            }
        }

        let client_state = self.0.borrow();
        let active_window = client_state.keyboard_focused_window.as_ref();
        inner(active_window.map(|aw| aw.surface()))
    }
}

struct DmabufProbeState {
    device: Option<u64>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for DmabufProbeState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for DmabufProbeState {
    fn event(
        _: &mut Self,
        _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        _: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for DmabufProbeState {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event {
            if let Ok(bytes) = <[u8; 8]>::try_from(device.as_slice()) {
                state.device = Some(u64::from_ne_bytes(bytes));
            }
        }
    }
}

fn detect_compositor_gpu() -> Option<CompositorGpuHint> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut event_queue) = registry_queue_init::<DmabufProbeState>(&connection).ok()?;
    let queue_handle = event_queue.handle();

    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 =
        globals.bind(&queue_handle, 4..=4, ()).ok()?;
    let feedback = dmabuf.get_default_feedback(&queue_handle, ());

    let mut state = DmabufProbeState { device: None };

    event_queue.roundtrip(&mut state).ok()?;

    feedback.destroy();
    dmabuf.destroy();

    crate::linux::compositor_gpu_hint_from_dev_t(state.device?)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let _guest = crate::fast::guest::seat();
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match &interface[..] {
                "wl_seat" => {
                    let Ok(version) = wl_seat_version(version) else {
                        log::error!("ignoring wl_seat below the required version");
                        return;
                    };
                    state.remove_keyboard();
                    let left = state.remove_pointer();
                    // So that the new seat's capabilities event makes both
                    // the keyboard and the pointer.
                    state.seat_capabilities = wl_seat::Capability::empty();
                    state.destroy_text_input();
                    state.wl_seat.release();
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version, qh, ());
                    state.text_input =
                        state
                            .globals
                            .text_input_manager
                            .as_ref()
                            .map(|text_input_manager| {
                                text_input_manager.get_text_input(
                                    &seat,
                                    qh,
                                    TextInputCommits::default(),
                                )
                            });
                    state.wl_seat = seat;
                    drop(state);
                    if let Some((window, input)) = left {
                        window.handle_input(input);
                        window.set_hovered(false);
                    }
                }
                "wl_output" => {
                    let Ok(version) = wl_output_version(version) else {
                        log::error!("ignoring wl_output below the required version");
                        return;
                    };
                    let output = registry.bind::<wl_output::WlOutput, _, _>(name, version, qh, ());

                    state
                        .in_progress_outputs
                        .insert(output.id(), InProgressOutput::default());
                    state.output_globals.insert(name, output.id());
                    state.wl_outputs.insert(output.id(), output);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                let Some(id) = state.output_globals.remove(&name) else {
                    return;
                };
                let was_complete = state.outputs.remove(&id).is_some();
                state.in_progress_outputs.remove(&id);
                // Not released: as a surface leaves the output, the compositor
                // names every `wl_output` of this client, those of another
                // event queue's surfaces as well. A thread that reads that
                // queue may be looking at this one just now.
                state.wl_outputs.remove(&id);
                if was_complete {
                    drop(state);
                    this.report_displays_changed();
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandClientStatePtr: ignore xdg_activation_v1::XdgActivationV1);
delegate_noop!(WaylandClientStatePtr: ignore xdg_system_bell_v1::XdgSystemBellV1);
delegate_noop!(WaylandClientStatePtr: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandClientStatePtr: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(WaylandClientStatePtr: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(WaylandClientStatePtr: ignore zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore wl_shm::WlShm);
delegate_noop!(WaylandClientStatePtr: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandClientStatePtr: ignore wl_buffer::WlBuffer);
delegate_noop!(WaylandClientStatePtr: ignore wl_region::WlRegion);
delegate_noop!(WaylandClientStatePtr: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(WaylandClientStatePtr: ignore xdg_positioner::XdgPositioner);
delegate_noop!(WaylandClientStatePtr: ignore org_kde_kwin_blur_manager::OrgKdeKwinBlurManager);
delegate_noop!(WaylandClientStatePtr: ignore ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1);
delegate_noop!(WaylandClientStatePtr: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(WaylandClientStatePtr: ignore org_kde_kwin_blur::OrgKdeKwinBlur);
delegate_noop!(WaylandClientStatePtr: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandClientStatePtr: ignore wp_viewport::WpViewport);

impl Dispatch<WlCallback, ObjectId> for WaylandClientStatePtr {
    fn event(
        state: &mut WaylandClientStatePtr,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = state.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);

        // The callback's timestamp uses a clock the protocol leaves unspecified,
        // so frame timing measures from receipt, as the other platforms do.
        if let wl_callback::Event::Done { .. } = event {
            window.frame_callback_fired(PlatformFrameSignal::capture(Instant::now));
        }
    }
}

impl Dispatch<WlCallback, KeyRepeatSync> for WaylandClientStatePtr {
    fn event(
        this: &mut WaylandClientStatePtr,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        sync: &KeyRepeatSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wl_callback::Event::Done { .. } = event else {
            return;
        };
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some((input, next)) = state.repeat.confirm(sync.id, sync.due, Instant::now()) else {
            return;
        };
        let Some(focused_window) = state.keyboard_focused_window.clone() else {
            return;
        };
        schedule_key_repeat(this, &mut state, sync.id, next);
        drop(state);
        focused_window.handle_input(PlatformInput::KeyDown(input));
    }
}

pub(crate) fn get_window(
    state: &mut RefMut<WaylandClientState>,
    surface_id: &ObjectId,
) -> Option<WaylandWindowStatePtr> {
    state.windows.get(surface_id).cloned()
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        surface: &wl_surface::WlSurface,
        event: <wl_surface::WlSurface as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = get_window(&mut state, &surface.id()) else {
            return;
        };
        #[allow(clippy::mutable_key_type)]
        let outputs = state.outputs.clone();
        drop(state);

        window.handle_surface_event(event, outputs);
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        output: &wl_output::WlOutput,
        event: <wl_output::WlOutput as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(in_progress_output) = state.in_progress_outputs.get_mut(&output.id()) else {
            return;
        };

        match event {
            wl_output::Event::Name { name } => {
                in_progress_output.name = Some(name);
            }
            wl_output::Event::Scale { factor } => {
                in_progress_output.scale = Some(factor);
            }
            wl_output::Event::Geometry { x, y, subpixel, .. } => {
                in_progress_output.position = Some(point(DevicePixels(x), DevicePixels(y)));
                if let WEnum::Value(subpixel) = subpixel {
                    in_progress_output.subpixel = Some(subpixel);
                }
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                // Compositors before wl_output v4 may also list modes the
                // output isn't using.
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    in_progress_output.size = Some(size(DevicePixels(width), DevicePixels(height)));
                    in_progress_output.refresh_interval = refresh_interval_from_millihertz(refresh);
                }
            }
            wl_output::Event::Done => {
                let Some(complete) = in_progress_output.complete() else {
                    return;
                };
                let id = output.id();
                state.outputs.insert(id.clone(), complete.clone());
                let windows = state.windows.values().cloned().collect::<Vec<_>>();
                drop(state);
                for window in windows {
                    window.handle_output_changed(&id, &complete);
                }
                this.report_displays_changed();
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ObjectId> for WaylandClientStatePtr {
    fn event(
        state: &mut Self,
        _: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = state.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);
        window.handle_xdg_surface_event(event);
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: <xdg_toplevel::XdgToplevel as Proxy>::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        let should_close = window.handle_toplevel_event(event);

        if should_close {
            // The close logic will be handled in drop_window()
            window.close();
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: <zwlr_layer_surface_v1::ZwlrLayerSurfaceV1 as Proxy>::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        let should_close = window.handle_layersurface_event(event);

        if should_close {
            // Close logic will be handled in drop_window()
            window.close();
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: <xdg_popup::XdgPopup as Proxy>::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        let should_close = window.handle_popup_event(event);

        if should_close {
            // The close logic will be handled in drop_window()
            window.close();
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: <xdg_wm_base::XdgWmBase as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, PendingActivation>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        token: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: <xdg_activation_token_v1::XdgActivationTokenV1 as Proxy>::Event,
        pending_activation: &PendingActivation,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        if let xdg_activation_token_v1::Event::Done { token } = event {
            let executor = state
                .common
                .borrow()
                .foreground_executor
                .background_executor();
            let environment = state.graphical_environment.clone();
            match pending_activation {
                PendingActivation::Uri(uri) => {
                    open_uri_internal(executor, uri, Some(token), environment)
                }
                PendingActivation::Path(path) => {
                    reveal_path_internal(executor, path.clone(), Some(token), environment)
                }
                PendingActivation::Window(window) => {
                    let activation = state.globals.activation.clone();
                    if let (Some(window), Some(activation)) =
                        (get_window(&mut state, window), activation)
                    {
                        activation.activate(token, &window.surface());
                    }
                }
            }
        }

        token.destroy();
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandClientStatePtr {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let _guest = crate::fast::guest::seat();
            let client = state.get_client();
            let mut state = client.borrow_mut();
            // KWin sends this whenever any capability changes (each nkctl run
            // adds a pointer), and a device made again drops the events still
            // on their way to the one it replaces.
            let old = std::mem::replace(&mut state.seat_capabilities, capabilities);
            match capability_change(old, capabilities, wl_seat::Capability::Keyboard) {
                CapabilityChange::Gained => state.add_keyboard(seat, qh),
                CapabilityChange::Lost => state.remove_keyboard(),
                CapabilityChange::Unchanged => {}
            }
            let left = match capability_change(old, capabilities, wl_seat::Capability::Pointer) {
                CapabilityChange::Gained => {
                    state.add_pointer(seat, qh);
                    None
                }
                CapabilityChange::Lost => state.remove_pointer(),
                CapabilityChange::Unchanged => None,
            };
            drop(state);
            if let Some((window, input)) = left {
                window.handle_input(input);
                window.set_hovered(false);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _guest = crate::fast::guest::keyboard(&event);
        let client = this.get_client();
        let mut state = client.borrow_mut();
        match event {
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat.characters_per_second = rate as u32;
                state.repeat.delay = Duration::from_millis(delay as u64);
            }
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(format),
                fd,
                size,
                ..
            } => {
                if format != wl_keyboard::KeymapFormat::XkbV1 {
                    log::error!("Received keymap format {:?}, expected XkbV1", format);
                    return;
                }
                let xkb_context = match new_xkb_context() {
                    Ok(context) => context,
                    Err(error) => {
                        log::error!("Failed to process Wayland keymap: {error:#}");
                        return;
                    }
                };
                let keymap = keymap_from_fd(&xkb_context, fd, size as usize)
                    .log_err()
                    .expect("Failed to create keymap");
                state.keymap_state = Some(xkb::State::new(&keymap));
                state.compose_state = get_xkb_compose_state(&xkb_context);
                drop(state);

                this.handle_keyboard_layout_change();
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_focused_window = get_window(&mut state, &surface.id());
                state.enter_token = Some(());

                if let Some(window) = state.keyboard_focused_window.clone() {
                    drop(state);
                    window.set_focused(true);
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let keyboard_focused_window = get_window(&mut state, &surface.id());
                state.keyboard_focused_window = None;
                state.enter_token.take();
                // Prevent keyboard events from repeating after opening e.g. a file chooser and closing it quickly
                state.repeat.stop();
                state.held_key.give_up();
                state.restore_cursor_after_hide();

                if let Some(window) = keyboard_focused_window {
                    if let Some(ref mut compose) = state.compose_state {
                        compose.reset();
                    }
                    state.pre_edit_text.take();
                    drop(state);
                    window.handle_ime(ImeInput::DeleteText);
                    window.set_focused(false);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let focused_window = state.keyboard_focused_window.clone();

                let keymap_state = state.keymap_state.as_mut().unwrap();
                let old_layout =
                    keymap_state.serialize_layout(xkbcommon::xkb::STATE_LAYOUT_EFFECTIVE);
                keymap_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                state.modifiers = modifiers_from_xkb(keymap_state);
                let keymap_state = state.keymap_state.as_mut().unwrap();
                state.capslock = capslock_from_xkb(keymap_state);

                let input = PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers: state.modifiers,
                    capslock: state.capslock,
                });
                drop(state);

                if let Some(focused_window) = focused_window {
                    focused_window.handle_input(input);
                }

                if group != old_layout {
                    this.handle_keyboard_layout_change();
                }
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                if key_state == wl_keyboard::KeyState::Pressed {
                    let focused_surface = state
                        .keyboard_focused_window
                        .as_ref()
                        .map(|window| window.surface());
                    state.serial_tracker.update_with_focused_surface(
                        SerialKind::KeyPress,
                        serial,
                        focused_surface,
                    );
                }

                let focused_window = state.keyboard_focused_window.clone();
                let Some(focused_window) = focused_window else {
                    return;
                };

                let keycode = Keycode::from(key + MIN_KEYCODE);
                let keysym = state
                    .keymap_state
                    .as_ref()
                    .unwrap()
                    .key_get_one_sym(keycode);
                if key_state == wl_keyboard::KeyState::Pressed && !keysym.is_modifier_key() {
                    if state.held_key.give_up() {
                        drop(state);
                        focused_window.update_ime_enabled();
                        state = client.borrow_mut();
                    }
                    state.held_key.press(key);
                }
                let keymap_state = state.keymap_state.as_ref().unwrap();

                match key_state {
                    wl_keyboard::KeyState::Pressed if !keysym.is_modifier_key() => {
                        let mut keystroke =
                            keystroke_from_xkb(keymap_state, state.modifiers, keycode);
                        if let Some(mut compose) = state.compose_state.take() {
                            compose.feed(keysym);
                            match compose.status() {
                                xkb::Status::Composing => {
                                    keystroke.key_char = None;
                                    state.pre_edit_text =
                                        compose.utf8().or(keystroke_underlying_dead_key(keysym));
                                    let pre_edit =
                                        state.pre_edit_text.clone().unwrap_or(String::default());
                                    drop(state);
                                    focused_window
                                        .handle_ime(ImeInput::SetMarkedText(pre_edit, None));
                                    state = client.borrow_mut();
                                }

                                xkb::Status::Composed => {
                                    state.pre_edit_text.take();
                                    keystroke.key_char = compose.utf8();
                                    if let Some(keysym) = compose.keysym() {
                                        keystroke.key = xkb::keysym_get_name(keysym);
                                    }
                                }
                                xkb::Status::Cancelled => {
                                    let pre_edit = state.pre_edit_text.take();
                                    let new_pre_edit = keystroke_underlying_dead_key(keysym);
                                    state.pre_edit_text = new_pre_edit.clone();
                                    drop(state);
                                    if let Some(pre_edit) = pre_edit {
                                        focused_window.handle_ime(ImeInput::InsertText(pre_edit));
                                    }
                                    if let Some(current_key) = new_pre_edit {
                                        focused_window
                                            .handle_ime(ImeInput::SetMarkedText(current_key, None));
                                    }
                                    compose.feed(keysym);
                                    state = client.borrow_mut();
                                }
                                _ => {}
                            }
                            state.compose_state = Some(compose);
                        }
                        let input = KeyDownEvent {
                            keystroke,
                            is_held: false,
                            prefer_character_input: false,
                        };

                        if let Some((id, delay)) = state.repeat.press(keycode, input.clone()) {
                            schedule_key_repeat(this, &mut state, id, Instant::now() + delay);
                        }

                        drop(state);
                        focused_window.handle_input(PlatformInput::KeyDown(input));
                    }
                    wl_keyboard::KeyState::Released if !keysym.is_modifier_key() => {
                        let input = PlatformInput::KeyUp(KeyUpEvent {
                            keystroke: keystroke_from_xkb(keymap_state, state.modifiers, keycode),
                        });

                        state.repeat.release(keycode);
                        let ime_waited = state.held_key.release(key);

                        drop(state);
                        focused_window.handle_input(input);
                        if ime_waited {
                            focused_window.update_ime_enabled();
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn keymap_from_fd(context: &xkb::Context, fd: OwnedFd, size: usize) -> anyhow::Result<xkb::Keymap> {
    // SAFETY: The compositor doesn't modify the keymap after sending it, and the mapping is
    // private and read-only.
    let mapped_keymap = unsafe {
        memmap2::MmapOptions::new()
            .len(size)
            .map_copy_read_only(&File::from(fd))
    }
    .context("mapping the keymap")?;
    let keymap_text = mapped_keymap
        .split(|byte| *byte == 0)
        .next()
        .unwrap_or_default();
    // SAFETY: The context is valid, and libxkbcommon reads only `keymap_text.len()` bytes of
    // `keymap_text`, which outlives the call.
    let keymap = unsafe {
        xkb::ffi::xkb_keymap_new_from_buffer(
            context.get_raw_ptr(),
            keymap_text.as_ptr().cast(),
            keymap_text.len(),
            XKB_KEYMAP_FORMAT_TEXT_V1,
            KEYMAP_COMPILE_NO_FLAGS,
        )
    };
    anyhow::ensure!(
        !keymap.is_null(),
        "libxkbcommon could not compile the keymap"
    );
    // SAFETY: The keymap is non-null, and `Keymap` takes over the one reference that
    // `xkb_keymap_new_from_buffer` returned.
    Ok(unsafe { xkb::Keymap::from_raw_ptr(keymap) })
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, TextInputCommits> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        text_input: &zwp_text_input_v3::ZwpTextInputV3,
        event: <zwp_text_input_v3::ZwpTextInputV3 as Proxy>::Event,
        _: &TextInputCommits,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _guest = crate::fast::guest::text_input(text_input, &event);
        for event in crate::fast::guest::for_gpui(text_input, event) {
            this.handle_text_input(text_input, event);
        }
    }
}

impl WaylandClientStatePtr {
    fn handle_text_input(
        &self,
        text_input: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
    ) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                if crate::fast::guest::text_input_taken()
                    || get_window(&mut state, &surface.id()).is_none()
                {
                    return;
                }
                drop(state);
                self.enable_ime();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                drop(state);
                self.disable_ime();
            }
            _ if crate::fast::guest::text_input_taken() => {}
            zwp_text_input_v3::Event::CommitString { text } => {
                state.composing = false;
                let Some(window) = state.keyboard_focused_window.clone() else {
                    return;
                };

                if let Some(commit_text) = text {
                    drop(state);
                    // IBus Intercepts keys like `a`, `b`, but those keys are needed for vim mode.
                    // We should only send ASCII characters to Zed, otherwise a user could remap a letter like `か` or `相`.
                    if commit_text.len() == 1 {
                        window.handle_input(PlatformInput::KeyDown(KeyDownEvent {
                            keystroke: Keystroke {
                                modifiers: Modifiers::default(),
                                key: commit_text.clone(),
                                key_char: Some(commit_text),
                            },
                            is_held: false,
                            prefer_character_input: false,
                        }));
                    } else {
                        window.handle_ime(ImeInput::InsertText(commit_text));
                    }
                }
            }
            zwp_text_input_v3::Event::PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                state.composing = true;
                state.ime_pre_edit_range = text.as_deref().and_then(|text| {
                    utf8_byte_range_to_utf16_range(text, cursor_begin, cursor_end)
                });
                state.ime_pre_edit = text;
            }
            zwp_text_input_v3::Event::Done { serial } => {
                let last_serial = state.serial_tracker.get(SerialKind::InputMethod);
                state.serial_tracker.update(SerialKind::InputMethod, serial);
                let Some(window) = state.keyboard_focused_window.clone() else {
                    return;
                };

                let composes = state
                    .ime_pre_edit
                    .as_ref()
                    .is_some_and(|text| !text.is_empty());
                let ime_waited = composes && state.held_key.give_up();
                if let Some(text) = state.ime_pre_edit.take() {
                    let range = state.ime_pre_edit_range.take();
                    drop(state);
                    window.handle_ime(ImeInput::SetMarkedText(text, range));
                    if let Some(area) = window.get_ime_area() {
                        let mut state = client.borrow_mut();
                        set_ime_cursor_rectangle_after_done(
                            text_input,
                            &mut state.last_ime_cursor_rectangle,
                            area,
                            last_serial.as_raw() == serial,
                        );
                    }
                } else {
                    state.composing = false;
                    state.ime_pre_edit_range = None;
                    drop(state);
                    window.handle_ime(ImeInput::DeleteText);
                }
                if ime_waited {
                    window.update_ime_enabled();
                }
            }
            _ => {}
        }
    }
}

fn utf8_byte_range_to_utf16_range(
    text: &str,
    cursor_begin: i32,
    cursor_end: i32,
) -> Option<Range<usize>> {
    let begin = usize::try_from(cursor_begin).ok()?;
    let end = usize::try_from(cursor_end).ok()?;
    if begin > end {
        return None;
    }
    let start_utf16 = text.get(..begin)?.encode_utf16().count();
    let end_utf16 = text.get(..end)?.encode_utf16().count();
    Some(start_utf16..end_utf16)
}

fn linux_button_to_gpui(button: u32) -> Option<MouseButton> {
    // These values are coming from <linux/input-event-codes.h>.
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const BTN_MIDDLE: u32 = 0x112;
    const BTN_SIDE: u32 = 0x113;
    const BTN_EXTRA: u32 = 0x114;
    const BTN_FORWARD: u32 = 0x115;
    const BTN_BACK: u32 = 0x116;

    Some(match button {
        BTN_LEFT => MouseButton::Left,
        BTN_RIGHT => MouseButton::Right,
        BTN_MIDDLE => MouseButton::Middle,
        BTN_BACK | BTN_SIDE => MouseButton::Navigate(NavigationDirection::Back),
        BTN_FORWARD | BTN_EXTRA => MouseButton::Navigate(NavigationDirection::Forward),
        _ => return None,
    })
}

// Chosen by whether the frame has wheel steps rather than by axis_source,
// which a compositor may leave out and which describes only the frame it
// arrives in: KWin's fake input and its EIS scroll_delta send frames with
// neither axis_source nor axis_value120 (PAR-14). A wheel frame carries axis
// as well, so its steps come first.
fn frame_scroll_delta(
    continuous: Option<Point<Pixels>>,
    discrete: Option<Point<f32>>,
) -> Option<ScrollDelta> {
    discrete
        .map(ScrollDelta::Lines)
        .or(continuous.map(ScrollDelta::Pixels))
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        wl_pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _guest = crate::fast::guest::pointer(&event);
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let position = point(px(surface_x as f32), px(surface_y as f32));
                let position = crate::fast::composition::wayland::pointer_position(
                    &mut state,
                    Some(&surface.id()),
                    position,
                );
                state.serial_tracker.update(SerialKind::MouseEnter, serial);
                state.mouse_location = Some(position);
                state.button_pressed = None;

                if let Some(window) =
                    crate::fast::composition::wayland::get_pointer_window(&mut state, &surface.id())
                {
                    state.mouse_focused_window = Some(window.clone());

                    state.enter_token = None;
                    state.restore_cursor_after_hide();
                    if let Some(style) = state.cursor_style {
                        if let Some(cursor_shape_device) = &state.cursor_shape_device {
                            cursor_shape_device.set_shape(serial, to_shape(style));
                        } else {
                            let scale = window.primary_output_scale();
                            state.cursor.set_icon(
                                wl_pointer,
                                serial,
                                cursor_style_to_icon_names(style),
                                scale,
                            );
                        }
                    }
                    let modifiers = state.modifiers;
                    drop(state);
                    window.set_hovered(true);
                    // No Motion follows Enter unless the pointer keeps moving, so synthesize
                    // a MouseMove to establish hover at the entry position.
                    window.handle_input(PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers,
                    }));
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if let Some((focused_window, input)) = state.pointer_left() {
                    drop(state);
                    focused_window.handle_input(input);
                    focused_window.set_hovered(false);
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if state.mouse_focused_window.is_none() {
                    return;
                }
                state.mouse_location = Some(crate::fast::composition::wayland::pointer_position(
                    &mut state,
                    None,
                    point(px(surface_x as f32), px(surface_y as f32)),
                ));
                state.restore_cursor_after_hide();

                if let Some(window) = state.mouse_focused_window.clone() {
                    if window.is_blocked() {
                        let default_style = CursorStyle::Arrow;
                        if state.cursor_style != Some(default_style) {
                            let serial = state.serial_tracker.get(SerialKind::MouseEnter);
                            state.cursor_style = Some(default_style);

                            if let Some(cursor_shape_device) = &state.cursor_shape_device {
                                cursor_shape_device
                                    .set_shape(serial.as_raw(), to_shape(default_style));
                            } else {
                                // cursor-shape-v1 isn't supported, set the cursor using a surface.
                                let wl_pointer = state
                                    .wl_pointer
                                    .clone()
                                    .expect("window is focused by pointer");
                                let scale = window.primary_output_scale();
                                state.cursor.set_icon(
                                    &wl_pointer,
                                    serial.as_raw(),
                                    cursor_style_to_icon_names(default_style),
                                    scale,
                                );
                            }
                        }
                    }
                    if state
                        .keyboard_focused_window
                        .as_ref()
                        .is_some_and(|keyboard_window| window.ptr_eq(keyboard_window))
                    {
                        state.enter_token = None;
                    }
                    let input = PlatformInput::MouseMove(MouseMoveEvent {
                        position: state.mouse_location.unwrap(),
                        pressed_button: state.button_pressed,
                        modifiers: state.modifiers,
                    });
                    drop(state);
                    window.handle_input(input);
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(button_state),
                ..
            } => {
                // Record presses only. Requests referencing this serial (popup grabs,
                // interactive moves) are declined when given a release serial.
                if button_state == wl_pointer::ButtonState::Pressed {
                    let focused_surface = state
                        .mouse_focused_window
                        .as_ref()
                        .map(|window| window.surface());
                    state.serial_tracker.update_with_focused_surface(
                        SerialKind::MousePress,
                        serial,
                        focused_surface,
                    );
                }
                let button = linux_button_to_gpui(button);
                let Some(button) = button else { return };
                if state.mouse_focused_window.is_none() {
                    return;
                }
                match button_state {
                    wl_pointer::ButtonState::Pressed => {
                        if let Some(window) = state.keyboard_focused_window.clone() {
                            if state.composing && state.text_input.is_some() {
                                drop(state);
                                // text_input_v3 don't have something like a reset function
                                this.disable_ime();
                                this.enable_ime();
                                window.handle_ime(ImeInput::UnmarkText);
                                state = client.borrow_mut();
                            } else if let (Some(text), Some(compose)) =
                                (state.pre_edit_text.take(), state.compose_state.as_mut())
                            {
                                compose.reset();
                                drop(state);
                                window.handle_ime(ImeInput::InsertText(text));
                                state = client.borrow_mut();
                            }
                        }
                        let click_elapsed = state.click.last_click.elapsed();

                        if click_elapsed < DOUBLE_CLICK_INTERVAL
                            && state
                                .click
                                .last_mouse_button
                                .is_some_and(|prev_button| prev_button == button)
                            && is_within_click_distance(
                                state.click.last_location,
                                state.mouse_location.unwrap(),
                            )
                        {
                            state.click.current_count += 1;
                        } else {
                            state.click.current_count = 1;
                        }

                        state.click.last_click = Instant::now();
                        state.click.last_mouse_button = Some(button);
                        state.click.last_location = state.mouse_location.unwrap();

                        state.button_pressed = Some(button);

                        if let Some(window) = state.mouse_focused_window.clone() {
                            let input = PlatformInput::MouseDown(MouseDownEvent {
                                button,
                                position: state.mouse_location.unwrap(),
                                modifiers: state.modifiers,
                                click_count: state.click.current_count,
                                first_mouse: state.enter_token.take().is_some(),
                            });
                            drop(state);
                            window.handle_input(input);
                        }
                    }
                    wl_pointer::ButtonState::Released => {
                        state.button_pressed = None;

                        if let Some(window) = state.mouse_focused_window.clone() {
                            let input = PlatformInput::MouseUp(MouseUpEvent {
                                button,
                                position: state.mouse_location.unwrap(),
                                modifiers: state.modifiers,
                                click_count: state.click.current_count,
                            });
                            drop(state);
                            window.handle_input(input);
                        }
                    }
                    _ => {}
                }
            }

            // Axis Events
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                crate::fast::wayland_wheel::axis(&mut state, axis, value);
                let axis = if state.modifiers.shift {
                    wl_pointer::Axis::HorizontalScroll
                } else {
                    axis
                };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => 1.0,
                };
                state.scroll_event_received = true;
                let scroll_delta = state
                    .continuous_scroll_delta
                    .get_or_insert(point(px(0.0), px(0.0)));
                let modifier = 3.0;
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += px(value as f32 * modifier * axis_modifier);
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += px(value as f32 * modifier * axis_modifier);
                    }
                    _ => unreachable!(),
                }
            }
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => {
                crate::fast::wayland_wheel::notches(&mut state.fast_wheel, false);
                state.scroll_event_received = true;
                let axis = if state.modifiers.shift {
                    wl_pointer::Axis::HorizontalScroll
                } else {
                    axis
                };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => 1.0,
                };

                let scroll_delta = state.discrete_scroll_delta.get_or_insert(point(0.0, 0.0));
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += discrete as f32 * axis_modifier * SCROLL_LINES;
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += discrete as f32 * axis_modifier * SCROLL_LINES;
                    }
                    _ => unreachable!(),
                }
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => {
                crate::fast::wayland_wheel::notches(&mut state.fast_wheel, true);
                state.scroll_event_received = true;
                let axis = if state.modifiers.shift {
                    wl_pointer::Axis::HorizontalScroll
                } else {
                    axis
                };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => unreachable!(),
                };

                let scroll_delta = state.discrete_scroll_delta.get_or_insert(point(0.0, 0.0));
                let wheel_percent = value120 as f32 / 120.0;
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += wheel_percent * axis_modifier * SCROLL_LINES;
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += wheel_percent * axis_modifier * SCROLL_LINES;
                    }
                    _ => unreachable!(),
                }
            }
            wl_pointer::Event::Frame => {
                if state.scroll_event_received {
                    state.scroll_event_received = false;
                    let continuous = state.continuous_scroll_delta.take();
                    let discrete = state.discrete_scroll_delta.take();
                    let discrete =
                        crate::fast::wayland_wheel::frame(&mut state.fast_wheel, discrete);
                    if let Some(delta) = frame_scroll_delta(continuous, discrete)
                        && let Some(window) = state.mouse_focused_window.clone()
                    {
                        let input = PlatformInput::Scroll(ScrollEvent {
                            position: state.mouse_location.unwrap(),
                            delta,
                            modifiers: state.modifiers,
                            touch_phase: TouchPhase::Moved,
                            source: ScrollSource::Pointer,
                        });
                        drop(state);
                        window.handle_input(input);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_pointer_gestures_v1::ZwpPointerGesturesV1, ()> for WaylandClientStatePtr {
    fn event(
        _this: &mut Self,
        _: &zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
        _: <zwp_pointer_gestures_v1::ZwpPointerGesturesV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The gesture manager doesn't generate events
    }
}

impl Dispatch<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, ()>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        _: &zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
        event: <zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use gpui::PinchEvent;

        let client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = state.mouse_focused_window.clone() else {
            return;
        };

        match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin {
                serial: _,
                time: _,
                surface: _,
                fingers: _,
            } => {
                state.pinch_scale = 1.0;
                let input = PlatformInput::Pinch(PinchEvent {
                    position: state.mouse_location.unwrap_or(point(px(0.0), px(0.0))),
                    delta: 0.0,
                    modifiers: state.modifiers,
                    phase: TouchPhase::Started,
                });
                drop(state);
                window.handle_input(input);
            }
            zwp_pointer_gesture_pinch_v1::Event::Update { time: _, scale, .. } => {
                let new_absolute_scale = scale as f32;
                let previous_scale = state.pinch_scale;
                let zoom_delta = new_absolute_scale - previous_scale;
                state.pinch_scale = new_absolute_scale;

                let input = PlatformInput::Pinch(PinchEvent {
                    position: state.mouse_location.unwrap_or(point(px(0.0), px(0.0))),
                    delta: zoom_delta,
                    modifiers: state.modifiers,
                    phase: TouchPhase::Moved,
                });
                drop(state);
                window.handle_input(input);
            }
            zwp_pointer_gesture_pinch_v1::Event::End {
                serial: _,
                time: _,
                cancelled: _,
            } => {
                state.pinch_scale = 1.0;
                let input = PlatformInput::Pinch(PinchEvent {
                    position: state.mouse_location.unwrap_or(point(px(0.0), px(0.0))),
                    delta: 0.0,
                    modifiers: state.modifiers,
                    phase: TouchPhase::Ended,
                });
                drop(state);
                window.handle_input(input);
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: <wp_fractional_scale_v1::WpFractionalScaleV1 as Proxy>::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        window.handle_fractional_scale_event(event);
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ObjectId>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        window.handle_toplevel_decoration_event(event);
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            // Clipboard
            wl_data_device::Event::DataOffer { id: data_offer } => {
                if let Some(oldest) = keep_offer(&mut state.data_offers, data_offer) {
                    oldest.destroy();
                }
            }
            wl_data_device::Event::Selection { id: data_offer } => {
                if let Some(offer) = data_offer {
                    let offer = state
                        .data_offers
                        .iter()
                        .find(|wrapper| wrapper.inner.id() == offer.id());
                    let offer = offer.cloned();
                    state.clipboard.set_offer(offer);
                } else {
                    state.clipboard.set_offer(None);
                }
            }

            // Drag and drop
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id: data_offer,
            } => {
                state.serial_tracker.update(SerialKind::DataDevice, serial);
                state.drag.release();
                if let Some(data_offer) = data_offer {
                    let offer = take_offer(&mut state.data_offers, &data_offer);
                    let surface_id = surface.id();
                    let offers = |mime_type| {
                        offer
                            .as_ref()
                            .is_some_and(|offer| offer.has_mime_type(mime_type))
                    };
                    let is_own_value = offers(DRAGGED_VALUE_MIME_TYPE)
                        && state
                            .external_drag
                            .as_ref()
                            .is_some_and(|drag| drag.progress.dragged_value_payload);
                    let drag_window = crate::fast::composition::wayland::get_pointer_window(
                        &mut state,
                        &surface_id,
                    );
                    let is_foreign = drag_window.is_none()
                        && !state.fast_composition_input_surfaces.contains(&surface_id);
                    if !is_own_value && crate::fast::guest::drags_taken(&surface_id, is_foreign) {
                        // Not refused: the source would hear that over the answer of whoever
                        // takes the drags here.
                        data_offer.destroy();
                        return;
                    }
                    let Some(drag_window) = drag_window else {
                        state.drag.refuse(data_offer, serial);
                        return;
                    };
                    let position = crate::fast::composition::wayland::drag_position(
                        &state,
                        &surface_id,
                        Point::new(x.into(), y.into()),
                    );
                    state.drag.surface = Some(surface_id);

                    if offers(DRAGGED_VALUE_MIME_TYPE) {
                        if !is_own_value {
                            state.drag.refuse(data_offer, serial);
                            return;
                        }
                        data_offer.set_actions(DndAction::Move, DndAction::Move);
                        data_offer.accept(serial, Some(DRAGGED_VALUE_MIME_TYPE.to_string()));
                        let input = state.drag.handle_dragged_value_enter(
                            data_offer,
                            drag_window,
                            position,
                        );
                        drop(state);
                        if let Some((drag_window, input)) = input {
                            drag_window.handle_input(input);
                        }
                        return;
                    }

                    if offers(FILE_LIST_MIME_TYPE) {
                        data_offer.accept(serial, Some(FILE_LIST_MIME_TYPE.to_string()));
                    }
                    let uri_read_generation = state.drag.begin_uri_read();

                    const ACTIONS: DndAction = DndAction::Copy;
                    data_offer.set_actions(ACTIONS, ACTIONS);

                    let pipe = Pipe::new().unwrap();
                    data_offer.receive(FILE_LIST_MIME_TYPE.to_string(), unsafe {
                        BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
                    });
                    let fd = pipe.read;
                    drop(pipe.write);

                    let executor = state
                        .common
                        .borrow()
                        .foreground_executor
                        .background_executor();
                    let read_task = executor.spawn(async {
                        let buffer = read_fd_with_timeout(fd, PIPE_READ_TIMEOUT)?;
                        let text = String::from_utf8(buffer)?;
                        anyhow::Ok(text)
                    });

                    let this = this.clone();
                    state
                        .common
                        .borrow()
                        .foreground_executor
                        .clone()
                        .spawn(async move {
                            let file_list = read_task
                                .await
                                .context("reading drag and drop pipe")
                                .log_err()
                                .unwrap_or_default();

                            let paths: SmallVec<[_; 2]> = file_list
                                .lines()
                                .filter_map(|path| Url::parse(path).log_err())
                                .filter_map(|url| match url.to_file_path() {
                                    Ok(url) => Some(url),
                                    Err(()) => {
                                        log::error!("Failed turn {url:?} into a file path");
                                        None
                                    }
                                })
                                .collect();

                            let Some(client) = this.0.upgrade() else {
                                data_offer.destroy();
                                return;
                            };
                            let mut state = client.borrow_mut();
                            // Prevent dropping text from other programs.
                            if paths.is_empty() {
                                state
                                    .drag
                                    .refuse_uri_read(uri_read_generation, data_offer, serial);
                                return;
                            }
                            let input = state.drag.complete_uri_read(
                                uri_read_generation,
                                data_offer,
                                drag_window,
                                position,
                                gpui::ExternalPaths(paths),
                            );

                            drop(state);
                            if let Some((drag_window, input)) = input {
                                drag_window.handle_input(input);
                            }
                        })
                        .detach();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                let Some(drag_window) = state.drag.window.clone() else {
                    return;
                };
                let mut position = Point::new(x.into(), y.into());
                if let Some(surface) = &state.drag.surface {
                    position =
                        crate::fast::composition::wayland::drag_position(&state, surface, position);
                }
                state.drag.position = position;

                let input = PlatformInput::FileDrop(FileDropEvent::Pending { position });
                drop(state);
                drag_window.handle_input(input);
            }
            wl_data_device::Event::Leave => {
                if let Some((drag_window, input)) = state.drag.handle_leave() {
                    end_drag_over(state, drag_window, input);
                }
            }
            wl_data_device::Event::Drop => {
                let input = {
                    let state = &mut *state;
                    let outbound = state.external_drag.as_mut();
                    state
                        .drag
                        .handle_drop(outbound.map(|drag| &mut drag.progress))
                };
                if let Some((drag_window, input)) = input {
                    end_drag_over(state, drag_window, input);
                }
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        data_offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        if let wl_data_offer::Event::Offer { mime_type } = event {
            if let Some(offer) = state
                .data_offers
                .iter_mut()
                .find(|wrapper| wrapper.inner.id() == data_offer.id())
            {
                offer.add_mime_type(mime_type);
            }
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, DataSourceKind> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        data_source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        kind: &DataSourceKind,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match (kind, event) {
            (DataSourceKind::Clipboard, wl_data_source::Event::Send { mime_type, fd }) => {
                state.clipboard.send(mime_type, fd);
            }
            (DataSourceKind::Clipboard, wl_data_source::Event::Cancelled) => {
                data_source.destroy();
            }
            (DataSourceKind::Drag, wl_data_source::Event::Send { fd, .. }) => {
                let Some(external_drag) = state
                    .external_drag
                    .as_ref()
                    .filter(|drag| drag.source == *data_source)
                else {
                    return;
                };
                let bytes = external_drag.bytes.clone();
                state.clipboard.send_bytes(fd, bytes);
            }
            (DataSourceKind::Drag, event) => {
                // The source outlives the drag's end, which `dnd_drop_performed` can report,
                // until the compositor is done with it.
                if matches!(
                    event,
                    wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled
                ) {
                    data_source.destroy();
                }
                // A new drag can start before the compositor is done with the last one's source.
                let Some(mut external_drag) = state
                    .external_drag
                    .take_if(|drag| drag.source == *data_source)
                else {
                    return;
                };
                let (input, result) = state
                    .drag
                    .handle_source_event(&mut external_drag.progress, &event);
                let Some(result) = result else {
                    state.external_drag = Some(external_drag);
                    return;
                };
                drop(external_drag.icon);
                match input {
                    Some((drag_window, input)) => end_drag_over(state, drag_window, input),
                    None => drop(state),
                }
                // The drop may have closed the window the drag started in.
                let window = external_drag.window.filter(|window| {
                    let state = client.borrow();
                    state.windows.values().any(|open| open.ptr_eq(window))
                });
                if let Some(window) = window {
                    window.handle_input(PlatformInput::FileDrop(FileDropEvent::Ended { result }));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                let old_offer = state.primary_data_offer.replace(DataOffer::new(offer));
                if let Some(old_offer) = old_offer {
                    old_offer.inner.destroy();
                }
            }
            zwp_primary_selection_device_v1::Event::Selection { id: data_offer } => {
                if data_offer.is_some() {
                    let offer = state.primary_data_offer.clone();
                    state.clipboard.set_primary_offer(offer);
                } else {
                    state.clipboard.set_primary_offer(None);
                }
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        _data_offer: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event
            && let Some(offer) = state.primary_data_offer.as_mut()
        {
            offer.add_mime_type(mime_type);
        }
    }
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, ()>
    for WaylandClientStatePtr
{
    fn event(
        this: &mut Self,
        selection_source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let state = client.borrow_mut();

        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type, fd } => {
                state.clipboard.send_primary(mime_type, fd);
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                selection_source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmDialogV1, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &XdgWmDialogV1,
        _: <XdgWmDialogV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgDialogV1, ()> for WaylandClientStatePtr {
    fn event(
        _state: &mut Self,
        _proxy: &XdgDialogV1,
        _event: <XdgDialogV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs::OpenOptions};

    use super::*;

    #[test]
    fn ascii_ranges_map_one_to_one() {
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 1, 2), Some(1..2));
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 0, 3), Some(0..3));
    }

    #[test]
    fn empty_range_is_a_plain_cursor() {
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 0, 0), Some(0..0));
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 3, 3), Some(3..3));
        assert_eq!(utf8_byte_range_to_utf16_range("", 0, 0), Some(0..0));
    }

    #[test]
    fn bmp_multibyte_chars_count_as_one_utf16_unit() {
        assert_eq!(utf8_byte_range_to_utf16_range("çğ", 2, 4), Some(1..2));
        assert_eq!(utf8_byte_range_to_utf16_range("çğ", 0, 4), Some(0..2));
        assert_eq!(utf8_byte_range_to_utf16_range("日本語", 3, 6), Some(1..2));
        assert_eq!(utf8_byte_range_to_utf16_range("日本語", 0, 9), Some(0..3));
    }

    #[test]
    fn mixed_ascii_and_multibyte_offsets_are_converted() {
        assert_eq!(utf8_byte_range_to_utf16_range("aあb", 1, 4), Some(1..2));
        assert_eq!(utf8_byte_range_to_utf16_range("aあb", 4, 5), Some(2..3));
    }

    #[test]
    fn surrogate_pairs_count_as_two_utf16_units() {
        assert_eq!(utf8_byte_range_to_utf16_range("a😀b", 1, 5), Some(1..3));
        assert_eq!(utf8_byte_range_to_utf16_range("a😀b", 5, 6), Some(3..4));
        assert_eq!(utf8_byte_range_to_utf16_range("a😀b", 0, 6), Some(0..4));
    }

    #[test]
    fn offset_inside_a_char_is_rejected() {
        assert_eq!(utf8_byte_range_to_utf16_range("çğ", 1, 2), None);
        assert_eq!(utf8_byte_range_to_utf16_range("日本", 1, 3), None);
        assert_eq!(utf8_byte_range_to_utf16_range("日本", 0, 2), None);
        assert_eq!(utf8_byte_range_to_utf16_range("😀", 0, 2), None);
    }

    #[test]
    fn negative_offsets_are_rejected() {
        assert_eq!(utf8_byte_range_to_utf16_range("abc", -1, -1), None);
        assert_eq!(utf8_byte_range_to_utf16_range("abc", -1, 2), None);
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 0, -1), None);
    }

    #[test]
    fn inverted_range_is_rejected() {
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 2, 1), None);
    }

    #[test]
    fn out_of_bounds_offsets_are_rejected() {
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 0, 4), None);
        assert_eq!(utf8_byte_range_to_utf16_range("abc", 4, 4), None);
        assert_eq!(utf8_byte_range_to_utf16_range("", 0, 1), None);
    }

    #[test]
    fn rejects_required_globals_below_supported_versions() {
        assert!(wl_seat_version(4).is_err());
        assert!(wl_output_version(1).is_err());
        assert_eq!(wl_seat_version(5).expect("minimum seat version"), 5);
        assert_eq!(wl_output_version(2).expect("minimum output version"), 2);
    }

    #[test]
    fn reads_keymap_up_to_its_nul_terminator() {
        let context = new_xkb_context().expect("xkb context");
        let expected = xkb::Keymap::new_from_string(
            &context,
            TEST_KEYMAP.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("test keymap")
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);

        for trailing_nul_bytes in [0, 1, 3] {
            let mut contents = TEST_KEYMAP.as_bytes().to_vec();
            contents.resize(contents.len() + trailing_nul_bytes, 0);
            let keymap = keymap_from_fd(&context, keymap_file(&contents), contents.len())
                .unwrap_or_else(|error| panic!("{trailing_nul_bytes} NUL bytes: {error:#}"));
            assert_eq!(
                keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
                expected,
                "{trailing_nul_bytes} NUL bytes"
            );
        }
    }

    #[test]
    fn frame_scroll_prefers_wheel_steps() {
        let delta = frame_scroll_delta(Some(point(px(0.0), px(-45.0))), Some(point(0.0, -3.0)));
        let Some(ScrollDelta::Lines(lines)) = delta else {
            panic!("expected lines, got {delta:?}");
        };
        assert_eq!(lines, point(0.0, -3.0));
    }

    #[test]
    fn frame_scroll_without_wheel_steps_is_in_pixels() {
        let delta = frame_scroll_delta(Some(point(px(0.0), px(-225.0))), None);
        let Some(ScrollDelta::Pixels(pixels)) = delta else {
            panic!("expected pixels, got {delta:?}");
        };
        assert_eq!(pixels, point(px(0.0), px(-225.0)));
    }

    #[test]
    fn frame_without_scroll_sends_nothing() {
        assert!(frame_scroll_delta(None, None).is_none());
    }

    fn changes(sequence: &[u32], capability: wl_seat::Capability) -> Vec<CapabilityChange> {
        let mut old = wl_seat::Capability::empty();
        sequence
            .iter()
            .map(|&bits| {
                let new = wl_seat::Capability::from_bits_truncate(bits);
                let change = capability_change(old, new, capability);
                old = new;
                change
            })
            .collect()
    }

    // What KWin sends while nkctl connects (3, 7) and exits (6, 2), twice.
    const NKCTL_TWICE: [u32; 9] = [2, 3, 7, 6, 2, 3, 7, 6, 2];

    #[test]
    fn the_keyboard_stays_while_nkctl_comes_and_goes() {
        let mut expected = vec![CapabilityChange::Unchanged; NKCTL_TWICE.len()];
        expected[0] = CapabilityChange::Gained;
        assert_eq!(
            changes(&NKCTL_TWICE, wl_seat::Capability::Keyboard),
            expected
        );
    }

    #[test]
    fn the_pointer_follows_its_capability() {
        use CapabilityChange::*;
        assert_eq!(
            changes(&NKCTL_TWICE, wl_seat::Capability::Pointer),
            [
                Unchanged, Gained, Unchanged, Lost, Unchanged, Gained, Unchanged, Lost, Unchanged
            ]
        );
    }

    #[test]
    fn losing_and_regaining_the_keyboard() {
        use CapabilityChange::*;
        assert_eq!(
            changes(&[3, 1, 3], wl_seat::Capability::Keyboard),
            [Gained, Lost, Gained]
        );
    }

    fn key_repeat(characters_per_second: u32) -> KeyRepeat {
        KeyRepeat {
            characters_per_second,
            delay: Duration::from_millis(600),
            current_id: 0,
            current_keycode: None,
            held: None,
        }
    }

    fn key_t() -> xkb::Keycode {
        xkb::Keycode::from(28u32)
    }

    fn key_a() -> xkb::Keycode {
        xkb::Keycode::from(38u32)
    }

    fn key_down(key: &str) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                key: key.into(),
                key_char: Some(key.into()),
                ..Keystroke::default()
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    #[test]
    fn a_release_before_the_answer_ends_the_repeat() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (id, delay) = repeat.press(key_t(), key_down("t")).expect("repeats");
        assert_eq!(delay, Duration::from_millis(600));
        assert!(repeat.is_repeating(id));
        repeat.release(key_t());
        assert!(!repeat.is_repeating(id));
        assert!(repeat.confirm(id, t0, t0).is_none());
    }

    #[test]
    fn releasing_another_key_keeps_the_repeat() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (id, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        repeat.release(key_a());
        assert!(repeat.confirm(id, t0, t0).is_some());
    }

    #[test]
    fn a_new_press_ends_the_old_repeat() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (first, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        let (second, _) = repeat.press(key_a(), key_down("a")).expect("repeats");
        assert!(repeat.confirm(first, t0, t0).is_none());
        let (event, _) = repeat.confirm(second, t0, t0).expect("repeats");
        assert_eq!(event.keystroke.key, "a");
    }

    #[test]
    fn stopping_ends_the_repeat() {
        let mut repeat = key_repeat(25);
        let (id, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        repeat.stop();
        assert!(!repeat.is_repeating(id));
    }

    #[test]
    fn the_repeated_event_is_held() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let pressed = key_down("t");
        let (id, _) = repeat.press(key_t(), pressed.clone()).expect("repeats");
        let (event, _) = repeat.confirm(id, t0, t0).expect("repeats");
        assert!(event.is_held);
        assert_eq!(event.keystroke, pressed.keystroke);
    }

    #[test]
    fn repeats_keep_their_pace() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (id, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        let (_, next) = repeat
            .confirm(id, t0, t0 + Duration::from_millis(1))
            .expect("repeats");
        assert_eq!(next, t0 + Duration::from_millis(40));
    }

    #[test]
    fn late_answers_do_not_catch_up() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (id, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        let (_, next) = repeat
            .confirm(id, t0, t0 + Duration::from_millis(300))
            .expect("repeats");
        assert_eq!(next, t0 + Duration::from_millis(340));
    }

    #[test]
    fn no_repeat_at_rate_zero() {
        let mut repeat = key_repeat(0);
        assert!(repeat.press(key_t(), key_down("t")).is_none());
    }

    #[test]
    fn turning_repeat_off_stops_it() {
        let t0 = Instant::now();
        let mut repeat = key_repeat(25);
        let (id, _) = repeat.press(key_t(), key_down("t")).expect("repeats");
        repeat.characters_per_second = 0;
        assert!(repeat.confirm(id, t0, t0).is_none());
    }

    #[derive(Clone)]
    struct FakeDataOffer {
        name: &'static str,
        refused: Rc<Cell<Option<u32>>>,
        finished: Rc<Cell<bool>>,
        destroyed: Rc<Cell<bool>>,
    }

    impl FakeDataOffer {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                refused: Rc::new(Cell::new(None)),
                finished: Rc::new(Cell::new(false)),
                destroyed: Rc::new(Cell::new(false)),
            }
        }
    }

    impl FileDragDataOffer for FakeDataOffer {
        fn refuse(&self, serial: u32) {
            self.refused.set(Some(serial));
        }

        fn finish(&self) {
            self.finished.set(true);
        }

        fn destroy(&self) {
            self.destroyed.set(true);
        }
    }

    fn drag_state() -> DragState<FakeDataOffer, &'static str> {
        DragState {
            data_offer: None,
            window: None,
            surface: None,
            position: Point::default(),
            uri_read_generation: 0,
        }
    }

    fn complete_drag_uri_read(
        drag: &mut DragState<FakeDataOffer, &'static str>,
        generation: u64,
        data_offer: FakeDataOffer,
        window: &'static str,
    ) -> Option<(&'static str, PlatformInput)> {
        drag.complete_uri_read(
            generation,
            data_offer,
            window,
            Point::default(),
            gpui::ExternalPaths(SmallVec::from_vec(vec![PathBuf::from("/tmp/file")])),
        )
    }

    fn record_entered(
        input: Option<(&'static str, PlatformInput)>,
        entered_windows: &mut Vec<&'static str>,
    ) {
        if let Some((window, PlatformInput::FileDrop(FileDropEvent::Entered { .. }))) = input {
            entered_windows.push(window);
        }
    }

    #[test]
    fn leave_discards_pending_drag_uri_read() {
        let mut drag = drag_state();
        let data_offer = FakeDataOffer::new("A");
        let generation = drag.begin_uri_read();
        let mut entered_windows = Vec::new();

        record_entered(drag.handle_leave(), &mut entered_windows);
        record_entered(
            complete_drag_uri_read(&mut drag, generation, data_offer.clone(), "window A"),
            &mut entered_windows,
        );

        assert!(entered_windows.is_empty());
        assert!(data_offer.destroyed.get());
        assert!(drag.data_offer.is_none());
        assert!(drag.window.is_none());
    }

    #[test]
    fn drop_then_leave_discards_pending_drag_uri_read() {
        let mut drag = drag_state();
        let data_offer = FakeDataOffer::new("A");
        let generation = drag.begin_uri_read();
        let mut entered_windows = Vec::new();

        record_entered(drag.handle_drop(None), &mut entered_windows);
        assert_ne!(drag.uri_read_generation, generation);
        record_entered(drag.handle_leave(), &mut entered_windows);
        record_entered(
            complete_drag_uri_read(&mut drag, generation, data_offer.clone(), "window A"),
            &mut entered_windows,
        );

        assert!(entered_windows.is_empty());
        assert!(!data_offer.finished.get());
        assert!(data_offer.destroyed.get());
        assert!(drag.data_offer.is_none());
        assert!(drag.window.is_none());
    }

    #[test]
    fn stale_completion_preserves_newer_drag_destination() {
        let mut drag = drag_state();
        let data_offer_a = FakeDataOffer::new("A");
        let generation_a = drag.begin_uri_read();
        let mut entered_windows = Vec::new();
        record_entered(drag.handle_leave(), &mut entered_windows);

        let data_offer_b = FakeDataOffer::new("B");
        let generation_b = drag.begin_uri_read();
        record_entered(
            complete_drag_uri_read(&mut drag, generation_b, data_offer_b.clone(), "window B"),
            &mut entered_windows,
        );
        record_entered(
            complete_drag_uri_read(&mut drag, generation_a, data_offer_a.clone(), "window A"),
            &mut entered_windows,
        );

        assert_eq!(entered_windows, ["window B"]);
        assert!(data_offer_a.destroyed.get());
        assert!(!data_offer_b.destroyed.get());
        assert_eq!(drag.data_offer.as_ref().map(|offer| offer.name), Some("B"));
        assert_eq!(drag.window, Some("window B"));
    }

    impl ReceiveData for &'static str {
        fn receive_data(&self, _: String, _: BorrowedFd<'_>) {}
    }

    #[test]
    fn drags_leave_the_clipboards_offer() {
        let mut offers = Vec::new();
        assert_eq!(keep_offer(&mut offers, "clipboard"), None);
        for drag in ["over A", "over B", "over A again"] {
            assert_eq!(keep_offer(&mut offers, drag), None);
            assert!(take_offer(&mut offers, &drag).is_some());
        }
        // Another application copies something during the drag.
        assert_eq!(keep_offer(&mut offers, "new clipboard"), None);
        assert_eq!(keep_offer(&mut offers, "over B again"), Some("clipboard"));
        assert!(take_offer(&mut offers, &"over B again").is_some());
        let left: Vec<_> = offers.iter().map(|offer| offer.inner).collect();
        assert_eq!(left, ["new clipboard"]);
    }

    /// What the compositor sends during an outbound drag.
    enum Sent {
        Enter(&'static str, FakeDataOffer),
        Leave,
        Drop,
        Source(wl_data_source::Event),
    }

    /// Plays an outbound drag from the window "source" and lists what its windows get.
    fn play(dragged_value_payload: bool, sent: Vec<Sent>) -> Vec<(&'static str, String)> {
        let mut drag = drag_state();
        let mut progress = ExternalDragProgress {
            dragged_value_payload,
            ..Default::default()
        };
        let mut ended = false;
        let mut got = Vec::new();
        for sent in sent {
            let mut result = None;
            let input = match sent {
                Sent::Enter(window, offer) => {
                    drag.handle_dragged_value_enter(offer, window, Point::default())
                }
                Sent::Leave => drag.handle_leave(),
                Sent::Drop => drag.handle_drop((!ended).then_some(&mut progress)),
                Sent::Source(_) if ended => None,
                Sent::Source(event) => {
                    let (input, end) = drag.handle_source_event(&mut progress, &event);
                    result = end;
                    input
                }
            };
            if let Some((window, PlatformInput::FileDrop(event))) = input {
                let name = match event {
                    FileDropEvent::Entered { .. } => "Entered",
                    FileDropEvent::Submit { .. } => "Submit",
                    FileDropEvent::Exited => "Exited",
                    _ => "other",
                };
                got.push((window, name.to_owned()));
            }
            if let Some(result) = result {
                ended = true;
                got.push(("source", format!("{result:?}")));
            }
        }
        got
    }

    fn target(mime_type: &str) -> Sent {
        Sent::Source(wl_data_source::Event::Target {
            mime_type: Some(mime_type.to_owned()),
        })
    }

    fn action(action: DndAction) -> Sent {
        Sent::Source(wl_data_source::Event::Action {
            dnd_action: WEnum::Value(action),
        })
    }

    use wl_data_source::Event::{Cancelled, DndDropPerformed, DndFinished};

    const DROPPED: &str = "Dropped";
    const NO_TARGET: &str = "NotDropped { reason: Some(NoTarget) }";
    const NO_REASON: &str = "NotDropped { reason: None }";

    fn owned(expected: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        expected
            .iter()
            .map(|(window, input)| (*window, input.to_string()))
            .collect()
    }

    #[test]
    fn dragged_value_dropped_on_a_window_ends_at_the_release() {
        let offer = FakeDataOffer::new("A");
        let got = play(
            true,
            vec![
                target(""),
                action(DndAction::empty()),
                Sent::Enter("B", offer.clone()),
                target(DRAGGED_VALUE_MIME_TYPE),
                action(DndAction::Move),
                Sent::Drop,
                Sent::Source(DndDropPerformed),
                Sent::Leave,
                Sent::Source(DndFinished),
            ],
        );
        assert_eq!(
            got,
            owned(&[("B", "Entered"), ("B", "Submit"), ("source", DROPPED)])
        );
        assert!(offer.finished.get());
        assert!(offer.destroyed.get());
    }

    #[test]
    fn dragged_value_released_before_its_acceptance_arrived_is_dropped() {
        let offer = FakeDataOffer::new("A");
        let got = play(
            true,
            vec![
                Sent::Enter("B", offer.clone()),
                Sent::Source(DndDropPerformed),
                Sent::Source(Cancelled),
                Sent::Leave,
            ],
        );
        assert_eq!(
            got,
            owned(&[("B", "Entered"), ("B", "Submit"), ("source", DROPPED)])
        );
        assert!(!offer.finished.get());
        assert!(offer.destroyed.get());
    }

    #[test]
    fn dragged_value_released_elsewhere_has_no_target() {
        // A desktop that takes any type finishes the drag; another window refuses it.
        for end in [DndFinished, Cancelled] {
            let offer = FakeDataOffer::new("A");
            let got = play(
                true,
                vec![
                    Sent::Enter("B", offer.clone()),
                    Sent::Leave,
                    target(DRAGGED_VALUE_MIME_TYPE),
                    action(DndAction::Move),
                    Sent::Source(DndDropPerformed),
                    Sent::Source(end),
                ],
            );
            assert_eq!(
                got,
                owned(&[("B", "Entered"), ("B", "Exited"), ("source", NO_TARGET)])
            );
            assert!(offer.destroyed.get());
        }
    }

    #[test]
    fn cancelled_dragged_value_ends_without_a_reason() {
        let offer = FakeDataOffer::new("A");
        let got = play(
            true,
            vec![
                Sent::Enter("B", offer.clone()),
                target(DRAGGED_VALUE_MIME_TYPE),
                action(DndAction::Move),
                Sent::Source(Cancelled),
                Sent::Leave,
            ],
        );
        assert_eq!(
            got,
            owned(&[("B", "Entered"), ("source", NO_REASON), ("B", "Exited")])
        );
        assert!(!offer.finished.get());
        assert!(offer.destroyed.get());
        // Released before the compositor saw `start_drag`.
        assert_eq!(
            play(true, vec![Sent::Source(Cancelled)]),
            owned(&[("source", NO_REASON)])
        );
    }

    #[test]
    fn file_drag_ends_with_its_data_source() {
        let accepted = || vec![target(FILE_LIST_MIME_TYPE), action(DndAction::Copy)];
        let release = |mut sent: Vec<Sent>, end| {
            sent.extend([Sent::Source(DndDropPerformed), Sent::Source(end)]);
            play(false, sent)
        };
        assert_eq!(
            release(accepted(), DndFinished),
            owned(&[("source", DROPPED)])
        );
        assert_eq!(
            release(accepted(), Cancelled),
            owned(&[("source", NO_REASON)])
        );
        // KWin names no type with an empty string.
        assert_eq!(
            release(vec![target(""), action(DndAction::Copy)], Cancelled),
            owned(&[("source", NO_TARGET)])
        );
        assert_eq!(
            play(false, vec![Sent::Source(DndDropPerformed)]),
            owned(&[])
        );
    }

    #[test]
    fn refused_offer_is_kept_until_the_drag_leaves_or_drops() {
        for drops in [false, true] {
            let mut drag = drag_state();
            let offer = FakeDataOffer::new("A");
            drag.refuse(offer.clone(), 7);
            assert_eq!(offer.refused.get(), Some(7));
            assert!(!offer.destroyed.get());
            let input = if drops {
                drag.handle_drop(None)
            } else {
                drag.handle_leave()
            };
            assert!(input.is_none());
            assert!(!offer.finished.get());
            assert!(offer.destroyed.get());
        }
    }

    #[test]
    fn offer_without_files_is_refused_only_while_the_drag_is_there() {
        let mut drag = drag_state();
        let offer = FakeDataOffer::new("A");
        let generation = drag.begin_uri_read();
        drag.refuse_uri_read(generation, offer.clone(), 7);
        assert_eq!(offer.refused.get(), Some(7));
        assert!(!offer.destroyed.get());

        let late = FakeDataOffer::new("B");
        let generation = drag.begin_uri_read();
        assert!(drag.handle_leave().is_none());
        assert!(offer.destroyed.get());
        drag.refuse_uri_read(generation, late.clone(), 8);
        assert_eq!(late.refused.get(), None);
        assert!(late.destroyed.get());
        assert!(drag.data_offer.is_none());
    }

    #[derive(Default)]
    struct FakeImeCursorRectangleSink {
        cursor_rectangles: RefCell<Vec<(i32, i32, i32, i32)>>,
        commit_count: Cell<usize>,
    }

    impl ImeCursorRectangleSink for FakeImeCursorRectangleSink {
        fn set_ime_cursor_rectangle(&self, x: i32, y: i32, width: i32, height: i32) {
            self.cursor_rectangles
                .borrow_mut()
                .push((x, y, width, height));
        }

        fn commit_ime_state(&self) {
            self.commit_count.set(self.commit_count.get() + 1);
        }
    }

    #[test]
    fn builds_terminated_uri_list_for_each_dragged_path() {
        let paths = FileDragPaths::new([
            (PathBuf::from("/tmp/first"), false),
            (PathBuf::from("/tmp/nested directory"), true),
        ]);

        assert_eq!(
            file_uri_list(&paths),
            "file:///tmp/first\r\nfile:///tmp/nested%20directory\r\n"
        );
    }

    #[test]
    fn builds_empty_uri_list_without_paths() {
        assert!(file_uri_list(&FileDragPaths::default()).is_empty());
    }

    fn ime_cursor_bounds(x: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(20.25)), size(px(1.0), px(18.75)))
    }

    #[test]
    fn caches_cursor_rectangle_committed_after_done() {
        let text_input = FakeImeCursorRectangleSink::default();
        let mut last_ime_cursor_rectangle = None;
        let initial_bounds = ime_cursor_bounds(10.0);
        let updated_bounds = ime_cursor_bounds(20.0);

        update_ime_cursor_rectangle(&text_input, &mut last_ime_cursor_rectangle, initial_bounds);
        set_ime_cursor_rectangle_after_done(
            &text_input,
            &mut last_ime_cursor_rectangle,
            updated_bounds,
            true,
        );
        update_ime_cursor_rectangle(&text_input, &mut last_ime_cursor_rectangle, updated_bounds);

        assert_eq!(text_input.commit_count.get(), 2);
        assert_eq!(text_input.cursor_rectangles.borrow().len(), 2);
    }

    #[test]
    fn skips_unchanged_cursor_rectangle_after_done() {
        let text_input = FakeImeCursorRectangleSink::default();
        let mut last_ime_cursor_rectangle = None;
        let bounds = ime_cursor_bounds(10.0);

        update_ime_cursor_rectangle(&text_input, &mut last_ime_cursor_rectangle, bounds);
        set_ime_cursor_rectangle_after_done(
            &text_input,
            &mut last_ime_cursor_rectangle,
            bounds,
            true,
        );

        assert_eq!(text_input.commit_count.get(), 1);
        assert_eq!(text_input.cursor_rectangles.borrow().len(), 1);
    }

    #[test]
    fn skips_cursor_rectangles_with_unchanged_protocol_coordinates() {
        let text_input = FakeImeCursorRectangleSink::default();
        let mut last_ime_cursor_rectangle = None;

        update_ime_cursor_rectangle(
            &text_input,
            &mut last_ime_cursor_rectangle,
            ime_cursor_bounds(10.25),
        );
        update_ime_cursor_rectangle(
            &text_input,
            &mut last_ime_cursor_rectangle,
            ime_cursor_bounds(10.75),
        );

        assert_eq!(text_input.commit_count.get(), 1);
        assert_eq!(
            text_input.cursor_rectangles.borrow().as_slice(),
            &[(10, 20, 1, 18)]
        );
    }

    const TEST_KEYMAP: &str = "xkb_keymap {
    xkb_keycodes \"gpui\" { <AC01> = 38; };
    xkb_types \"gpui\" { };
    xkb_compat \"gpui\" { };
    xkb_symbols \"gpui\" { key <AC01> { [ a ] }; };
};";

    fn keymap_file(contents: &[u8]) -> OwnedFd {
        let path = std::env::temp_dir().join(format!(
            "gpui-wayland-keymap-{}-{}",
            std::process::id(),
            contents.len()
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create keymap file");
        std::fs::remove_file(&path).expect("remove keymap file");
        file.write_all(contents).expect("write keymap file");
        OwnedFd::from(file)
    }
}
