//! What the app window is showing: the full app, the miniplayer or nothing
//! (running in the background, with only the notification area icon). Pure
//! logic, without Windows calls, so it can be tested without a window.

use serde::{Deserialize, Serialize};

use crate::grid::VIDEO_ASPECT;
use crate::model::Camera;

/// What the window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The full app: sidebar and grid (or the enlarged camera).
    Full,
    /// A small always-on-top window with the priority camera.
    Mini,
    /// No window: the app runs in the background, with no camera open.
    Hidden,
}

/// What the user (or another part of Windows) asked the window to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Show the full app: a click on the notification area icon, opening the
    /// app again while it runs, or the miniplayer's open button.
    ShowFull,
    /// Right-click on the notification area icon: opens the miniplayer, or
    /// closes it if it is already open.
    ToggleMini,
    /// Hide the window and keep running in the background: the window's close
    /// button, or the miniplayer's.
    Hide,
    /// Close the app for real.
    Quit,
}

/// Mode the window goes to after `request`; `None` for `Quit`, which closes the
/// app instead.
pub fn next_mode(current: Mode, request: Request) -> Option<Mode> {
    match request {
        Request::ShowFull => Some(Mode::Full),
        Request::ToggleMini if current == Mode::Mini => Some(Mode::Hidden),
        Request::ToggleMini => Some(Mode::Mini),
        Request::Hide => Some(Mode::Hidden),
        Request::Quit => None,
    }
}

/// The camera the miniplayer shows: the one chosen by the user, or the first
/// in the grid when none was chosen (or the chosen one was removed).
pub fn priority_camera<'a>(cameras: &'a [Camera], chosen: Option<&str>) -> Option<&'a Camera> {
    chosen
        .and_then(|id| cameras.iter().find(|camera| camera.id == id))
        .or_else(|| cameras.first())
}

/// Width of the miniplayer until the user resizes it, in points.
pub const MINI_WIDTH: f32 = 384.0;
/// Smallest width of the miniplayer, in points: its context menu still fits.
pub const MINI_MIN_WIDTH: f32 = 256.0;
/// Height of the miniplayer's title strip, above the video, in points.
pub const MINI_HEADER_HEIGHT: f32 = 36.0;
/// Space between the miniplayer and the edges of the screen's work area (the
/// part not covered by the taskbar), in points.
pub const MINI_SCREEN_MARGIN: f32 = 12.0;

/// Size of the whole miniplayer window for a `width`, in points: the title strip
/// and a video with the proportions of the grid's.
pub fn mini_window_size(width: f32) -> [f32; 2] {
    [width, width / VIDEO_ASPECT + MINI_HEADER_HEIGHT]
}

/// Rectangle in physical pixels, as Windows uses for window positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Size and position of the full app window, kept between runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    /// The window when it is not maximized.
    pub rect: PixelRect,
    pub maximized: bool,
}

/// Limits of a believable saved window side, in physical pixels.
const SAVED_SIDE: std::ops::RangeInclusive<i64> = 200..=20_000;

impl SavedWindow {
    /// The saved size makes sense, so a damaged file cannot leave the window
    /// too small to use. Windows itself moves a window that would be off every
    /// screen.
    pub fn is_usable(&self) -> bool {
        let PixelRect {
            left,
            top,
            right,
            bottom,
        } = self.rect;
        SAVED_SIDE.contains(&(i64::from(right) - i64::from(left)))
            && SAVED_SIDE.contains(&(i64::from(bottom) - i64::from(top)))
    }
}

/// Where the miniplayer goes: the bottom-right corner of the work area of the
/// screen (next to the notification area), at the screen's `scale` (1.0 at
/// 96 DPI) and with the `width` the user gave it, in points. Kept inside the
/// work area even on very small screens.
pub fn mini_window_rect(work_area: PixelRect, scale: f32, width: Option<u32>) -> PixelRect {
    let px = |points: f32| (points * scale).round() as i32;
    let area_width = (work_area.right - work_area.left).max(0);
    let area_height = (work_area.bottom - work_area.top).max(0);
    // Resized on a larger screen: smaller here, with the same proportions.
    let video_height = area_height as f32 / scale - MINI_HEADER_HEIGHT;
    let width = width
        .map_or(MINI_WIDTH, |width| width as f32)
        .min((area_width as f32 / scale).floor())
        .min((video_height * VIDEO_ASPECT).floor())
        .max(MINI_MIN_WIDTH);
    let [width, height] = mini_window_size(width);
    let width = px(width).min(area_width);
    let height = px(height).min(area_height);
    let margin = px(MINI_SCREEN_MARGIN);
    let right = (work_area.right - margin).max(work_area.left + width);
    let bottom = (work_area.bottom - margin).max(work_area.top + height);
    PixelRect {
        left: right - width,
        top: bottom - height,
        right,
        bottom,
    }
}

/// Where the miniplayer goes when the user left it at `last`: the same place,
/// with its `width` at the `scale` of the screen it is on, moved inside that
/// screen's `work_area` if it would not fit in it.
pub fn mini_window_rect_at(
    last: PixelRect,
    work_area: PixelRect,
    scale: f32,
    width: Option<u32>,
) -> PixelRect {
    let corner = mini_window_rect(work_area, scale, width);
    let (width, height) = (corner.right - corner.left, corner.bottom - corner.top);
    // Never `clamp`: it panics when the area is smaller than the window.
    let left = last
        .left
        .min(work_area.right.saturating_sub(width))
        .max(work_area.left);
    let top = last
        .top
        .min(work_area.bottom.saturating_sub(height))
        .max(work_area.top);
    PixelRect {
        left,
        top,
        right: left.saturating_add(width),
        bottom: top.saturating_add(height),
    }
}

/// Steps of a change of mode, one per frame. The window is cloaked (invisible
/// to the user but still painted) during the change, so the user never sees it
/// half-way, with the old size or the old title bar.
///
/// `Start` and `Vanish` are the ones of the app starting in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Cloak the window and change its style (title bar, minimum size, always
    /// on top) for the new mode. The style changes are applied by eframe at
    /// the end of the frame.
    Style,
    /// With the new style in place: move and resize the window.
    Place,
    /// Show the window again, with the new mode already drawn.
    Reveal,
    /// First frame of the app, started in the background: eframe always shows
    /// the window (cloaked, in this case) when it ends.
    Start,
    /// Hide the window eframe has just shown.
    Vanish,
}

impl Step {
    /// The step after this one, `None` when the change is complete.
    pub fn next(self) -> Option<Step> {
        match self {
            Step::Style => Some(Step::Place),
            Step::Place => Some(Step::Reveal),
            Step::Reveal => None,
            Step::Start => Some(Step::Vanish),
            Step::Vanish => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(id: &str) -> Camera {
        Camera {
            id: id.to_owned(),
            rtsp_url: format!("rtsp://10.0.0.1/{id}"),
            name: None,
            substream_url: None,
        }
    }

    #[test]
    fn a_damaged_saved_window_is_not_used() {
        let saved = |left, top, right, bottom| SavedWindow {
            rect: PixelRect {
                left,
                top,
                right,
                bottom,
            },
            maximized: false,
        };
        assert!(saved(100, 100, 1396, 899).is_usable());
        // On a screen to the left of the main one.
        assert!(saved(-1900, 0, -600, 800).is_usable());
        assert!(!saved(0, 0, 0, 0).is_usable());
        assert!(!saved(500, 500, 100, 100).is_usable());
        assert!(!saved(i32::MIN, 0, i32::MAX, 800).is_usable());
    }

    #[test]
    fn the_icon_click_and_reopening_always_show_the_full_app() {
        for mode in [Mode::Full, Mode::Mini, Mode::Hidden] {
            assert_eq!(next_mode(mode, Request::ShowFull), Some(Mode::Full));
        }
    }

    #[test]
    fn right_click_opens_the_miniplayer_and_closes_it_when_open() {
        assert_eq!(
            next_mode(Mode::Hidden, Request::ToggleMini),
            Some(Mode::Mini)
        );
        assert_eq!(next_mode(Mode::Full, Request::ToggleMini), Some(Mode::Mini));
        assert_eq!(
            next_mode(Mode::Mini, Request::ToggleMini),
            Some(Mode::Hidden)
        );
    }

    #[test]
    fn closing_hides_and_quit_leaves_no_mode() {
        for mode in [Mode::Full, Mode::Mini, Mode::Hidden] {
            assert_eq!(next_mode(mode, Request::Hide), Some(Mode::Hidden));
            assert_eq!(next_mode(mode, Request::Quit), None);
        }
    }

    #[test]
    fn the_priority_camera_is_the_chosen_one_or_the_first() {
        let cameras = [camera("a"), camera("b")];
        assert_eq!(priority_camera(&cameras, Some("b")).unwrap().id, "b");
        assert_eq!(priority_camera(&cameras, None).unwrap().id, "a");
        // The chosen camera was removed.
        assert_eq!(priority_camera(&cameras, Some("gone")).unwrap().id, "a");
        assert!(priority_camera(&[], Some("a")).is_none());
    }

    #[test]
    fn the_miniplayer_sits_in_the_bottom_right_corner_of_the_work_area() {
        // 1920x1080 screen with a 48 px taskbar at the bottom, 150% scale.
        let work = PixelRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let rect = mini_window_rect(work, 1.5, None);
        assert_eq!(rect.right, 1920 - 18);
        assert_eq!(rect.bottom, 1032 - 18);
        assert_eq!(rect.right - rect.left, 576);
        assert_eq!(rect.bottom - rect.top, 378);
    }

    #[test]
    fn the_miniplayer_stays_inside_a_tiny_or_offset_work_area() {
        // A second screen left of the main one, smaller than the miniplayer.
        let work = PixelRect {
            left: -300,
            top: 100,
            right: 0,
            bottom: 300,
        };
        let rect = mini_window_rect(work, 1.0, None);
        assert!(rect.left >= work.left && rect.top >= work.top);
        assert!(rect.right <= work.right && rect.bottom <= work.bottom);
    }

    #[test]
    fn the_miniplayer_opens_where_it_was_left() {
        let work = PixelRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let left_at = |left, top| PixelRect {
            left,
            top,
            right: left + 384,
            bottom: top + 252,
        };
        assert_eq!(
            mini_window_rect_at(left_at(40, 60), work, 1.0, None),
            left_at(40, 60)
        );
        // The same place on a screen that now has another scale.
        let scaled = mini_window_rect_at(left_at(40, 60), work, 1.5, None);
        assert_eq!((scaled.left, scaled.top), (40, 60));
        assert_eq!(scaled.right - scaled.left, 576);
        // Half out of the screen: moved back in.
        let inside = mini_window_rect_at(left_at(1800, 1000), work, 1.0, None);
        assert_eq!((inside.right, inside.bottom), (1920, 1032));
        assert_eq!(
            mini_window_rect_at(left_at(-300, -200), work, 1.0, None),
            left_at(0, 0)
        );
    }

    #[test]
    fn the_miniplayer_opens_with_the_size_it_was_given() {
        let work = |right, bottom| PixelRect {
            left: 0,
            top: 0,
            right,
            bottom,
        };
        let size = |work, scale, width| {
            let rect = mini_window_rect(work, scale, Some(width));
            (rect.right - rect.left, rect.bottom - rect.top)
        };
        let large = work(1920, 1032);
        assert_eq!(size(large, 1.0, 800), (800, 450 + 36));
        assert_eq!(size(large, 1.5, 800), (1200, 675 + 54));
        // Too large for this screen: as tall as it, with the same proportions.
        let (width, height) = size(work(1366, 720), 1.0, 1700);
        assert_eq!(width, 1216);
        assert_eq!(height, 720);
        // A damaged file.
        assert_eq!(size(large, 1.0, 0), (256, 180));
        let (width, height) = size(large, 1.0, u32::MAX);
        assert!(width <= 1920 && height <= 1032);
    }

    proptest::proptest! {
        // Any saved position, even from a damaged file, gives a window inside
        // the screen.
        #[test]
        fn property_the_miniplayer_is_always_on_screen(
            left in proptest::num::i32::ANY, top in proptest::num::i32::ANY,
            right in proptest::num::i32::ANY, bottom in proptest::num::i32::ANY,
            area_left in -5000i32..5000, area_top in -5000i32..5000,
            width in 100i32..8000, height in 100i32..5000, scale in 1.0f32..4.0,
            given in proptest::option::of(proptest::num::u32::ANY),
        ) {
            let last = PixelRect { left, top, right, bottom };
            let work = PixelRect {
                left: area_left,
                top: area_top,
                right: area_left + width,
                bottom: area_top + height,
            };
            let rect = mini_window_rect_at(last, work, scale, given);
            proptest::prop_assert!(rect.left >= work.left && rect.right <= work.right);
            proptest::prop_assert!(rect.top >= work.top && rect.bottom <= work.bottom);
            proptest::prop_assert!(rect.left < rect.right && rect.top < rect.bottom);
        }
    }

    #[test]
    fn a_change_of_mode_takes_three_steps() {
        assert_eq!(Step::Style.next(), Some(Step::Place));
        assert_eq!(Step::Place.next(), Some(Step::Reveal));
        assert_eq!(Step::Reveal.next(), None);
        // Starting in the background takes two.
        assert_eq!(Step::Start.next(), Some(Step::Vanish));
        assert_eq!(Step::Vanish.next(), None);
    }
}
