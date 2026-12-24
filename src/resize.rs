//! Resizing the miniplayer by its edges and corners, like the picture-in-picture
//! window of a browser: the video keeps its proportions and the opposite side
//! stays where it is. The miniplayer has no Windows frame, which would give a
//! normal window its resizing. Pure logic, without Windows calls, so it can be
//! tested without a window.

use egui::{CursorIcon, Pos2, Rect};

use crate::grid::VIDEO_ASPECT;
use crate::window_mode::{self, PixelRect, MINI_HEADER_HEIGHT, MINI_MIN_WIDTH};

/// How far from the border an edge can be grabbed, in points.
const EDGE: f32 = 8.0;
/// How far from the border a corner can be grabbed, in points: more than an
/// edge, because it is what the user aims at.
const CORNER: f32 = 16.0;

/// The side of the window, on one axis, that follows the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Left or top.
    Near,
    /// Right or bottom.
    Far,
}

/// The edge (one side) or corner (two) the user grabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grip {
    horizontal: Option<Side>,
    vertical: Option<Side>,
}

impl Grip {
    /// The edge or corner of `window` at `pos`; `None` away from the border.
    pub fn at(window: Rect, pos: Pos2) -> Option<Self> {
        if !window.contains(pos) {
            return None;
        }
        let within = |reach: f32| {
            let side = |pos: f32, near: f32, far: f32| {
                if pos - near < reach {
                    Some(Side::Near)
                } else if far - pos < reach {
                    Some(Side::Far)
                } else {
                    None
                }
            };
            Self {
                horizontal: side(pos.x, window.left(), window.right()),
                vertical: side(pos.y, window.top(), window.bottom()),
            }
        };
        let corner = within(CORNER);
        if corner.horizontal.is_some() && corner.vertical.is_some() {
            return Some(corner);
        }
        let edge = within(EDGE);
        (edge.horizontal.is_some() || edge.vertical.is_some()).then_some(edge)
    }

    /// The pointer that tells the user where this goes.
    pub fn cursor(self) -> CursorIcon {
        match (self.horizontal, self.vertical) {
            (Some(Side::Near), Some(Side::Near)) | (Some(Side::Far), Some(Side::Far)) => {
                CursorIcon::ResizeNwSe
            }
            (Some(_), Some(_)) => CursorIcon::ResizeNeSw,
            (Some(_), None) => CursorIcon::ResizeHorizontal,
            (None, _) => CursorIcon::ResizeVertical,
        }
    }
}

/// A drag of an edge or corner in progress.
#[derive(Debug, Clone, Copy)]
pub struct Resize {
    pub grip: Grip,
    /// The window when the drag started.
    pub start: PixelRect,
    /// Where on the screen the user pressed the button, in physical pixels.
    pub from: [i32; 2],
    /// Work area and scale (1.0 at 96 DPI) of the screen the window is on.
    pub work_area: PixelRect,
    pub scale: f32,
}

impl Resize {
    /// The window for the pointer at `pointer`, and its width in points. It
    /// never gets smaller than the miniplayer's minimum, nor grows out of the
    /// work area of its screen.
    pub fn to(&self, pointer: [i32; 2]) -> (PixelRect, u32) {
        let Self {
            grip,
            start,
            work_area: area,
            scale,
            ..
        } = *self;
        // The side that does not move. For an edge, the other axis has none:
        // the one closer to the border of the screen stays, so the miniplayer
        // grows towards the middle.
        let keeps_far = |side: Option<Side>, near: i32, far: i32, area_near: i32, area_far: i32| {
            side.map_or_else(
                || to_i64(near) - to_i64(area_near) > to_i64(area_far) - to_i64(far),
                |side| side == Side::Near,
            )
        };
        let keeps_right = keeps_far(
            grip.horizontal,
            start.left,
            start.right,
            area.left,
            area.right,
        );
        let keeps_bottom = keeps_far(
            grip.vertical,
            start.top,
            start.bottom,
            area.top,
            area.bottom,
        );

        let points = |from: i32, to: i32| (to_i64(to) - to_i64(from)) as f32 / scale;
        let start_width = points(start.left, start.right);
        let room_width = if keeps_right {
            points(area.left, start.right)
        } else {
            points(start.left, area.right)
        };
        let room_height = if keeps_bottom {
            points(area.top, start.bottom)
        } else {
            points(start.top, area.bottom)
        };
        // A window already past the border of the screen does not shrink by
        // itself when grabbed.
        let limit = room_width
            .min((room_height - MINI_HEADER_HEIGHT) * VIDEO_ASPECT)
            .floor()
            .max(start_width);

        // How much the pointer moved outwards, on the axes that follow it.
        let outwards = |side: Side, moved: f32| match side {
            Side::Near => -moved,
            Side::Far => moved,
        };
        let moved_x = points(self.from[0], pointer[0]);
        let moved_y = points(self.from[1], pointer[1]);
        let growth = match (grip.horizontal, grip.vertical) {
            // The closest the corner can stay to the pointer, on the diagonal
            // the proportions allow.
            (Some(x), Some(y)) => {
                let slope = 1.0 / VIDEO_ASPECT;
                (outwards(x, moved_x) + outwards(y, moved_y) * slope) / (1.0 + slope * slope)
            }
            (Some(x), None) => outwards(x, moved_x),
            (None, Some(y)) => outwards(y, moved_y) * VIDEO_ASPECT,
            (None, None) => 0.0,
        };

        // Whole points, as saved: the miniplayer reopens with this exact size.
        let width = (start_width + growth)
            .min(limit)
            .max(MINI_MIN_WIDTH)
            .round();
        let [width_px, height_px] =
            window_mode::mini_window_size(width).map(|side| (side * scale).round() as i32);
        let (left, right) = anchored(start.left, start.right, width_px, keeps_right);
        let (top, bottom) = anchored(start.top, start.bottom, height_px, keeps_bottom);
        let rect = PixelRect {
            left,
            top,
            right,
            bottom,
        };
        (rect, width as u32)
    }
}

fn to_i64(value: i32) -> i64 {
    value.into()
}

/// The two sides of a window of `length`, keeping `far` or `near` in place.
fn anchored(near: i32, far: i32, length: i32, keeps_far: bool) -> (i32, i32) {
    if keeps_far {
        (far.saturating_sub(length), far)
    } else {
        (near, near.saturating_add(length))
    }
}

#[cfg(test)]
mod tests {
    use egui::pos2;

    use super::*;

    /// A 1920x1080 screen with a 48 px taskbar at the bottom.
    const WORK: PixelRect = PixelRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1032,
    };

    fn grip(horizontal: Option<Side>, vertical: Option<Side>) -> Grip {
        Grip {
            horizontal,
            vertical,
        }
    }

    /// The miniplayer in the corner of `WORK`, at its usual size.
    fn resize(grip: Grip) -> Resize {
        Resize {
            grip,
            start: window_mode::mini_window_rect(WORK, 1.0, None),
            from: [1600, 800],
            work_area: WORK,
            scale: 1.0,
        }
    }

    fn size(rect: PixelRect) -> (i32, i32) {
        (rect.right - rect.left, rect.bottom - rect.top)
    }

    #[test]
    fn the_border_is_split_in_edges_and_corners() {
        use Side::{Far, Near};
        let window = Rect::from_min_max(pos2(0.0, 0.0), pos2(384.0, 252.0));
        for (pos, horizontal, vertical, cursor) in [
            ((0.0, 0.0), Some(Near), Some(Near), CursorIcon::ResizeNwSe),
            ((383.0, 251.0), Some(Far), Some(Far), CursorIcon::ResizeNwSe),
            ((383.0, 1.0), Some(Far), Some(Near), CursorIcon::ResizeNeSw),
            ((12.0, 240.0), Some(Near), Some(Far), CursorIcon::ResizeNeSw),
            ((2.0, 120.0), Some(Near), None, CursorIcon::ResizeHorizontal),
            (
                (380.0, 120.0),
                Some(Far),
                None,
                CursorIcon::ResizeHorizontal,
            ),
            ((200.0, 3.0), None, Some(Near), CursorIcon::ResizeVertical),
            ((200.0, 249.0), None, Some(Far), CursorIcon::ResizeVertical),
        ] {
            let found = Grip::at(window, pos.into());
            assert_eq!(found, Some(grip(horizontal, vertical)), "{pos:?}");
            assert_eq!(found.map(Grip::cursor), Some(cursor), "{pos:?}");
        }
        // The title, the video and outside the window: a drag moves it.
        for pos in [(200.0, 18.0), (12.0, 120.0), (200.0, 120.0), (-1.0, 0.0)] {
            assert_eq!(Grip::at(window, pos.into()), None, "{pos:?}");
        }
    }

    #[test]
    fn a_corner_follows_the_pointer_and_the_opposite_one_stays() {
        let resize = resize(grip(Some(Side::Near), Some(Side::Near)));
        let start = resize.start;
        // Along the diagonal of the video: exactly under the pointer.
        let (rect, width) = resize.to([1600 - 160, 800 - 90]);
        assert_eq!(width, 384 + 160);
        assert_eq!((rect.right, rect.bottom), (start.right, start.bottom));
        assert_eq!((rect.left, rect.top), (start.left - 160, start.top - 90));
        // Back where it started.
        assert_eq!(resize.to([1600, 800]), (start, 384));
        // Smaller, down to the minimum.
        let (rect, width) = resize.to([1600 + 5000, 800 + 5000]);
        assert_eq!(width as f32, MINI_MIN_WIDTH);
        assert_eq!((rect.right, rect.bottom), (start.right, start.bottom));
    }

    #[test]
    fn an_edge_grows_towards_the_middle_of_the_screen() {
        // In the bottom-right corner, the left edge also takes the top along.
        let left = resize(grip(Some(Side::Near), None));
        let (rect, _) = left.to([1600 - 160, 0]);
        assert_eq!(
            (rect.right, rect.bottom),
            (left.start.right, left.start.bottom)
        );
        assert_eq!(size(rect), (384 + 160, 252 + 90));
        // And the top edge, the left one.
        let top = resize(grip(None, Some(Side::Near)));
        let (rect, _) = top.to([0, 800 - 90]);
        assert_eq!(
            (rect.right, rect.bottom),
            (top.start.right, top.start.bottom)
        );
        assert_eq!(size(rect), (384 + 160, 252 + 90));
        // In the top-left corner, the opposite.
        let mut right = resize(grip(Some(Side::Far), None));
        right.start = window_mode::mini_window_rect_at(
            PixelRect {
                left: 12,
                top: 12,
                right: 0,
                bottom: 0,
            },
            WORK,
            1.0,
            None,
        );
        let (rect, _) = right.to([1600 + 160, 0]);
        assert_eq!((rect.left, rect.top), (12, 12));
        assert_eq!(size(rect), (384 + 160, 252 + 90));
    }

    #[test]
    fn the_miniplayer_does_not_grow_out_of_the_screen() {
        let resize = resize(grip(Some(Side::Near), Some(Side::Near)));
        let (rect, _) = resize.to([-9000, -9000]);
        assert!(rect.left >= WORK.left && rect.top >= WORK.top, "{rect:?}");
        // As tall as the work area allows: within one step of its top.
        assert!(rect.top < WORK.top + 2, "{rect:?}");
    }

    #[test]
    fn a_window_past_the_border_of_the_screen_keeps_its_size_when_grabbed() {
        let mut resize = resize(grip(Some(Side::Far), Some(Side::Far)));
        resize.start = PixelRect {
            left: 1700,
            top: 900,
            right: 1700 + 384,
            bottom: 900 + 252,
        };
        assert_eq!(resize.to([1600, 800]), (resize.start, 384));
        assert_eq!(resize.to([1700, 900]), (resize.start, 384));
        assert!(resize.to([1500, 700]).1 < 384);
    }

    fn any_grip() -> impl proptest::strategy::Strategy<Value = Grip> {
        use proptest::prelude::{any, Strategy};
        let side =
            |chosen: Option<bool>| chosen.map(|far| if far { Side::Far } else { Side::Near });
        (any::<Option<bool>>(), any::<Option<bool>>())
            .prop_filter("an edge or a corner", |(x, y)| x.is_some() || y.is_some())
            .prop_map(move |(x, y)| grip(side(x), side(y)))
    }

    proptest::proptest! {
        // Wherever the pointer goes, the window keeps the proportions and its
        // place on the screen, and reopens with the same size.
        #[test]
        fn property_the_resized_miniplayer_is_always_usable(
            grip in any_grip(),
            left in 0i32..1200, top in 0i32..600,
            x in proptest::num::i32::ANY, y in proptest::num::i32::ANY,
            scale in 1.0f32..2.0,
        ) {
            let place = PixelRect { left, top, right: left, bottom: top };
            let start = window_mode::mini_window_rect_at(place, WORK, scale, None);
            let resize = Resize { grip, start, from: [left, top], work_area: WORK, scale };
            let (rect, width) = resize.to([x, y]);

            proptest::prop_assert!(rect.left >= WORK.left && rect.right <= WORK.right);
            proptest::prop_assert!(rect.top >= WORK.top && rect.bottom <= WORK.bottom);
            proptest::prop_assert!(width as f32 >= MINI_MIN_WIDTH);
            match grip.horizontal {
                Some(Side::Near) => proptest::prop_assert_eq!(rect.right, start.right),
                Some(Side::Far) => proptest::prop_assert_eq!(rect.left, start.left),
                None => {}
            }
            match grip.vertical {
                Some(Side::Near) => proptest::prop_assert_eq!(rect.bottom, start.bottom),
                Some(Side::Far) => proptest::prop_assert_eq!(rect.top, start.top),
                None => {}
            }
            let reopened = window_mode::mini_window_rect_at(rect, WORK, scale, Some(width));
            proptest::prop_assert_eq!(reopened, rect);
        }
    }
}
