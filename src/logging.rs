//! Where the app's log goes: the console (debug builds; release builds have
//! none) and a file, so a problem in the installed app leaves a trace.
//!
//! The file is `%LOCALAPPDATA%\Simple RTSP Viewer\logs\simple-rtsp-viewer.log`.
//! When it reaches `MAX_LOG_SIZE` it becomes `.old.log`, replacing the previous
//! one, so the log never takes more than twice that. It never has credentials
//! (see `model::redact_rtsp_credentials`), but it does have camera addresses.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Size at which the log file is rotated.
const MAX_LOG_SIZE: u64 = 2 * 1024 * 1024;

/// Debug builds log to a file of their own, like they have their own single
/// instance (see `shell.rs`).
const FILE_NAME: &str = if cfg!(debug_assertions) {
    "simple-rtsp-viewer-debug.log"
} else {
    "simple-rtsp-viewer.log"
};

/// The open log file; `None` until `open_file`, or if it could not be opened.
static LOG_FILE: Mutex<Option<RotatingFile>> = Mutex::new(None);

/// Installs the `tracing` subscriber, so the events of every module are
/// recorded, and logs panics too. The level comes from the `RUST_LOG`
/// environment variable; without it, `info` and up.
pub fn init() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(|| LogFileWriter),
        )
        .init();

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        tracing::error!(message_text = message, %location, "the app panicked");
        default_hook(info);
    }));
}

/// Starts writing the log to the file. Call it only in the instance that keeps
/// running: two processes rotating the same file would lose events.
pub fn open_file() {
    let Some(folder) = std::env::var_os("LOCALAPPDATA") else {
        tracing::warn!("LOCALAPPDATA is not set; the log is not saved to a file");
        return;
    };
    let path = Path::new(&folder)
        .join("Simple RTSP Viewer")
        .join("logs")
        .join(FILE_NAME);
    match RotatingFile::open(path, MAX_LOG_SIZE) {
        Ok(file) => {
            *LOG_FILE.lock().unwrap_or_else(PoisonError::into_inner) = Some(file);
            tracing::info!(version = env!("CARGO_PKG_VERSION"), "the app started");
        }
        Err(err) => tracing::warn!(error = %err, "the log file could not be opened"),
    }
}

/// Writes to `LOG_FILE`, dropping the event when there is no file.
struct LogFileWriter;

impl Write for LogFileWriter {
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        if let Some(file) = &mut *LOG_FILE.lock().unwrap_or_else(PoisonError::into_inner) {
            file.write_event(event)?;
        }
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A log file with a maximum size. Not buffered: what was logged right before
/// a crash is already in the file.
struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    max_size: u64,
}

impl RotatingFile {
    /// Opens `path` to append to it, creating its folder if needed.
    fn open(path: PathBuf, max_size: u64) -> io::Result<Self> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            size,
            max_size,
        })
    }

    /// Writes one event, first rotating the file if it would grow too large.
    fn write_event(&mut self, event: &[u8]) -> io::Result<()> {
        let length = event.len() as u64;
        if self.size > 0 && self.size + length > self.max_size {
            self.rotate()?;
        }
        self.file.write_all(event)?;
        self.size += length;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // If the rename fails (the old file is open in an editor that locks
        // it), the current one is emptied anyway: the size limit holds.
        let _ = std::fs::rename(&self.path, self.path.with_extension("old.log"));
        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!(
            "simple_rtsp_viewer_log_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn the_log_is_rotated_at_its_maximum_size_and_keeps_one_old_file() {
        let folder = test_folder("rotation");
        let path = folder.join("logs").join("app.log");
        let mut log = RotatingFile::open(path.clone(), 10).expect("log opened");

        for event in ["first\n", "second\n", "third\n"] {
            log.write_event(event.as_bytes()).expect("event written");
        }

        let read = |path: &Path| std::fs::read_to_string(path).expect("log readable");
        assert_eq!(read(&path), "third\n");
        assert_eq!(read(&path.with_extension("old.log")), "second\n");
        assert_eq!(
            std::fs::read_dir(folder.join("logs")).unwrap().count(),
            2,
            "only the current and the previous files are kept"
        );
        drop(log);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn the_log_of_the_previous_run_is_kept_and_counts_towards_the_limit() {
        let folder = test_folder("append");
        let path = folder.join("app.log");
        for event in ["one\n", "two\n"] {
            let mut log = RotatingFile::open(path.clone(), 10).expect("log opened");
            log.write_event(event.as_bytes()).expect("event written");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");

        let mut log = RotatingFile::open(path.clone(), 10).expect("log opened");
        log.write_event(b"three\n").expect("event written");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\n");
        drop(log);
        let _ = std::fs::remove_dir_all(folder);
    }
}
