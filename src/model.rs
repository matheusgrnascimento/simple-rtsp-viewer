//! Domain types shared by the other modules.

/// Camera ready to display: full URLs, already with the login.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Camera {
    /// Stable camera id, which does not change when the address or the login
    /// change. The UI keeps each camera's state by it.
    #[serde(default)]
    pub id: String,
    pub rtsp_url: String,     // up to 2048 characters, validated on import
    pub name: Option<String>, // up to 100 characters, validated on import
    /// The camera's secondary stream (lower resolution), shown in the grid. The
    /// main `rtsp_url` is only opened when the camera is enlarged, or always if
    /// there is no substream. Validated on import like `rtsp_url`.
    #[serde(default)]
    pub substream_url: Option<String>,
}

impl Camera {
    /// URL to open to show the camera: the main one when `main_stream` is
    /// requested (or when there is no substream), the substream otherwise.
    pub fn stream_url(&self, main_stream: bool) -> &str {
        match (&self.substream_url, main_stream) {
            (Some(substream), false) => substream,
            _ => &self.rtsp_url,
        }
    }
}

/// Maximum size, in physical pixels, at which the UI shows a camera's video.
/// The StreamTask scales each frame down to fit it, keeping the aspect ratio,
/// before converting it to RGBA, so it does not convert and send pixels the
/// screen would not show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplaySize {
    pub width: u32,
    pub height: u32,
}

/// Connection status of a camera, used by the UI to pick the visual indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected,
    Disconnected,
    Reconnecting,
}

/// Why a camera is not showing video, for the user to know what to fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    /// The camera asked for a login, or refused the one sent.
    Login,
    /// Nothing answered at the address: camera off, or a wrong IP or port.
    Unreachable,
    /// The camera answered, but does not have this stream path.
    PathNotFound,
    /// The stream has no video, or it is in a format the app does not play.
    UnsupportedVideo,
    /// Anything else, such as a connection that dropped.
    Interrupted,
}

impl StreamFailure {
    /// Short text shown to the user.
    pub fn label(self) -> &'static str {
        match self {
            StreamFailure::Login => "Login refused",
            StreamFailure::Unreachable => "Camera not answering",
            StreamFailure::PathNotFound => "Stream path not found",
            StreamFailure::UnsupportedVideo => "Video not supported",
            StreamFailure::Interrupted => "Reconnecting…",
        }
    }

    /// Trying again does not help until the user changes something.
    pub fn needs_user(self) -> bool {
        matches!(
            self,
            StreamFailure::Login | StreamFailure::PathNotFound | StreamFailure::UnsupportedVideo
        )
    }
}

/// Connection of a camera, as shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection {
    pub status: ConnectionStatus,
    /// Why the last attempt failed, if it did.
    pub failure: Option<StreamFailure>,
    /// The camera already showed video.
    pub has_video: bool,
}

impl Connection {
    /// The first connection is still in progress. The status says disconnected
    /// until the camera answers or fails.
    pub fn is_connecting(self) -> bool {
        self.status == ConnectionStatus::Disconnected && !self.has_video
    }

    /// The camera stays without video until the user fixes something.
    pub fn needs_user(self) -> bool {
        self.status == ConnectionStatus::Reconnecting
            && self.failure.is_some_and(StreamFailure::needs_user)
    }

    /// Short text for the status and, while reconnecting, what is wrong.
    pub fn label(self) -> &'static str {
        match self.status {
            ConnectionStatus::Connected => "Connected",
            ConnectionStatus::Reconnecting => {
                self.failure.unwrap_or(StreamFailure::Interrupted).label()
            }
            ConnectionStatus::Disconnected if self.is_connecting() => "Connecting…",
            ConnectionStatus::Disconnected => "Disconnected",
        }
    }
}

/// Decoded video frame, already at display size and in egui's image format
/// (RGBA, alpha 255). The pixel converter writes straight into this image's
/// buffer, which becomes a texture without any copy or conversion on the UI
/// thread.
pub type CameraFrame = egui::ColorImage;

/// Removes the embedded credentials (`user:password@`) from an RTSP URL,
/// replacing them with `***`, for safe use in logs and messages.
///
/// An RTSP_URL may contain embedded basic authentication
/// (`rtsp://user:password@host/path`); logging the raw URL would leak the
/// password in plain text. This function keeps the host and path (useful for
/// diagnostics) and hides only the `userinfo`. URLs without credentials are
/// returned unchanged.
pub fn redact_rtsp_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;

    // The `authority` runs up to the first '/' after the scheme (or the end of
    // the string).
    let authority_end = url[authority_start..]
        .find('/')
        .map(|idx| authority_start + idx)
        .unwrap_or(url.len());
    let authority = &url[authority_start..authority_end];

    match authority.rfind('@') {
        Some(at_idx) => {
            let host_port = &authority[at_idx + 1..];
            format!(
                "{}***@{}{}",
                &url[..authority_start],
                host_port,
                &url[authority_end..]
            )
        }
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_userinfo_preserving_host_and_path() {
        assert_eq!(
            redact_rtsp_credentials("rtsp://user:pass@192.168.1.10:554/stream1"),
            "rtsp://***@192.168.1.10:554/stream1"
        );
    }

    #[test]
    fn leaves_url_without_credentials_unchanged() {
        assert_eq!(
            redact_rtsp_credentials("rtsp://192.168.1.20/stream1"),
            "rtsp://192.168.1.20/stream1"
        );
    }

    #[test]
    fn at_sign_in_path_is_not_treated_as_credentials() {
        assert_eq!(
            redact_rtsp_credentials("rtsp://host/path@x"),
            "rtsp://host/path@x"
        );
    }

    #[test]
    fn redacts_password_containing_at_sign() {
        assert_eq!(
            redact_rtsp_credentials("rtsp://user:p@ss@host/s"),
            "rtsp://***@host/s"
        );
    }

    #[test]
    fn non_url_string_is_unchanged() {
        assert_eq!(redact_rtsp_credentials("not a url"), "not a url");
    }

    #[test]
    fn stream_url_uses_main_only_when_requested() {
        let camera = Camera {
            id: "a".to_string(),
            rtsp_url: "rtsp://host/main".to_string(),
            name: None,
            substream_url: Some("rtsp://host/sub".to_string()),
        };
        assert_eq!(camera.stream_url(false), "rtsp://host/sub");
        assert_eq!(camera.stream_url(true), "rtsp://host/main");
    }

    #[test]
    fn stream_url_without_substream_is_always_main() {
        let camera = Camera {
            id: "b".to_string(),
            rtsp_url: "rtsp://host/main".to_string(),
            name: None,
            substream_url: None,
        };
        assert_eq!(camera.stream_url(false), "rtsp://host/main");
        assert_eq!(camera.stream_url(true), "rtsp://host/main");
    }
}
