//! Windows integration that eframe does not offer: one app process per user
//! session, the icon in the notification area, and direct control of the app
//! window (hiding, cloaking, placing it).
//!
//! The notification area icon lives in a hidden window of its own, on a thread
//! of its own with its own message loop. It keeps working while the app window
//! is hidden: eframe stops running frames for a hidden window (not even a
//! requested repaint wakes it), so to act on a request the shell first shows
//! the window again, cloaked, which makes eframe paint it, and then the app
//! handles the request in its next frame. A second launch of the app finds that
//! window and asks the first one to show itself, then exits.

use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::window_mode::{PixelRect, Request, SavedWindow};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
        RECT, WPARAM,
    },
    Graphics::{
        Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK},
        Gdi::{
            GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, HMONITOR, MONITORINFO,
            MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
        },
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON},
        Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO,
            NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
            NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
        },
        WindowsAndMessaging::{
            AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
            DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, GetSystemMetrics,
            GetWindowPlacement, GetWindowRect, IsIconic, IsWindowVisible, IsZoomed, LoadIconW,
            LoadImageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
            SetForegroundWindow, SetWindowPlacement, SetWindowPos, ShowWindow, ShowWindowAsync,
            TranslateMessage, ASFW_ANY, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, MSG,
            SM_CXSMICON, SM_CYSMICON, SM_SWAPBUTTON, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE,
            SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNOACTIVATE, SW_SHOWNORMAL,
            WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WNDCLASSW,
            WS_OVERLAPPED,
        },
    },
};

/// Debug builds use their own names, so a development build runs next to an
/// installed copy of the app instead of activating it.
#[cfg(debug_assertions)]
const NAME_SUFFIX: &str = ".Debug";
#[cfg(not(debug_assertions))]
const NAME_SUFFIX: &str = "";

/// Named mutex that marks the app as running in the user's session (`Local\`
/// is per session, so other users signed in to the same PC run their own).
const MUTEX_NAME: &str = "Local\\SimpleRtspViewer.Instance";
/// Window class of the hidden window that owns the notification area icon.
/// A second launch looks for it to reach the running app.
const SHELL_CLASS: &str = "SimpleRtspViewer.Shell";

/// Text shown when hovering the notification area icon.
const TOOLTIP: &str = "Simple RTSP Viewer";

/// Messages of the shell window.
#[cfg(windows)]
const WM_TRAY_ICON: u32 = WM_APP + 1;
/// Sent by a second launch of the app: show the running one.
#[cfg(windows)]
const WM_SHOW_APP: u32 = WM_APP + 2;
/// Sent by `Shell::shutdown`: remove the icon and end the thread.
#[cfg(windows)]
const WM_SHUTDOWN: u32 = WM_APP + 3;

/// The icon was chosen with the keyboard (`NIN_SELECT | NINF_KEY`).
#[cfg(windows)]
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;

/// Id of the app's icon among the notification area icons of the shell window.
#[cfg(windows)]
const ICON_ID: u32 = 1;
/// Id of the app icon in the executable's resources (see `build.rs`).
#[cfg(windows)]
const APP_ICON_RESOURCE: usize = 1;

/// How long a second launch waits for the running app's shell window, which
/// may still be starting.
const FIND_RUNNING_APP_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum wait for the icon thread when the app closes.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn class_name() -> String {
    format!("{SHELL_CLASS}{NAME_SUFFIX}")
}

/// Copies `text` into a fixed-size, null-terminated UTF-16 field, cutting it
/// if it does not fit.
#[cfg(windows)]
fn copy_wide(field: &mut [u16], text: &str) {
    let Some(capacity) = field.len().checked_sub(1) else {
        return;
    };
    let mut length = 0;
    for (slot, unit) in field.iter_mut().zip(text.encode_utf16().take(capacity)) {
        *slot = unit;
        length += 1;
    }
    field[length] = 0;
}

// ---------------------------------------------------------------------------
// Single instance
// ---------------------------------------------------------------------------

/// Proof that this is the only running app in the session. Keep it alive for
/// the whole run: Windows releases the mutex when the process ends.
pub struct InstanceLock {
    #[cfg(windows)]
    _handle: isize,
}

/// Claims the app for this session. When the app is already running, returns
/// `None`: this launch should exit. With `show_running`, asks the running one
/// to show its window.
pub fn claim_single_instance(show_running: bool) -> Option<InstanceLock> {
    #[cfg(windows)]
    {
        let name = wide(&format!("{MUTEX_NAME}{NAME_SUFFIX}"));
        // SAFETY: a null-terminated name; the handle is kept for the whole run
        // (or closed right away when another instance owns the name).
        let (handle, already_running) = unsafe {
            let handle: HANDLE = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            (handle, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        if handle.is_null() {
            // Without the mutex it is impossible to tell: run normally.
            tracing::warn!("the single instance mutex could not be created");
            return Some(InstanceLock { _handle: 0 });
        }
        if already_running {
            // SAFETY: a handle created above, not used afterwards.
            unsafe { CloseHandle(handle) };
            if show_running {
                show_running_app();
            }
            return None;
        }
        Some(InstanceLock {
            _handle: handle as isize,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = show_running;
        Some(InstanceLock {})
    }
}

/// Asks the app that is already running to show its window, letting it come to
/// the front (Windows only lets the foreground app give the focus away).
#[cfg(windows)]
fn show_running_app() {
    let class = wide(&class_name());
    let deadline = std::time::Instant::now() + FIND_RUNNING_APP_TIMEOUT;
    loop {
        // SAFETY: a null-terminated class name and no window name.
        let window = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
        if !window.is_null() {
            // SAFETY: plain calls on a window handle; a stale one just fails.
            unsafe {
                AllowSetForegroundWindow(ASFW_ANY);
                PostMessageW(window, WM_SHOW_APP, 0, 0);
            }
            return;
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!("the running app did not answer");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// The app window
// ---------------------------------------------------------------------------

/// The app's main window, for the operations eframe does not offer. Holds the
/// handle as a number so it can be shared between threads; every call is safe
/// on a window that no longer exists (Windows just fails it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window(isize);

/// Saved size, position and maximized state of the full app window.
#[derive(Clone, Copy)]
pub struct Placement {
    #[cfg(windows)]
    placement: WINDOWPLACEMENT,
}

impl Placement {
    /// What to keep between runs; `None` for a minimized window.
    pub fn to_saved(self) -> Option<SavedWindow> {
        #[cfg(windows)]
        {
            let show = self.placement.showCmd;
            (show != SW_SHOWMINIMIZED as u32).then_some(SavedWindow {
                rect: pixel_rect(self.placement.rcNormalPosition),
                maximized: show == SW_SHOWMAXIMIZED as u32,
            })
        }
        #[cfg(not(windows))]
        None
    }

    /// The placement a previous run kept.
    pub fn from_saved(saved: SavedWindow) -> Self {
        #[cfg(windows)]
        {
            // SAFETY: a plain struct, valid when zeroed.
            let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            placement.showCmd = if saved.maximized {
                SW_SHOWMAXIMIZED as u32
            } else {
                SW_SHOWNORMAL as u32
            };
            placement.rcNormalPosition = RECT {
                left: saved.rect.left,
                top: saved.rect.top,
                right: saved.rect.right,
                bottom: saved.rect.bottom,
            };
            Self { placement }
        }
        #[cfg(not(windows))]
        {
            let _ = saved;
            Self {}
        }
    }
}

impl Window {
    /// The window eframe created, from its raw handle.
    pub fn from_handle(handle: &impl raw_window_handle::HasWindowHandle) -> Option<Self> {
        match handle.window_handle().ok()?.as_raw() {
            raw_window_handle::RawWindowHandle::Win32(win32) => Some(Self(win32.hwnd.get())),
            _ => None,
        }
    }

    #[cfg(windows)]
    fn hwnd(self) -> HWND {
        self.0 as HWND
    }

    /// Cloaks the window: Windows keeps it shown and painted but draws nothing
    /// of it on screen, so it can be restyled and moved unseen.
    pub fn set_cloaked(self, cloaked: bool) {
        #[cfg(windows)]
        {
            let value: i32 = cloaked.into();
            // SAFETY: the attribute is a BOOL read from a live local.
            unsafe {
                DwmSetWindowAttribute(
                    self.hwnd(),
                    DWMWA_CLOAK as u32,
                    (&value as *const i32).cast(),
                    std::mem::size_of::<i32>() as u32,
                );
            }
        }
        #[cfg(not(windows))]
        let _ = cloaked;
    }

    /// Hides the window and its taskbar button.
    pub fn hide(self) {
        #[cfg(windows)]
        // SAFETY: a plain call on a window handle.
        unsafe {
            ShowWindow(self.hwnd(), SW_HIDE);
        };
    }

    /// Shows a hidden or minimized window again, cloaked, so eframe paints it
    /// and the app can handle a request in its next frame. Asynchronous: safe
    /// to call from any thread.
    fn wake(self) {
        #[cfg(windows)]
        // SAFETY: plain calls on a window handle.
        unsafe {
            let minimized = IsIconic(self.hwnd()) != 0;
            if minimized || IsWindowVisible(self.hwnd()) == 0 {
                self.set_cloaked(true);
                ShowWindowAsync(
                    self.hwnd(),
                    if minimized {
                        SW_RESTORE
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
            }
        }
    }

    /// Brings the window to the front with the keyboard focus, restoring it if
    /// it was minimized.
    pub fn focus(self) {
        #[cfg(windows)]
        // SAFETY: plain calls on a window handle.
        unsafe {
            if IsIconic(self.hwnd()) != 0 {
                ShowWindow(self.hwnd(), SW_RESTORE);
            }
            SetForegroundWindow(self.hwnd());
        }
    }

    /// Current size, position and maximized state.
    pub fn placement(self) -> Option<Placement> {
        #[cfg(windows)]
        {
            // SAFETY: a zeroed plain struct with its length set, as required.
            let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            // SAFETY: the struct outlives the call.
            let ok = unsafe { GetWindowPlacement(self.hwnd(), &mut placement) } != 0;
            ok.then_some(Placement { placement })
        }
        #[cfg(not(windows))]
        None
    }

    /// Puts the window back where `placement` was taken, maximized if it was
    /// (never minimized).
    pub fn set_placement(self, placement: &Placement) {
        #[cfg(windows)]
        {
            let mut placement = placement.placement;
            if placement.showCmd != SW_SHOWMAXIMIZED as u32 {
                placement.showCmd = SW_SHOWNORMAL as u32;
            }
            // SAFETY: the struct outlives the call.
            unsafe { SetWindowPlacement(self.hwnd(), &placement) };
        }
        #[cfg(not(windows))]
        let _ = placement;
    }

    /// Where the window is on the screen; `None` while it is minimized.
    pub fn rect(self) -> Option<PixelRect> {
        #[cfg(windows)]
        {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: plain queries on a window handle, one writing into a live
            // local.
            let ok =
                unsafe { IsIconic(self.hwnd()) == 0 && GetWindowRect(self.hwnd(), &mut rect) != 0 };
            ok.then(|| pixel_rect(rect))
        }
        #[cfg(not(windows))]
        None
    }

    /// Moves and resizes the window to `rect` (physical pixels), restoring it
    /// first if it is maximized.
    pub fn set_rect(self, rect: PixelRect) {
        #[cfg(windows)]
        // SAFETY: plain calls on a window handle.
        unsafe {
            if IsZoomed(self.hwnd()) != 0 {
                ShowWindow(self.hwnd(), SW_RESTORE);
            }
            SetWindowPos(
                self.hwnd(),
                std::ptr::null_mut(),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        #[cfg(not(windows))]
        let _ = rect;
    }
}

/// Where the mouse pointer is on the screen, in physical pixels.
pub fn pointer() -> Option<[i32; 2]> {
    #[cfg(windows)]
    {
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: a plain query writing into a live local.
        let ok = unsafe { GetCursorPos(&mut point) } != 0;
        ok.then_some([point.x, point.y])
    }
    #[cfg(not(windows))]
    None
}

/// The main mouse button (the right one, when the user swapped them) is pressed
/// at this moment.
pub fn main_button_down() -> bool {
    #[cfg(windows)]
    // SAFETY: plain queries.
    unsafe {
        let swapped = GetSystemMetrics(SM_SWAPBUTTON) != 0;
        let button = if swapped { VK_RBUTTON } else { VK_LBUTTON };
        // The sign bit: pressed now.
        GetAsyncKeyState(button.into()) < 0
    }
    #[cfg(not(windows))]
    true
}

/// Work area (the screen minus the taskbar) and scale (1.0 at 96 DPI) of the
/// screen the mouse pointer is on: the one where the user clicked the
/// notification area icon.
pub fn work_area_under_pointer() -> Option<(PixelRect, f32)> {
    #[cfg(windows)]
    {
        let [x, y] = pointer().unwrap_or_default();
        // SAFETY: a plain query.
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        work_area(monitor)
    }
    #[cfg(not(windows))]
    None
}

/// Work area and scale of the screen `rect` is on (most of it, if on several);
/// `None` when it is off every screen, such as one no longer connected.
pub fn work_area_at(rect: PixelRect) -> Option<(PixelRect, f32)> {
    #[cfg(windows)]
    {
        let rect = RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        // SAFETY: a plain query reading a live local.
        let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
        (!monitor.is_null()).then(|| work_area(monitor))?
    }
    #[cfg(not(windows))]
    {
        let _ = rect;
        None
    }
}

/// Work area and scale of `monitor`.
#[cfg(windows)]
fn work_area(monitor: HMONITOR) -> Option<(PixelRect, f32)> {
    // SAFETY: plain queries writing into live locals; `info` has its size set,
    // as required.
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (96, 96);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0 {
            dpi_x = 96;
        }
        Some((pixel_rect(info.rcWork), dpi_x as f32 / 96.0))
    }
}

#[cfg(windows)]
fn pixel_rect(rect: RECT) -> PixelRect {
    PixelRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

// ---------------------------------------------------------------------------
// Notification area icon
// ---------------------------------------------------------------------------

/// The notification area icon and the requests it (or a second launch of the
/// app) makes to the app window.
pub struct Shell {
    requests: Mutex<Vec<Request>>,
    /// The app's egui context, to wake it when a request arrives.
    ctx: OnceLock<egui::Context>,
    window: OnceLock<Window>,
    /// The hidden window that owns the icon.
    shell_window: OnceLock<isize>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// The one `Shell` of the process, reached by the shell window's procedure.
static SHELL: OnceLock<Arc<Shell>> = OnceLock::new();

impl Shell {
    /// Adds the notification area icon, on a thread of its own. Call once,
    /// before the app window exists: requests that arrive before `attach` wait
    /// for the app's first frame.
    pub fn start() -> Arc<Shell> {
        let shell = Arc::new(Shell {
            requests: Mutex::new(Vec::new()),
            ctx: OnceLock::new(),
            window: OnceLock::new(),
            shell_window: OnceLock::new(),
            thread: Mutex::new(None),
        });
        if SHELL.set(shell.clone()).is_err() {
            tracing::error!("the shell was started twice");
            return shell;
        }
        #[cfg(windows)]
        {
            let spawned = std::thread::Builder::new()
                .name("notification-icon".to_owned())
                .spawn(run_shell_window);
            match spawned {
                Ok(thread) => {
                    if let Ok(mut slot) = shell.thread.lock() {
                        *slot = Some(thread);
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "the notification icon thread did not start")
                }
            }
        }
        shell
    }

    /// Connects the app window, once eframe created it.
    pub fn attach(&self, ctx: egui::Context, window: Window) {
        let _ = self.ctx.set(ctx);
        let _ = self.window.set(window);
    }

    pub fn window(&self) -> Option<Window> {
        self.window.get().copied()
    }

    /// Requests that arrived since the last call, oldest first.
    pub fn take_requests(&self) -> Vec<Request> {
        self.requests
            .lock()
            .map(|mut requests| std::mem::take(&mut *requests))
            .unwrap_or_default()
    }

    /// Queues `request` for the app and makes sure it runs a frame to handle
    /// it, showing the window (cloaked) if it is hidden or minimized.
    fn deliver(&self, request: Request) {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request);
        }
        if let Some(window) = self.window() {
            window.wake();
        }
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }

    /// Shows a notification from the icon (once the app is hidden, to tell
    /// where it went).
    pub fn notify(&self, title: &str, text: &str) {
        #[cfg(windows)]
        {
            let Some(shell_window) = self.shell_window.get() else {
                return;
            };
            let mut data = icon_data(*shell_window as HWND);
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
            copy_wide(&mut data.szInfoTitle, title);
            copy_wide(&mut data.szInfo, text);
            // SAFETY: the struct outlives the call.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
        #[cfg(not(windows))]
        let _ = (title, text);
    }

    /// Removes the icon and ends its thread, when the app closes.
    pub fn shutdown(&self) {
        #[cfg(windows)]
        if let Some(shell_window) = self.shell_window.get() {
            // SAFETY: a plain call; a destroyed window just fails it.
            unsafe { PostMessageW(*shell_window as HWND, WM_SHUTDOWN, 0, 0) };
        }
        let thread = self.thread.lock().ok().and_then(|mut slot| slot.take());
        if let Some(thread) = thread {
            let deadline = std::time::Instant::now() + SHUTDOWN_TIMEOUT;
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

/// The icon's data with the fields every call needs.
#[cfg(windows)]
fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: a plain struct, valid zeroed; its size is set as required.
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = ICON_ID;
    data
}

/// Adds the icon to the notification area (again after Explorer restarts).
#[cfg(windows)]
fn add_icon(window: HWND) {
    let mut data = icon_data(window);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_TRAY_ICON;
    // SAFETY: the app icon from the executable's resources, at the small icon
    // size; the standard application icon if it is missing.
    data.hIcon = unsafe {
        let icon = LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            APP_ICON_RESOURCE as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        );
        if icon.is_null() {
            LoadIconW(std::ptr::null_mut(), IDI_APPLICATION)
        } else {
            icon
        }
    };
    copy_wide(&mut data.szTip, TOOLTIP);
    // SAFETY: the struct outlives the calls.
    unsafe {
        if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
            tracing::warn!("the notification area icon could not be added");
            return;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data);
    }
}

/// Message Explorer broadcasts when the taskbar is (re)created.
#[cfg(windows)]
fn taskbar_created_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| {
        let name = wide("TaskbarCreated");
        // SAFETY: a null-terminated name.
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    })
}

/// The icon thread: creates the hidden shell window, adds the icon and runs
/// the window's message loop until `Shell::shutdown`.
#[cfg(windows)]
fn run_shell_window() {
    let Some(shell) = SHELL.get() else {
        return;
    };
    let class = wide(&class_name());
    let title = wide(TOOLTIP);
    // SAFETY: the class and title strings outlive the window (they live until
    // the end of this function, after the message loop ends).
    let window = unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let mut class_info: WNDCLASSW = std::mem::zeroed();
        class_info.lpfnWndProc = Some(shell_window_proc);
        class_info.hInstance = instance;
        class_info.lpszClassName = class.as_ptr();
        RegisterClassW(&class_info);
        // A top-level window that is never shown (not a message-only window,
        // which would not receive Explorer's "TaskbarCreated" broadcast).
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if window.is_null() {
        tracing::error!("the notification icon window could not be created");
        return;
    }
    let _ = shell.shell_window.set(window as isize);
    taskbar_created_message();
    add_icon(window);

    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn shell_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(shell) = SHELL.get() else {
        // SAFETY: the default handling of a message for this window.
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };
    match message {
        WM_TRAY_ICON => {
            // With NOTIFYICON_VERSION_4 the event is in the low word.
            match (lparam & 0xFFFF) as u32 {
                NIN_SELECT | NIN_KEYSELECT => shell.deliver(Request::ShowFull),
                WM_CONTEXTMENU => shell.deliver(Request::ToggleMini),
                _ => {}
            }
            0
        }
        WM_SHOW_APP => {
            shell.deliver(Request::ShowFull);
            0
        }
        // Another program (an installer updating the app, for example) asked
        // the app to close: the app window's own close button only hides it.
        WM_CLOSE => {
            shell.deliver(Request::Quit);
            0
        }
        WM_SHUTDOWN => {
            // SAFETY: this thread's own window.
            unsafe { DestroyWindow(window) };
            0
        }
        WM_DESTROY => {
            let data = icon_data(window);
            // SAFETY: the struct outlives the calls.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &data);
                PostQuitMessage(0);
            }
            0
        }
        _ if message == taskbar_created_message() => {
            add_icon(window);
            0
        }
        // SAFETY: the default handling of any other message.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
