//! Layout tests: the whole interface is drawn without a window, at many window
//! sizes, display scales and numbers of cameras, and every component's
//! rectangle (recorded by the `probe!` calls) is checked: nothing overlaps
//! anything else, everything stays inside its own area, and the sidebar and
//! the content never share space.
//!
//! These guard the bug class the redesign removed (controls drawn over each
//! other or over the video) without needing a screen.

use egui::{pos2, vec2, Rect, Vec2};
use tokio::sync::{mpsc, watch};

use super::*;
use crate::store::{CameraAuth, ScanSettings, StoreData, StoredCamera};
use crate::window_mode::{mini_window_size, MINI_MIN_WIDTH, MINI_WIDTH};

/// Slack for float noise when comparing rectangles.
const EPS: f32 = 0.51;

/// Window sizes, in points: the smallest the app allows and common ones.
const WINDOW_SIZES: [(f32, f32); 4] = [
    (720.0, 480.0),
    (1024.0, 600.0),
    (1280.0, 760.0),
    (1920.0, 1080.0),
];
/// Display scales: 100%, 150%, 200%.
const SCALES: [f32; 3] = [1.0, 1.5, 2.0];
/// Numbers of cameras: none, one, an incomplete grid, a prime, a full wall.
const CAMERA_COUNTS: [usize; 5] = [0, 1, 5, 13, 64];

fn stored_camera(index: usize, name_length: usize) -> StoredCamera {
    StoredCamera {
        id: format!("camera-{index}"),
        name: Some(format!("{} {index}", "Camera".repeat(name_length.max(1)))),
        // 192.0.2.0/24 is reserved for documentation (RFC 5737) and never
        // routed: even if a stream were opened by mistake it could not reach a
        // real device. These tests do not open any (see `app_with_cameras`).
        host: format!("192.0.2.{}", 1 + index % 250),
        port: 554,
        main_path: format!("/stream{index}"),
        sub_path: Some(format!("/sub{index}")),
        auth: CameraAuth::Shared,
    }
}

/// An app with `count` cameras laid out, WITHOUT opening any stream: the app
/// is built with an empty library (so `new` has nothing to connect to) and the
/// cameras are set afterwards, directly, bypassing `rebuild_cameras`. These
/// tests are about layout; they must never touch the network.
fn app_with_cameras(count: usize, name_length: usize) -> SimpleRtspViewerApp {
    let handle = StreamManagerHandle::new();
    let library = CameraLibrary {
        path: std::env::temp_dir().join("layout_tests_nao_usado.json"),
        data: StoreData {
            cameras: Vec::new(),
            scan: ScanSettings::default(),
            ..StoreData::default()
        },
        shared: Some(crate::credentials::Credentials {
            username: "user".to_owned(),
            password: "password".to_owned(),
        }),
        own: HashMap::new(),
    };
    let mut app = SimpleRtspViewerApp::new(library, handle, Mode::Full);
    app.startup = StartupOption {
        is_on: || true,
        set: |_| Ok(()),
    };
    app.audio.open = || Ok(AudioOutput::detached(48_000));

    app.library.data.cameras = (0..count).map(|i| stored_camera(i, name_length)).collect();
    app.cameras = app.library.cameras();
    for camera in &app.cameras {
        app.statuses
            .insert(camera.id.clone(), ConnectionStatus::Reconnecting);
    }
    assert!(app.streams.is_empty(), "layout tests must not open streams");
    app
}

/// Gives camera `id` a stream entry that reports audio, so the sound controls
/// show. The returned senders must stay alive while the app is drawn.
fn give_audio(
    app: &mut SimpleRtspViewerApp,
    id: &str,
) -> (watch::Sender<bool>, mpsc::Sender<CameraFrame>) {
    let (has_audio_tx, has_audio_rx) = watch::channel(true);
    let (frame_tx, frame_rx) = mpsc::channel(1);
    let (_status_tx, status_rx) = watch::channel(ConnectionStatus::Connected);
    let (_failure_tx, failure_rx) = watch::channel(None);
    let (display_tx, _display_rx) = watch::channel(None);
    let (audio_tx, _audio_rx) = watch::channel(None);
    app.streams.insert(
        id.to_owned(),
        ActiveStream {
            url: "rtsp://127.0.0.1:1/x".to_owned(),
            frames: frame_rx,
            status: status_rx,
            failure: failure_rx,
            display_size: display_tx,
            audio: audio_tx,
            has_audio: has_audio_rx,
            pictures: PictureRequests::default(),
        },
    );
    (has_audio_tx, frame_tx)
}

/// Draws a few frames at `window` size and `ppp` scale and returns the
/// rectangles recorded in the last one.
fn draw(
    app: &mut SimpleRtspViewerApp,
    ctx: &egui::Context,
    window: Vec2,
    ppp: f32,
) -> Vec<(String, Rect)> {
    ctx.set_pixels_per_point(ppp);
    let mut recorded = Vec::new();
    // Several frames: egui settles sizes (scroll areas, panels) over a couple of
    // passes, and the last one is what the user keeps seeing.
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), window)),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.ui(ctx);
        });
        recorded = app.probe.take();
    }
    recorded
}

/// A context with the app's theme and fonts applied, as at startup.
fn themed_context(app: &mut SimpleRtspViewerApp, dark: bool) -> egui::Context {
    let ctx = egui::Context::default();
    app.look.icons = theme::install_fonts(&ctx);
    app.apply_theme(&ctx, dark);
    ctx
}

fn named<'a>(rects: &'a [(String, Rect)], name: &str) -> Option<&'a Rect> {
    rects.iter().find(|(n, _)| n == name).map(|(_, r)| r)
}

fn overlap(a: Rect, b: Rect) -> f32 {
    let i = a.intersect(b);
    if i.width() > 0.0 && i.height() > 0.0 {
        i.area()
    } else {
        0.0
    }
}

/// `inner` lies inside `outer` (with float slack) on the x axis.
fn within_x(inner: Rect, outer: Rect) -> bool {
    inner.min.x >= outer.min.x - EPS && inner.max.x <= outer.max.x + EPS
}

fn within(inner: Rect, outer: Rect) -> bool {
    within_x(inner, outer) && inner.min.y >= outer.min.y - EPS && inner.max.y <= outer.max.y + EPS
}

/// Every check on one frame. `context` describes the scenario for the message.
fn check_layout(
    context: &str,
    window: Vec2,
    rects: &[(String, Rect)],
    expected_sidebar_width: f32,
    camera_count: usize,
) {
    let fail = |message: String| panic!("{context}: {message}");
    let screen = Rect::from_min_size(pos2(0.0, 0.0), window);

    // --- Sidebar: exactly the designed width, at the left edge, full height.
    let sidebar = *named(rects, "container:sidebar")
        .unwrap_or_else(|| fail("the sidebar was not drawn".to_owned()));
    if (sidebar.width() - expected_sidebar_width).abs() > EPS {
        fail(format!(
            "sidebar is {} wide, expected {expected_sidebar_width}",
            sidebar.width()
        ));
    }
    if sidebar.min.x.abs() > EPS
        || sidebar.min.y.abs() > EPS
        || (sidebar.max.y - window.y).abs() > 1.0
    {
        fail(format!(
            "sidebar is not flush with the window edges: {sidebar:?}"
        ));
    }

    // --- Content: right of the sidebar, inside the window.
    let content = *named(rects, "container:content")
        .unwrap_or_else(|| fail("the content area was not drawn".to_owned()));
    if content.min.x < sidebar.max.x - EPS {
        fail(format!(
            "content {content:?} overlaps the sidebar {sidebar:?}"
        ));
    }
    if !within(content, screen) {
        fail(format!("content {content:?} leaves the window {screen:?}"));
    }
    if content.width() <= 0.0 || content.height() <= 0.0 {
        fail(format!("content area is empty: {content:?}"));
    }
    if let Some(notice) = named(rects, "notice") {
        if notice.min.x < sidebar.max.x - EPS || notice.max.x > window.x + EPS {
            fail(format!(
                "notice bar {notice:?} is not inside the content column"
            ));
        }
        if content.min.y < notice.max.y - EPS {
            fail(format!(
                "content {content:?} starts above the notice bar {notice:?}"
            ));
        }
    }

    // --- Sidebar components: horizontally inside it, never over each other.
    let leaves: Vec<&(String, Rect)> = rects
        .iter()
        .filter(|(name, _)| name.starts_with("sidebar:"))
        .collect();
    for (name, rect) in &leaves {
        if !within_x(*rect, sidebar) {
            fail(format!(
                "{name} {rect:?} sticks out of the sidebar {sidebar:?}"
            ));
        }
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            fail(format!("{name} has no size: {rect:?}"));
        }
    }
    for (i, (name_a, a)) in leaves.iter().enumerate() {
        for (name_b, b) in &leaves[i + 1..] {
            if overlap(*a, *b) > 0.5 {
                fail(format!("{name_a} {a:?} overlaps {name_b} {b:?}"));
            }
        }
    }
    if let Some(card) = named(rects, "container:sidebar:viewing-card") {
        for (name, rect) in leaves
            .iter()
            .filter(|(n, _)| n.starts_with("sidebar:viewing:"))
        {
            if !within(*rect, *card) {
                fail(format!("{name} {rect:?} is outside its card {card:?}"));
            }
        }
    }
    let camera_rows = leaves
        .iter()
        .filter(|(name, _)| name.starts_with("sidebar:camera:"))
        .count();
    if camera_rows != camera_count {
        fail(format!(
            "{camera_rows} camera rows in the sidebar, expected {camera_count}"
        ));
    }

    // --- Tiles: inside the content, disjoint; overlays inside their tile.
    let tiles: Vec<&(String, Rect)> = rects
        .iter()
        .filter(|(name, _)| name.starts_with("tile:") && name.matches(':').count() == 1)
        .collect();
    // One tile per camera in the grid, a single one when a camera is enlarged.
    let expected_tiles = if named(rects, "tile:enlarged").is_some() {
        1
    } else {
        camera_count
    };
    if tiles.len() != expected_tiles {
        fail(format!(
            "{} tiles drawn, expected {expected_tiles}",
            tiles.len()
        ));
    }
    for (name, rect) in &tiles {
        if !within(*rect, content) {
            fail(format!(
                "{name} {rect:?} leaves the content area {content:?}"
            ));
        }
    }
    for (i, (name_a, a)) in tiles.iter().enumerate() {
        for (name_b, b) in &tiles[i + 1..] {
            if overlap(*a, *b) > 0.01 {
                fail(format!("{name_a} {a:?} overlaps {name_b} {b:?}"));
            }
        }
    }
    for (name, tile) in &tiles {
        let overlays: Vec<&(String, Rect)> = rects
            .iter()
            .filter(|(overlay, _)| overlay.starts_with(&format!("{name}:")))
            .collect();
        for (overlay, rect) in &overlays {
            if !within(*rect, *tile) {
                fail(format!(
                    "{overlay} {rect:?} sticks out of its tile {tile:?}"
                ));
            }
        }
        for (i, (name_a, a)) in overlays.iter().enumerate() {
            for (name_b, b) in &overlays[i + 1..] {
                if overlap(*a, *b) > 0.5 {
                    fail(format!("{name_a} {a:?} overlaps {name_b} {b:?}"));
                }
            }
        }
    }

    // --- Toast: inside the window and the content column, clear of the sidebar.
    if let Some(toast) = named(rects, "toast") {
        if !within(*toast, screen) {
            fail(format!("toast {toast:?} leaves the window"));
        }
        if toast.min.x < sidebar.max.x - EPS {
            fail(format!("toast {toast:?} covers the sidebar {sidebar:?}"));
        }
    }
}

/// Runs `check_layout` over every window size and scale for one scenario.
fn check_everywhere(
    name: &str,
    camera_count: usize,
    name_length: usize,
    collapsed: bool,
    scenario: impl Fn(&mut SimpleRtspViewerApp),
) {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();

    for dark in [true, false] {
        for &(width, height) in &WINDOW_SIZES {
            for &ppp in &SCALES {
                let mut app = app_with_cameras(camera_count, name_length);
                app.sidebar_collapsed = collapsed;
                let ctx = themed_context(&mut app, dark);
                scenario(&mut app);
                let rects = draw(&mut app, &ctx, vec2(width, height), ppp);
                let expected = if collapsed {
                    sidebar::COLLAPSED_WIDTH
                } else {
                    sidebar::EXPANDED_WIDTH
                };
                check_layout(
                    &format!(
                        "{name}, {camera_count} cameras, {width}x{height} at {ppp}x, {}",
                        if dark { "dark" } else { "light" }
                    ),
                    vec2(width, height),
                    &rects,
                    expected,
                    camera_count,
                );
            }
        }
    }
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

#[test]
fn grid_layout_has_no_overlaps_at_any_size() {
    for count in CAMERA_COUNTS {
        check_everywhere("grid", count, 1, false, |_| {});
    }
}

#[test]
fn collapsed_sidebar_layout_has_no_overlaps_at_any_size() {
    for count in CAMERA_COUNTS {
        check_everywhere("collapsed grid", count, 1, true, |_| {});
    }
}

#[test]
fn enlarged_camera_layout_has_no_overlaps_at_any_size() {
    for collapsed in [false, true] {
        check_everywhere("enlarged", 5, 1, collapsed, |app| {
            app.enlarged = Some("camera-0".to_owned());
            app.enlarged_since = Some(Instant::now());
        });
    }
}

#[test]
fn enlarged_camera_with_every_control_shown_has_no_overlaps() {
    // High resolution on, sound controls shown (the stream reports audio), and
    // a camera that is also marked disconnected so its status pill competes
    // with the name label for room.
    for collapsed in [false, true] {
        let senders = std::cell::RefCell::new(Vec::new());
        check_everywhere("enlarged with sound", 3, 1, collapsed, |app| {
            app.enlarged = Some("camera-1".to_owned());
            app.enlarged_since = Some(Instant::now());
            app.high_resolution = true;
            senders.borrow_mut().push(give_audio(app, "camera-1"));
            app.statuses
                .insert("camera-1".to_owned(), ConnectionStatus::Disconnected);
        });
    }
}

#[test]
fn every_failure_reason_fits_in_the_tiles() {
    use StreamFailure::*;
    for failure in [
        Login,
        Unreachable,
        PathNotFound,
        UnsupportedVideo,
        Interrupted,
    ] {
        let senders = std::cell::RefCell::new(Vec::new());
        check_everywhere("failure reason", 13, 3, false, |app| {
            for index in 0..13 {
                let id = format!("camera-{index}");
                senders.borrow_mut().push(give_audio(app, &id));
                let (_failure_tx, failure_rx) = watch::channel(Some(failure));
                let stream = app.streams.get_mut(&id).expect("stream just added");
                stream.failure = failure_rx;
                let (_status_tx, status_rx) = watch::channel(ConnectionStatus::Reconnecting);
                stream.status = status_rx;
            }
        });
    }
}

#[test]
fn very_long_names_errors_and_toasts_do_not_break_the_layout() {
    // A 150-character camera name, a long error in the notice bar and a long
    // toast, all at once, in the smallest window too.
    check_everywhere("long texts", 5, 25, false, |app| {
        app.enlarged = Some("camera-2".to_owned());
        app.enlarged_since = Some(Instant::now());
        app.show_notice(NoticeKind::Error, "The login was not saved: ".repeat(14));
        app.show_notice(
            NoticeKind::Success,
            "Imported many cameras at once. ".repeat(8),
        );
    });
    check_everywhere("long texts, grid", 13, 25, false, |app| {
        app.show_notice(NoticeKind::Error, "Gerenciador de Credenciais: ".repeat(12));
        app.show_notice(NoticeKind::Success, "Done. ".repeat(40));
    });
}

#[test]
fn missing_login_bar_does_not_overlap_the_content() {
    check_everywhere("missing login", 5, 1, false, |app| {
        app.library.shared = None;
    });
}

#[test]
fn dialogs_do_not_change_the_layout_behind_them() {
    // With a dialog open the sidebar and the grid are drawn the same (inert),
    // so the layout checks still hold.
    check_everywhere("dialog open", 5, 1, false, |app| {
        app.dialog = Some(Dialog::ConfirmRemove {
            id: "camera-0".to_owned(),
            label: "Camera 0".to_owned(),
        });
    });
}

#[test]
fn the_grid_fills_the_content_area_with_the_best_fit() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();

    // 5 cameras: the grid follows `best_grid` for the content area, the tiles
    // have equal sizes and the incomplete last row is centered.
    let mut app = app_with_cameras(5, 1);
    let ctx = themed_context(&mut app, true);
    let rects = draw(&mut app, &ctx, vec2(1600.0, 900.0), 1.0);
    let tile = |i: usize| *named(&rects, &format!("tile:{i}")).expect("tile drawn");
    let content = *named(&rects, "container:content").unwrap();

    let (columns, rows) = grid::best_grid(5, content.width(), content.height(), GAP);
    assert!(columns * rows >= 5);
    // Reading order: the first row has `columns` tiles at the same height.
    for i in 1..columns.min(5) {
        assert!(
            (tile(i).min.y - tile(0).min.y).abs() < EPS,
            "tile {i} is not in the first row"
        );
        assert!(tile(i - 1).max.x <= tile(i).min.x + EPS);
    }
    // The next row starts below the first one.
    if rows > 1 {
        assert!(tile(columns).min.y >= tile(0).max.y);
    }
    // Equal sizes (to the pixel).
    assert!((tile(0).width() - tile(4).width()).abs() <= 1.0);
    assert!((tile(0).height() - tile(4).height()).abs() <= 1.0);
    // The last row is centered under the first one.
    let last_row_first = columns * (rows - 1);
    let in_last_row = 5 - last_row_first;
    let first_row_center = (tile(0).min.x + tile(columns.min(5) - 1).max.x) / 2.0;
    let last_row_center = (tile(last_row_first).min.x + tile(4).max.x) / 2.0;
    assert!(
        (first_row_center - last_row_center).abs() <= 1.0,
        "{in_last_row} tiles in the last row are not centered: {first_row_center} vs {last_row_center}"
    );

    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

#[test]
fn collapsing_the_sidebar_gives_its_space_to_the_video() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();

    let mut app = app_with_cameras(4, 1);
    let ctx = themed_context(&mut app, true);
    let expanded = draw(&mut app, &ctx, vec2(1280.0, 760.0), 1.0);
    app.sidebar_collapsed = true;
    let collapsed = draw(&mut app, &ctx, vec2(1280.0, 760.0), 1.0);

    let expanded_content = *named(&expanded, "container:content").unwrap();
    let collapsed_content = *named(&collapsed, "container:content").unwrap();
    let gained = sidebar::EXPANDED_WIDTH - sidebar::COLLAPSED_WIDTH;
    assert!(
        (collapsed_content.width() - expanded_content.width() - gained).abs() <= 1.0,
        "{} -> {}",
        expanded_content.width(),
        collapsed_content.width()
    );

    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// The checker itself: deliberate overlaps must be caught.
// ---------------------------------------------------------------------------

/// A valid frame by hand: the sidebar, the content with two tiles side by
/// side, and one overlay in each tile.
fn valid_frame() -> Vec<(String, Rect)> {
    let r = |x: f32, y: f32, w: f32, h: f32| Rect::from_min_size(pos2(x, y), vec2(w, h));
    vec![
        ("container:sidebar".to_owned(), r(0.0, 0.0, 296.0, 600.0)),
        ("sidebar:add".to_owned(), r(12.0, 60.0, 272.0, 36.0)),
        ("sidebar:Import".to_owned(), r(12.0, 100.0, 272.0, 36.0)),
        (
            "sidebar:camera:camera-0".to_owned(),
            r(12.0, 200.0, 272.0, 56.0),
        ),
        (
            "sidebar:camera:camera-1".to_owned(),
            r(12.0, 260.0, 272.0, 56.0),
        ),
        ("container:content".to_owned(), r(296.0, 0.0, 704.0, 600.0)),
        ("tile:0".to_owned(), r(304.0, 8.0, 340.0, 584.0)),
        ("tile:0:status".to_owned(), r(374.0, 280.0, 200.0, 32.0)),
        ("tile:0:name".to_owned(), r(312.0, 560.0, 120.0, 24.0)),
        ("tile:1".to_owned(), r(652.0, 8.0, 340.0, 584.0)),
    ]
}

fn check_valid(rects: &[(String, Rect)], camera_count: usize) {
    check_layout(
        "hand-made frame",
        vec2(1000.0, 600.0),
        rects,
        296.0,
        camera_count,
    );
}

#[test]
fn the_checker_accepts_a_valid_frame() {
    check_valid(&valid_frame(), 2);
}

#[test]
#[should_panic(expected = "overlaps")]
fn the_checker_catches_overlapping_sidebar_components() {
    let mut frame = valid_frame();
    // The second camera row slides up over the first one.
    frame[4].1 = frame[4].1.translate(vec2(0.0, -30.0));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "overlaps")]
fn the_checker_catches_overlapping_tiles() {
    let mut frame = valid_frame();
    frame[9].1 = frame[9].1.translate(vec2(-40.0, 0.0));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "overlaps")]
fn the_checker_catches_a_name_label_over_the_status_pill() {
    let mut frame = valid_frame();
    frame[8].1 = frame[8].1.translate(vec2(100.0, -260.0));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "overlaps the sidebar")]
fn the_checker_catches_content_under_the_sidebar() {
    let mut frame = valid_frame();
    frame[5].1 = Rect::from_min_size(pos2(250.0, 0.0), vec2(750.0, 600.0));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "sticks out of the sidebar")]
fn the_checker_catches_a_component_wider_than_the_sidebar() {
    let mut frame = valid_frame();
    frame[1].1 = Rect::from_min_size(pos2(12.0, 60.0), vec2(400.0, 36.0));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "covers the sidebar")]
fn the_checker_catches_a_toast_over_the_sidebar() {
    let mut frame = valid_frame();
    frame.push((
        "toast".to_owned(),
        Rect::from_min_size(pos2(100.0, 540.0), vec2(400.0, 40.0)),
    ));
    check_valid(&frame, 2);
}

#[test]
#[should_panic(expected = "expected 3")]
fn the_checker_catches_missing_tiles_and_rows() {
    check_valid(&valid_frame(), 3);
}

/// The miniplayer, at its smallest and usual sizes and larger, at every scale
/// and theme: the name and the buttons never overlap, and everything stays in
/// the window.
#[test]
fn miniplayer_layout_has_no_overlaps() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();
    let sizes = [MINI_MIN_WIDTH, MINI_WIDTH, 640.0].map(|width| mini_window_size(width).into());
    for count in [0, 1, 13] {
        for name_length in [1, 20] {
            for dark in [false, true] {
                for &ppp in &SCALES {
                    for window in sizes {
                        let mut app = app_with_cameras(count, name_length);
                        app.window.mode = Mode::Mini;
                        let ctx = themed_context(&mut app, dark);
                        let rects = draw(&mut app, &ctx, window, ppp);
                        let context = format!(
                            "miniplayer {count} cameras, name x{name_length}, dark {dark}, \
                             {ppp}x, {window:?}"
                        );
                        let screen = Rect::from_min_size(pos2(0.0, 0.0), window);
                        let get = |name: &str| {
                            *named(&rects, name)
                                .unwrap_or_else(|| panic!("{context}: {name} was not drawn"))
                        };
                        let header = get("mini:header");
                        let open = get("mini:open");
                        let close = get("mini:close");
                        let name = get("mini:name");
                        for (label, rect) in [("open", open), ("close", close), ("name", name)] {
                            assert!(within(rect, header), "{context}: {label} leaves the strip");
                        }
                        assert!(overlap(open, close) == 0.0, "{context}: buttons overlap");
                        assert!(overlap(name, open) == 0.0, "{context}: name under a button");
                        assert!(within(header, screen), "{context}: strip leaves the window");
                        match named(&rects, "mini:video") {
                            Some(video) => {
                                assert!(count > 0, "{context}: video without cameras");
                                assert!(within(*video, screen), "{context}: video leaves");
                                assert!(
                                    overlap(*video, header) == 0.0,
                                    "{context}: video under strip"
                                );
                            }
                            None => assert_eq!(count, 0, "{context}: video not drawn"),
                        }
                        // Nothing of the full app is drawn.
                        assert!(named(&rects, "container:sidebar").is_none(), "{context}");
                    }
                }
            }
        }
    }
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// The "More" menu opens inside the window from both forms of the sidebar, and
/// closes after a choice.
#[test]
fn the_more_menu_opens_inside_the_window() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();
    for collapsed in [false, true] {
        for (width, height) in WINDOW_SIZES {
            let context = format!("collapsed {collapsed}, {width}x{height}");
            let window = vec2(width, height);
            let mut app = app_with_cameras(3, 1);
            app.sidebar_collapsed = collapsed;
            let ctx = themed_context(&mut app, true);
            let rects = draw(&mut app, &ctx, window, 1.0);
            let more = *named(&rects, "sidebar:More").expect("the More item");
            assert!(named(&rects, "sidebar:more:start").is_none(), "{context}");

            let click = |app: &mut SimpleRtspViewerApp, pos| {
                for pressed in [true, false] {
                    let button = egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    };
                    let input = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), window)),
                        events: vec![egui::Event::PointerMoved(pos), button],
                        ..Default::default()
                    };
                    let _ = ctx.run(input, |ctx| {
                        app.ui(ctx);
                    });
                }
                draw(app, &ctx, window, 1.0)
            };
            let open = click(&mut app, more.center());
            let screen = Rect::from_min_size(pos2(0.0, 0.0), window);
            let items: Vec<_> = open
                .iter()
                .filter(|(name, _)| name.starts_with("sidebar:more:"))
                .collect();
            assert!(!items.is_empty(), "{context}: the menu did not open");
            for (name, rect) in &items {
                assert!(within(*rect, screen), "{context}: {name} leaves the window");
            }
            // The option of these tests is on: a click turns it off.
            let start = *named(&open, "sidebar:more:start").expect("the option");
            let closed = click(&mut app, start.center());
            assert!(app.toast.is_some(), "{context}: the click did nothing");
            assert!(named(&closed, "sidebar:more:start").is_none(), "{context}");
        }
    }
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// Near the border of the miniplayer the pointer shows that a drag resizes it,
/// and the drag does not move it; anywhere else it does. A click on a button
/// still works in the part of it that is a corner of the window.
#[test]
fn dragging_the_border_of_the_miniplayer_resizes_it() {
    use egui::CursorIcon;
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();
    for width in [MINI_MIN_WIDTH, MINI_WIDTH, 900.0] {
        let window: Vec2 = mini_window_size(width).into();
        let screen = Rect::from_min_size(pos2(0.0, 0.0), window);
        let (right, bottom) = (window.x - 3.0, window.y - 3.0);
        for (pos, cursor) in [
            (pos2(3.0, 3.0), Some(CursorIcon::ResizeNwSe)),
            (pos2(right, 3.0), Some(CursorIcon::ResizeNeSw)),
            (pos2(3.0, bottom), Some(CursorIcon::ResizeNeSw)),
            (pos2(right, bottom), Some(CursorIcon::ResizeNwSe)),
            (pos2(3.0, 100.0), Some(CursorIcon::ResizeHorizontal)),
            (pos2(100.0, bottom), Some(CursorIcon::ResizeVertical)),
            // The title and the video.
            (pos2(100.0, 18.0), None),
            (screen.center(), None),
        ] {
            let context = format!("{window:?}, {pos:?}");
            let mut app = app_with_cameras(2, 1);
            app.window.mode = Mode::Mini;
            let ctx = themed_context(&mut app, true);
            // One frame; returns its pointer and whether it moves the window.
            let frame = |app: &mut SimpleRtspViewerApp, events: Vec<egui::Event>| {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                let output = ctx.run(input, |ctx| {
                    app.ui(ctx);
                });
                let moves = output.viewport_output[&egui::ViewportId::ROOT]
                    .commands
                    .contains(&egui::ViewportCommand::StartDrag);
                (output.platform_output.cursor_icon, moves)
            };
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&mut app, vec![]);
            frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
            let (shown, _) = frame(&mut app, vec![]);
            assert_eq!(shown, cursor.unwrap_or_default(), "{context}");

            frame(&mut app, vec![button(pos, true)]);
            let away = pos + vec2(30.0, 30.0);
            let (_, moves) = frame(&mut app, vec![egui::Event::PointerMoved(away)]);
            assert_eq!(moves, cursor.is_none(), "{context}");
            frame(&mut app, vec![button(away, false)]);
            assert!(app.window.pending.is_empty(), "{context}: a drag clicked");

            if pos == pos2(right, 3.0) {
                frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
                frame(&mut app, vec![button(pos, true)]);
                frame(&mut app, vec![button(pos, false)]);
                assert_eq!(app.window.pending.pop_front(), Some(Request::Hide));
            }
        }
    }
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// A window that shrinks can leave the pointer out of it, and then egui is not
/// told that the button was released: the drag ends all the same, and the next
/// one is a new drag.
#[test]
fn a_release_out_of_the_miniplayer_ends_the_drag() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();
    let window: Vec2 = mini_window_size(MINI_WIDTH).into();
    let mut app = app_with_cameras(1, 1);
    app.window.mode = Mode::Mini;
    let ctx = themed_context(&mut app, true);
    // One frame; returns whether the window is being dragged by the border, and
    // whether it moves.
    let frame = |app: &mut SimpleRtspViewerApp, events: Vec<egui::Event>, lost: bool| {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), window)),
            events,
            ..Default::default()
        };
        if lost {
            miniplayer::release_button(&ctx, &mut input);
        }
        let output = ctx.run(input, |ctx| {
            app.ui(ctx);
        });
        let moves = output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::StartDrag);
        (ctx.dragged_id().is_some(), moves)
    };
    let press = |pos| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    let corner = (window - vec2(3.0, 3.0)).to_pos2();
    let moved = egui::Event::PointerMoved;
    frame(&mut app, vec![], false);
    frame(&mut app, vec![moved(corner), press(corner)], false);
    let dragged = frame(&mut app, vec![moved(corner - vec2(30.0, 0.0))], false);
    assert_eq!(dragged, (true, false));
    // The pointer leaves, and nothing says that the button was released.
    let gone = frame(&mut app, vec![egui::Event::PointerGone], false);
    assert_eq!(gone, (true, false));
    assert_eq!(frame(&mut app, vec![], true), (false, false));

    let video = pos2(200.0, 120.0);
    frame(&mut app, vec![moved(video), press(video)], false);
    let next = frame(&mut app, vec![moved(video + vec2(30.0, 0.0))], false);
    assert_eq!(next, (true, true), "the next drag did not move the window");
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// The miniplayer's context menu opens from the video and from the strip, and
/// its last items stay inside the small window, whatever the number of cameras.
#[test]
fn the_miniplayer_menu_opens_and_closes_the_app() {
    for width in [MINI_MIN_WIDTH, MINI_WIDTH] {
        check_miniplayer_menu(mini_window_size(width).into());
    }
}

fn check_miniplayer_menu(window: Vec2) {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();
    let screen = Rect::from_min_size(pos2(0.0, 0.0), window);
    let on_video = pos2(20.0, 60.0);
    let on_strip = pos2(60.0, 10.0);
    for (count, target) in [(0, on_video), (0, on_strip), (3, on_strip), (64, on_video)] {
        for (item, request) in [
            ("mini:menu:open", Request::ShowFull),
            ("mini:menu:quit", Request::Quit),
        ] {
            let context = format!("{window:?}, {count} cameras, {item}");
            let mut app = app_with_cameras(count, 1);
            app.window.mode = Mode::Mini;
            let ctx = themed_context(&mut app, true);
            let frame = |app: &mut SimpleRtspViewerApp, events: Vec<egui::Event>| {
                app.probe.take();
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    app.ui(ctx);
                });
            };
            let click = |pos, button| {
                [true, false].map(|pressed| egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                })
            };
            let click_at = |app: &mut SimpleRtspViewerApp, pos, button| {
                frame(app, vec![egui::Event::PointerMoved(pos)]);
                for event in click(pos, button) {
                    frame(app, vec![event]);
                }
                for _ in 0..3 {
                    frame(app, vec![]);
                }
            };
            click_at(&mut app, target, egui::PointerButton::Secondary);
            let rects = app.probe.take();
            let rect =
                *named(&rects, item).unwrap_or_else(|| panic!("{context}: the menu did not open"));
            assert!(
                within(rect, screen),
                "{context}: {rect:?} leaves the window"
            );
            click_at(&mut app, rect.center(), egui::PointerButton::Primary);
            assert_eq!(app.window.pending.pop_front(), Some(request), "{context}");
        }
    }
    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// Manual benchmark: the cost of one frame of the interface (building it and
/// tessellating it into triangles), with 5 and 64 cameras, in the grid and
/// enlarged. Run with:
/// `cargo test --release ui_frame_benchmark -- --ignored --nocapture`
#[test]
#[ignore = "manual benchmark"]
fn ui_frame_benchmark() {
    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let _guard = runtime.enter();

    println!(
        "\n  {:<34} {:>10}",
        "scenario (1920x1080, 150%)", "ms / frame"
    );
    for (title, count, enlarged) in [
        ("grid, 5 cameras", 5, false),
        ("grid, 64 cameras", 64, false),
        ("one camera enlarged (of 5)", 5, true),
    ] {
        let mut app = app_with_cameras(count, 1);
        let ctx = themed_context(&mut app, true);
        if enlarged {
            app.enlarged = Some("camera-0".to_owned());
        }
        ctx.set_pixels_per_point(1.5);

        let frame = |app: &mut SimpleRtspViewerApp| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1920.0, 1080.0))),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                app.ui(ctx);
            });
            let _ = ctx.tessellate(output.shapes, 1.5);
            app.probe.take();
        };
        for _ in 0..20 {
            frame(&mut app);
        }
        let runs = 200;
        let started = Instant::now();
        for _ in 0..runs {
            frame(&mut app);
        }
        let millis = started.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
        println!("  {title:<34} {millis:>10.2}");
    }

    drop(_guard);
    runtime.shutdown_timeout(Duration::from_secs(1));
}
