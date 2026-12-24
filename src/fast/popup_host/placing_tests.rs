use std::collections::VecDeque;

use gpui::{Anchor, Axis, Bounds, Point, Size, point, px, size};

use super::{Attached, Placing, along, span};

/// Every side of a target a popup opens on, with its start, middle or end
/// lined up with the target's: the corners of both that meet.
const PLACES: [(Anchor, Anchor); 12] = [
    (Anchor::BottomLeft, Anchor::TopLeft),
    (Anchor::BottomCenter, Anchor::TopCenter),
    (Anchor::BottomRight, Anchor::TopRight),
    (Anchor::TopLeft, Anchor::BottomLeft),
    (Anchor::TopCenter, Anchor::BottomCenter),
    (Anchor::TopRight, Anchor::BottomRight),
    (Anchor::TopRight, Anchor::TopLeft),
    (Anchor::RightCenter, Anchor::LeftCenter),
    (Anchor::BottomRight, Anchor::BottomLeft),
    (Anchor::TopLeft, Anchor::TopRight),
    (Anchor::LeftCenter, Anchor::RightCenter),
    (Anchor::BottomLeft, Anchor::BottomRight),
];

fn bounds(x: i32, y: i32, width: i32, height: i32) -> Bounds<i32> {
    Bounds::new(point(x, y), size(width, height))
}

/// What the compositor did to keep a popup on the screen along an axis.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fit {
    AsAsked,
    Flipped,
    /// Moved to the screen's start or end.
    SlidToStart,
    SlidToEnd,
}

/// KWin 6.8.3's side of a popup: `XdgPositioner::placement`, and
/// `XdgPopupWindow` and `XdgSurfaceWindow` for when a place takes effect.
struct KWin {
    /// The screen, relative to the parent's window geometry.
    screen: Bounds<i32>,
    positioner: Attached,
    place: Point<i32>,
    /// Where the window is, and what was last committed.
    at: Point<i32>,
    committed: Option<Bounds<i32>>,
    /// A configure is to be sent as the event loop goes idle.
    scheduled: bool,
    token: Option<u32>,
    sent: VecDeque<(Option<u32>, Point<i32>)>,
    acknowledged: Option<Point<i32>>,
}

impl KWin {
    fn open(screen: Bounds<i32>, positioner: Attached) -> Self {
        let place = place(screen, &positioner).0;
        Self {
            screen,
            positioner,
            place,
            at: place,
            committed: None,
            scheduled: true,
            token: None,
            sent: VecDeque::new(),
            acknowledged: None,
        }
    }

    fn relayout(&mut self) {
        self.place = place(self.screen, &self.positioner).0;
        if self.committed.map(|committed| committed.size) == Some(self.positioner.size) {
            self.at = self.place;
        }
        self.scheduled = true;
    }

    fn reposition(&mut self, positioner: Attached, token: u32) {
        self.positioner = positioner;
        self.token = Some(token);
        self.relayout();
    }

    fn idle(&mut self) {
        if std::mem::take(&mut self.scheduled) {
            self.sent.push_back((self.token.take(), self.place));
        }
    }

    fn commit(&mut self, geometry: Bounds<i32>) {
        self.committed = Some(geometry);
        if let Some(at) = self.acknowledged.take() {
            self.at = at;
        }
    }
}

/// KWin's placement of a popup on `screen`, which each popup here may be
/// flipped and moved along the edges of.
fn place(screen: Bounds<i32>, positioner: &Attached) -> (Point<i32>, [Fit; 2]) {
    let along = |axis| {
        let screen = span(screen, axis);
        let end = screen.start + screen.length;
        let length = positioner.length(axis);
        let fits = |start: i32| start >= screen.start && start + length <= end;
        let start = positioner.start(axis, false);
        let flipped = positioner.start(axis, true);
        if fits(start) {
            return (start, Fit::AsAsked);
        }
        if fits(flipped) {
            return (flipped, Fit::Flipped);
        }
        let start = start.max(screen.start);
        if start + length > end {
            (end - length, Fit::SlidToEnd)
        } else {
            (start, Fit::SlidToStart)
        }
    };
    let (x, fit_x) = along(Axis::Horizontal);
    let (y, fit_y) = along(Axis::Vertical);
    (point(x, y), [fit_x, fit_y])
}

/// A popup and the compositor that shows it.
struct Popup {
    placing: Placing,
    kwin: KWin,
    attached: Attached,
    /// Where the box is in the surface: what is around it is drawn too.
    content: Point<i32>,
}

impl Popup {
    /// Opened, placed and drawn.
    fn open(screen: Bounds<i32>, attached: Attached) -> Self {
        let mut popup = Self::unplaced(screen, attached);
        popup.answer_all();
        popup.draw();
        popup
    }

    fn unplaced(screen: Bounds<i32>, attached: Attached) -> Self {
        Self {
            placing: Placing::new(attached, Bounds::default()),
            kwin: KWin::open(screen, attached),
            attached,
            content: point(20, 16),
        }
    }

    fn change(&mut self, attached: Attached) {
        self.attached = attached;
        if let Some((token, _)) = self.placing.ask(attached, Bounds::default()) {
            self.kwin.reposition(attached, token);
        }
    }

    fn draw(&mut self) {
        let geometry = self.placing.geometry(self.content);
        self.placing.committed(geometry);
        self.kwin.commit(geometry);
    }

    /// Hears the oldest configure that was sent.
    fn answer(&mut self) {
        let Some((token, at)) = self.kwin.sent.pop_front() else {
            return;
        };
        self.kwin.acknowledged = Some(at);
        let answer = self.placing.answer(token, at);
        if answer.latest
            && let Some(geometry) = self.placing.settled(self.content)
        {
            self.placing.committed(geometry);
            self.kwin.commit(geometry);
        }
    }

    fn answer_all(&mut self) {
        self.kwin.idle();
        while !self.kwin.sent.is_empty() {
            self.answer();
        }
    }

    /// Where the box is on the screen.
    fn shown(&self) -> Bounds<i32> {
        let geometry = self.kwin.committed.expect("it is drawn");
        let origin = point(
            self.kwin.at.x + self.content.x - geometry.origin.x,
            self.kwin.at.y + self.content.y - geometry.origin.y,
        );
        Bounds::new(origin, self.attached.size)
    }

    /// Where it belongs.
    fn wanted(&self) -> Bounds<i32> {
        let origin = place(self.kwin.screen, &self.attached).0;
        Bounds::new(origin, self.attached.size)
    }
}

const SCREEN: Bounds<i32> = Bounds {
    origin: Point { x: -300, y: -200 },
    size: Size {
        width: 1000,
        height: 800,
    },
};

/// Targets in the middle, at each edge and in each corner of [`SCREEN`], a
/// button's size and a point's.
fn targets() -> impl Iterator<Item = Bounds<i32>> {
    [size(81, 25), size(1, 1)].into_iter().flat_map(|size| {
        [-296, 150, 610].into_iter().flat_map(move |x| {
            [-195, 180, 570]
                .into_iter()
                .map(move |y| Bounds::new(point(x, y), size))
        })
    })
}

fn attached(target: Bounds<i32>, corners: (Anchor, Anchor), size: Size<i32>) -> Attached {
    Attached {
        size,
        target,
        target_anchor: corners.0,
        anchor: corners.1,
        offset: point(0, 0),
    }
}

/// Whether what the compositor does next follows from what it did last.
fn follows(before: [Fit; 2], after: [Fit; 2]) -> bool {
    before
        .iter()
        .zip(after)
        .all(|(&before, after)| before == after || after == Fit::AsAsked && before != Fit::Flipped)
}

#[test]
fn a_change_shows_where_it_is_going_to_be_placed() {
    let sizes = [
        size(200, 150),
        size(201, 151),
        size(200, 320),
        size(333, 150),
        size(420, 777),
        size(960, 790),
        size(1100, 900),
    ];
    let (mut seen, mut exact) = (0, 0);
    for target in targets() {
        for corners in PLACES {
            for before in sizes {
                for after in sizes {
                    for moved in [point(0, 0), point(3, 0), point(-7, 5)] {
                        let first = attached(target, corners, before);
                        let target = Bounds::new(target.origin + moved, target.size);
                        let second = attached(target, corners, after);
                        let case = format!("{first:?} to {second:?}");
                        let mut popup = Popup::open(SCREEN, first);
                        assert_eq!(popup.shown(), popup.wanted(), "{case}");
                        popup.change(second);
                        popup.draw();
                        if follows(place(SCREEN, &first).1, place(SCREEN, &second).1) {
                            seen += 1;
                            // A pixel off when it was moved by a pixel, which
                            // passes for another way to round.
                            let off = popup.shown().origin - popup.wanted().origin;
                            assert!(off.x.abs() <= 1 && off.y.abs() <= 1, "{off:?}, {case}");
                            exact += usize::from(off == Point::default());
                        }
                        popup.answer_all();
                        assert_eq!(popup.shown(), popup.wanted(), "{case}");
                    }
                }
            }
        }
    }
    assert!(seen > 15_000, "only {seen} cases compared");
    assert!(exact * 100 > seen * 99, "{exact} of {seen} exact");
}

#[test]
fn each_way_to_fit_is_kept_through_a_change() {
    let below = (Anchor::BottomLeft, Anchor::TopLeft);
    let right = (Anchor::RightCenter, Anchor::LeftCenter);
    let centered = (Anchor::BottomCenter, Anchor::TopCenter);
    use Fit::*;
    for (target, corners, fit, grown) in [
        (bounds(100, 100, 80, 25), below, [AsAsked, AsAsked], 125),
        // Upwards: it grows from its bottom edge.
        (bounds(100, 540, 80, 25), below, [AsAsked, Flipped], 90),
        // To the left of a row, and down along the screen's bottom edge.
        (bounds(600, 540, 80, 25), right, [Flipped, SlidToEnd], 150),
        (
            bounds(650, 100, 30, 25),
            centered,
            [SlidToEnd, AsAsked],
            125,
        ),
        (
            bounds(-295, 100, 30, 25),
            centered,
            [SlidToStart, AsAsked],
            125,
        ),
    ] {
        let first = attached(target, corners, size(200, 300));
        assert_eq!(place(SCREEN, &first).1, fit, "{first:?}");
        let mut popup = Popup::open(SCREEN, first);
        popup.change(Attached {
            size: size(200, 450),
            ..first
        });
        popup.draw();
        assert_eq!(popup.shown().origin.y, grown, "{first:?}");
        assert_eq!(popup.shown(), popup.wanted(), "{first:?}");
    }
}

#[test]
fn a_box_taller_than_the_screen_stays_where_its_end_was() {
    let target = bounds(100, 180, 80, 25);
    let first = attached(target, PLACES[0], size(200, 790));
    let mut popup = Popup::open(SCREEN, first);
    assert_eq!(popup.shown().origin.y, -190);
    popup.change(Attached {
        size: size(200, 900),
        ..first
    });
    popup.draw();
    assert_eq!(popup.shown(), popup.wanted());
    assert_eq!(popup.shown().origin.y, -300);
}

#[test]
fn a_move_alone_is_not_waited_for() {
    for corners in PLACES {
        let first = attached(bounds(100, 200, 80, 25), corners, size(200, 100));
        let mut popup = Popup::open(SCREEN, first);
        for step in 1..5 {
            let target = bounds(100 + 9 * step, 200 - 4 * step, 80, 25);
            popup.change(Attached { target, ..first });
            popup.draw();
            assert_eq!(popup.shown(), popup.wanted(), "{corners:?}");
            let committed = popup.kwin.committed.map(|geometry| geometry.size);
            assert_eq!(committed, Some(size(200, 100)));
        }
        // It grows before any of that is answered.
        popup.change(Attached {
            size: size(260, 180),
            ..popup.attached
        });
        popup.draw();
        assert_eq!(popup.shown(), popup.wanted(), "{corners:?}");
        popup.answer_all();
        assert_eq!(popup.shown(), popup.wanted(), "{corners:?}");
    }
}

#[test]
fn an_answer_to_an_earlier_placement_ends_no_wait() {
    let first = attached(bounds(100, 540, 80, 25), PLACES[0], size(200, 100));
    let mut popup = Popup::open(SCREEN, first);
    let grown = |height| Attached {
        size: size(200, height),
        ..first
    };
    popup.change(grown(200));
    popup.draw();
    popup.kwin.idle();
    popup.change(grown(300));
    popup.draw();
    let waiting = popup.kwin.committed;
    popup.answer();
    assert_eq!(popup.kwin.committed, waiting, "nothing is committed");
    assert_eq!(popup.shown(), popup.wanted());
    popup.draw();
    assert_eq!(
        popup.shown(),
        popup.wanted(),
        "from where that answer put it"
    );
    popup.answer_all();
    assert_eq!(popup.shown(), popup.wanted());
    assert_eq!(
        popup.kwin.committed,
        Some(Bounds::new(popup.content, size(200, 300)))
    );
}

#[test]
fn a_change_before_the_first_placement_waits_for_its_own() {
    let first = attached(bounds(100, 540, 80, 25), PLACES[0], size(200, 100));
    let mut popup = Popup::unplaced(SCREEN, first);
    popup.kwin.idle();
    popup.answer();
    popup.change(Attached {
        size: size(200, 250),
        ..first
    });
    popup.draw();
    assert_eq!(popup.shown(), popup.wanted());
    popup.answer_all();
    assert_eq!(popup.shown(), popup.wanted());
}

/// Answers that come late, together and in the middle of further changes, to
/// a popup that keeps its side: it never shows elsewhere than it belongs.
#[test]
fn any_order_of_changes_and_answers_shows_the_same_place() {
    let mut state = 0x2545_f491_u32;
    let mut random = move |below: u32| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state % below) as i32
    };
    // Room for every size here on the side asked for, only on the other one,
    // or on neither, so that the popup is at the end of the screen.
    for (target, corners, fit) in [
        (bounds(100, 100, 80, 25), PLACES[0], [Fit::AsAsked; 2]),
        (bounds(100, 100, 80, 25), PLACES[1], [Fit::AsAsked; 2]),
        (
            bounds(600, 550, 60, 25),
            PLACES[7],
            [Fit::Flipped, Fit::SlidToEnd],
        ),
        (
            bounds(100, 550, 80, 25),
            PLACES[0],
            [Fit::AsAsked, Fit::Flipped],
        ),
        (
            bounds(100, 550, 80, 25),
            PLACES[2],
            [Fit::AsAsked, Fit::Flipped],
        ),
        (
            bounds(660, 100, 20, 25),
            PLACES[4],
            [Fit::SlidToEnd, Fit::AsAsked],
        ),
    ] {
        let first = attached(target, corners, size(200, 100));
        let mut popup = Popup::open(SCREEN, first);
        for step in 0..4000 {
            match random(7) {
                0 | 1 => {
                    let moved = point(random(9), random(9));
                    popup.change(Attached {
                        target: Bounds::new(target.origin + moved, target.size),
                        size: size(180 + random(40), 90 + random(60)),
                        ..first
                    });
                    popup.draw();
                }
                2 => {
                    let moved = point(random(9), random(9));
                    popup.change(Attached {
                        target: Bounds::new(target.origin + moved, target.size),
                        ..popup.attached
                    });
                    popup.draw();
                }
                3 => popup.draw(),
                // The parent moved, say. KWin also moves a popup of the size it
                // waits for then, which no client hears of before the answer.
                4 if popup.placing.unanswered.is_empty() => popup.kwin.relayout(),
                4 => {}
                5 => popup.kwin.idle(),
                _ => popup.answer(),
            }
            assert_eq!(place(SCREEN, &popup.attached).1, fit, "{target:?}");
            assert_eq!(popup.shown(), popup.wanted(), "{target:?}, step {step}");
        }
        popup.answer_all();
        assert_eq!(popup.shown(), popup.wanted());
    }
}

#[test]
fn the_same_place_is_not_asked_for_again() {
    let first = attached(bounds(100, 200, 80, 25), PLACES[0], size(200, 100));
    let mut popup = Popup::open(SCREEN, first);
    let at = |x: f32| Bounds::new(point(px(x), px(9.)), size(px(200.), px(100.)));
    assert_eq!(popup.placing.ask(first, at(5.)), None);
    // The next answer is about where it is laid out by then.
    assert_eq!(popup.placing.settled_at(), Some(point(100, 225)));
    let answer = popup.placing.answer(None, point(100, 225));
    assert_eq!(answer.laid_out, at(5.));
    let moved = Attached {
        offset: point(1, 0),
        ..first
    };
    assert_eq!(
        popup.placing.ask(moved, at(6.)).map(|(token, _)| token),
        Some(1)
    );
    assert_eq!(popup.placing.ask(moved, at(7.)), None);
    assert_eq!(popup.placing.settled_at(), None);
    let answer = popup.placing.answer(Some(1), point(101, 225));
    assert_eq!(answer.laid_out, at(7.));
}

#[test]
fn the_offset_is_the_same_on_both_sides() {
    let mut first = attached(bounds(100, 540, 80, 25), PLACES[0], size(200, 100));
    first.offset = point(0, 6);
    assert_eq!(first.start(Axis::Vertical, false), 571);
    assert_eq!(first.start(Axis::Vertical, true), 446);
    assert_eq!(along(first.offset, Axis::Vertical), 6);
}
