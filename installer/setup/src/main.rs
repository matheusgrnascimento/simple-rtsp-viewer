//! Simple RTSP Viewer Setup: installs the app for the current user, with no
//! administrator rights, in one Windows 11 style window; also its
//! uninstaller (`uninstall.exe --uninstall`).
//!
//! Options: `--silent` (no window), and for `--uninstall`,
//! `--remove-settings`.

#![windows_subsystem = "windows"]

mod app;
mod install;
mod payload;
mod ui;

use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

const VERSION: &str = env!("APP_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Install,
    Uninstall,
}

fn main() {
    // The setup usually runs from the Downloads folder (and the uninstaller
    // from a copy in the temporary folder), where anyone could have left a DLL
    // named like a system one. Every DLL loaded from now on comes only from
    // System32; the ones the executable imports are covered by the
    // /DEPENDENTLOADFLAG set in build.rs.
    // SAFETY: a plain process-wide setting, made before any other thread or
    // DLL load.
    // Without it (Windows 7 lacking KB2533623) the setup carries on as before.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let mode = if has("--uninstall") {
        Mode::Uninstall
    } else {
        Mode::Install
    };
    let payload = payload::embedded();
    // SAFETY: COM for this thread (shortcuts, images), before any COM call.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if mode == Mode::Uninstall && install::relaunch_from_temp(&args) {
        return;
    }
    let code = if has("--silent") {
        let result = match mode {
            Mode::Install => install::install(payload, VERSION, &mut |_, _| {}).map(|_| ()),
            Mode::Uninstall => install::uninstall(!has("--remove-settings"), &mut |_, _| {}),
        };
        i32::from(result.is_err())
    } else {
        ui::run(mode, payload, VERSION)
    };
    if mode == Mode::Uninstall {
        install::delete_self_later();
    }
    std::process::exit(code);
}
