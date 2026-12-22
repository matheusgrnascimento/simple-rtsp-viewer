//! Video paths of the common camera brands. In RTSP each maker chooses the path
//! of its streams, and it is the part of the address people do not know.
//!
//! The paths come from each maker's own support pages or manuals. A model can
//! still differ, or have them changed in its settings, so they are a starting
//! point the user can edit.

use crate::rtsp_url::DEFAULT_PORT;

/// The paths of a camera's two streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPaths {
    pub main: String,
    /// Substream (lower resolution), if there is one.
    pub sub: Option<String>,
}

/// A camera brand, or several that share the same paths.
#[derive(Debug, PartialEq, Eq)]
pub struct Brand {
    pub name: &'static str,
    /// Usual RTSP port.
    pub port: u16,
    pub main: &'static str,
    pub sub: Option<&'static str>,
    /// Words, in lowercase, that identify the brand in what a camera says about
    /// itself.
    words: &'static [&'static str],
}

impl Brand {
    pub fn paths(&self) -> StreamPaths {
        StreamPaths {
            main: self.main.to_owned(),
            sub: self.sub.map(str::to_owned),
        }
    }
}

/// The known brands, in the order they are shown and tried.
pub const BRANDS: [Brand; 8] = [
    Brand {
        name: "TP-Link Tapo, VIGI",
        port: DEFAULT_PORT,
        main: "/stream1",
        sub: Some("/stream2"),
        words: &["tapo", "vigi", "tp-link", "tplink", "tp-ipc"],
    },
    Brand {
        name: "Intelbras, Dahua, Amcrest",
        port: DEFAULT_PORT,
        main: "/cam/realmonitor?channel=1&subtype=0",
        sub: Some("/cam/realmonitor?channel=1&subtype=1"),
        words: &["intelbras", "dahua", "amcrest"],
    },
    Brand {
        name: "Hikvision",
        port: DEFAULT_PORT,
        main: "/Streaming/Channels/101",
        sub: Some("/Streaming/Channels/102"),
        words: &["hikvision", "hilook"],
    },
    Brand {
        name: "Reolink",
        port: DEFAULT_PORT,
        main: "/Preview_01_main",
        sub: Some("/Preview_01_sub"),
        words: &["reolink"],
    },
    Brand {
        name: "Uniview",
        port: DEFAULT_PORT,
        main: "/media/video1",
        sub: Some("/media/video2"),
        words: &["uniview"],
    },
    Brand {
        name: "Axis",
        port: DEFAULT_PORT,
        main: "/axis-media/media.amp",
        sub: Some("/axis-media/media.amp?resolution=640x360"),
        words: &["axis"],
    },
    Brand {
        name: "Hanwha Wisenet",
        port: DEFAULT_PORT,
        main: "/profile2/media.smp",
        sub: None,
        words: &["hanwha", "wisenet"],
    },
    Brand {
        name: "Foscam",
        port: 88,
        main: "/videoMain",
        sub: Some("/videoSub"),
        words: &["foscam"],
    },
];

/// The brand whose main stream has the path `main`.
pub fn with_main_path(main: &str) -> Option<&'static Brand> {
    BRANDS.iter().find(|brand| brand.main == main)
}

/// The brand with exactly these paths.
pub fn with_paths(paths: &StreamPaths) -> Option<&'static Brand> {
    with_main_path(&paths.main).filter(|brand| brand.sub == paths.sub.as_deref())
}

/// The brand `text`, what a camera says about itself, names. A word only counts
/// from its start: "Praxis" is not "Axis".
pub fn named_in(text: &str) -> Option<&'static Brand> {
    let text = text.to_lowercase();
    let names = |word: &str| {
        text.match_indices(word)
            .any(|(at, _)| !text[..at].ends_with(char::is_alphanumeric))
    };
    BRANDS
        .iter()
        .find(|brand| brand.words.iter().any(|word| names(word)))
}

/// `port` is the usual one of some brand, so another brand may replace it:
/// anything else was typed on purpose.
pub fn is_usual_port(port: &str) -> bool {
    let port = port.trim();
    port.is_empty()
        || port
            .parse()
            .is_ok_and(|port: u16| BRANDS.iter().any(|brand| brand.port == port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_brand_gives_a_valid_address() {
        for brand in &BRANDS {
            for path in [Some(brand.main), brand.sub].into_iter().flatten() {
                let url = crate::rtsp_url::build("10.0.0.1", brand.port, path, None);
                assert!(crate::import::is_valid_rtsp_url(&url), "{url}");
                assert_eq!(crate::rtsp_url::normalize_path(path), path);
            }
            assert_ne!(Some(brand.main), brand.sub, "{}", brand.name);
            assert_eq!(with_paths(&brand.paths()), Some(brand));
        }
    }

    #[test]
    fn a_brand_is_known_by_its_paths() {
        let tapo = with_main_path("/stream1").expect("a known path");
        assert!(tapo.name.contains("Tapo"));
        assert!(with_main_path("/live").is_none());
        let other_sub = StreamPaths {
            main: "/stream1".to_owned(),
            sub: None,
        };
        assert!(with_paths(&other_sub).is_none());
    }

    #[test]
    fn a_brand_is_known_by_what_the_camera_says() {
        let name = |text: &str| named_in(text).map(|brand| brand.name);
        assert_eq!(name("AXIS M1065-L"), Some("Axis"));
        assert_eq!(name("IP camera (Hikvision)"), Some("Hikvision"));
        assert_eq!(name("Tapo_C200"), Some("TP-Link Tapo, VIGI"));
        assert_eq!(name("Praxis 3"), None);
        assert_eq!(name(""), None);
        for brand in &BRANDS {
            assert_eq!(named_in(brand.name), Some(brand));
        }
    }

    #[test]
    fn only_a_port_typed_on_purpose_is_kept() {
        assert!(is_usual_port("") && is_usual_port(" 554 ") && is_usual_port("88"));
        assert!(!is_usual_port("8554") && !is_usual_port("x"));
    }
}
