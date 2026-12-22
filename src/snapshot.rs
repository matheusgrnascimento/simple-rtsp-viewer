//! Pictures of a camera: writing one to the user's Pictures folder and copying
//! one to the clipboard. Everything here blocks (encoding, disk, clipboard):
//! call it outside the UI thread.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use eframe::icon_data::IconDataExt;

use crate::model::CameraFrame;

/// The app's folder inside the user's Pictures folder.
const FOLDER: &str = "Simple RTSP Viewer";
/// Longest camera name used in a file name, in characters.
const MAX_NAME: usize = 80;
/// Pictures of one camera in the same second before giving up on a free name.
const MAX_SAME_NAME: u32 = 100;

/// Date and time in the user's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl LocalTime {
    pub fn now() -> Self {
        #[cfg(windows)]
        {
            // SAFETY: a plain struct, valid zeroed, which the call fills in.
            let now = unsafe {
                let mut now: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
                windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now);
                now
            };
            Self {
                year: now.wYear,
                month: now.wMonth,
                day: now.wDay,
                hour: now.wHour,
                minute: now.wMinute,
                second: now.wSecond,
            }
        }
        #[cfg(not(windows))]
        Self {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        }
    }
}

/// Writes `picture` as a PNG in the app's folder inside the Pictures folder and
/// returns the file.
pub fn save(picture: &CameraFrame, camera: &str, time: LocalTime) -> Result<PathBuf, String> {
    let folder = pictures_folder().ok_or("the Pictures folder was not found")?;
    save_in(&folder.join(FOLDER), picture, camera, time)
}

fn save_in(
    folder: &Path,
    picture: &CameraFrame,
    camera: &str,
    time: LocalTime,
) -> Result<PathBuf, String> {
    let png = encode_png(picture)?;
    std::fs::create_dir_all(folder)
        .map_err(|err| format!("{} could not be created: {err}", folder.display()))?;
    let stem = file_stem(camera, time);
    for copy in 1..=MAX_SAME_NAME {
        let name = if copy == 1 {
            format!("{stem}.png")
        } else {
            format!("{stem} ({copy}).png")
        };
        let path = folder.join(name);
        // Never replaces a picture that is already there.
        let mut file = match File::create_new(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("{} could not be created: {err}", path.display())),
        };
        if let Err(err) = file.write_all(&png) {
            // Half a picture is of no use.
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("{} could not be written: {err}", path.display()));
        }
        return Ok(path);
    }
    Err(format!("{} already has this picture", folder.display()))
}

/// Puts `picture` in the clipboard, to paste in another program.
pub fn copy(picture: &CameraFrame) -> Result<(), String> {
    let [width, height] = picture.size;
    arboard::Clipboard::new()
        .and_then(|mut clipboard| {
            clipboard.set_image(arboard::ImageData {
                width,
                height,
                bytes: picture.as_raw().into(),
            })
        })
        .map_err(|err| err.to_string())
}

/// Uses the PNG encoder eframe has for icons, so the app needs no image library
/// of its own.
fn encode_png(picture: &CameraFrame) -> Result<Vec<u8>, String> {
    let side = |length: usize| u32::try_from(length).map_err(|err| err.to_string());
    egui::IconData {
        rgba: picture.as_raw().to_vec(),
        width: side(picture.width())?,
        height: side(picture.height())?,
    }
    .to_png_bytes()
}

/// File name, without the extension: the camera and when the picture was taken.
/// Windows does not allow some characters in it, nor a name such as "CON" (the
/// date that follows takes care of that).
fn file_stem(camera: &str, time: LocalTime) -> String {
    let name: String = camera
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .take(MAX_NAME)
        .collect();
    let name = match name.trim() {
        "" => "Camera",
        name => name,
    };
    let LocalTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    } = time;
    format!("{name} {year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
}

/// The user's Pictures folder, wherever it is (OneDrive can move it).
fn pictures_folder() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{FOLDERID_Pictures, SHGetKnownFolderPath};

        let mut path: *mut u16 = std::ptr::null_mut();
        // SAFETY: on success `path` is a null-terminated string that this code
        // owns; it has to be released in any case.
        unsafe {
            let result =
                SHGetKnownFolderPath(&FOLDERID_Pictures, 0, std::ptr::null_mut(), &mut path);
            let folder = (result == 0 && !path.is_null()).then(|| {
                let length = (0..).take_while(|&i| *path.add(i) != 0).count();
                let text = std::slice::from_raw_parts(path, length);
                PathBuf::from(std::ffi::OsString::from_wide(text))
            });
            CoTaskMemFree(path.cast());
            folder
        }
    }
    #[cfg(not(windows))]
    None
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    #[ignore = "replaces what the user copied"]
    fn a_copied_picture_is_in_the_clipboard() {
        let pixels: Vec<u8> = (0..6u8)
            .flat_map(|i| [i * 40, 255 - i * 40, i, 255])
            .collect();
        copy(&CameraFrame::from_rgba_unmultiplied([3, 2], &pixels)).expect("copied");
        let copied = arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.get_image())
            .expect("a picture in the clipboard");
        assert_eq!((copied.width, copied.height), (3, 2));
        assert_eq!(copied.bytes.as_ref(), pixels);
    }

    const TIME: LocalTime = LocalTime {
        year: 2026,
        month: 3,
        day: 9,
        hour: 7,
        minute: 5,
        second: 0,
    };

    #[test]
    fn the_file_name_has_the_camera_and_the_time() {
        assert_eq!(file_stem("Garage", TIME), "Garage 2026-03-09 07-05-00");
        assert_eq!(
            file_stem("Back: door/left?", TIME),
            "Back_ door_left_ 2026-03-09 07-05-00"
        );
        assert_eq!(file_stem("  ", TIME), "Camera 2026-03-09 07-05-00");
    }

    #[test]
    fn a_second_picture_does_not_replace_the_first() {
        let folder = std::env::temp_dir().join(format!(
            "simple_rtsp_viewer_pictures_{}",
            std::process::id()
        ));
        let mut picture = CameraFrame::new([4, 2], egui::Color32::RED);
        picture.pixels[5] = egui::Color32::from_rgb(1, 2, 3);

        let first = save_in(&folder, &picture, "Garage", TIME).expect("the first is saved");
        let second = save_in(&folder, &picture, "Garage", TIME).expect("the second is saved");
        assert_ne!(first, second);
        assert!(second.ends_with("Garage 2026-03-09 07-05-00 (2).png"));

        // The file has the same pixels, at the same size.
        let bytes = std::fs::read(&first).expect("the file is there");
        let read = eframe::icon_data::from_png_bytes(&bytes).expect("it is a PNG");
        assert_eq!((read.width, read.height), (4, 2));
        assert_eq!(read.rgba, picture.as_raw());
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn the_pictures_folder_exists() {
        assert!(pictures_folder().is_some_and(|folder| folder.is_absolute()));
    }

    proptest! {
        // Any camera name gives a file name Windows accepts.
        #[test]
        fn property_file_names_are_valid(name in any::<String>()) {
            let stem = file_stem(&name, TIME);
            prop_assert!(!stem.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']));
            prop_assert!(!stem.chars().any(char::is_control));
            prop_assert!(stem.chars().count() <= MAX_NAME + 20);
            prop_assert!(!stem.starts_with(' ') && stem.ends_with("07-05-00"));
        }
    }
}
