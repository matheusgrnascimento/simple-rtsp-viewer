//! Work the user asks for that takes a while (writing a file, encoding a
//! picture): it runs outside the UI thread and reports back here when done.

use std::path::PathBuf;

use super::*;
use crate::snapshot::{self, LocalTime};

/// How long to wait for the camera's next frame when taking a picture.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(3);

/// File name "Export" suggests.
const EXPORT_FILE: &str = "simple-rtsp-viewer-cameras.json";

/// What to do with a picture of a camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PictureUse {
    /// Write it to the Pictures folder.
    Save,
    /// Put it in the clipboard.
    Copy,
}

/// What a finished task tells the user: a confirmation, or what went wrong.
pub(super) type Report = Result<String, String>;

/// Both ends of the channel the tasks report through.
pub(super) struct Reports {
    sender: mpsc::UnboundedSender<Report>,
    receiver: mpsc::UnboundedReceiver<Report>,
}

impl Reports {
    pub(super) fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self { sender, receiver }
    }

    #[cfg(test)]
    pub(super) fn send(&self, report: Report) {
        let _ = self.sender.send(report);
    }
}

impl SimpleRtspViewerApp {
    /// Runs once per frame: shows what the finished tasks reported.
    pub(super) fn show_reports(&mut self) {
        while let Ok(report) = self.reports.receiver.try_recv() {
            match report {
                Ok(text) => self.show_notice(NoticeKind::Success, text),
                Err(text) => self.show_notice(NoticeKind::Error, text),
            }
        }
    }

    /// Camera `id` has live video to take a picture of.
    pub(super) fn has_live_video(&self, id: &str) -> bool {
        let connection = self.connection(id);
        connection.has_video && connection.status == ConnectionStatus::Connected
    }

    /// Takes a picture of the enlarged camera; does nothing in the grid.
    pub(super) fn picture_of_enlarged(&mut self, picture_use: PictureUse) {
        if let Some(id) = self.enlarged.clone() {
            self.take_picture(&id, picture_use);
        }
    }

    /// Takes a picture of camera `id`: the next frame of the stream that is
    /// open, at its full size, whatever the size on screen.
    pub(super) fn take_picture(&mut self, id: &str, picture_use: PictureUse) {
        let label = self.camera_label(id);
        let stream = self.streams.get(id).filter(|_| self.has_live_video(id));
        let Some(stream) = stream else {
            let text = format!("\"{label}\" has no live video to take a picture of.");
            self.show_notice(NoticeKind::Error, text);
            return;
        };
        let frame = stream.pictures.ask();
        let time = LocalTime::now();
        let reports = self.reports.sender.clone();
        tokio::spawn(async move {
            let report = match tokio::time::timeout(PICTURE_TIMEOUT, frame).await {
                Ok(Ok(frame)) => tokio::task::spawn_blocking(move || {
                    use_picture(&frame, &label, time, picture_use)
                })
                .await
                .unwrap_or_else(|err| Err(format!("The picture was lost: {err}"))),
                // The camera stopped sending video, or another picture was
                // asked for right after this one, which reports by itself.
                Ok(Err(_)) => return,
                Err(_) => Err(format!("\"{label}\" sent no video for the picture.")),
            };
            // The app may be closing.
            let _ = reports.send(report);
        });
    }
}

impl SimpleRtspViewerApp {
    /// "Export": picks a file and writes the cameras to it, without the logins,
    /// in the format "Import" reads.
    pub(super) fn export_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export cameras")
            .add_filter("JSON", &["json"])
            .set_file_name(EXPORT_FILE)
            .save_file()
        else {
            return;
        };
        self.export_to(path);
    }

    /// Writes the cameras to `path`, outside the UI thread.
    pub(super) fn export_to(&mut self, path: PathBuf) {
        let cameras = self.library.data.cameras.clone();
        let reports = self.reports.sender.clone();
        tokio::task::spawn_blocking(move || {
            let count = cameras.len();
            let report = import::export(&path, &cameras)
                .map(|()| format!("{count} camera(s) exported, without the logins."))
                .map_err(|err| format!("The cameras were not exported: {err}"));
            // The app may be closing.
            let _ = reports.send(report);
        });
    }
}

/// Saves or copies `frame`, a picture of the camera `label` taken at `time`.
fn use_picture(
    frame: &CameraFrame,
    label: &str,
    time: LocalTime,
    picture_use: PictureUse,
) -> Report {
    let [width, height] = frame.size;
    match picture_use {
        PictureUse::Save => snapshot::save(frame, label, time)
            .map(|path| {
                format!(
                    "Picture of \"{label}\" ({width}×{height}) saved to {}",
                    path.display()
                )
            })
            .map_err(|err| format!("The picture was not saved: {err}")),
        PictureUse::Copy => snapshot::copy(frame)
            .map(|()| format!("Picture of \"{label}\" ({width}×{height}) copied."))
            .map_err(|err| format!("The picture was not copied: {err}")),
    }
}
