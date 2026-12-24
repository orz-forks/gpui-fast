// Modified by Longbridge for gpui-fast.
// Modified for parasol: drags between windows of the application (PAR-4), and
// deferred draws are hit in the order they are painted (PAR-89).
//! Whether the pointer is in the window, for hit testing.
//!
//! `MouseExited` carries the exit position, which lies on the window edge and
//! so is still inside hitboxes flush with that edge (such as maximized title
//! bar buttons on X11). Hit testing ignores the last position from the exit
//! until the next pointer event, so those hitboxes stop showing as hovered.

use std::ops::Range;

use smallvec::{SmallVec, smallvec};

use crate::{DispatchPhase, FileDropEvent, Frame, HitTest, MouseExitEvent, PlatformInput, Window};

/// Records whether `event` moves the pointer out of the window or back in.
pub(crate) fn note_input(window: &mut Window, event: &PlatformInput) {
    match event {
        PlatformInput::MouseExited(_) => window.fast_pointer_outside = true,
        PlatformInput::KeyDown(_)
        | PlatformInput::KeyUp(_)
        | PlatformInput::ModifiersChanged(_)
        | PlatformInput::MousePressure(_)
        | PlatformInput::FileDrop(FileDropEvent::Exited | FileDropEvent::Ended { .. }) => {}
        _ => window.fast_pointer_outside = false,
    }
}

/// Hit tests `frame` at the pointer, or nothing while the pointer is outside.
pub(crate) fn hit_test(window: &Window, frame: &Frame) -> HitTest {
    if window.fast_pointer_outside {
        HitTest::default()
    } else {
        frame.hit_test(window.mouse_position)
    }
}

/// `frame`'s hitboxes from back to front, as ranges of them.
///
/// They were inserted in the order of prepaint, which goes in rounds: what is
/// deferred inside a deferred draw comes after all that is deferred outside
/// of it, also after what has a higher priority and is painted over it. A
/// draw inside another is never behind that one, as it may be on a surface
/// of its own above it.
pub(crate) fn hitboxes_back_to_front(frame: &Frame) -> SmallVec<[Range<usize>; 8]> {
    let draws = &frame.deferred_draws;
    if draws.is_empty() {
        return smallvec![0..frame.hitboxes.len()];
    }
    let mut priorities: SmallVec<[usize; 8]> = draws.iter().map(|draw| draw.priority).collect();
    for (ix, draw) in draws.iter().enumerate() {
        let inside = draw.prepaint_range.start.deferred_draws_index
            ..draw.prepaint_range.end.deferred_draws_index;
        for inside in inside {
            priorities[inside] = priorities[inside].max(priorities[ix]);
        }
    }
    let mut order: SmallVec<[usize; 8]> = (0..draws.len()).collect();
    order.sort_by_key(|ix| priorities[*ix]);
    let hitboxes = |ix: usize| {
        let range = &draws[ix].prepaint_range;
        range.start.hitboxes_index..range.end.hitboxes_index
    };
    let start = draws
        .iter()
        .map(|draw| draw.prepaint_range.start.hitboxes_index);
    let end = draws
        .iter()
        .map(|draw| draw.prepaint_range.end.hitboxes_index);
    let mut ranges = smallvec![0..start.min().unwrap_or_default()];
    ranges.extend(order.into_iter().map(hitboxes));
    ranges.push(end.max().unwrap_or_default()..frame.hitboxes.len());
    ranges
}

/// Records the hover state an element paints with, so the next mouse move compares against
/// what is on screen. An element can become hovered without a mouse move (an occluding overlay
/// closes under a still pointer); if the move that leaves it compared against a stale `false`,
/// nothing would be redrawn and the hover style would stay (gpui-kit#4072).
///
/// The pointer can also leave the window straight from a hovered element, with no mouse move
/// outside it first (macOS only sends `MouseExited`). Upstream only updates hover styles on
/// mouse moves, so `hover` and `group_hover` stayed on; clear them on the exit too
/// (gpui-kit#3552).
pub(crate) fn note_painted_hover(
    state: &Option<std::rc::Rc<std::cell::RefCell<crate::ElementHoverState>>>,
    group: bool,
    hitbox: &crate::HitboxId,
    window: &mut Window,
) {
    let Some(state) = state else {
        return;
    };
    let hovered = !window.last_input_was_touch() && hitbox.is_hovered(window);
    {
        let mut state = state.borrow_mut();
        if group {
            state.group = hovered;
        } else {
            state.element = hovered;
        }
    }

    let state = state.clone();
    let current_view = window.current_view();
    let subtrees = crate::fast::retained::enclosing_retained_subtrees(window);
    window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture {
            return;
        }
        let was_hovered = {
            let mut state = state.borrow_mut();
            let hovered = if group {
                &mut state.group
            } else {
                &mut state.element
            };
            std::mem::replace(hovered, false)
        };
        if was_hovered {
            crate::fast::retained::invalidate_retained_subtrees(window, &subtrees);
            cx.notify(current_view);
        }
    });
}
