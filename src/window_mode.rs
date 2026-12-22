//! What the app window is showing: the full app, the miniplayer or nothing
//! (running in the background, with only the notification area icon). Pure
//! logic, without Windows calls, so it can be tested without a window.

use serde::{Deserialize, Serialize};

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

/// Size of the miniplayer's video, in points (16:9).
pub const MINI_VIDEO_SIZE: [f32; 2] = [384.0, 216.0];
/// Height of the miniplayer's title strip, above the video, in points.
pub const MINI_HEADER_HEIGHT: f32 = 36.0;
/// Space between the miniplayer and the edges of the screen's work area (the
/// part not covered by the taskbar), in points.
pub const MINI_SCREEN_MARGIN: f32 = 12.0;

/// Size of the whole miniplayer window, in points.
pub fn mini_window_size() -> [f32; 2] {
    [MINI_VIDEO_SIZE[0], MINI_VIDEO_SIZE[1] + MINI_HEADER_HEIGHT]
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
/// 96 DPI). Kept inside the work area even on very small screens.
pub fn mini_window_rect(work_area: PixelRect, scale: f32) -> PixelRect {
    let [width, height] = mini_window_size();
    let px = |points: f32| (points * scale).round() as i32;
    let area_width = (work_area.right - work_area.left).max(0);
    let area_height = (work_area.bottom - work_area.top).max(0);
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

/// Steps of a change of mode, one per frame. The window is cloaked (invisible
/// to the user but still painted) during the change, so the user never sees it
/// half-way, with the old size or the old title bar.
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
}

impl Step {
    /// The step after this one, `None` when the change is complete.
    pub fn next(self) -> Option<Step> {
        match self {
            Step::Style => Some(Step::Place),
            Step::Place => Some(Step::Reveal),
            Step::Reveal => None,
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
        let rect = mini_window_rect(work, 1.5);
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
        let rect = mini_window_rect(work, 1.0);
        assert!(rect.left >= work.left && rect.top >= work.top);
        assert!(rect.right <= work.right && rect.bottom <= work.bottom);
    }

    #[test]
    fn a_change_of_mode_takes_three_steps() {
        assert_eq!(Step::Style.next(), Some(Step::Place));
        assert_eq!(Step::Place.next(), Some(Step::Reveal));
        assert_eq!(Step::Reveal.next(), None);
    }
}
