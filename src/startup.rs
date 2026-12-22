//! "Start with Windows": the app's entry in the list of programs Windows opens
//! when the user signs in, and the command line that entry uses.
//!
//! The entry is per user, in the registry, and only exists while the option is
//! on. The user can also turn it off in Windows itself (Settings > Apps >
//! Startup, or the Task Manager), which keeps the entry and marks it as
//! disabled in another key.

use std::ffi::OsString;
use std::path::PathBuf;

/// Argument that opens the app in the background, with only the notification
/// area icon.
const BACKGROUND_FLAG: &str = "--background";

/// How the app was asked to start.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Arguments {
    /// Start in the background, without the window.
    pub background: bool,
    /// Camera file to import.
    pub import: Option<PathBuf>,
}

impl Arguments {
    /// Reads the command line, without the program itself.
    pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Self {
        let mut parsed = Self::default();
        for argument in arguments {
            if argument == BACKGROUND_FLAG {
                parsed.background = true;
            } else if parsed.import.is_none() {
                parsed.import = Some(PathBuf::from(argument));
            }
        }
        parsed
    }
}

/// Whether Windows opens the app when the user signs in.
pub fn starts_with_windows() -> bool {
    #[cfg(windows)]
    {
        this_app().is_some_and(|entry| entry.is_on())
    }
    #[cfg(not(windows))]
    false
}

/// Turns "Start with Windows" on or off.
pub fn set_start_with_windows(on: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let entry = this_app().ok_or("the app's own file was not found")?;
        let changed = if on {
            entry.turn_on()
        } else {
            entry.turn_off()
        };
        changed.map_err(|err| err.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = on;
        Err("only available on Windows".to_owned())
    }
}

/// The entry of the running executable.
#[cfg(windows)]
fn this_app() -> Option<Entry> {
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    // The name the user sees in Windows; the setup's uninstaller removes it. A
    // development build has its own, next to the one of the installed app.
    const NAME: &str = if cfg!(debug_assertions) {
        "Simple RTSP Viewer (debug)"
    } else {
        "Simple RTSP Viewer"
    };
    let program = std::env::current_exe().ok()?;
    Some(Entry {
        run: RUN.to_owned(),
        approved: APPROVED.to_owned(),
        name: NAME.to_owned(),
        command: format!("\"{}\" {BACKGROUND_FLAG}", program.to_str()?),
    })
}

/// A program in the list of the ones Windows opens.
#[cfg(windows)]
struct Entry {
    /// Key with the commands to run.
    run: String,
    /// Key where Windows keeps what the user turned off.
    approved: String,
    name: String,
    command: String,
}

#[cfg(windows)]
impl Entry {
    /// The entry exists, opens this copy of the app, and the user did not turn
    /// it off in Windows.
    fn is_on(&self) -> bool {
        let user = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let command: Option<String> = user
            .open_subkey(&self.run)
            .and_then(|run| run.get_value(&self.name))
            .ok();
        let ours = command.is_some_and(|command| command.eq_ignore_ascii_case(&self.command));
        // The first byte is odd when it was turned off.
        let turned_off = user
            .open_subkey(&self.approved)
            .and_then(|approved| approved.get_raw_value(&self.name))
            .is_ok_and(|state| state.bytes.first().is_some_and(|first| first % 2 == 1));
        ours && !turned_off
    }

    fn turn_on(&self) -> std::io::Result<()> {
        let user = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let (run, _) = user.create_subkey(&self.run)?;
        run.set_value(&self.name, &self.command)?;
        // Turned off in Windows before: the user has just asked for it again.
        self.forget(&self.approved)
    }

    fn turn_off(&self) -> std::io::Result<()> {
        self.forget(&self.run)?;
        self.forget(&self.approved)
    }

    /// Deletes this entry's value from `key`, if it is there.
    fn forget(&self, key: &str) -> std::io::Result<()> {
        let user = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let deleted = user
            .open_subkey_with_flags(key, winreg::enums::KEY_SET_VALUE)
            .and_then(|key| key.delete_value(&self.name));
        match deleted {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Arguments {
        Arguments::parse(arguments.iter().map(OsString::from))
    }

    #[test]
    fn the_background_flag_is_not_a_file_to_import() {
        assert_eq!(parse(&[]), Arguments::default());
        let file = Some(PathBuf::from("cameras.json"));
        let background = parse(&["--background"]);
        assert!(background.background && background.import.is_none());
        let import = parse(&["cameras.json"]);
        assert!(!import.background && import.import == file);
        let both = parse(&["--background", "cameras.json"]);
        assert!(both.background && both.import == file);
    }

    #[cfg(windows)]
    #[test]
    fn the_entry_is_created_turned_off_in_windows_and_removed() {
        use winreg::enums::{RegType, HKEY_CURRENT_USER};

        // Keys of its own, deleted at the end: the real list is not touched.
        let user = winreg::RegKey::predef(HKEY_CURRENT_USER);
        let root = format!(r"Software\SimpleRtspViewerTest{}", std::process::id());
        let entry = Entry {
            run: format!(r"{root}\Run"),
            approved: format!(r"{root}\Approved"),
            name: "App".to_owned(),
            command: r#""C:\App\app.exe" --background"#.to_owned(),
        };
        let checks = || -> std::io::Result<()> {
            // Nothing there yet.
            assert!(!entry.is_on());
            entry.turn_off()?;

            entry.turn_on()?;
            assert!(entry.is_on());

            // Turned off in the Task Manager, then on again in the app.
            let (approved, _) = user.create_subkey(&entry.approved)?;
            let state = |first: u8| winreg::RegValue {
                bytes: vec![first, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8].into(),
                vtype: RegType::REG_BINARY,
            };
            approved.set_raw_value(&entry.name, &state(3))?;
            assert!(!entry.is_on());
            approved.set_raw_value(&entry.name, &state(2))?;
            assert!(entry.is_on());
            approved.set_raw_value(&entry.name, &state(3))?;
            entry.turn_on()?;
            assert!(entry.is_on());

            // Another copy of the app, elsewhere.
            let (run, _) = user.create_subkey(&entry.run)?;
            run.set_value(&entry.name, &r#""D:\Old\app.exe" --background"#)?;
            assert!(!entry.is_on());

            entry.turn_on()?;
            entry.turn_off()?;
            assert!(!entry.is_on());
            assert!(run.get_raw_value(&entry.name).is_err(), "the entry is gone");
            Ok(())
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(checks));
        user.delete_subkey_all(&root)
            .expect("the test keys are deleted");
        result
            .expect("the checks pass")
            .expect("the registry works");
    }
}
