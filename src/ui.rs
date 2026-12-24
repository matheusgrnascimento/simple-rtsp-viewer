//! SimpleRtspViewerApp: eframe/egui integration.
//!
//! This module implements the `Viewing_Grid`: it builds the cameras from the
//! app's library (`store`), drains without blocking the events produced by the
//! `StreamTask`s of the `Stream_Manager`, draws the command bar and the grid of
//! `Camera_Tile`s, and handles drag-and-drop reordering and the camera
//! management dialogs, saving the library when it changes.
//!
//! No network I/O, decoding or file write happens directly on the UI thread:
//! communication with the `Stream_Manager` goes through channels
//! (`tokio::sync::mpsc`) and the library is written by a thread of its own
//! (`store::LibraryWriter`). The exceptions are the Windows credential vault,
//! written right when the user saves a login, the "Import" and "Export" file
//! pickers and the registry value of "Start with Windows".

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::audio::{self, AudioOutput, AudioSink};
use crate::credentials;
use crate::dialogs::{CameraForm, Dialog, DialogAction, DialogEnv, LoginForm, ScanDialog};
use crate::grid;
use crate::import;
use crate::keys;
use crate::miniplayer::{self, BorderDrag, HeaderAction, MenuAction};
use crate::model::{Camera, CameraFrame, Connection, ConnectionStatus, DisplaySize, StreamFailure};
use crate::pixel::{self, border_rect, hairline_stroke, snap_pos, snap_rect};
use crate::probe::Probe;
use crate::resize::Resize;
use crate::shell::{self, Placement, Shell, Window};
use crate::sidebar::{self, AudioControls, CameraEntry, SidebarAction, SidebarInput, Viewing};
use crate::startup;
use crate::store::{self, CameraLibrary, LibraryWriter, Preferences};
use crate::streaming::{PictureRequests, StreamChannels, StreamManagerHandle};
use crate::theme;
use crate::widgets;
use crate::window_mode::{self, Mode, PixelRect, Request, SavedWindow, Step};
use crate::zoom::{self, Zoom};

/// How long a toast (the short confirmation popup) stays on screen, counting
/// its fade in and fade out. Error messages are not toasts: they stay in the
/// notice bar until closed.
const TOAST_DURATION: Duration = Duration::from_millis(2800);
const TOAST_FADE_IN: Duration = Duration::from_millis(150);
const TOAST_FADE_OUT: Duration = Duration::from_millis(350);

/// Pause before opening the sound output again after its device went away or
/// the default one changed: Windows takes a moment to settle on the new one.
const AUDIO_REOPEN_DELAY: Duration = Duration::from_millis(500);
/// Pause before trying again after the sound output failed to open.
const AUDIO_RETRY_DELAY: Duration = Duration::from_secs(3);
/// Start of the error shown when there is no sound output.
const AUDIO_UNAVAILABLE: &str = "The camera sound is unavailable";

/// How often the choices the app remembers (volume, sidebar, window) are
/// compared with the saved ones. They are written only when they changed, so a
/// drag of the volume or of the window does not write on every frame.
const PREFERENCES_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum width of a toast; longer messages wrap.
const TOAST_MAX_WIDTH: f32 = 420.0;

/// Opacity (0 to 1) of a toast `elapsed` after it appeared, or `None` once its
/// duration is over: it fades in, stays solid, then fades out.
fn toast_opacity(elapsed: Duration) -> Option<f32> {
    if elapsed >= TOAST_DURATION {
        return None;
    }
    let fade_in = (elapsed.as_secs_f32() / TOAST_FADE_IN.as_secs_f32()).min(1.0);
    let remaining = TOAST_DURATION - elapsed;
    let fade_out = (remaining.as_secs_f32() / TOAST_FADE_OUT.as_secs_f32()).min(1.0);
    Some(fade_in.min(fade_out))
}

/// Space between the camera tiles and around the grid, as between Windows 11
/// cards.
const GAP: f32 = 8.0;

/// Corner radius of the camera tiles (the same as Windows 11 cards).
const TILE_ROUNDING: f32 = 8.0;

/// How long the "double-click or Esc to go back" hint shows after enlarging a
/// camera; it fades out during the last half second.
const ENLARGED_HINT_DURATION: Duration = Duration::from_secs(3);
const ENLARGED_HINT_FADE: Duration = Duration::from_millis(500);

/// Capacity of each camera's frame channel (`CameraFrame`). A single frame:
/// only the latest one matters to the UI, which drains the channel on every
/// render frame. While the previous frame has not been consumed, the
/// `StreamTask` drops new ones even before converting them to RGBA, without
/// spending CPU on frames that would not be shown (Requirement 7.2, see
/// design.md).
const FRAME_CHANNEL_CAPACITY: usize = 1;

/// Smallest size of the full app window, in points: the smallest the layout
/// tests cover (the sidebar alone takes 296 points, and the video needs room
/// next to it).
pub const FULL_MIN_SIZE: [f32; 2] = [720.0, 480.0];
/// Space around the miniplayer's video, in points.
const MINI_GAP: f32 = 4.0;

/// Size, in whole physical pixels, at which a tile of `size_points` (egui
/// points) appears on screen, floored to even numbers.
///
/// It is the exact size of the tile, never larger: the decoder scales every
/// frame to fit in it, and the frame is then drawn 1:1 (one texel per screen
/// pixel, see `pixel::video_rect`) with no resampling on the GPU, which is what
/// keeps the video sharp. Following every pixel of a window resize only makes
/// each camera recreate its pixel converter, which costs well under a
/// millisecond.
fn display_size_for(size_points: egui::Vec2, pixels_per_point: f32) -> DisplaySize {
    let (width, height) = pixel::physical_size(size_points, pixels_per_point);
    DisplaySize {
        width: (width & !1).max(2),
        height: (height & !1).max(2),
    }
}

/// Stream currently open for a camera and the UI's ends of the matching
/// `StreamTask` channels.
struct ActiveStream {
    /// Open URL: the substream, or the main one when the enlarged camera is in
    /// high resolution.
    url: String,
    frames: mpsc::Receiver<CameraFrame>,
    status: watch::Receiver<ConnectionStatus>,
    /// Why the last connection attempt failed, if it did.
    failure: watch::Receiver<Option<StreamFailure>>,
    /// Size at which the camera is being shown, read by the `StreamTask`.
    display_size: watch::Sender<Option<DisplaySize>>,
    /// Where the `StreamTask` plays this stream's sound: `Some` only while the
    /// camera is enlarged and not muted.
    audio: watch::Sender<Option<AudioSink>>,
    /// The stream has an audio track the app can decode.
    has_audio: watch::Receiver<bool>,
    /// Where to ask for a picture of the video at its full size.
    pictures: PictureRequests,
}

/// Sound of the enlarged camera: the output device, opened the first time it
/// is needed, and the user's mute and volume choices (the same for every
/// camera, and remembered between runs).
struct AudioState {
    output: Option<AudioOutput>,
    /// Opens the output device. A field so tests do not touch a real device.
    open: fn() -> Result<AudioOutput, String>,
    /// Opening the device failed; remembered so the error shows once, not on
    /// every enlarge.
    open_failed: bool,
    /// When to try opening the device again, after it was lost or failed to
    /// open while a camera should be playing.
    retry_at: Option<Instant>,
    /// The device is running (a camera is enlarged and not muted).
    playing: bool,
    muted: bool,
    /// Volume from 0 to 1.
    volume: f32,
}

impl AudioState {
    fn new(preferences: &Preferences) -> Self {
        Self {
            output: None,
            open: AudioOutput::open,
            open_failed: false,
            retry_at: None,
            playing: false,
            muted: preferences.muted,
            volume: preferences.volume(),
        }
    }
}

/// What the user did on a grid tile in this frame.
enum BlockAction {
    None,
    /// Dropped tile `from` onto tile `to` (drag and drop).
    Drop {
        from: usize,
        to: usize,
    },
    /// Double-clicked the tile (or used the menu) to enlarge it.
    Enlarge,
    /// Asked to edit the camera from the context menu.
    Edit,
    /// Asked to remove the camera from the context menu.
    Remove,
    /// Asked to show the camera in the miniplayer, from the context menu.
    ShowInMiniplayer,
    /// Asked to enter or leave the full screen, from the context menu.
    FullScreen,
    /// Asked for a picture of the camera, from the context menu.
    Picture(PictureUse),
}

/// How a tile is drawn in this frame.
#[derive(Clone, Copy)]
struct TileState {
    /// The pointer is over it.
    hovered: bool,
    /// A dragged tile would be dropped here.
    drop_target: bool,
    /// It is the tile being dragged: stays in place, dimmed.
    dimmed: bool,
    /// Part of the picture shown, in normalized texture coordinates.
    view: egui::Rect,
}

/// Rectangles of the overlays drawn on a tile (`None` when not drawn).
#[derive(Clone, Copy)]
struct Overlays {
    /// Connection status pill, centered.
    status: Option<egui::Rect>,
    /// Camera name label, bottom-left.
    name: Option<egui::Rect>,
}

/// Action requested from the sidebar.
enum Command {
    AddCamera,
    Scan,
    Import,
    Export,
    SharedLogin,
    Refresh,
    FullScreen,
    Quit,
}

/// Error message in the notice bar, below the command bar. It stays until the
/// user closes it.
struct Notice {
    text: String,
}

/// Short confirmation popup at the bottom of the window. It goes away on its
/// own after `TOAST_DURATION`.
struct Toast {
    text: String,
    /// When the toast appeared.
    since: Instant,
}

/// How a message is shown to the user.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    /// Something worked: a short toast that disappears by itself.
    Success,
    /// Something failed: the notice bar, which stays until closed.
    Error,
}

/// Applies a drag-and-drop position swap and tells whether the result actually
/// differs from the original list, and therefore whether the layout persistence
/// should be triggered. Pure function (no I/O), used both by the real UI and by
/// the unit tests of the wiring logic (Requirements 4.1, 4.2, 4.4).
fn reorder_and_should_persist(cameras: &[Camera], from: usize, to: usize) -> (Vec<Camera>, bool) {
    let reordered = grid::reorder(cameras, from, to);
    let changed = reordered != cameras;
    (reordered, changed)
}

/// The widget was chosen with Enter or Space, while it had the keyboard focus.
fn clicked_by_key(response: &egui::Response) -> bool {
    response.clicked() && !response.clicked_by(egui::PointerButton::Primary)
}

/// Windows dark theme; without information from the system, assumes dark.
fn is_dark(system_theme: Option<eframe::Theme>) -> bool {
    system_theme.is_none_or(|theme| theme == eframe::Theme::Dark)
}

/// Pill-shaped status notice, centered in the tile: an indicator (spinner or
/// colored dot) and the text. Returns the pill's rectangle, or `None` when the
/// tile is too small for it (nothing is drawn then, rather than overflowing).
fn paint_status_pill(
    ui: &egui::Ui,
    painter: &egui::Painter,
    tile: egui::Rect,
    label: &str,
    color: Option<egui::Color32>,
    spinner: bool,
) -> Option<egui::Rect> {
    const MARKER: f32 = 14.0;
    let ppp = ui.ctx().pixels_per_point();
    let marker_space = if spinner || color.is_some() {
        MARKER + 8.0
    } else {
        0.0
    };

    // The pill must fit in the tile, with a margin; the label shrinks (with an
    // ellipsis) before the pill outgrows it.
    let max_label = tile.width() - 16.0 - 28.0 - marker_space;
    if max_label < 24.0 || tile.height() < 48.0 {
        return None;
    }
    let label = widgets::single_line(
        ui,
        label,
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
        max_label,
    );
    let pill = snap_rect(
        egui::Rect::from_center_size(
            tile.center(),
            egui::vec2(marker_space + label.size().x + 28.0, 32.0),
        ),
        ppp,
    );
    painter.rect_filled(pill, 16.0, theme::OVERLAY_CHIP);

    let mut x = pill.left() + 14.0;
    if marker_space > 0.0 {
        let marker = egui::Rect::from_center_size(
            egui::pos2(x + MARKER / 2.0, pill.center().y),
            egui::vec2(MARKER, MARKER),
        );
        if spinner {
            egui::Spinner::new()
                .size(MARKER)
                .color(color.unwrap_or(egui::Color32::WHITE))
                .paint_at(ui, marker);
        } else if let Some(color) = color {
            painter.circle_filled(snap_pos(marker.center(), ppp), 4.0, color);
        }
        x += marker_space;
    }
    widgets::paint_text_left(ui, label, x, pill.center().y, egui::Color32::WHITE);
    Some(pill)
}

/// Label with the camera name in the bottom-left corner of the tile, with a
/// green dot when the video is live. The name is cut with an ellipsis to fit
/// the tile; the label is omitted when even a short name would not fit, or
/// when it would touch `avoid` (the status pill, which takes priority).
/// Returns the label's rectangle when drawn.
fn paint_name_chip(
    ui: &egui::Ui,
    painter: &egui::Painter,
    tile: egui::Rect,
    name: &str,
    live: bool,
    avoid: Option<egui::Rect>,
) -> Option<egui::Rect> {
    let ppp = ui.ctx().pixels_per_point();
    let dot_space = if live { 14.0 } else { 0.0 };
    let max_label = tile.width() - 16.0 - 16.0 - dot_space;
    if max_label < 24.0 || tile.height() < 56.0 {
        return None;
    }
    let label = widgets::single_line(
        ui,
        name,
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
        max_label,
    );
    let size = egui::vec2(dot_space + label.size().x + 16.0, 24.0);
    let chip = snap_rect(
        egui::Rect::from_min_size(
            egui::pos2(tile.left() + 8.0, tile.bottom() - 8.0 - size.y),
            size,
        ),
        ppp,
    );
    if avoid.is_some_and(|other| other.expand(4.0).intersects(chip)) {
        return None;
    }
    painter.rect_filled(chip, 4.0, theme::OVERLAY_CHIP);

    let mut x = chip.left() + 8.0;
    if live {
        painter.circle_filled(
            snap_pos(egui::pos2(x + 3.0, chip.center().y), ppp),
            3.0,
            theme::SUCCESS,
        );
        x += dot_space;
    }
    widgets::paint_text_left(ui, label, x, chip.center().y, egui::Color32::WHITE);
    Some(chip)
}

/// `SimpleRtspViewerApp`: integration of the `Viewing_Grid` with
/// `eframe`/`egui`.
pub struct SimpleRtspViewerApp {
    /// Current in-memory camera order (reflected in the grid).
    cameras: Vec<Camera>,
    /// Stream open for each camera, keyed by the camera `id` (which identifies
    /// it even when the open one is the substream or the login changed). The
    /// status comes in a `watch`, which always holds the latest value, so no
    /// status change is lost even with the frame channel full.
    streams: HashMap<String, ActiveStream>,
    /// Last GPU texture loaded for each camera, keyed by `id`.
    textures: HashMap<String, egui::TextureHandle>,
    /// Last `ConnectionStatus` read for each camera, keyed by `id`.
    statuses: HashMap<String, ConnectionStatus>,
    /// Index of the tile being dragged (drag and drop), if any, to draw the
    /// preview that follows the pointer and dim the tile it came from.
    dragging: Option<usize>,
    /// The sidebar shows only icons.
    sidebar_collapsed: bool,
    /// Area of the window the video fills (everything right of the sidebar),
    /// from the last frame; the toast is placed in it.
    content_rect: egui::Rect,
    /// Where each component was drawn, recorded for the layout tests.
    probe: Probe,
    /// Enlarged camera (filling the content area), by `id`; `None` shows the
    /// grid.
    enlarged: Option<String>,
    /// When the current camera was enlarged, to show the hint on how to go back
    /// for a few seconds.
    enlarged_since: Option<Instant>,
    /// The enlarged camera shows its main stream (higher resolution) instead of
    /// the substream. Turned off whenever the enlarged camera changes.
    high_resolution: bool,
    /// Zoom of the enlarged camera. Reset whenever the enlarged camera changes.
    zoom: Zoom,
    /// Handle to the `Stream_Manager`, used to open and close streams.
    stream_manager_handle: StreamManagerHandle,
    /// Camera library (stored list and logins), source of `cameras`.
    library: CameraLibrary,
    /// Writes `library` to its file.
    library_writer: LibraryWriter,
    /// Open dialog, if any.
    dialog: Option<Dialog>,
    /// Error message in the notice bar, if any.
    notice: Option<Notice>,
    /// Confirmation toast on screen, if any.
    toast: Option<Toast>,
    /// Reports of the tasks running outside the UI thread.
    reports: Reports,
    /// Sound of the enlarged camera.
    audio: AudioState,
    /// Windows 11 look in use.
    look: Look,
    /// The window: what it shows and the changes between modes.
    window: WindowState,
    /// "Start with Windows".
    startup: StartupOption,
    /// When to compare the remembered choices with the saved ones again.
    preferences_check_at: Instant,
}

/// How to read and change "Start with Windows", which Windows itself keeps.
/// Fields so the tests do not touch the real option.
struct StartupOption {
    is_on: fn() -> bool,
    set: fn(bool) -> Result<(), String>,
}

impl Default for StartupOption {
    fn default() -> Self {
        Self {
            is_on: startup::starts_with_windows,
            set: startup::set_start_with_windows,
        }
    }
}

/// What the window shows and how it gets there (see `window_mode`).
struct WindowState {
    /// The full app, the miniplayer or nothing (in the background).
    mode: Mode,
    /// Size and style the window has now, `Full` or `Mini`; hiding the window
    /// keeps them.
    layout: Mode,
    /// A change of mode in progress: the step to run in the next frame.
    transition: Option<Step>,
    /// Requests waiting for the current change of mode to finish.
    pending: VecDeque<Request>,
    /// Where to put the full app window the next time it shows: where it was
    /// before it became the miniplayer, or in the previous run.
    full_placement: Option<Placement>,
    /// Where the window was just put, to check in the next step.
    placed: Option<Placement>,
    /// Where the miniplayer was put when it opened, to know if the user moved
    /// it since.
    mini_placed: Option<PixelRect>,
    /// Width the user gave the miniplayer in this run, in points.
    mini_width: Option<u32>,
    /// The user is dragging the border of the miniplayer.
    resizing: Option<Resize>,
    /// Only the video, on the whole screen, without the sidebar or the title
    /// bar.
    full_screen: bool,
    /// What the window was last told about the full screen.
    full_screen_applied: bool,
    /// The notification area icon. `None` in tests, and if the window handle
    /// could not be read: then the close button closes the app.
    shell: Option<Arc<Shell>>,
    /// The user chose Quit: the close is not turned into hiding.
    quitting: bool,
}

impl WindowState {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            layout: Mode::Full,
            transition: None,
            pending: VecDeque::new(),
            full_placement: None,
            placed: None,
            mini_placed: None,
            mini_width: None,
            resizing: None,
            full_screen: false,
            full_screen_applied: false,
            shell: None,
            quitting: false,
        }
    }

    /// The app window, when there is one to control.
    fn handle(&self) -> Option<Window> {
        self.shell.as_ref()?.window()
    }
}

/// Look state: palette of the current theme, Mica backdrop and Windows fonts.
struct Look {
    palette: theme::Palette,
    /// Windows accent color, read at startup.
    accent: egui::Color32,
    /// Mica was requested (not turned off by the environment variable).
    mica_requested: bool,
    /// Mica is actually applied to the window (Windows 11).
    mica: bool,
    /// The Windows icon font was loaded.
    icons: bool,
    /// Theme (dark?) the style was last applied for.
    applied_dark: Option<bool>,
}

impl Look {
    fn new(dark: bool) -> Self {
        let accent = theme::system_accent();
        Self {
            palette: theme::Palette::new(dark, accent),
            accent,
            mica_requested: false,
            mica: false,
            icons: false,
            applied_dark: None,
        }
    }
}

impl SimpleRtspViewerApp {
    /// Builds the initial app state from the camera library, starting the
    /// decoding of each camera through `stream_manager_handle` (Requirements
    /// 2.1, 2.3, 3.1).
    ///
    /// A stream (the substream, if any) is opened for each camera with
    /// dedicated channels; the UI's ends are kept in `streams`. The initial
    /// `statuses` are all `Disconnected`, until the matching `StreamTask`
    /// publishes the first status.
    ///
    /// `mode` is what the window shows first: with `Mode::Hidden`, for an app
    /// starting in the background, no stream is opened yet.
    ///
    /// `StreamManagerHandle::new` needs an active tokio runtime on the current
    /// thread; the commands sent here are synchronous.
    pub fn new(
        library: CameraLibrary,
        stream_manager_handle: StreamManagerHandle,
        mode: Mode,
    ) -> Self {
        let preferences = &library.data.preferences;
        let mut app = Self {
            cameras: Vec::new(),
            streams: HashMap::new(),
            textures: HashMap::new(),
            statuses: HashMap::new(),
            dragging: None,
            sidebar_collapsed: preferences.sidebar_collapsed,
            content_rect: egui::Rect::NOTHING,
            probe: Probe::default(),
            enlarged: None,
            enlarged_since: None,
            zoom: Zoom::default(),
            high_resolution: false,
            stream_manager_handle,
            audio: AudioState::new(preferences),
            library_writer: LibraryWriter::start(library.path.clone()),
            library,
            dialog: None,
            notice: None,
            toast: None,
            reports: Reports::new(),
            look: Look::new(true),
            window: WindowState::new(mode),
            startup: StartupOption::default(),
            preferences_check_at: Instant::now() + PREFERENCES_INTERVAL,
        };
        app.rebuild_cameras();
        app
    }

    /// Rebuilds the cameras from the library (after adding, editing, removing
    /// or changing a login): drops the state of the cameras that left and opens
    /// or switches the streams of what changed.
    fn rebuild_cameras(&mut self) {
        self.cameras = self.library.cameras();
        let ids: HashSet<String> = self
            .cameras
            .iter()
            .map(|camera| camera.id.clone())
            .collect();

        let removed: Vec<String> = self
            .streams
            .keys()
            .filter(|id| !ids.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            if let Some(stream) = self.streams.remove(&id) {
                self.stream_manager_handle.remove_stream(stream.url);
            }
        }
        self.textures.retain(|id, _| ids.contains(id));
        self.statuses.retain(|id, _| ids.contains(id));
        for camera in &self.cameras {
            self.statuses
                .entry(camera.id.clone())
                .or_insert(ConnectionStatus::Disconnected);
        }
        if self.enlarged.as_ref().is_some_and(|id| !ids.contains(id)) {
            self.enlarged = None;
        }
        self.sync_streams();
        self.sync_audio();
    }

    /// Applies the Windows 11 look when the window is created: system fonts,
    /// the current Windows light/dark theme, accent color and Mica backdrop.
    pub fn with_windows_look(mut self, cc: &eframe::CreationContext<'_>) -> Self {
        let dark = is_dark(cc.integration_info.system_theme);

        self.look.icons = theme::install_fonts(&cc.egui_ctx);
        self.look.mica_requested = theme::mica_requested();
        self.look.mica = self.look.mica_requested && theme::apply_mica_on_start(cc, dark);
        self.apply_theme(&cc.egui_ctx, dark);
        self
    }

    /// Follows Windows light/dark theme changes while the app is open.
    fn sync_theme(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let dark = is_dark(frame.info().system_theme);
        if self.look.applied_dark == Some(dark) {
            return;
        }
        if self.look.mica_requested {
            self.look.mica = theme::apply_mica_on_frame(frame, dark);
        }
        self.apply_theme(ctx, dark);
    }

    fn apply_theme(&mut self, ctx: &egui::Context, dark: bool) {
        self.look.palette = theme::Palette::new(dark, self.look.accent);
        self.look.applied_dark = Some(dark);
        theme::apply_style(ctx, &self.look.palette, self.look.mica);
    }

    /// Makes sure each camera has the right stream open for the current mode:
    /// the main one for the enlarged camera in high resolution (or for a camera
    /// without a substream), the substream for the others. Only switches what
    /// changed.
    ///
    /// Outside the full app fewer streams are open: in the miniplayer only the
    /// priority camera's substream, in the background none. A closed camera
    /// keeps its last frame and status, shown again while it reconnects.
    fn sync_streams(&mut self) {
        let changes: Vec<(String, Option<String>)> = self
            .cameras
            .iter()
            .filter_map(|camera| {
                let wanted = self.wanted_stream(camera);
                let current = self
                    .streams
                    .get(&camera.id)
                    .map(|stream| stream.url.as_str());
                (current != wanted).then(|| (camera.id.clone(), wanted.map(str::to_owned)))
            })
            .collect();

        for (key, url) in changes {
            match url {
                Some(url) => self.start_stream(&key, url),
                None => {
                    if let Some(stream) = self.streams.remove(&key) {
                        self.stream_manager_handle.remove_stream(stream.url);
                    }
                }
            }
        }
    }

    /// The URL `camera` should have open in the current mode, if any.
    fn wanted_stream<'a>(&self, camera: &'a Camera) -> Option<&'a str> {
        match self.window.mode {
            Mode::Full => {
                let main = self.high_resolution && self.enlarged.as_ref() == Some(&camera.id);
                Some(camera.stream_url(main))
            }
            Mode::Mini => self
                .miniplayer_camera()
                .is_some_and(|priority| priority.id == camera.id)
                .then(|| camera.stream_url(false)),
            Mode::Hidden => None,
        }
    }

    /// The camera the miniplayer shows.
    fn miniplayer_camera(&self) -> Option<&Camera> {
        window_mode::priority_camera(
            &self.cameras,
            self.library.data.miniplayer_camera.as_deref(),
        )
    }

    /// Makes camera `id` the one the miniplayer shows, and saves the choice.
    fn set_miniplayer_camera(&mut self, id: String) {
        if self.library.data.miniplayer_camera.as_deref() != Some(id.as_str()) {
            self.library.data.miniplayer_camera = Some(id);
            self.persist_library();
            self.sync_streams();
        }
    }

    /// Reconnects every camera: closes each open stream and opens it again,
    /// which also resets the reconnection backoff. The last frame stays on
    /// screen until the new connection delivers one.
    fn refresh_streams(&mut self) {
        let open: Vec<(String, String)> = self
            .streams
            .iter()
            .map(|(key, stream)| (key.clone(), stream.url.clone()))
            .collect();
        for (key, url) in open {
            self.start_stream(&key, url);
        }
    }

    /// Opens `url` to show camera `key`, first closing the stream that was open
    /// for it, if any.
    fn start_stream(&mut self, key: &str, url: String) {
        // The new stream starts with the camera's current status and the last
        // known display size. So, when switching between substream and main
        // stream, the last frame stays on screen, without flashing
        // "Disconnected", while the new stream connects; if the connection
        // fails, the StreamTask publishes "Reconnecting".
        let current_status = self
            .statuses
            .get(key)
            .copied()
            .unwrap_or(ConnectionStatus::Disconnected);
        let current_display = self
            .streams
            .get(key)
            .and_then(|stream| *stream.display_size.borrow());
        // The sound controls stay on screen while the stream switches.
        let had_audio = self
            .streams
            .get(key)
            .is_some_and(|stream| *stream.has_audio.borrow());

        if let Some(previous) = self.streams.remove(key) {
            self.stream_manager_handle.remove_stream(previous.url);
        }

        let (frame_tx, frame_rx) = mpsc::channel(FRAME_CHANNEL_CAPACITY);
        let (status_tx, status_rx) = watch::channel(current_status);
        // Starts with no reason: what stopped the previous stream (a wrong
        // login just corrected, for example) may not apply to this one.
        let (failure_tx, failure_rx) = watch::channel(None);
        let (display_tx, display_rx) = watch::channel(current_display);
        // The new stream of the enlarged camera keeps playing its sound.
        let (audio_tx, audio_rx) = watch::channel(self.current_audio_sink(key));
        let (has_audio_tx, has_audio_rx) = watch::channel(had_audio);
        let pictures = PictureRequests::default();
        self.stream_manager_handle.add_stream(
            url.clone(),
            StreamChannels {
                frames: frame_tx,
                status: status_tx,
                failure: failure_tx,
                display_size: display_rx,
                audio: audio_rx,
                has_audio: has_audio_tx,
                pictures: pictures.clone(),
            },
        );
        self.streams.insert(
            key.to_string(),
            ActiveStream {
                url,
                frames: frame_rx,
                status: status_rx,
                failure: failure_rx,
                display_size: display_tx,
                audio: audio_tx,
                has_audio: has_audio_rx,
                pictures,
            },
        );
    }

    /// Where camera `key` plays its sound: the output's sink for the enlarged
    /// camera while it is not muted, nowhere for all the others.
    fn current_audio_sink(&self, key: &str) -> Option<AudioSink> {
        if !self.audio_wanted() || self.enlarged.as_deref() != Some(key) {
            return None;
        }
        self.audio.output.as_ref().map(AudioOutput::sink)
    }

    /// Sound plays only in the full app (never in the miniplayer or in the
    /// background) and when not muted.
    fn audio_wanted(&self) -> bool {
        self.window.mode == Mode::Full && !self.audio.muted
    }

    /// Opens the audio output if it is not open yet. A failure (no output
    /// device) shows an error once and leaves the cameras without sound.
    fn ensure_audio_output(&mut self) {
        if self.audio.output.is_some() {
            return;
        }
        self.audio.retry_at = None;
        match (self.audio.open)() {
            Ok(output) => {
                output.set_volume(self.audio.volume);
                self.audio.output = Some(output);
                self.audio.open_failed = false;
                // The sound is back: its error no longer applies.
                if self
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.text.starts_with(AUDIO_UNAVAILABLE))
                {
                    self.notice = None;
                }
            }
            Err(err) => {
                if !self.audio.open_failed {
                    tracing::warn!(error = %err, "audio output unavailable");
                    self.show_notice(NoticeKind::Error, format!("{AUDIO_UNAVAILABLE}: {err}"));
                }
                self.audio.open_failed = true;
                self.audio.retry_at = Some(Instant::now() + AUDIO_RETRY_DELAY);
            }
        }
    }

    /// Runs once per frame: when the output device goes away or stops being
    /// the default one (headphones plugged in or out), drops it and, a moment
    /// later, opens the new default one. Also tries again after a failure to
    /// open, so the sound starts when a device appears.
    fn recover_audio(&mut self, now: Instant) {
        if self.audio.output.as_ref().is_some_and(AudioOutput::is_lost) {
            tracing::info!("the audio output device changed or went away");
            self.audio.output = None;
            self.audio.playing = false;
            self.audio.retry_at = Some(now + AUDIO_REOPEN_DELAY);
            // No output, no sinks: the streams stop decoding the sound.
            for stream in self.streams.values() {
                stream.audio.send_replace(None);
            }
        } else if self.audio.retry_at.is_some_and(|at| now >= at) {
            self.audio.retry_at = None;
            self.sync_audio();
        }
    }

    /// Brings the sound in line with what is on screen: the device runs, and
    /// the enlarged camera's stream gets the sink, only while a camera is
    /// enlarged and not muted. Every other stream gets none, so its audio
    /// packets are dropped without decoding.
    fn sync_audio(&mut self) {
        let playing = self.enlarged.is_some() && self.audio_wanted();
        if playing {
            self.ensure_audio_output();
        }
        if let Some(output) = &self.audio.output {
            if playing != self.audio.playing {
                output.set_active(playing);
            }
            self.audio.playing = playing;
        }
        for (key, stream) in &self.streams {
            stream.audio.send_replace(self.current_audio_sink(key));
        }
    }

    fn set_muted(&mut self, muted: bool) {
        if self.audio.muted != muted {
            self.audio.muted = muted;
            self.sync_audio();
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.audio.volume = volume.clamp(0.0, 1.0);
        if let Some(output) = &self.audio.output {
            output.set_volume(self.audio.volume);
        }
    }

    /// Enlarges camera `key` (or goes back to the grid, with `None`) and
    /// switches the open streams accordingly.
    fn set_enlarged(&mut self, key: Option<String>) {
        if self.enlarged != key {
            self.enlarged_since = key.as_ref().map(|_| Instant::now());
            self.enlarged = key;
            self.high_resolution = false;
            self.zoom = Zoom::default();
            self.sync_streams();
            self.sync_audio();
        }
    }

    /// Enlarges the camera at index (0-based, in grid order). Pressing the
    /// number of the camera that is already enlarged goes back to the grid.
    /// Does nothing when there is no camera at that position.
    fn toggle_enlarged_at(&mut self, index: usize) {
        let Some(id) = self.cameras.get(index).map(|camera| camera.id.clone()) else {
            return;
        };
        if self.enlarged.as_deref() == Some(id.as_str()) {
            self.set_enlarged(None);
        } else {
            self.set_enlarged(Some(id));
        }
    }

    /// Enlarges the camera `step` positions after the enlarged one, going
    /// around at the ends. Does nothing in the grid.
    fn step_enlarged(&mut self, step: isize) {
        let Some(index) = self.enlarged_index() else {
            return;
        };
        let count = self.cameras.len() as isize;
        let next = (index as isize + step).rem_euclid(count) as usize;
        self.set_enlarged(Some(self.cameras[next].id.clone()));
    }

    /// The app's keyboard shortcuts. Ignored while a dialog is open: every text
    /// field is in a dialog, and the keys belong to it.
    ///
    /// - 1 to 9: enlarge the camera at that position in the grid;
    /// - left and right: the previous and the next camera, with one enlarged;
    /// - Ctrl+S and Ctrl+C: save and copy a picture of the enlarged camera;
    /// - F5: reconnect the cameras;
    /// - F11: enter or leave the full screen, which Esc also leaves (with a
    ///   camera enlarged, Esc goes back to the grid first).
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() {
            return;
        }
        const POSITIONS: [egui::Key; 9] = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
            egui::Key::Num7,
            egui::Key::Num8,
            egui::Key::Num9,
        ];
        let position = POSITIONS
            .iter()
            .position(|key| keys::pressed_once(ctx, *key));
        if let Some(index) = position {
            self.toggle_enlarged_at(index);
        }
        // With a control focused, the arrows move the focus instead.
        if ctx.memory(|memory| memory.focused()).is_none() {
            if keys::pressed_once(ctx, egui::Key::ArrowLeft) {
                self.step_enlarged(-1);
            }
            if keys::pressed_once(ctx, egui::Key::ArrowRight) {
                self.step_enlarged(1);
            }
        }
        if keys::save_pressed(ctx) {
            self.picture_of_enlarged(PictureUse::Save);
        }
        if keys::copy_pressed(ctx) {
            self.picture_of_enlarged(PictureUse::Copy);
        }
        if keys::pressed_once(ctx, egui::Key::F5) {
            self.run_command(Command::Refresh);
        }
        let leave = self.window.full_screen
            && self.enlarged.is_none()
            && keys::pressed_once(ctx, egui::Key::Escape);
        if leave || keys::pressed_once(ctx, egui::Key::F11) {
            self.toggle_full_screen();
        }
    }

    /// Enters or leaves the full screen. The window follows at the end of the
    /// frame (see `apply_full_screen`).
    fn toggle_full_screen(&mut self) {
        self.window.full_screen = !self.window.full_screen;
        // An enlarged camera shows its own hint.
        if self.window.full_screen && self.enlarged.is_none() {
            self.show_notice(
                NoticeKind::Success,
                "Press F11 or Esc to leave the full screen.",
            );
        } else if self.window.full_screen {
            self.enlarged_since = Some(Instant::now());
        }
    }

    /// Tells the window to enter or leave the full screen, when that changed.
    fn apply_full_screen(&mut self, ctx: &egui::Context) {
        if self.window.full_screen_applied != self.window.full_screen {
            self.window.full_screen_applied = self.window.full_screen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.window.full_screen));
        }
    }

    /// Switches the enlarged camera between its substream and its main stream.
    fn set_high_resolution(&mut self, high: bool) {
        if self.high_resolution != high {
            self.high_resolution = high;
            self.sync_streams();
        }
    }

    /// Index, in `cameras`, of the enlarged camera.
    fn enlarged_index(&self) -> Option<usize> {
        let key = self.enlarged.as_ref()?;
        self.cameras.iter().position(|camera| &camera.id == key)
    }

    /// Tells the `StreamTask` of camera `key` the size at which it is shown, so
    /// the frames already arrive at that size. Only sends when the (rounded)
    /// size changes.
    fn report_display_size(&self, key: &str, size_points: egui::Vec2, pixels_per_point: f32) {
        let Some(stream) = self.streams.get(key) else {
            return;
        };
        let requested = Some(display_size_for(size_points, pixels_per_point));
        if *stream.display_size.borrow() != requested {
            stream.display_size.send_replace(requested);
        }
    }

    /// Drains without blocking (`try_recv`) the pending frames of each camera,
    /// updating the associated GPU texture, and reads the latest connection
    /// status published in the matching `watch` (Requirements 2.4, 2.7, 3.5).
    /// No network I/O or decoding happens here, only reads from channels
    /// already filled by the background `StreamTask`s. Returns `true` if at
    /// least one frame arrived or some status changed in this cycle, so the
    /// caller can adjust the repaint rate.
    fn drain_camera_events(&mut self, ctx: &egui::Context) -> bool {
        let mut received_any = false;
        for camera in &self.cameras {
            let key = &camera.id;
            let Some(stream) = self.streams.get_mut(key) else {
                continue;
            };

            // Only the latest frame becomes a texture; uploading to the GPU
            // frames that would be replaced within the same screen frame would
            // be wasted work.
            let mut newest = None;
            while let Ok(frame) = stream.frames.try_recv() {
                newest = Some(frame);
            }
            if let Some(frame) = newest {
                received_any = true;
                Self::update_texture(&mut self.textures, ctx, key, frame);
            }

            // Compares with the last value read: works the same before and
            // after the `StreamTask` ends and drops the `Sender`.
            let latest = *stream.status.borrow();
            if self.statuses.get(key) != Some(&latest) {
                self.statuses.insert(key.clone(), latest);
                received_any = true;
            }
        }
        received_any
    }

    /// Updates (or creates) the camera's `egui::TextureHandle` with the frame.
    /// The frame already arrives in egui's format and is moved into the
    /// texture, without a copy.
    fn update_texture(
        textures: &mut HashMap<String, egui::TextureHandle>,
        ctx: &egui::Context,
        url: &str,
        frame: CameraFrame,
    ) {
        if let Some(texture) = textures.get_mut(url) {
            texture.set(frame, egui::TextureOptions::LINEAR);
        } else {
            let texture = ctx.load_texture(url.to_string(), frame, egui::TextureOptions::LINEAR);
            textures.insert(url.to_string(), texture);
        }
    }

    // -----------------------------------------------------------------------
    // Sidebar
    // -----------------------------------------------------------------------

    /// Draws the sidebar and applies what the user did in it.
    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        let actions = {
            let entries: Vec<CameraEntry<'_>> = self
                .cameras
                .iter()
                .zip(&self.library.data.cameras)
                .map(|(camera, stored)| {
                    debug_assert_eq!(camera.id, stored.id);
                    CameraEntry {
                        id: &camera.id,
                        name: camera.name.as_deref().unwrap_or(&stored.host),
                        address: stored.address(),
                        connection: self.connection(&camera.id),
                    }
                })
                .collect();
            let input = SidebarInput {
                palette: &self.look.palette,
                icons: self.look.icons,
                mica: self.look.mica,
                collapsed: self.sidebar_collapsed,
                enabled: self.dialog.is_none(),
                cameras: &entries,
                enlarged: self.enlarged.as_deref(),
                miniplayer: self.miniplayer_camera().map(|camera| camera.id.as_str()),
                start_with_windows: self.startup.is_on,
                viewing: self.viewing(),
            };
            sidebar::show(ctx, &input, &self.probe)
        };

        for action in actions {
            self.apply_sidebar_action(action);
        }
    }

    /// What the sidebar shows about the enlarged camera, if any.
    fn viewing(&self) -> Option<Viewing<'_>> {
        let index = self.enlarged_index()?;
        let camera = &self.cameras[index];
        let stored = self.library.data.cameras.get(index)?;
        let has_substream = camera.substream_url.is_some();
        let main_open = !has_substream || self.high_resolution;
        let has_audio = !self.audio.open_failed
            && self
                .streams
                .get(&camera.id)
                .is_some_and(|stream| *stream.has_audio.borrow());

        Some(Viewing {
            name: camera.name.as_deref().unwrap_or(&stored.host),
            detail: format!(
                "{} · {}",
                stored.address(),
                if main_open {
                    "Main stream"
                } else {
                    "Substream"
                }
            ),
            high_resolution: has_substream.then_some(self.high_resolution),
            live: self.has_live_video(&camera.id),
            audio: has_audio.then_some(AudioControls {
                muted: self.audio.muted,
                volume: self.audio.volume,
                default_volume: audio::DEFAULT_VOLUME,
            }),
        })
    }

    fn apply_sidebar_action(&mut self, action: SidebarAction) {
        match action {
            SidebarAction::AddCamera => self.run_command(Command::AddCamera),
            SidebarAction::Scan => self.run_command(Command::Scan),
            SidebarAction::Import => self.run_command(Command::Import),
            SidebarAction::Export => self.run_command(Command::Export),
            SidebarAction::Refresh => self.run_command(Command::Refresh),
            SidebarAction::FullScreen => self.run_command(Command::FullScreen),
            SidebarAction::SharedLogin => self.run_command(Command::SharedLogin),
            SidebarAction::Quit => self.run_command(Command::Quit),
            SidebarAction::SetStartWithWindows(on) => self.set_start_with_windows(on),
            SidebarAction::ShowInMiniplayer(id) => self.set_miniplayer_camera(id),
            SidebarAction::ToggleCollapsed => self.sidebar_collapsed = !self.sidebar_collapsed,
            SidebarAction::Select(id) => {
                // Selecting the camera that is already enlarged goes back to
                // the grid.
                if self.enlarged.as_deref() == Some(id.as_str()) {
                    self.set_enlarged(None);
                } else {
                    self.set_enlarged(Some(id));
                }
            }
            SidebarAction::Edit(id) => self.open_edit_dialog(&id),
            SidebarAction::Remove(id) => {
                let label = self.camera_label(&id);
                self.dialog = Some(Dialog::ConfirmRemove { id, label });
            }
            SidebarAction::BackToGrid => self.set_enlarged(None),
            SidebarAction::SavePicture => self.picture_of_enlarged(PictureUse::Save),
            SidebarAction::CopyPicture => self.picture_of_enlarged(PictureUse::Copy),
            SidebarAction::SetHighResolution(high) => self.set_high_resolution(high),
            SidebarAction::SetMuted(muted) => self.set_muted(muted),
            SidebarAction::SetVolume(volume) => self.set_volume(volume),
        }
    }

    // -----------------------------------------------------------------------
    // Content: grid or enlarged camera
    // -----------------------------------------------------------------------

    /// Draws everything right of the sidebar: the empty screen, the enlarged
    /// camera or the grid of `Camera_Tile`s (Requirements 2.1, 2.2, 2.3).
    fn draw_content(&mut self, ctx: &egui::Context) {
        // With Mica, the panel is transparent so the effect shows around and
        // between the tiles. In full screen it is black, and an enlarged camera
        // gets all of it.
        let (fill, margin) = match (self.window.full_screen, self.enlarged.is_some()) {
            (true, true) => (egui::Color32::BLACK, 0.0),
            (true, false) => (egui::Color32::BLACK, GAP),
            (false, _) => (self.panel_fill(), GAP),
        };
        let panel = egui::Frame::none()
            .fill(fill)
            .inner_margin(egui::Margin::same(margin));

        // With a dialog open, the content is inactive (as in a modal window).
        let interactive = self.dialog.is_none();
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            ui.add_enabled_ui(interactive, |ui| self.content(ui));
        });
    }

    fn content(&mut self, ui: &mut egui::Ui) {
        let ppp = ui.ctx().pixels_per_point();
        let area = ui.available_rect_before_wrap();
        self.content_rect = area;
        probe!(self.probe, "container:content", area);

        if self.cameras.is_empty() {
            self.paint_empty_state(ui, area);
            return;
        }

        if let Some(index) = self.enlarged_index() {
            self.enlarged_tile(ui, index, snap_rect(area, ppp));
            return;
        }

        self.grid_tiles(ui, area, ppp);
    }

    /// The grid: every tile laid out by `grid::tile_rects` (equal size, edges
    /// on whole pixels, never overlapping), with drag-and-drop reordering
    /// (Requirements 4.1, 4.2, 4.3).
    fn grid_tiles(&mut self, ui: &mut egui::Ui, area: egui::Rect, ppp: f32) {
        let rects = grid::tile_rects(self.cameras.len(), area, GAP, ppp);

        let mut action: Option<(usize, BlockAction)> = None;
        let mut dragging = None;
        for (index, rect) in rects.iter().copied().enumerate() {
            let (block_action, is_dragged) = self.camera_tile(ui, index, rect);
            if is_dragged {
                dragging = Some(index);
            }
            if !matches!(block_action, BlockAction::None) {
                action = Some((index, block_action));
            }
        }
        self.dragging = dragging;
        self.paint_drag_preview(ui);

        let Some((index, action)) = action else {
            return;
        };
        let id = self.cameras[index].id.clone();
        match action {
            BlockAction::None => {}
            BlockAction::Drop { from, to } => self.apply_reorder(from, to),
            BlockAction::Enlarge => self.set_enlarged(Some(id)),
            BlockAction::Edit => self.open_edit_dialog(&id),
            BlockAction::ShowInMiniplayer => self.set_miniplayer_camera(id),
            BlockAction::FullScreen => self.run_command(Command::FullScreen),
            BlockAction::Picture(picture_use) => self.take_picture(&id, picture_use),
            BlockAction::Remove => {
                let label = self.camera_label(&id);
                self.dialog = Some(Dialog::ConfirmRemove { id, label });
            }
        }
    }

    /// One grid tile, as both a drag-and-drop source and target (Requirements
    /// 2.1, 4.1, 4.2, 4.3). Returns what the user did on it and whether it is
    /// being dragged.
    fn camera_tile(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        rect: egui::Rect,
    ) -> (BlockAction, bool) {
        let id = ui
            .id()
            .with(("camera_tile", self.cameras[index].id.as_str()));
        let response = ui.interact(rect, id, egui::Sense::click_and_drag());
        // Stores the payload the moment the drag starts.
        response.dnd_set_drag_payload(index);

        let is_dragged = ui.ctx().is_being_dragged(id);
        if is_dragged {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }

        let drop_target = response
            .dnd_hover_payload::<usize>()
            .is_some_and(|from| *from != index);
        let overlays = self.paint_camera(
            ui,
            index,
            rect,
            TileState {
                hovered: response.hovered(),
                drop_target,
                dimmed: is_dragged,
                view: zoom::full_view(),
            },
        );
        probe!(self.probe, format!("tile:{index}"), rect);
        if let Some(status) = overlays.status {
            probe!(self.probe, format!("tile:{index}:status"), status);
        }
        if let Some(name) = overlays.name {
            probe!(self.probe, format!("tile:{index}:name"), name);
        }

        widgets::paint_focus(ui, &self.look.palette, &response, rect, TILE_ROUNDING);

        if response.double_clicked() || clicked_by_key(&response) {
            return (BlockAction::Enlarge, is_dragged);
        }

        // Context menu (right button), as on Windows items.
        let mut menu_action = None;
        response.context_menu(|ui| {
            ui.set_min_width(160.0);
            if ui.button("Enlarge").clicked() {
                menu_action = Some(BlockAction::Enlarge);
                ui.close_menu();
            }
            if ui.button("Edit…").clicked() {
                menu_action = Some(BlockAction::Edit);
                ui.close_menu();
            }
            if ui.button("Show in miniplayer").clicked() {
                menu_action = Some(BlockAction::ShowInMiniplayer);
                ui.close_menu();
            }
            if self.full_screen_item(ui) {
                menu_action = Some(BlockAction::FullScreen);
            }
            ui.separator();
            if let Some(picture_use) = self.picture_items(ui, index, false) {
                menu_action = Some(BlockAction::Picture(picture_use));
            }
            ui.separator();
            if ui.button("Remove…").clicked() {
                menu_action = Some(BlockAction::Remove);
                ui.close_menu();
            }
        });
        if let Some(action) = menu_action {
            return (action, is_dragged);
        }

        if let Some(from) = response.dnd_release_payload::<usize>() {
            if *from != index {
                return (
                    BlockAction::Drop {
                        from: *from,
                        to: index,
                    },
                    is_dragged,
                );
            }
        }

        (BlockAction::None, is_dragged)
    }

    /// The context menu item that enters or leaves the full screen. Returns
    /// whether it was clicked, closing the menu.
    fn full_screen_item(&self, ui: &mut egui::Ui) -> bool {
        let label = if self.window.full_screen {
            "Leave full screen"
        } else {
            "Full screen"
        };
        let clicked = ui
            .add(egui::Button::new(label).shortcut_text("F11"))
            .clicked();
        if clicked {
            ui.close_menu();
        }
        clicked
    }

    /// The context menu items that take a picture of camera `index`, with their
    /// shortcuts when they apply to it (`shortcuts`). Returns the one that was
    /// clicked, closing the menu.
    fn picture_items(
        &self,
        ui: &mut egui::Ui,
        index: usize,
        shortcuts: bool,
    ) -> Option<PictureUse> {
        let live = self.has_live_video(&self.cameras[index].id);
        let mut clicked = None;
        for (label, shortcut, picture_use) in [
            ("Save picture", "Ctrl+S", PictureUse::Save),
            ("Copy picture", "Ctrl+C", PictureUse::Copy),
        ] {
            let mut item = egui::Button::new(label);
            if shortcuts {
                item = item.shortcut_text(shortcut);
            }
            let response = ui
                .add_enabled(live, item)
                .on_disabled_hover_text("The camera has no live video now");
            if response.clicked() {
                clicked = Some(picture_use);
                ui.close_menu();
            }
        }
        clicked
    }

    /// Small preview of the tile being dragged, following the pointer.
    fn paint_drag_preview(&self, ui: &egui::Ui) {
        let Some(index) = self.dragging else {
            return;
        };
        let Some(pointer) = ui.ctx().pointer_interact_pos() else {
            return;
        };
        let camera = &self.cameras[index];
        let palette = &self.look.palette;
        let size = egui::vec2(176.0, 100.0);

        egui::Area::new(egui::Id::new("simple_rtsp_viewer_drag_preview"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pointer - size / 2.0)
            .interactable(false)
            .show(ui.ctx(), |ui| {
                ui.set_opacity(0.92);
                let ppp = ui.ctx().pixels_per_point();
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let rect = snap_rect(rect, ppp);
                ui.painter()
                    .rect_filled(rect, TILE_ROUNDING, palette.tile_background);
                if let Some(texture) = self.textures.get(&camera.id) {
                    let video = pixel::fit_preserving_aspect(rect, texture.size_vec2());
                    let mut shape = egui::epaint::RectShape::filled(
                        snap_rect(video, ppp),
                        0.0,
                        egui::Color32::WHITE,
                    );
                    shape.fill_texture_id = texture.id();
                    shape.uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                    ui.painter().add(shape);
                }
                ui.painter().rect_stroke(
                    border_rect(rect, ppp),
                    TILE_ROUNDING,
                    egui::Stroke::new(2.0 / ppp, palette.accent),
                );
                if let Some(name) = camera.name.as_deref() {
                    paint_name_chip(ui, ui.painter(), rect, name, false, None);
                }
            });
    }

    /// The enlarged camera filling the content area. Double-click or Esc
    /// returns to the grid; the resolution and the sound are controlled from
    /// the sidebar, so nothing floats over the picture except the name, the
    /// connection status and a temporary hint.
    fn enlarged_tile(&mut self, ui: &mut egui::Ui, index: usize, rect: egui::Rect) {
        let id = ui
            .id()
            .with(("enlarged_tile", self.cameras[index].id.as_str()));
        let response = ui.interact(rect, id, egui::Sense::click_and_drag());
        self.zoom_with_pointer(ui, index, rect, &response);

        let overlays = self.paint_camera(
            ui,
            index,
            rect,
            TileState {
                hovered: false,
                drop_target: false,
                dimmed: false,
                view: self.zoom.view(),
            },
        );
        let hint = self.paint_enlarged_hint(ui, rect, &[overlays.status, overlays.name]);

        probe!(self.probe, "tile:enlarged", rect);
        if let Some(status) = overlays.status {
            probe!(self.probe, "tile:enlarged:status", status);
        }
        if let Some(name) = overlays.name {
            probe!(self.probe, "tile:enlarged:name", name);
        }
        if let Some(hint) = hint {
            probe!(self.probe, "tile:enlarged:hint", hint);
        }

        widgets::paint_focus(ui, &self.look.palette, &response, rect, TILE_ROUNDING);

        let mut back = response.double_clicked() || clicked_by_key(&response);
        let mut full_screen = false;
        let mut picture = None;
        response.context_menu(|ui| {
            ui.set_min_width(160.0);
            if ui
                .add(egui::Button::new("Back to grid").shortcut_text("Esc"))
                .clicked()
            {
                back = true;
                ui.close_menu();
            }
            full_screen = self.full_screen_item(ui);
            ui.separator();
            picture = self.picture_items(ui, index, true);
        });
        if full_screen {
            self.run_command(Command::FullScreen);
        }
        if let Some(picture_use) = picture {
            let id = self.cameras[index].id.clone();
            self.take_picture(&id, picture_use);
        }

        // With a dialog open the area is inactive and Esc belongs to the
        // dialog.
        let escape = ui.is_enabled() && keys::pressed_once(ui.ctx(), egui::Key::Escape);
        if back || escape {
            self.set_enlarged(None);
        }
    }

    /// Scrolling over the enlarged picture zooms around the pointer, and
    /// dragging moves the zoomed picture. Does nothing while a dialog is open.
    fn zoom_with_pointer(
        &mut self,
        ui: &egui::Ui,
        index: usize,
        rect: egui::Rect,
        response: &egui::Response,
    ) {
        let dragged = response.dragged_by(egui::PointerButton::Primary);
        if !ui.is_enabled() || !(response.hovered() || dragged) {
            return;
        }
        let Some(texture) = self.textures.get(&self.cameras[index].id) else {
            return;
        };
        let video = pixel::video_rect(rect, texture.size_vec2(), ui.ctx().pixels_per_point());
        if dragged {
            self.zoom.pan(response.drag_delta(), video);
        } else if let Some(pointer) = ui.input(|input| input.pointer.hover_pos()) {
            let scroll_y = ui.input(|input| input.smooth_scroll_delta.y);
            self.zoom.scroll(scroll_y, pointer, video);
        }
        // The hand shows that the picture can be moved.
        if !self.zoom.is_reset() {
            ui.ctx().set_cursor_icon(if dragged {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Grab
            });
        }
    }

    /// Hint on how to go back to the grid, in the top-right corner of the
    /// enlarged camera, during the first seconds after enlarging. Uses the
    /// longest wording that fits, and is skipped when it would touch another
    /// overlay (`avoid`). Returns its rectangle while visible.
    fn paint_enlarged_hint(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
        avoid: &[Option<egui::Rect>],
    ) -> Option<egui::Rect> {
        let since = self.enlarged_since?;
        let elapsed = since.elapsed();
        if elapsed >= ENLARGED_HINT_DURATION {
            return None;
        }
        // Keeps the fade-out animation running even without new frames.
        ui.ctx().request_repaint_after(Duration::from_millis(50));

        let ppp = ui.ctx().pixels_per_point();
        let remaining = ENLARGED_HINT_DURATION - elapsed;
        let opacity = (remaining.as_secs_f32() / ENLARGED_HINT_FADE.as_secs_f32()).min(1.0);
        let text_color = egui::Color32::WHITE.gamma_multiply(opacity);

        let icon_space = if self.look.icons { 22.0 } else { 0.0 };
        let painter = ui.painter().with_clip_rect(rect);
        let wordings: &[&str] = match (self.window.full_screen, self.cameras.len() > 1) {
            (true, _) => &[
                "Esc to go back to the grid, F11 to leave the full screen",
                "Esc to go back",
            ],
            (false, true) => &[
                "Double-click or Esc to go back, ← → for the other cameras",
                "Double-click or Esc to go back to the grid",
                "Esc to go back",
            ],
            (false, false) => &[
                "Double-click or Esc to go back to the grid",
                "Esc to go back",
            ],
        };
        let max_width = rect.width() - 24.0 - 24.0 - icon_space;
        let label = wordings.iter().find_map(|wording| {
            let galley = widgets::single_line(
                ui,
                wording,
                egui::FontId::proportional(13.0),
                text_color,
                f32::INFINITY,
            );
            (galley.size().x <= max_width).then(|| {
                widgets::single_line(
                    ui,
                    wording,
                    egui::FontId::proportional(13.0),
                    text_color,
                    max_width,
                )
            })
        })?;

        let size = egui::vec2(icon_space + label.size().x + 24.0, 32.0);
        let chip = snap_rect(
            egui::Rect::from_min_size(
                egui::pos2(rect.right() - 12.0 - size.x, rect.top() + 12.0),
                size,
            ),
            ppp,
        );
        if avoid
            .iter()
            .flatten()
            .any(|other| other.expand(4.0).intersects(chip))
        {
            return None;
        }
        painter.rect_filled(chip, 6.0, theme::OVERLAY_CHIP.gamma_multiply(opacity));

        let mut x = chip.left() + 12.0;
        if self.look.icons {
            widgets::paint_icon(
                ui,
                theme::ICON_BACK_TO_WINDOW,
                14.0,
                egui::pos2(x + 7.0, chip.center().y),
                text_color,
            );
            x += icon_space;
        }
        widgets::paint_text_left(ui, label, x, chip.center().y, text_color);
        Some(chip)
    }

    /// Screen without cameras: icon, title and where to add them.
    fn paint_empty_state(&self, ui: &egui::Ui, area: egui::Rect) {
        let palette = &self.look.palette;
        let painter = ui.painter();
        let center_x = area.center().x;
        let mut y = area.center().y - 48.0;

        if self.look.icons {
            painter.text(
                snap_pos(egui::pos2(center_x, y), ui.ctx().pixels_per_point()),
                egui::Align2::CENTER_CENTER,
                theme::ICON_VIDEO,
                theme::icon_font(40.0),
                palette.text_secondary,
            );
            y += 48.0;
        }
        painter.text(
            egui::pos2(center_x, y),
            egui::Align2::CENTER_CENTER,
            "No cameras yet",
            theme::semibold(20.0),
            palette.text,
        );
        y += 32.0;
        painter.text(
            egui::pos2(center_x, y),
            egui::Align2::CENTER_CENTER,
            "Use \"Scan network\" in the sidebar to find your cameras,",
            egui::FontId::proportional(14.0),
            palette.text_secondary,
        );
        y += 22.0;
        painter.text(
            egui::pos2(center_x, y),
            egui::Align2::CENTER_CENTER,
            "or \"Add camera\" to enter the address of one.",
            egui::FontId::proportional(14.0),
            palette.text_secondary,
        );
    }

    /// Connection of camera `id`, as shown to the user.
    fn connection(&self, id: &str) -> Connection {
        Connection {
            status: self
                .statuses
                .get(id)
                .copied()
                .unwrap_or(ConnectionStatus::Disconnected),
            failure: self
                .streams
                .get(id)
                .and_then(|stream| *stream.failure.borrow()),
            has_video: self.textures.contains_key(id),
        }
    }

    /// Draws camera `index` in `rect` and tells its `StreamTask` the size at
    /// which it is shown. Returns where the overlays were drawn.
    fn paint_camera(
        &self,
        ui: &egui::Ui,
        index: usize,
        rect: egui::Rect,
        state: TileState,
    ) -> Overlays {
        let camera = &self.cameras[index];
        let key = &camera.id;
        let overlays = self.paint_tile(
            ui,
            rect,
            self.textures.get(key),
            self.connection(key),
            camera.name.as_deref(),
            state,
        );
        self.report_display_size(key, rect.size(), ui.ctx().pixels_per_point());
        overlays
    }

    /// Paints a `Camera_Tile` as a Windows 11 card: dark background with
    /// rounded corners, the latest video drawn 1:1 when it matches the tile
    /// (see `pixel::video_rect`) or fitted keeping its aspect ratio, the camera
    /// name in a label in the bottom-left corner and the connection status
    /// notice (Requirements 2.4, 2.5, 2.6).
    fn paint_tile(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
        texture: Option<&egui::TextureHandle>,
        connection: Connection,
        name: Option<&str>,
        state: TileState,
    ) -> Overlays {
        let palette = &self.look.palette;
        let ppp = ui.ctx().pixels_per_point();
        let painter = ui.painter().with_clip_rect(rect.expand(1.0));
        painter.rect_filled(rect, TILE_ROUNDING, palette.tile_background);

        if let Some(texture) = texture {
            let video = pixel::video_rect(rect, texture.size_vec2(), ppp);
            // The picture only has rounded corners when it reaches the tile's
            // corners; with bars it sits inside them.
            let covers_tile =
                video.width() >= rect.width() - 2.0 && video.height() >= rect.height() - 2.0;
            let mut shape = egui::epaint::RectShape::filled(
                video,
                if covers_tile { TILE_ROUNDING } else { 0.0 },
                egui::Color32::WHITE,
            );
            shape.fill_texture_id = texture.id();
            shape.uv = state.view;
            painter.add(shape);
        }

        // Status notices: distinct from each other and from normal video, which
        // gets no notice (Requirements 2.5, 2.6). Over a frozen video, the
        // video is darkened so the notice stands out.
        let Connection {
            status, failure, ..
        } = connection;
        let has_video = texture.is_some();
        let dim = |painter: &egui::Painter| {
            painter.rect_filled(rect, TILE_ROUNDING, egui::Color32::from_black_alpha(140));
        };
        let pill = match grid::status_indicator(status) {
            grid::IndicatorKind::None => {
                if has_video {
                    None
                } else {
                    // Connected, but the first frame has not arrived yet.
                    paint_status_pill(ui, &painter, rect, "Connecting…", None, true)
                }
            }
            grid::IndicatorKind::Reconnecting => {
                if has_video {
                    dim(&painter);
                }
                // A spinner while waiting may be enough; a still, red dot when
                // the user has to fix something.
                let failure = failure.unwrap_or(StreamFailure::Interrupted);
                let (color, spinner) = if failure.needs_user() {
                    (theme::CRITICAL, false)
                } else {
                    (theme::CAUTION, true)
                };
                paint_status_pill(ui, &painter, rect, failure.label(), Some(color), spinner)
            }
            grid::IndicatorKind::Disconnected if has_video => {
                dim(&painter);
                paint_status_pill(
                    ui,
                    &painter,
                    rect,
                    "Disconnected",
                    Some(theme::CRITICAL),
                    false,
                )
            }
            grid::IndicatorKind::Disconnected => {
                // Initial state: the first connection is still in progress.
                paint_status_pill(ui, &painter, rect, "Connecting…", None, true)
            }
        };

        let name_chip = name.and_then(|name| {
            let live = has_video && status == ConnectionStatus::Connected;
            paint_name_chip(ui, &painter, rect, name, live, pill)
        });

        // The tile being dragged stays in place, dimmed.
        if state.dimmed {
            painter.rect_filled(rect, TILE_ROUNDING, egui::Color32::from_black_alpha(120));
        }

        // Border: exactly one physical pixel, a little more visible under the
        // pointer, and in the accent color on the tile a drag would drop on.
        if state.drop_target {
            painter.rect_filled(rect, TILE_ROUNDING, palette.accent.gamma_multiply(0.18));
            painter.rect_stroke(
                snap_rect(rect, ppp).shrink(1.0 / ppp),
                TILE_ROUNDING,
                egui::Stroke::new(2.0 / ppp, palette.accent),
            );
        } else {
            let color = if state.hovered {
                palette.tile_border_hover
            } else {
                palette.tile_border
            };
            painter.rect_stroke(
                border_rect(rect, ppp),
                TILE_ROUNDING,
                hairline_stroke(ppp, color),
            );
        }

        Overlays {
            status: pill,
            name: name_chip,
        }
    }

    /// Applies the `from`/`to` position swap to `self.cameras` and, if the
    /// order actually changed, takes the new order to the library and saves it
    /// (Requirements 4.4, 5.1). If `to` is invalid or equal to `from`,
    /// `grid::reorder` already returns the original list unchanged and no write
    /// is triggered.
    fn apply_reorder(&mut self, from: usize, to: usize) {
        let (reordered, changed) = reorder_and_should_persist(&self.cameras, from, to);
        self.cameras = reordered;

        if changed {
            let position: HashMap<&str, usize> = self
                .cameras
                .iter()
                .enumerate()
                .map(|(index, camera)| (camera.id.as_str(), index))
                .collect();
            self.library.data.cameras.sort_by_key(|camera| {
                position
                    .get(camera.id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
            self.persist_library();
        }
    }

    /// Queues the write of the camera library, without blocking the UI thread
    /// (Requirement 5.1); failures are logged, without interrupting the app
    /// (Requirement 5.7). See `store::LibraryWriter`.
    fn persist_library(&self) {
        self.library_writer.save(self.library.data.clone());
    }

    /// Camera name for messages (or the address, if it has no name).
    fn camera_label(&self, id: &str) -> String {
        self.library
            .data
            .cameras
            .iter()
            .find(|camera| camera.id == id)
            .map(|camera| camera.name.clone().unwrap_or_else(|| camera.address()))
            .unwrap_or_default()
    }

    fn open_edit_dialog(&mut self, id: &str) {
        if let Some(camera) = self
            .library
            .data
            .cameras
            .iter()
            .find(|camera| camera.id == id)
        {
            let own = self.library.own.get(id);
            self.dialog = Some(Dialog::Camera(CameraForm::edit(camera, own)));
        }
    }

    /// Shows a message: a success as a short toast, an error in the notice bar.
    /// A new toast replaces the one on screen.
    fn show_notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        let text = text.into();
        match kind {
            NoticeKind::Success => {
                self.toast = Some(Toast {
                    text,
                    since: Instant::now(),
                });
            }
            NoticeKind::Error => self.notice = Some(Notice { text }),
        }
    }

    /// Runs a command from the command bar.
    fn run_command(&mut self, command: Command) {
        let defaults = &self.library.data.scan;
        match command {
            Command::AddCamera => self.dialog = Some(Dialog::Camera(CameraForm::new(defaults))),
            Command::Scan => self.dialog = Some(Dialog::Scan(ScanDialog::new(defaults))),
            Command::SharedLogin => {
                self.dialog = Some(Dialog::SharedLogin(LoginForm::new(
                    self.library.shared.as_ref(),
                )));
            }
            Command::Import => self.import_file(),
            Command::Export => self.export_file(),
            Command::Refresh => {
                self.refresh_streams();
                self.show_notice(NoticeKind::Success, "Reconnecting all cameras.");
            }
            Command::FullScreen => self.toggle_full_screen(),
            Command::Quit => self.window.pending.push_back(Request::Quit),
        }
    }

    /// Turns "Start with Windows" on or off.
    fn set_start_with_windows(&mut self, on: bool) {
        match (self.startup.set)(on) {
            Ok(()) if on => self.show_notice(
                NoticeKind::Success,
                "The app will start with Windows, in the background: only its icon next to the clock.",
            ),
            Ok(()) => {
                self.show_notice(NoticeKind::Success, "The app will not start with Windows.")
            }
            Err(err) => self.show_notice(
                NoticeKind::Error,
                format!("\"Start with Windows\" was not changed: {err}"),
            ),
        }
    }

    /// "Import": picks a camera file (the `cameras.json` format) and merges its
    /// cameras into the library.
    fn import_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import cameras")
            .add_filter("JSON", &["json"])
            .pick_file()
        else {
            return;
        };
        match import::load_import_file(&path) {
            Ok(outcome) => {
                let had_shared = self.library.shared.is_some();
                let merge = store::merge_imported(
                    &mut self.library.data,
                    &outcome.cameras,
                    &outcome.logins,
                    &mut self.library.shared,
                );
                let mut problems = Vec::new();
                if merge.shared_defined {
                    if let Some(shared) = &self.library.shared {
                        if let Err(err) = credentials::save_shared(shared) {
                            problems.push(err);
                        }
                    }
                }
                for (id, login) in merge.own {
                    if let Err(err) = credentials::save_for_camera(&id, &login) {
                        problems.push(err);
                    }
                    self.library.own.insert(id, login);
                }
                self.persist_library();
                self.rebuild_cameras();

                if let Some(problem) = problems.first() {
                    self.show_notice(
                        NoticeKind::Error,
                        format!("Cameras imported, but the login was not saved: {problem}"),
                    );
                } else {
                    let mut text = format!("{} camera(s) imported", merge.added);
                    if merge.duplicates > 0 {
                        text.push_str(&format!(", {} were already in the list", merge.duplicates));
                    }
                    if outcome.rejected_count > 0 {
                        text.push_str(&format!(", {} invalid entry(ies)", outcome.rejected_count));
                    }
                    if outcome.truncated {
                        text.push_str(", the rest did not fit (64 at a time)");
                    }
                    if merge.shared_defined && !had_shared {
                        text.push_str(". The login from the URLs became the default login");
                    }
                    if merge.need_login > 0 {
                        text.push_str(&format!(
                            ". {} camera(s) need their own login: enter it in \"Edit…\"",
                            merge.need_login
                        ));
                    }
                    text.push('.');
                    self.show_notice(NoticeKind::Success, text);
                }
            }
            Err(err) => self.show_notice(NoticeKind::Error, format!("Could not import: {err}")),
        }
    }

    /// Applies what the user confirmed in a dialog.
    fn apply_dialog_action(&mut self, action: DialogAction) {
        match action {
            DialogAction::None => return,
            DialogAction::Close => {}
            DialogAction::SaveCamera { camera, own } => {
                let id = camera.id.clone();
                let label = camera.name.clone().unwrap_or_else(|| camera.address());
                let login_saved = match &own {
                    Some(login) => credentials::save_for_camera(&id, login),
                    None => credentials::delete_for_camera(&id),
                };
                match own {
                    Some(login) => {
                        self.library.own.insert(id.clone(), login);
                    }
                    None => {
                        self.library.own.remove(&id);
                    }
                }

                let cameras = &mut self.library.data.cameras;
                let edited = match cameras.iter_mut().find(|existing| existing.id == id) {
                    Some(existing) => {
                        let moved = !existing.same_stream(&camera);
                        *existing = camera;
                        Some(moved)
                    }
                    None => {
                        cameras.push(camera);
                        None
                    }
                };
                // New address: the last frame and status belonged to the old
                // camera.
                if edited == Some(true) {
                    self.textures.remove(&id);
                    self.statuses.remove(&id);
                }
                self.persist_library();
                self.rebuild_cameras();

                match login_saved {
                    Err(err) => self.show_notice(
                        NoticeKind::Error,
                        format!("\"{label}\" was saved, but the login was not: {err}"),
                    ),
                    Ok(()) if edited.is_some() => {
                        self.show_notice(NoticeKind::Success, format!("\"{label}\" updated."))
                    }
                    Ok(()) => self.show_notice(NoticeKind::Success, format!("\"{label}\" added.")),
                }
            }
            DialogAction::SaveSharedLogin(login) => match credentials::save_shared(&login) {
                Ok(()) => {
                    self.library.shared = Some(login);
                    self.rebuild_cameras();
                    self.show_notice(
                        NoticeKind::Success,
                        "Default login saved to the Windows Credential Manager.",
                    );
                }
                Err(err) => {
                    self.show_notice(NoticeKind::Error, format!("The login was not saved: {err}"));
                    return;
                }
            },
            DialogAction::AddCameras { cameras, scan } => {
                let added = cameras.len();
                self.library.data.cameras.extend(cameras);
                self.library.data.scan = scan;
                self.persist_library();
                self.rebuild_cameras();
                self.show_notice(NoticeKind::Success, format!("{added} camera(s) added."));
            }
            DialogAction::RemoveCamera(id) => {
                let label = self.camera_label(&id);
                self.library.data.cameras.retain(|camera| camera.id != id);
                if self.library.own.remove(&id).is_some() {
                    if let Err(err) = credentials::delete_for_camera(&id) {
                        tracing::warn!(error = %err, "the removed camera's own login was not deleted from the vault");
                    }
                }
                self.persist_library();
                self.rebuild_cameras();
                self.show_notice(NoticeKind::Success, format!("\"{label}\" removed."));
            }
        }
        self.dialog = None;
    }

    /// Notice bar (Windows 11 InfoBar) at the top of the content area: the
    /// missing default login or the last error. It stays until closed;
    /// confirmations are toasts instead (see `draw_toast`). The text wraps
    /// inside the space left by the icon and the button, so nothing overlaps at
    /// any window width.
    fn draw_notice_bar(&mut self, ctx: &egui::Context) {
        let palette = self.look.palette;
        let icons = self.look.icons;
        let missing_login = self.library.missing_shared_login();
        if self.notice.is_none() && !missing_login {
            return;
        }

        let ppp = ctx.pixels_per_point();
        let skin = widgets::Skin {
            palette: &palette,
            icons,
        };
        let mut define_login = false;
        let mut dismiss = false;
        let _bar = egui::TopBottomPanel::top("notice_bar")
            .frame(
                egui::Frame::none()
                    .fill(self.panel_fill())
                    .inner_margin(egui::Margin {
                        left: GAP,
                        right: GAP,
                        top: GAP,
                        bottom: 0.0,
                    }),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.add_enabled_ui(self.dialog.is_none(), |ui| {
                    let (text, fill, icon, icon_color) = match &self.notice {
                        Some(notice) => (
                            notice.text.as_str(),
                            palette.notice_error,
                            theme::ICON_WARNING,
                            palette.critical_text,
                        ),
                        None => (
                            "Set the default login so the app can connect to the cameras.",
                            palette.notice_info,
                            theme::ICON_INFO,
                            palette.accent,
                        ),
                    };
                    let has_error = self.notice.is_some();
                    egui::Frame::none()
                        .fill(fill)
                        .stroke(hairline_stroke(ppp, palette.control_stroke))
                        .rounding(4.0)
                        .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.horizontal(|ui| {
                                if icons {
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(16.0, 16.0),
                                        egui::Sense::hover(),
                                    );
                                    widgets::paint_icon(ui, icon, 16.0, rect.center(), icon_color);
                                }
                                // The button on the right has a known width; the
                                // text gets all the rest and wraps inside it.
                                let button_width = if has_error { 32.0 } else { 104.0 };
                                let text_width =
                                    (ui.available_width() - button_width - 8.0).max(40.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(text_width, 0.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_width(text_width);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(text).color(palette.text),
                                            )
                                            .wrap(),
                                        );
                                    },
                                );
                                if has_error {
                                    let close = widgets::icon_button(
                                        ui,
                                        &skin,
                                        theme::ICON_CLOSE,
                                        "x",
                                        32.0,
                                        false,
                                        false,
                                    )
                                    .on_hover_text("Close");
                                    if close.clicked() {
                                        dismiss = true;
                                    }
                                } else if ui
                                    .add_sized([button_width, 32.0], egui::Button::new("Set login"))
                                    .clicked()
                                {
                                    define_login = true;
                                }
                            });
                        });
                });
            });

        probe!(self.probe, "notice", _bar.response.rect);
        if dismiss {
            self.notice = None;
        }
        if define_login {
            self.run_command(Command::SharedLogin);
        }
    }

    /// Toast: a short confirmation popup, centered at the bottom of the
    /// content area (not of the window: it never covers the sidebar), over
    /// everything else. It fades in, stays for `TOAST_DURATION` and fades out
    /// by itself; it does not take clicks, so it never gets in the way of the
    /// tiles under it.
    fn draw_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else {
            return;
        };
        let Some(opacity) = toast_opacity(toast.since.elapsed()) else {
            self.toast = None;
            return;
        };

        let palette = self.look.palette;
        let icons = self.look.icons;
        let ppp = ctx.pixels_per_point();
        let content = self.content_rect;
        // Never wider than the content area, whatever the window size.
        let max_width = TOAST_MAX_WIDTH.min((content.width() - 4.0 * GAP).max(120.0));
        let _shown = egui::Area::new(egui::Id::new("simple_rtsp_viewer_toast"))
            .order(egui::Order::Tooltip)
            .pivot(egui::Align2::CENTER_BOTTOM)
            .fixed_pos(snap_pos(
                egui::pos2(content.center().x, content.bottom() - 2.0 * GAP),
                ppp,
            ))
            .interactable(false)
            .show(ctx, |ui| {
                // One opacity for everything drawn in the toast (background,
                // shadow, icon and text).
                ui.set_opacity(opacity);
                egui::Frame::none()
                    .fill(palette.dialog_background)
                    .stroke(hairline_stroke(ppp, palette.control_stroke))
                    .rounding(8.0)
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 4.0),
                        blur: 16.0,
                        spread: 0.0,
                        color: egui::Color32::from_black_alpha(70),
                    })
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_max_width(max_width);
                        ui.horizontal(|ui| {
                            if icons {
                                ui.label(
                                    egui::RichText::new(theme::ICON_SUCCESS)
                                        .font(theme::icon_font(16.0))
                                        .color(palette.success_text),
                                );
                            }
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&toast.text).color(palette.text),
                                )
                                .wrap(),
                            );
                        });
                    });
            });
        probe!(self.probe, "toast", _shown.response.rect);

        // Keeps the fade animation running while nothing else repaints.
        ctx.request_repaint_after(Duration::from_millis(16));
    }

    /// Open dialog, over the darkened rest of the window.
    fn draw_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };

        // Darkens the window behind the dialog, above the panels and below the
        // egui windows.
        let screen = ctx.screen_rect();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::PanelResizeLine,
            egui::Id::new("dialog_scrim"),
        ))
        .rect_filled(screen, 0.0, egui::Color32::from_black_alpha(110));

        let env = DialogEnv {
            palette: &self.look.palette,
            shared: self.library.shared.as_ref(),
            cameras: &self.library.data.cameras,
            probe: &self.probe,
        };
        let action = dialog.show(ctx, &env);
        self.apply_dialog_action(action);
    }

    /// Panel background: transparent with Mica, the theme color without it.
    fn panel_fill(&self) -> egui::Color32 {
        if self.look.mica {
            egui::Color32::TRANSPARENT
        } else {
            self.look.palette.window_background
        }
    }
}

impl eframe::App for SimpleRtspViewerApp {
    /// Color the window is cleared with before each frame: transparent with
    /// Mica (so the effect shows), the theme background color without it.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.look.mica {
            [0.0; 4]
        } else {
            self.look
                .palette
                .window_background
                .to_normalized_gamma_f32()
        }
    }

    /// Main UI loop, called on every `eframe` frame. Drains the pending events
    /// of each camera, redraws the interface (handling drag-and-drop) and
    /// requests an immediate repaint, to keep the video display responsive even
    /// without user interaction (Requirements 2.4, 2.7, 3.5).
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.sync_theme(ctx, frame);
        self.handle_window(ctx);
        let received_update = self.ui(ctx);
        self.schedule_repaint(ctx, received_update);
    }

    /// Called before each frame, with the input it will get.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if self.window.resizing.is_some() && !shell::main_button_down() {
            miniplayer::release_button(ctx, raw_input);
        }
    }
}

// ---------------------------------------------------------------------------
// Window modes: full app, miniplayer, background
// ---------------------------------------------------------------------------

impl SimpleRtspViewerApp {
    /// Connects the notification area icon. Without it (in tests) the window
    /// stays in the full app mode and its close button closes the app.
    ///
    /// Puts the window where it was in the previous run, unseen (cloaked) until
    /// it is in place, with the last steps of a change of mode. An app starting
    /// in the background keeps it hidden.
    pub fn with_shell(mut self, shell: Arc<Shell>) -> Self {
        self.window.shell = Some(shell);
        let saved = self
            .library
            .data
            .preferences
            .window
            .filter(SavedWindow::is_usable);
        let Some(window) = self.window.handle() else {
            return self;
        };
        self.window.full_placement = saved.map(Placement::from_saved);
        if self.window.mode == Mode::Hidden {
            self.window.transition = Some(Step::Start);
        } else if saved.is_some() {
            self.window.transition = Some(Step::Place);
        }
        window.set_cloaked(self.window.transition.is_some());
        self
    }

    /// Runs once per frame: every `PREFERENCES_INTERVAL`, saves the remembered
    /// choices that changed.
    fn remember_preferences(&mut self, now: Instant) {
        if now >= self.preferences_check_at {
            self.preferences_check_at = now + PREFERENCES_INTERVAL;
            self.save_preferences();
        }
    }

    /// Saves the volume, the sidebar and the windows, if any changed.
    fn save_preferences(&mut self) {
        let saved = &self.library.data.preferences;
        let current = Preferences {
            volume_percent: store::volume_to_percent(self.audio.volume),
            muted: self.audio.muted,
            sidebar_collapsed: self.sidebar_collapsed,
            window: self.window_to_remember().or(saved.window),
            miniplayer: self.miniplayer_to_remember().or(saved.miniplayer),
            miniplayer_width: self.window.mini_width.or(saved.miniplayer_width),
        };
        if current != *saved {
            self.library.data.preferences = current;
            self.persist_library();
        }
    }

    /// Size and position of the full app window, while it shows as one: not as
    /// the miniplayer, in full screen, minimized or on its way to another mode.
    fn window_to_remember(&self) -> Option<SavedWindow> {
        let window = &self.window;
        let settled = window.mode == Mode::Full
            && window.layout == Mode::Full
            && window.transition.is_none()
            && !window.full_screen
            && !window.full_screen_applied;
        if !settled {
            return None;
        }
        window.handle()?.placement()?.to_saved()
    }

    /// Where the user left the miniplayer, while it is open and once they moved
    /// it: until then it keeps opening in the corner, on the screen in use.
    fn miniplayer_to_remember(&self) -> Option<PixelRect> {
        let window = &self.window;
        let settled =
            window.mode == Mode::Mini && window.layout == Mode::Mini && window.transition.is_none();
        if !settled {
            return None;
        }
        window
            .handle()?
            .rect()
            .filter(|rect| Some(*rect) != window.mini_placed)
    }

    /// Runs once per frame, before drawing: turns the close button into
    /// hiding, collects the requests from the notification area icon and
    /// advances the change of mode in progress, one step per frame.
    fn handle_window(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        if close_requested && !self.window.quitting && self.window.handle().is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.window.pending.push_back(Request::Hide);
            self.tell_about_background();
        }
        if let Some(shell) = &self.window.shell {
            self.window.pending.extend(shell.take_requests());
        }

        if let Some(step) = self.window.transition {
            self.run_step(step);
        } else if let Some(request) = self.window.pending.pop_front() {
            self.apply_request(ctx, request);
        }
        if self.window.transition.is_some() || !self.window.pending.is_empty() {
            ctx.request_repaint();
        }
    }

    /// Starts what `request` asks for. Going to the full app or to the
    /// miniplayer takes the steps of `Step`, one per frame; hiding and quitting
    /// happen at once.
    fn apply_request(&mut self, ctx: &egui::Context, request: Request) {
        let window = self.window.handle();
        let Some(target) = window_mode::next_mode(self.window.mode, request) else {
            self.save_preferences();
            self.window.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        };

        if target != Mode::Full && self.window.full_screen {
            // Leaves the full screen first, unseen: the window gets its own size
            // and title bar back at the end of this frame, and the request goes
            // on in the next one.
            if let Some(window) = window {
                window.set_cloaked(true);
            }
            self.window.full_screen = false;
            self.window.pending.push_front(request);
            return;
        }
        // Where the window is now, before it changes.
        self.save_preferences();

        if target == Mode::Hidden {
            // The streams close before the window hides: eframe runs no frame
            // while it is hidden.
            self.set_mode(Mode::Hidden);
            if let Some(window) = window {
                window.hide();
                window.set_cloaked(false);
            }
            return;
        }

        if target == self.window.mode && target == self.window.layout {
            // Already showing (the icon may have shown it cloaked): just bring
            // it forward.
            if let Some(window) = window {
                window.set_cloaked(false);
                window.focus();
            }
            return;
        }

        let Some(window) = window else {
            // No window to restyle (tests): only the mode changes.
            self.set_mode(target);
            self.window.layout = target;
            return;
        };
        // Step::Style, right away.
        window.set_cloaked(true);
        // A placement still waiting is the saved one: the app started in the
        // background and has not shown the full window yet.
        let waiting = self.window.full_placement.is_some();
        if self.window.layout == Mode::Full && target == Mode::Mini && !waiting {
            self.window.full_placement = window.placement();
        }
        if target != self.window.layout {
            let mini = target == Mode::Mini;
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(!mini));
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if mini {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
            let [width, height] = if mini {
                window_mode::mini_window_size(window_mode::MINI_MIN_WIDTH)
            } else {
                FULL_MIN_SIZE
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                width, height,
            )));
        }
        self.set_mode(target);
        self.window.transition = Step::Style.next();
    }

    /// Runs one step of the change of mode in progress (see `Step`).
    fn run_step(&mut self, step: Step) {
        let Some(window) = self.window.handle() else {
            self.window.transition = None;
            return;
        };
        match step {
            Step::Style | Step::Start => {}
            Step::Vanish => {
                window.hide();
                window.set_cloaked(false);
            }
            Step::Place => {
                match self.window.mode {
                    Mode::Mini => {
                        self.window.mini_placed = self.miniplayer_rect();
                        if let Some(rect) = self.window.mini_placed {
                            window.set_rect(rect);
                        }
                    }
                    Mode::Full => {
                        if let Some(placement) = self.window.full_placement.take() {
                            window.set_placement(&placement);
                            self.window.placed = Some(placement);
                        }
                    }
                    Mode::Hidden => {}
                }
                self.window.layout = self.window.mode;
            }
            Step::Reveal => {
                // On a screen with another scale, moving the window there also
                // resized it: now that it is there, the size sticks.
                if let Some(placed) = self.window.placed.take() {
                    let now = window.placement().and_then(Placement::to_saved);
                    if now != placed.to_saved() {
                        window.set_placement(&placed);
                    }
                }
                if self.window.mode == Mode::Mini {
                    if let Some(placed) = self.window.mini_placed {
                        if window.rect() != Some(placed) {
                            window.set_rect(placed);
                        }
                    }
                    // Where it really is, whatever Windows made of the size.
                    self.window.mini_placed = window.rect();
                }
                window.set_cloaked(false);
                window.focus();
            }
        }
        self.window.transition = step.next();
    }

    /// Where the miniplayer opens: where the user left it, if that is still on a
    /// screen, or the corner of the screen where the icon was clicked.
    fn miniplayer_rect(&self) -> Option<PixelRect> {
        let left_at = self.library.data.preferences.miniplayer;
        let width = self.library.data.preferences.miniplayer_width;
        left_at
            .and_then(|last| {
                let (area, scale) = shell::work_area_at(last)?;
                Some(window_mode::mini_window_rect_at(last, area, scale, width))
            })
            .or_else(|| {
                let (area, scale) = shell::work_area_under_pointer()?;
                Some(window_mode::mini_window_rect(area, scale, width))
            })
    }

    /// Follows the pointer while the user drags the border of the miniplayer.
    fn resize_miniplayer(&mut self, ctx: &egui::Context, drag: Option<BorderDrag>) {
        let window = self.window.handle();
        match drag {
            None => self.window.resizing = None,
            Some(BorderDrag::Continue) => {}
            Some(BorderDrag::Start(grip, pressed)) => {
                self.window.resizing = window.and_then(Window::rect).and_then(|start| {
                    let (work_area, scale) = shell::work_area_at(start)?;
                    let pressed = pressed.to_vec2() * ctx.pixels_per_point();
                    Some(Resize {
                        grip,
                        start,
                        from: [
                            start.left + pressed.x.round() as i32,
                            start.top + pressed.y.round() as i32,
                        ],
                        work_area,
                        scale,
                    })
                });
            }
        }
        let (Some(resize), Some(window)) = (self.window.resizing, window) else {
            return;
        };
        ctx.set_cursor_icon(resize.grip.cursor());
        if let Some(pointer) = shell::pointer() {
            let (rect, width) = resize.to(pointer);
            if window.rect() != Some(rect) {
                window.set_rect(rect);
                self.window.mini_width = Some(width);
            }
        }
    }

    /// Switches the mode, opening and closing streams and sound to match.
    fn set_mode(&mut self, mode: Mode) {
        if self.window.mode != mode {
            self.window.mode = mode;
            self.sync_streams();
            self.sync_audio();
        }
    }

    /// The first time the window is closed, tells the user that the app keeps
    /// running in the notification area and how to get it back.
    fn tell_about_background(&mut self) {
        if self.library.data.background_notice_shown {
            return;
        }
        if let Some(shell) = &self.window.shell {
            shell.notify(
                "Simple RTSP Viewer is still running",
                "Click its icon to open it again, or right-click it for the miniplayer. \
                 To close the app, right-click the miniplayer or use Quit in the sidebar.",
            );
        }
        self.library.data.background_notice_shown = true;
        self.persist_library();
    }

    /// The miniplayer: a title strip and the priority camera's video, filling
    /// the window.
    fn draw_miniplayer(&mut self, ctx: &egui::Context) {
        let panel = egui::Frame::none().fill(self.panel_fill());
        let mut header_actions = Vec::new();
        let mut chosen = None;
        let mut border_drag = None;
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            let ppp = ui.ctx().pixels_per_point();
            let area = ui.max_rect();
            probe!(self.probe, "container:mini", area);
            let header = egui::Rect::from_min_size(
                area.min,
                egui::vec2(area.width(), window_mode::MINI_HEADER_HEIGHT),
            );
            let video = snap_rect(
                egui::Rect::from_min_max(
                    egui::pos2(area.left() + MINI_GAP, header.bottom()),
                    egui::pos2(area.right() - MINI_GAP, area.bottom() - MINI_GAP),
                ),
                ppp,
            );

            let priority = self
                .miniplayer_camera()
                .and_then(|camera| self.cameras.iter().position(|c| c.id == camera.id));
            let label = priority.map(|index| {
                let camera = &self.cameras[index];
                let name = camera
                    .name
                    .clone()
                    .unwrap_or_else(|| self.camera_label(&camera.id));
                (name, self.connection(&camera.id))
            });
            let skin = widgets::Skin {
                palette: &self.look.palette,
                icons: self.look.icons,
            };
            let strip;
            (header_actions, strip) = miniplayer::header(
                ui,
                &skin,
                header,
                label
                    .as_ref()
                    .map(|(name, connection)| (name.as_str(), *connection)),
                &self.probe,
            );

            // Right-click, anywhere: another camera for the miniplayer, opening
            // the app and closing it.
            let choices: Vec<(&str, String)> = self
                .cameras
                .iter()
                .map(|camera| (camera.id.as_str(), self.camera_label(&camera.id)))
                .collect();
            let current = priority.map(|index| self.cameras[index].id.as_str());
            let mut menu = |target: &egui::Response| {
                target.context_menu(|ui| {
                    if let Some(action) = miniplayer::menu(ui, &choices, current, &self.probe) {
                        chosen = Some(action);
                    }
                });
            };
            menu(&strip);
            // With the space around the video, to reach the border.
            let response = ui.interact(
                egui::Rect::from_min_max(header.left_bottom(), area.max),
                ui.id().with("mini_video"),
                egui::Sense::click_and_drag(),
            );
            border_drag =
                miniplayer::drag(area, &strip).or_else(|| miniplayer::drag(area, &response));
            if video.width() <= 0.0 || video.height() <= 0.0 {
                return;
            }
            if response.double_clicked() {
                header_actions.push(HeaderAction::OpenApp);
            }
            menu(&response);
            let Some(index) = priority else {
                return;
            };
            // The name is already in the strip: the tile shows only the status.
            let camera = &self.cameras[index];
            self.paint_tile(
                ui,
                video,
                self.textures.get(&camera.id),
                self.connection(&camera.id),
                None,
                TileState {
                    hovered: false,
                    drop_target: false,
                    dimmed: false,
                    view: zoom::full_view(),
                },
            );
            self.report_display_size(&camera.id, video.size(), ppp);
            probe!(self.probe, "mini:video", video);
        });
        self.resize_miniplayer(ctx, border_drag);

        match chosen {
            Some(MenuAction::Show(id)) => self.set_miniplayer_camera(id),
            Some(MenuAction::OpenApp) => self.window.pending.push_back(Request::ShowFull),
            Some(MenuAction::Quit) => self.window.pending.push_back(Request::Quit),
            None => {}
        }
        for action in header_actions {
            self.window.pending.push_back(match action {
                HeaderAction::OpenApp => Request::ShowFull,
                HeaderAction::Hide => Request::Hide,
            });
        }
    }
}

impl SimpleRtspViewerApp {
    /// Draws one frame of the interface, from the cameras' events to the
    /// dialogs. Returns whether a frame or a status change arrived. Separate
    /// from `update` (which also follows the system theme) so the layout tests
    /// can run it without a window.
    ///
    /// In full screen only the content is drawn, with the dialogs and toasts.
    ///
    /// Order matters: the panels take their space from the window in the order
    /// they are drawn (the sidebar first, then the notice bar, then what is
    /// left for the content), and the dialog and the toast are drawn last, over
    /// everything.
    fn ui(&mut self, ctx: &egui::Context) -> bool {
        let received_update = self.drain_camera_events(ctx);
        self.recover_audio(Instant::now());
        self.remember_preferences(Instant::now());
        self.show_reports();
        if self.window.mode == Mode::Mini {
            self.draw_miniplayer(ctx);
            return received_update;
        }
        self.handle_shortcuts(ctx);
        if !self.window.full_screen {
            self.draw_sidebar(ctx);
            self.draw_notice_bar(ctx);
        }
        self.draw_content(ctx);
        // After the content, which sees the open dialog and stays inactive in
        // this frame even if the dialog closes now (e.g. Esc belongs only to the
        // dialog).
        self.draw_dialog(ctx);
        self.draw_toast(ctx);
        self.apply_full_screen(ctx);
        received_update
    }

    fn schedule_repaint(&self, ctx: &egui::Context, received_update: bool) {
        // Avoids a continuous repaint busy-loop (which would keep CPU/GPU
        // always busy, against Requirements 7.2/7.3). egui already schedules an
        // immediate repaint in response to user interaction (e.g.
        // drag-and-drop); here we only make sure the video channels are drained
        // periodically: if some event arrived in this frame, schedule an
        // immediate repaint to keep up with the stream; otherwise, poll at a
        // modest rate (slower when no camera is connected).
        if received_update {
            ctx.request_repaint();
        } else {
            let any_connected = self
                .statuses
                .values()
                .any(|status| *status == ConnectionStatus::Connected);
            let poll_interval = if any_connected {
                std::time::Duration::from_millis(33)
            } else {
                std::time::Duration::from_millis(250)
            };
            ctx.request_repaint_after(poll_interval);
        }
    }
}

mod tasks;
use tasks::{PictureUse, Reports};

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::CameraAuth;

    fn camera(url: &str) -> Camera {
        Camera {
            id: url.to_string(),
            rtsp_url: url.to_string(),
            name: None,
            substream_url: None,
        }
    }

    fn stored(id: &str, main_path: &str, sub_path: Option<&str>) -> store::StoredCamera {
        // Port 1 on localhost: without a server, the StreamTasks just keep
        // trying to connect.
        store::StoredCamera {
            id: id.to_string(),
            name: None,
            host: "127.0.0.1".to_string(),
            port: 1,
            main_path: main_path.to_string(),
            sub_path: sub_path.map(str::to_string),
            auth: CameraAuth::None,
        }
    }

    /// Test app with the given library, inside a tokio runtime.
    fn with_app(cameras: Vec<store::StoredCamera>, test: impl FnOnce(&mut SimpleRtspViewerApp)) {
        let runtime = tokio::runtime::Runtime::new().expect("failed to create the test runtime");
        let guard = runtime.enter();
        let handle = StreamManagerHandle::new();
        let library = CameraLibrary {
            path: std::env::temp_dir().join("library_ui_test_unused.json"),
            data: store::StoreData {
                cameras,
                scan: store::ScanSettings::default(),
                ..store::StoreData::default()
            },
            shared: None,
            own: HashMap::new(),
        };
        let mut app = SimpleRtspViewerApp::new(library, handle.clone(), Mode::Full);
        // Never open the real audio device in tests, nor change how Windows
        // starts.
        app.audio.open = || Ok(AudioOutput::detached(48_000));
        app.startup = StartupOption {
            is_on: || false,
            set: |_| Err("not in tests".to_owned()),
        };
        // Also stops the streams when the test fails: dropping the runtime
        // waits for them, so the failure would hang the whole suite.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&mut app)));
        drop(app);
        runtime.block_on(handle.shutdown());
        drop(guard);
        runtime.shutdown_timeout(Duration::from_secs(2));
        if let Err(failure) = result {
            std::panic::resume_unwind(failure);
        }
    }

    #[test]
    fn display_size_is_the_exact_tile_size_in_even_physical_pixels() {
        // 300x170 points on a screen with 1.5 scale = 450x255 pixels: never
        // larger than the tile, even numbers -> 450x254.
        assert_eq!(
            display_size_for(egui::vec2(300.0, 170.0), 1.5),
            DisplaySize {
                width: 450,
                height: 254
            }
        );
        // An exact size does not change.
        assert_eq!(
            display_size_for(egui::vec2(640.0, 352.0), 1.0),
            DisplaySize {
                width: 640,
                height: 352
            }
        );
        // A tile slightly short of a whole pixel does not round up: the frame
        // would then be larger than the tile and have to be resampled.
        assert_eq!(
            display_size_for(egui::vec2(640.9, 360.9), 1.0),
            DisplaySize {
                width: 640,
                height: 360
            }
        );
        // An empty tile (minimized window) still asks for at least 2x2.
        assert_eq!(
            display_size_for(egui::vec2(0.0, 0.0), 1.0),
            DisplaySize {
                width: 2,
                height: 2
            }
        );
    }

    fn open_url(app: &SimpleRtspViewerApp, id: &str) -> String {
        app.streams[id].url.clone()
    }

    #[test]
    fn enlarged_camera_keeps_the_substream_until_high_resolution_is_asked() {
        let cameras = vec![
            stored("a", "/main-a", Some("/sub-a")),
            stored("b", "/main-b", None),
            stored("c", "/main-c", Some("/sub-c")),
        ];
        with_app(cameras, |app| {
            // In the grid: substream when there is one, main stream when not.
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/main-b");

            // Enlarged: still on the substream.
            app.set_enlarged(Some("a".to_string()));
            assert_eq!(app.enlarged_index(), Some(0));
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");

            // High resolution: only camera A switches to the main stream.
            app.set_high_resolution(true);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/main-a");
            assert_eq!(open_url(app, "c"), "rtsp://127.0.0.1:1/sub-c");
            app.set_high_resolution(false);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");

            // Leaving the enlarged view turns high resolution off.
            app.set_high_resolution(true);
            app.set_enlarged(None);
            assert_eq!(app.enlarged_index(), None);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            app.set_enlarged(Some("c".to_string()));
            assert_eq!(open_url(app, "c"), "rtsp://127.0.0.1:1/sub-c");
        });
    }

    #[test]
    fn number_positions_open_switch_and_close_the_enlarged_camera() {
        let cameras = vec![stored("a", "/main-a", None), stored("b", "/main-b", None)];
        with_app(cameras, |app| {
            app.toggle_enlarged_at(0);
            assert_eq!(app.enlarged_index(), Some(0));
            // Another number goes straight to that camera.
            app.toggle_enlarged_at(1);
            assert_eq!(app.enlarged_index(), Some(1));
            // The same number again goes back to the grid.
            app.toggle_enlarged_at(1);
            assert_eq!(app.enlarged_index(), None);
            // A position without a camera does nothing.
            app.toggle_enlarged_at(5);
            assert_eq!(app.enlarged_index(), None);
        });
    }

    /// Runs frames of the interface: one with `keys` pressed, then one without
    /// input. Returns the window commands sent.
    fn press(
        app: &mut SimpleRtspViewerApp,
        ctx: &egui::Context,
        keys: &[egui::Key],
    ) -> Vec<egui::ViewportCommand> {
        let mut commands = Vec::new();
        for events in [
            keys.iter().map(|key| crate::keys::press(*key)).collect(),
            // Released, so the next press is not a repeat.
            keys.iter()
                .map(|key| match crate::keys::press(*key) {
                    egui::Event::Key {
                        key,
                        physical_key,
                        modifiers,
                        ..
                    } => egui::Event::Key {
                        key,
                        physical_key,
                        pressed: false,
                        repeat: false,
                        modifiers,
                    },
                    other => other,
                })
                .collect(),
        ] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 760.0),
                )),
                events,
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                app.ui(ctx);
            });
            for viewport in output.viewport_output.values() {
                commands.extend(viewport.commands.iter().cloned());
            }
        }
        commands
    }

    /// Names of the components drawn in the last frame.
    fn drawn(app: &SimpleRtspViewerApp) -> HashSet<String> {
        app.probe.take().into_iter().map(|(name, _)| name).collect()
    }

    fn three_cameras() -> Vec<store::StoredCamera> {
        ["a", "b", "c"]
            .map(|id| stored(id, &format!("/main-{id}"), None))
            .to_vec()
    }

    /// The app with the Windows fonts, which the interface needs to draw.
    fn drawable(app: &mut SimpleRtspViewerApp) -> egui::Context {
        let ctx = egui::Context::default();
        app.look.icons = theme::install_fonts(&ctx);
        app.apply_theme(&ctx, true);
        ctx
    }

    #[test]
    fn the_arrow_keys_go_around_the_cameras_only_while_one_is_enlarged() {
        use egui::Key::{ArrowLeft, ArrowRight, Num3};
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            press(app, &ctx, &[ArrowRight]);
            assert_eq!(app.enlarged_index(), None);
            press(app, &ctx, &[Num3]);
            assert_eq!(app.enlarged_index(), Some(2));
            press(app, &ctx, &[ArrowRight]);
            assert_eq!(app.enlarged_index(), Some(0));
            press(app, &ctx, &[ArrowLeft]);
            assert_eq!(app.enlarged_index(), Some(2));
        });
    }

    #[test]
    fn the_shortcuts_still_work_after_moving_the_focus_with_tab() {
        use egui::Key::{Enter, Num2, Tab, F5};
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            press(app, &ctx, &[Tab]);
            press(app, &ctx, &[Tab]);
            assert!(ctx.memory(|memory| memory.focused()).is_some());
            press(app, &ctx, &[Num2]);
            assert_eq!(app.enlarged_index(), Some(1));
            assert!(app.toast.is_none());
            press(app, &ctx, &[F5]);
            assert!(app.toast.is_some());

            // Tab reaches the tiles, and Enter enlarges the focused one. Enter is
            // pressed only on a tile: "Import" would open a file picker.
            app.set_enlarged(None);
            let on_a_tile = |ctx: &egui::Context| {
                ctx.memory(|memory| memory.focused())
                    .and_then(|id| ctx.read_response(id))
                    .is_some_and(|response| response.rect.min.x > sidebar::EXPANDED_WIDTH)
            };
            let reached = (0..30).any(|_| {
                press(app, &ctx, &[Tab]);
                on_a_tile(&ctx)
            });
            assert!(reached, "Tab never reaches a camera");
            press(app, &ctx, &[Enter]);
            assert!(app.enlarged.is_some());
        });
    }

    #[test]
    fn full_screen_shows_only_the_video_and_esc_leaves_it_last() {
        use egui::Key::{Escape, Num1, F11};
        let full_screen = |commands: &[egui::ViewportCommand]| {
            commands.iter().find_map(|command| match command {
                egui::ViewportCommand::Fullscreen(on) => Some(*on),
                _ => None,
            })
        };
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            press(app, &ctx, &[]);
            assert!(drawn(app).contains("container:sidebar"));

            assert_eq!(full_screen(&press(app, &ctx, &[F11])), Some(true));
            app.probe.take();
            press(app, &ctx, &[Num1]);
            assert_eq!(app.enlarged_index(), Some(0));
            // The enlarged camera gets the whole screen.
            app.probe.take();
            press(app, &ctx, &[]);
            let rects = app.probe.take();
            assert!(rects.iter().all(|(name, _)| !name.contains("sidebar")));
            let tile = rects.iter().rfind(|(name, _)| name == "tile:enlarged");
            assert_eq!(
                tile.expect("the camera is drawn").1.size(),
                egui::vec2(1280.0, 760.0)
            );

            // Esc: first back to the grid, then out of the full screen.
            assert_eq!(full_screen(&press(app, &ctx, &[Escape])), None);
            assert_eq!(app.enlarged_index(), None);
            assert!(app.window.full_screen);
            assert_eq!(full_screen(&press(app, &ctx, &[Escape])), Some(false));
            app.probe.take();
            press(app, &ctx, &[]);
            assert!(drawn(app).contains("container:sidebar"));
        });
    }

    #[test]
    fn the_wheel_zooms_and_dragging_moves_the_picture() {
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            let image = egui::ColorImage::new([640, 360], egui::Color32::GRAY);
            let texture = ctx.load_texture("test", image, egui::TextureOptions::LINEAR);
            app.textures.insert("a".to_owned(), texture);
            app.set_enlarged(Some("a".to_owned()));

            let mut time = 0.0;
            let mut frame = |app: &mut SimpleRtspViewerApp, events: Vec<egui::Event>| {
                time += 0.1;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 760.0),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    app.ui(ctx);
                });
            };
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let center = egui::pos2(780.0, 380.0);

            frame(app, vec![egui::Event::PointerMoved(center)]);
            frame(app, vec![]);
            frame(
                app,
                vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 400.0),
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            for _ in 0..10 {
                frame(app, vec![]);
            }
            let zoomed = app.zoom.view();
            assert!(zoomed.width() < 0.6, "the wheel did not zoom: {zoomed:?}");

            // Dragging to the left shows what is at the right.
            frame(app, vec![button(center, true)]);
            for step in 1..=5 {
                let pos = center - egui::vec2(20.0 * step as f32, 0.0);
                frame(app, vec![egui::Event::PointerMoved(pos)]);
            }
            frame(app, vec![button(center - egui::vec2(100.0, 0.0), false)]);
            let moved = app.zoom.view();
            assert!(moved.min.x > zoomed.min.x + 0.01, "{zoomed:?} -> {moved:?}");
            assert!((moved.width() - zoomed.width()).abs() < 1e-5);
            assert_eq!(app.enlarged.as_deref(), Some("a"), "a drag is not a click");
        });
    }

    /// Gives camera `id` live video, from a stream with no camera behind.
    /// Returns where the pictures of it are asked for.
    fn go_live(app: &mut SimpleRtspViewerApp, ctx: &egui::Context, id: &str) -> PictureRequests {
        let image = egui::ColorImage::new([640, 360], egui::Color32::GRAY);
        let texture = ctx.load_texture("test", image, egui::TextureOptions::LINEAR);
        app.textures.insert(id.to_owned(), texture);
        app.statuses
            .insert(id.to_owned(), ConnectionStatus::Connected);
        let pictures = PictureRequests::default();
        // The senders are dropped: the receivers keep the last value.
        app.streams.insert(
            id.to_owned(),
            ActiveStream {
                url: format!("rtsp://127.0.0.1:1/main-{id}"),
                frames: mpsc::channel(1).1,
                status: watch::channel(ConnectionStatus::Connected).1,
                failure: watch::channel(None).1,
                display_size: watch::channel(None).0,
                audio: watch::channel(None).0,
                has_audio: watch::channel(false).1,
                pictures: pictures.clone(),
            },
        );
        pictures
    }

    #[test]
    fn a_picture_is_asked_of_the_enlarged_camera_only() {
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            let pictures = go_live(app, &ctx, "a");
            let ctrl_s = |down: bool| egui::Event::Key {
                key: egui::Key::S,
                physical_key: None,
                pressed: down,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            };
            let frame = |app: &mut SimpleRtspViewerApp, event: egui::Event| {
                let input = egui::RawInput {
                    events: vec![event],
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    app.ui(ctx);
                });
            };

            // The answers are never sent: a picture would reach the Pictures
            // folder or the clipboard of who runs the tests.
            frame(app, ctrl_s(true));
            frame(app, ctrl_s(false));
            assert!(pictures.take().is_none(), "no camera is enlarged");
            app.set_enlarged(Some("a".to_owned()));
            frame(app, ctrl_s(true));
            assert!(pictures.take().is_some());
            // Holding the keys does not take one picture after another.
            frame(app, ctrl_s(true));
            assert!(pictures.take().is_none());
            frame(app, ctrl_s(false));
            frame(app, egui::Event::Copy);
            assert!(pictures.take().is_some());
            assert!(app.notice.is_none());

            // Without live video there is nothing to save: the user is told.
            app.set_enlarged(Some("b".to_owned()));
            frame(app, ctrl_s(true));
            assert!(app.notice.is_some());
        });
    }

    #[test]
    fn finished_tasks_tell_the_user() {
        with_app(three_cameras(), |app| {
            app.reports.send(Ok("saved".to_owned()));
            app.show_reports();
            assert_eq!(app.toast.as_ref().expect("a toast").text, "saved");
            assert!(app.notice.is_none());
            app.reports.send(Err("disk full".to_owned()));
            app.show_reports();
            assert_eq!(app.notice.as_ref().expect("a notice").text, "disk full");
        });
    }

    #[test]
    fn exporting_reports_the_file_written_or_the_error() {
        with_app(three_cameras(), |app| {
            let wait_for_report = |app: &mut SimpleRtspViewerApp| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while app.toast.is_none() && app.notice.is_none() {
                    assert!(Instant::now() < deadline, "no report arrived");
                    std::thread::sleep(Duration::from_millis(5));
                    app.show_reports();
                }
            };
            let name = format!("export_ui_test_{}.json", std::process::id());
            let path = std::env::temp_dir().join(name);
            app.export_to(path.clone());
            wait_for_report(app);
            let toast = app.toast.take().expect("a confirmation");
            assert!(toast.text.starts_with("3 camera(s)"), "{}", toast.text);
            let written = import::load_import_file(&path).expect("the file can be imported");
            assert_eq!(written.cameras.len(), 3);
            let _ = std::fs::remove_file(&path);

            // A folder that does not exist.
            app.export_to(path.join("missing").join("cameras.json"));
            wait_for_report(app);
            assert!(app.notice.is_some() && app.toast.is_none());
        });
    }

    #[test]
    fn hiding_the_window_leaves_the_full_screen_first() {
        with_app(three_cameras(), |app| {
            let ctx = drawable(app);
            press(app, &ctx, &[egui::Key::F11]);
            app.apply_request(&ctx, Request::Hide);
            assert_eq!(app.window.mode, Mode::Full);
            assert!(!app.window.full_screen);
            let request = app.window.pending.pop_front();
            assert_eq!(request, Some(Request::Hide));
            app.apply_request(&ctx, Request::Hide);
            assert_eq!(app.window.mode, Mode::Hidden);
        });
    }

    #[test]
    fn an_app_started_in_the_background_opens_no_camera_until_shown() {
        with_app(three_cameras(), |app| {
            let library = app.library.clone();
            let handle = app.stream_manager_handle.clone();
            let mut hidden = SimpleRtspViewerApp::new(library, handle, Mode::Hidden);
            assert_eq!(hidden.cameras.len(), 3);
            assert!(hidden.streams.is_empty());
            let ctx = drawable(&mut hidden);
            hidden.apply_request(&ctx, Request::ShowFull);
            assert_eq!(hidden.window.mode, Mode::Full);
            assert_eq!(hidden.streams.len(), 3);
        });
    }

    #[test]
    fn starting_with_windows_tells_what_happened() {
        with_app(three_cameras(), |app| {
            // The option of the tests always fails.
            app.set_start_with_windows(true);
            assert!(app.notice.take().is_some() && app.toast.is_none());
            app.startup.set = |_| Ok(());
            app.set_start_with_windows(true);
            assert!(app.notice.is_none() && app.toast.is_some());
        });
    }

    #[test]
    fn volume_mute_and_sidebar_are_remembered() {
        with_app(vec![stored("a", "/main-a", None)], |app| {
            assert_eq!(app.audio.volume, audio::DEFAULT_VOLUME);
            app.set_volume(0.8);
            app.set_muted(true);
            app.sidebar_collapsed = true;

            // Not on every frame, but soon.
            let before = app.library.data.preferences.clone();
            app.remember_preferences(app.preferences_check_at - Duration::from_millis(1));
            assert_eq!(app.library.data.preferences, before);
            app.remember_preferences(app.preferences_check_at);
            let saved = app.library.data.preferences.clone();
            assert_eq!(saved.volume_percent, 80);
            assert!(saved.muted && saved.sidebar_collapsed);

            // The next run starts with them.
            let next = SimpleRtspViewerApp::new(
                CameraLibrary {
                    path: app.library.path.clone(),
                    data: store::StoreData {
                        preferences: saved,
                        ..store::StoreData::default()
                    },
                    shared: None,
                    own: HashMap::new(),
                },
                app.stream_manager_handle.clone(),
                Mode::Full,
            );
            assert!((next.audio.volume - 0.8).abs() < 1e-6);
            assert!(next.audio.muted && next.sidebar_collapsed);
        });
    }

    #[test]
    fn zoom_is_reset_when_the_enlarged_camera_changes() {
        let cameras = vec![stored("a", "/main-a", None), stored("b", "/main-b", None)];
        with_app(cameras, |app| {
            let video = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 200.0));
            app.set_enlarged(Some("a".to_string()));
            app.zoom.scroll(300.0, egui::pos2(100.0, 50.0), video);
            assert!(!app.zoom.is_reset());
            app.set_enlarged(Some("b".to_string()));
            assert!(app.zoom.is_reset());
            app.zoom.scroll(300.0, egui::pos2(100.0, 50.0), video);
            app.set_enlarged(None);
            assert!(app.zoom.is_reset());
        });
    }

    #[test]
    fn library_changes_open_close_and_switch_streams() {
        with_app(vec![stored("a", "/main-a", None)], |app| {
            // New camera: opens its stream.
            app.library.data.cameras.push(stored("b", "/main-b", None));
            app.rebuild_cameras();
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/main-b");

            // Edited camera (another path): switches the stream, same `id`.
            app.library.data.cameras[1].main_path = "/new-b".to_string();
            app.rebuild_cameras();
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/new-b");

            // Removed enlarged camera: closes the stream and goes back to the
            // grid.
            app.set_enlarged(Some("a".to_string()));
            app.library.data.cameras.retain(|camera| camera.id != "a");
            app.rebuild_cameras();
            assert!(!app.streams.contains_key("a"));
            assert!(!app.statuses.contains_key("a"));
            assert_eq!(app.enlarged, None);
            assert_eq!(app.cameras.len(), 1);
        });
    }

    #[test]
    fn the_background_closes_every_stream_and_the_full_app_reopens_them() {
        let cameras = vec![
            stored("a", "/main-a", Some("/sub-a")),
            stored("b", "/main-b", None),
        ];
        with_app(cameras, |app| {
            assert_eq!(app.streams.len(), 2);
            app.set_mode(Mode::Hidden);
            assert!(app.streams.is_empty());
            // Library changes while hidden open nothing either.
            app.rebuild_cameras();
            assert!(app.streams.is_empty());

            app.set_mode(Mode::Full);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/main-b");
        });
    }

    #[test]
    fn the_miniplayer_opens_only_the_priority_camera_substream_without_sound() {
        let cameras = vec![
            stored("a", "/main-a", Some("/sub-a")),
            stored("b", "/main-b", Some("/sub-b")),
        ];
        with_app(cameras, |app| {
            // Camera b enlarged, in high resolution and playing its sound.
            app.set_enlarged(Some("b".to_owned()));
            app.set_high_resolution(true);
            assert!(sink_of(app, "b").is_some());

            // No camera chosen: the first one.
            app.set_mode(Mode::Mini);
            assert_eq!(app.streams.len(), 1);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            assert!(!app.audio.playing);

            // Choosing b switches the stream (its substream) and keeps it saved.
            app.set_miniplayer_camera("b".to_owned());
            assert_eq!(app.streams.len(), 1);
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/sub-b");
            assert!(sink_of(app, "b").is_none());
            assert_eq!(app.library.data.miniplayer_camera.as_deref(), Some("b"));

            // Back in the full app, b is still enlarged in high resolution,
            // with its sound.
            app.set_mode(Mode::Full);
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/main-b");
            assert!(sink_of(app, "b").is_some());
        });
    }

    #[test]
    fn requests_switch_modes_and_quit_closes_for_real() {
        with_app(vec![stored("a", "/main-a", None)], |app| {
            let ctx = egui::Context::default();
            app.apply_request(&ctx, Request::ToggleMini);
            assert_eq!(
                (app.window.mode, app.window.layout),
                (Mode::Mini, Mode::Mini)
            );
            app.apply_request(&ctx, Request::ToggleMini);
            assert_eq!(app.window.mode, Mode::Hidden);
            assert!(app.streams.is_empty());
            app.apply_request(&ctx, Request::ShowFull);
            assert_eq!(
                (app.window.mode, app.window.layout),
                (Mode::Full, Mode::Full)
            );
            assert_eq!(app.streams.len(), 1);
            assert!(!app.window.quitting);
            app.apply_request(&ctx, Request::Quit);
            assert!(app.window.quitting);
        });
    }

    fn sink_of(app: &SimpleRtspViewerApp, id: &str) -> Option<AudioSink> {
        app.streams[id].audio.borrow().clone()
    }

    #[test]
    fn sound_follows_the_enlarged_camera_and_the_mute_button() {
        let cameras = vec![
            stored("a", "/main-a", Some("/sub-a")),
            stored("b", "/main-b", None),
        ];
        with_app(cameras, |app| {
            // In the grid nobody plays, and the device is not even opened.
            assert!(sink_of(app, "a").is_none() && sink_of(app, "b").is_none());
            assert!(app.audio.output.is_none());
            assert!(!app.audio.playing);

            // Enlarging starts only that camera's sound.
            app.set_enlarged(Some("a".to_string()));
            assert!(sink_of(app, "a").is_some());
            assert!(sink_of(app, "b").is_none());
            assert!(app.audio.playing);

            // Muting stops it (the stream drops the audio packets); unmuting
            // brings it back.
            app.set_muted(true);
            assert!(sink_of(app, "a").is_none());
            assert!(!app.audio.playing);
            app.set_muted(false);
            assert!(sink_of(app, "a").is_some());
            assert!(app.audio.playing);

            // Switching to the main stream opens a new stream that keeps the
            // sound, and so does a refresh.
            let before = app.streams["a"].url.clone();
            app.set_high_resolution(true);
            assert_ne!(app.streams["a"].url, before);
            assert!(sink_of(app, "a").is_some());
            app.refresh_streams();
            assert!(sink_of(app, "a").is_some());

            // Enlarging another camera moves the sound to it.
            app.set_enlarged(Some("b".to_string()));
            assert!(sink_of(app, "a").is_none());
            assert!(sink_of(app, "b").is_some());

            // Back to the grid: silence, and the device is paused.
            app.set_enlarged(None);
            assert!(sink_of(app, "a").is_none() && sink_of(app, "b").is_none());
            assert!(!app.audio.playing);
        });
    }

    #[test]
    fn mute_and_volume_are_kept_across_cameras() {
        with_app(
            vec![stored("a", "/a", None), stored("b", "/b", None)],
            |app| {
                app.set_enlarged(Some("a".to_string()));
                app.set_muted(true);
                app.set_volume(0.4);

                // Still muted on the next camera, and the volume stays.
                app.set_enlarged(Some("b".to_string()));
                assert!(sink_of(app, "b").is_none());
                assert_eq!(app.audio.volume, 0.4);

                // Out-of-range volumes are clamped.
                app.set_volume(3.0);
                assert_eq!(app.audio.volume, 1.0);
            },
        );
    }

    #[test]
    fn removing_the_enlarged_camera_stops_the_sound() {
        with_app(
            vec![stored("a", "/a", None), stored("b", "/b", None)],
            |app| {
                app.set_enlarged(Some("a".to_string()));
                assert!(app.audio.playing);

                app.library.data.cameras.retain(|camera| camera.id != "a");
                app.rebuild_cameras();
                assert_eq!(app.enlarged, None);
                assert!(!app.audio.playing);
                assert!(sink_of(app, "b").is_none());
            },
        );
    }

    #[test]
    fn a_missing_audio_device_is_reported_once_and_cameras_stay_silent() {
        with_app(vec![stored("a", "/a", None)], |app| {
            app.audio.open = || Err("no audio output device".to_string());

            app.set_enlarged(Some("a".to_string()));
            assert!(app.audio.open_failed);
            assert!(sink_of(app, "a").is_none());
            let first = app.notice.as_ref().map(|notice| notice.text.clone());
            assert_eq!(
                first.as_deref(),
                Some("The camera sound is unavailable: no audio output device")
            );

            // Enlarging again does not repeat the error.
            app.notice = None;
            app.set_enlarged(None);
            app.set_enlarged(Some("a".to_string()));
            assert!(app.notice.is_none());

            // Once the device works, the next enlarge brings the sound.
            app.audio.open = || Ok(AudioOutput::detached(48_000));
            app.set_enlarged(None);
            app.set_enlarged(Some("a".to_string()));
            assert!(!app.audio.open_failed);
            assert!(sink_of(app, "a").is_some());
        });
    }

    #[test]
    fn the_sound_moves_to_the_new_device_when_the_old_one_is_lost() {
        with_app(vec![stored("a", "/a", None)], |app| {
            app.set_enlarged(Some("a".to_string()));
            let old = sink_of(app, "a").expect("the camera plays");
            app.set_volume(0.8);

            let lost_at = Instant::now();
            app.audio.output.as_ref().unwrap().lose();
            app.recover_audio(lost_at);
            assert!(app.audio.output.is_none());
            assert!(sink_of(app, "a").is_none());

            // Not before Windows settles on the new device.
            app.recover_audio(lost_at + AUDIO_REOPEN_DELAY / 2);
            assert!(app.audio.output.is_none());

            app.recover_audio(lost_at + AUDIO_REOPEN_DELAY);
            let new = sink_of(app, "a").expect("the camera plays again");
            assert!(!new.same_output(&old));
            assert!(app.audio.playing);
            assert!(app.notice.is_none());
        });
    }

    #[test]
    fn the_sound_starts_when_a_device_appears() {
        with_app(vec![stored("a", "/a", None)], |app| {
            app.audio.open = || Err("no audio output device".to_string());
            app.set_enlarged(Some("a".to_string()));
            assert!(app.notice.is_some());

            app.audio.open = || Ok(AudioOutput::detached(48_000));
            app.recover_audio(Instant::now() + AUDIO_RETRY_DELAY);
            assert!(sink_of(app, "a").is_some());
            assert!(app.notice.is_none(), "the error went away with its cause");
        });
    }

    #[test]
    fn a_lost_device_is_not_reopened_while_nothing_plays() {
        with_app(vec![stored("a", "/a", None)], |app| {
            app.set_enlarged(Some("a".to_string()));
            app.set_enlarged(None);
            let lost_at = Instant::now();
            app.audio.output.as_ref().unwrap().lose();
            app.recover_audio(lost_at);
            app.recover_audio(lost_at + AUDIO_REOPEN_DELAY);
            assert!(app.audio.output.is_none());
            assert!(app.audio.retry_at.is_none());
        });
    }

    #[test]
    fn toast_fades_in_stays_solid_then_fades_out_and_ends() {
        let ms = Duration::from_millis;
        // Starts invisible and fades in.
        assert_eq!(toast_opacity(ms(0)), Some(0.0));
        let half = toast_opacity(TOAST_FADE_IN / 2).unwrap();
        assert!((half - 0.5).abs() < 1e-3);
        // Solid in the middle.
        assert_eq!(toast_opacity(TOAST_DURATION / 2), Some(1.0));
        // Fades out during the last `TOAST_FADE_OUT`.
        let fading = toast_opacity(TOAST_DURATION - TOAST_FADE_OUT / 2).unwrap();
        assert!((fading - 0.5).abs() < 1e-3);
        // Gone once the duration is over.
        assert_eq!(toast_opacity(TOAST_DURATION), None);
        assert_eq!(toast_opacity(TOAST_DURATION + ms(1)), None);
    }

    #[test]
    fn toast_opacity_is_always_between_zero_and_one() {
        let mut elapsed = Duration::ZERO;
        while elapsed < TOAST_DURATION {
            let opacity = toast_opacity(elapsed).expect("still on screen");
            assert!((0.0..=1.0).contains(&opacity), "{opacity} at {elapsed:?}");
            elapsed += Duration::from_millis(7);
        }
    }

    #[test]
    fn successes_become_toasts_and_errors_stay_in_the_notice_bar() {
        with_app(vec![], |app| {
            app.show_notice(NoticeKind::Success, "Reconnecting all cameras.");
            assert_eq!(
                app.toast.as_ref().map(|toast| toast.text.as_str()),
                Some("Reconnecting all cameras.")
            );
            assert!(app.notice.is_none());

            app.show_notice(NoticeKind::Error, "The login was not saved.");
            assert_eq!(
                app.notice.as_ref().map(|notice| notice.text.as_str()),
                Some("The login was not saved.")
            );
            // The error does not take the toast away.
            assert!(app.toast.is_some());

            // A new toast replaces the one on screen.
            app.show_notice(NoticeKind::Success, "Camera added.");
            assert_eq!(
                app.toast.as_ref().map(|toast| toast.text.as_str()),
                Some("Camera added.")
            );
        });
    }

    #[test]
    fn refresh_shows_a_toast_not_a_notice() {
        with_app(vec![stored("a", "/main-a", None)], |app| {
            app.run_command(Command::Refresh);
            assert!(app.toast.is_some());
            assert!(app.notice.is_none());
        });
    }

    #[test]
    fn refresh_reopens_every_stream_with_the_same_url() {
        let cameras = vec![
            stored("a", "/main-a", Some("/sub-a")),
            stored("b", "/main-b", None),
        ];
        with_app(cameras, |app| {
            let before: HashMap<String, watch::Receiver<ConnectionStatus>> = app
                .streams
                .iter()
                .map(|(id, stream)| (id.clone(), stream.status.clone()))
                .collect();

            app.refresh_streams();

            for (id, old_status) in &before {
                let stream = &app.streams[id];
                assert!(
                    !stream.status.same_channel(old_status),
                    "{id} was not reopened"
                );
            }
            assert_eq!(open_url(app, "a"), "rtsp://127.0.0.1:1/sub-a");
            assert_eq!(open_url(app, "b"), "rtsp://127.0.0.1:1/main-b");
        });
    }

    #[test]
    fn reorder_is_mirrored_in_the_library() {
        let cameras = vec![
            stored("a", "/a", None),
            stored("b", "/b", None),
            stored("c", "/c", None),
        ];
        with_app(cameras, |app| {
            app.library.path = std::env::temp_dir().join(format!(
                "library_ui_reorder_{}.json",
                store::new_camera_id()
            ));
            app.apply_reorder(0, 2);
            let ids: Vec<&str> = app
                .library
                .data
                .cameras
                .iter()
                .map(|camera| camera.id.as_str())
                .collect();
            assert_eq!(ids, ["c", "b", "a"]);
            let shown: Vec<&str> = app
                .cameras
                .iter()
                .map(|camera| camera.id.as_str())
                .collect();
            assert_eq!(shown, ["c", "b", "a"]);
        });
    }

    #[test]
    fn successful_reorder_updates_order_and_requests_persistence() {
        let cameras = vec![camera("rtsp://a"), camera("rtsp://b"), camera("rtsp://c")];

        let (reordered, changed) = reorder_and_should_persist(&cameras, 0, 2);

        assert!(changed);
        assert_eq!(
            reordered,
            vec![camera("rtsp://c"), camera("rtsp://b"), camera("rtsp://a")]
        );
    }

    #[test]
    fn drop_out_of_bounds_keeps_original_order_without_persistence() {
        let cameras = vec![camera("rtsp://a"), camera("rtsp://b")];

        let (reordered, changed) = reorder_and_should_persist(&cameras, 0, 5);

        assert!(!changed);
        assert_eq!(reordered, cameras);
    }

    #[test]
    fn drop_on_same_position_keeps_original_order_without_persistence() {
        let cameras = vec![camera("rtsp://a"), camera("rtsp://b")];

        let (reordered, changed) = reorder_and_should_persist(&cameras, 1, 1);

        assert!(!changed);
        assert_eq!(reordered, cameras);
    }

    #[test]
    fn empty_camera_list_never_triggers_persistence() {
        let cameras: Vec<Camera> = Vec::new();

        let (reordered, changed) = reorder_and_should_persist(&cameras, 0, 0);

        assert!(!changed);
        assert!(reordered.is_empty());
    }
}
