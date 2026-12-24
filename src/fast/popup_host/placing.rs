//! Where a Wayland compositor has a popup while it is asked to place it again.
//!
//! The compositor puts the top left of a popup's window geometry where it
//! placed the popup. A popup that changed size is placed again, and until the
//! answer to that is committed, the place stays the old one. A new geometry
//! would jump there: content that opens upwards and grows would first grow
//! down over what it is attached to. So the geometry stays the box that was
//! placed, moved within the new surface to leave the content where the answer
//! is going to have it ([`Placing::geometry`]).
//!
//! What the answer is going to be follows from the last one, which tells the
//! sides the compositor flipped the popup to and the edges it moved it along.
//! Only a popup that flips because it changed size jumps, as it has to.
//!
//! Everything is in whole pixels relative to the parent's window geometry, as
//! positioners are and `xdg_popup.configure` is.

use std::collections::VecDeque;

use gpui::{Anchor, Axis, Bounds, Pixels, Point, Size, point, size};

/// What a positioner asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Attached {
    /// The size of the box that is placed, the popup's window geometry.
    pub(super) size: Size<i32>,
    /// What it is attached to, at least a pixel large.
    pub(super) target: Bounds<i32>,
    /// The point of `target` it is attached at.
    pub(super) target_anchor: Anchor,
    /// The point of the box that is put there.
    pub(super) anchor: Anchor,
    pub(super) offset: Point<i32>,
}

/// The two edges of a box along an axis.
#[derive(Clone, Copy)]
struct Span {
    start: i32,
    length: i32,
}

/// Which edge of a box, or its middle, an anchor is on along an axis.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Start,
    Middle,
    End,
}

fn side(anchor: Anchor, axis: Axis) -> Side {
    match axis {
        Axis::Horizontal => match anchor {
            Anchor::TopLeft | Anchor::BottomLeft | Anchor::LeftCenter => Side::Start,
            Anchor::TopCenter | Anchor::BottomCenter => Side::Middle,
            Anchor::TopRight | Anchor::BottomRight | Anchor::RightCenter => Side::End,
        },
        Axis::Vertical => match anchor {
            Anchor::TopLeft | Anchor::TopRight | Anchor::TopCenter => Side::Start,
            Anchor::LeftCenter | Anchor::RightCenter => Side::Middle,
            Anchor::BottomLeft | Anchor::BottomRight | Anchor::BottomCenter => Side::End,
        },
    }
}

fn span(bounds: Bounds<i32>, axis: Axis) -> Span {
    match axis {
        Axis::Horizontal => Span {
            start: bounds.origin.x,
            length: bounds.size.width,
        },
        Axis::Vertical => Span {
            start: bounds.origin.y,
            length: bounds.size.height,
        },
    }
}

fn along(point: Point<i32>, axis: Axis) -> i32 {
    match axis {
        Axis::Horizontal => point.x,
        Axis::Vertical => point.y,
    }
}

/// Half of `length`, rounded as KWin rounds the middle of a box: away from 0.
fn half(length: i32) -> i32 {
    (length as f32 / 2.).round() as i32
}

impl Attached {
    /// Where the box starts along `axis` if nothing is in its way, or, if
    /// `flipped`, on the other side of its target. The offset stays as it is
    /// on both sides.
    fn start(&self, axis: Axis, flipped: bool) -> i32 {
        let (mut target_anchor, mut anchor) = (self.target_anchor, self.anchor);
        if flipped {
            target_anchor = target_anchor.other_side_along(axis);
            anchor = anchor.other_side_along(axis);
        }
        let target = span(self.target, axis);
        let at = match side(target_anchor, axis) {
            Side::Start => target.start,
            Side::Middle => target.start + half(target.length),
            Side::End => target.start + target.length,
        };
        let length = self.length(axis);
        let before = match side(anchor, axis) {
            Side::Start => 0,
            Side::Middle => half(length),
            Side::End => length,
        };
        at - before + along(self.offset, axis)
    }

    fn length(&self, axis: Axis) -> i32 {
        span(Bounds::new(Point::default(), self.size), axis).length
    }

    /// Where the box is going to start along `axis`, given that the compositor
    /// placed `last` so that it starts at `at`.
    fn start_after(&self, last: &Attached, at: i32, axis: Axis) -> i32 {
        for flipped in [false, true] {
            let off = at - last.start(axis, flipped);
            // Compositors do not round middles all the same way.
            if off.abs() <= 1 {
                return self.start(axis, flipped) + off;
            }
        }
        // Moved along the edge of the screen it would have crossed, which it
        // is at. No flipped box is: a box is flipped only if it fits then.
        let start = self.start(axis, false);
        if at < last.start(axis, false) {
            start.min(at + last.length(axis) - self.length(axis))
        } else {
            start.max(at)
        }
    }

    fn origin_after(&self, last: &Attached, at: Point<i32>) -> Point<i32> {
        point(
            self.start_after(last, at.x, Axis::Horizontal),
            self.start_after(last, at.y, Axis::Vertical),
        )
    }
}

/// A placement the compositor was asked for.
#[derive(Clone, Copy, Debug)]
struct Asked {
    /// `xdg_popup.reposition`'s token; 0 for the one the popup opened with.
    token: u32,
    attached: Attached,
    /// Where GPUI laid the box out, in window coordinates.
    laid_out: Bounds<Pixels>,
}

/// What the compositor answered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Answer {
    /// Where GPUI had laid out the box it placed, in window coordinates.
    pub(super) laid_out: Bounds<Pixels>,
    /// It is the last placement asked for.
    pub(super) latest: bool,
}

/// Where the compositor has a popup, and what it was asked for since.
#[derive(Debug)]
pub(super) struct Placing {
    /// What it answered last, or, before that, was asked for first.
    answered: Asked,
    /// What it was asked for since, oldest first.
    unanswered: VecDeque<Asked>,
    /// The box it placed and where, once the next commit is made.
    placed: Option<(Attached, Point<i32>)>,
    /// Whether that place takes the next commit: it came with a configure.
    uncommitted: bool,
    /// The window geometry committed with the last buffer.
    geometry: Option<Bounds<i32>>,
}

impl Placing {
    /// The popup opens, asking for `attached`.
    pub(super) fn new(attached: Attached, laid_out: Bounds<Pixels>) -> Self {
        Self {
            answered: Asked {
                token: 0,
                attached,
                laid_out,
            },
            unanswered: VecDeque::new(),
            placed: None,
            uncommitted: false,
            geometry: None,
        }
    }

    /// The popup is to go at `attached` now, which takes an
    /// `xdg_popup.reposition` with the token this returns, unless that is what
    /// was asked for last. Gives also where the compositor puts the popup at
    /// once, if it does.
    pub(super) fn ask(
        &mut self,
        attached: Attached,
        laid_out: Bounds<Pixels>,
    ) -> Option<(u32, Option<Point<i32>>)> {
        let last = self.unanswered.back_mut().unwrap_or(&mut self.answered);
        if last.attached == attached {
            // Its parent moved with it, or only what is around the box changed.
            last.laid_out = laid_out;
            return None;
        }
        let token = last.token.checked_add(1).unwrap_or(1);
        self.unanswered.push_back(Asked {
            token,
            attached,
            laid_out,
        });
        // A window of the size that is asked for is moved right away, unless
        // the next commit moves it to where an earlier answer has it.
        let same_size = self.geometry.map(|geometry| geometry.size) == Some(attached.size);
        let moved = self
            .placed
            .filter(|_| same_size && !self.uncommitted)
            .map(|(last, at)| attached.origin_after(&last, at));
        if let Some(at) = moved {
            self.placed = Some((attached, at));
        }
        Some((token, moved))
    }

    /// The compositor placed the popup at `at`, answering the reposition with
    /// this token, or none: the parent moved, say.
    pub(super) fn answer(&mut self, token: Option<u32>, at: Point<i32>) -> Answer {
        if let Some(token) = token
            && let Some(index) = self
                .unanswered
                .iter()
                .position(|asked| asked.token == token)
        {
            self.answered = self.unanswered[index];
            self.unanswered.drain(..=index);
        }
        self.placed = Some((self.answered.attached, at));
        self.uncommitted = true;
        Answer {
            laid_out: self.answered.laid_out,
            latest: self.unanswered.is_empty(),
        }
    }

    /// Where the compositor has the popup, once it answered all it was asked.
    pub(super) fn settled_at(&self) -> Option<Point<i32>> {
        self.placed
            .filter(|_| self.unanswered.is_empty())
            .map(|(_, at)| at)
    }

    /// The window geometry to commit, in the popup's surface, whose content is
    /// `content` from its top left.
    pub(super) fn geometry(&self, content: Point<i32>) -> Bounds<i32> {
        let wanted = self.latest().attached;
        let Some((last, at)) = self.placed else {
            return Bounds::new(content, wanted.size);
        };
        let origin = wanted.origin_after(&last, at);
        Bounds::new(
            point(content.x + at.x - origin.x, content.y + at.y - origin.y),
            last.size,
        )
    }

    /// `geometry` was committed, with a buffer or after one.
    pub(super) fn committed(&mut self, geometry: Bounds<i32>) {
        self.geometry = Some(geometry);
        self.uncommitted = false;
    }

    /// The window geometry to commit without drawing again: the answer to the
    /// last placement asked for came, and what is shown, with its content at
    /// `content`, still has the geometry it waited with.
    pub(super) fn settled(&self, content: Point<i32>) -> Option<Bounds<i32>> {
        let geometry = self.geometry(content);
        (self.unanswered.is_empty() && self.geometry? != geometry).then_some(geometry)
    }

    fn latest(&self) -> &Asked {
        self.unanswered.back().unwrap_or(&self.answered)
    }
}

/// `value` in the whole pixels Wayland takes.
pub(super) fn whole(value: Pixels) -> i32 {
    value.as_f32().round() as i32
}

/// `value` in whole pixels, at least one each way.
pub(super) fn whole_size(value: Size<Pixels>) -> Size<i32> {
    size(whole(value.width).max(1), whole(value.height).max(1))
}

/// `value` in whole pixels.
pub(super) fn whole_point(value: Point<Pixels>) -> Point<i32> {
    point(whole(value.x), whole(value.y))
}

#[cfg(test)]
#[path = "placing_tests.rs"]
mod tests;
