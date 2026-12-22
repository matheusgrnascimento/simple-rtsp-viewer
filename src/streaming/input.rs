//! Opens an RTSP source with only the parts of FFmpeg the app needs.
//!
//! Everything a camera sends (and, during a network scan, anything a device on
//! the network answers) goes through FFmpeg's demuxers and decoders, which have
//! a long history of memory-safety bugs. FFmpeg ships dozens of protocols,
//! formats and codecs the app never uses, and an RTSP session description can
//! ask for any of them. So the source is opened with allow lists: the RTSP
//! demuxer over TCP only, and only the video and audio codecs cameras use. A
//! stream in any other codec is refused before a decoder is opened for it.

use ffmpeg_next::codec::Id;

use crate::model::StreamFailure;

/// Network protocols FFmpeg may open: RTSP, interleaved over its own TCP
/// connection (`rtsp_transport` is forced to `tcp`).
const PROTOCOLS: &str = "rtsp,tcp";
/// Container formats FFmpeg may use: only the RTSP demuxer.
const FORMATS: &str = "rtsp";

/// Video codecs of IP cameras.
const VIDEO_CODECS: [Id; 3] = [Id::H264, Id::HEVC, Id::MJPEG];
/// Audio codecs of IP cameras: G.711 (A-law and µ-law), G.726, AAC and Opus.
const AUDIO_CODECS: [Id; 6] = [
    Id::PCM_ALAW,
    Id::PCM_MULAW,
    Id::ADPCM_G726,
    Id::ADPCM_G726LE,
    Id::AAC,
    Id::OPUS,
];

pub fn is_allowed_video(id: Id) -> bool {
    VIDEO_CODECS.contains(&id)
}

pub fn is_allowed_audio(id: Id) -> bool {
    AUDIO_CODECS.contains(&id)
}

/// Names of the allowed decoders, for FFmpeg's `codec_whitelist`, which limits
/// the decoders FFmpeg opens on its own while reading the stream information.
fn decoder_names() -> String {
    VIDEO_CODECS
        .iter()
        .chain(&AUDIO_CODECS)
        .filter_map(|id| ffmpeg_next::codec::decoder::find(*id))
        .map(|codec| codec.name().to_owned())
        .collect::<Vec<_>>()
        .join(",")
}

/// Opens `url` (RTSP over TCP) and reads its stream information. `timeout` is
/// the network timeout: without it a connection that hangs would block the
/// read forever.
pub fn open(
    url: &str,
    timeout: std::time::Duration,
) -> Result<ffmpeg_next::format::context::Input, ffmpeg_next::Error> {
    let mut options = ffmpeg_next::Dictionary::new();
    options.set("rtsp_transport", "tcp");
    // Socket timeout, in microseconds.
    options.set("timeout", &timeout.as_micros().to_string());
    options.set("protocol_whitelist", PROTOCOLS);
    options.set("format_whitelist", FORMATS);
    options.set("codec_whitelist", &decoder_names());
    ffmpeg_next::format::input_with_dictionary(url, options)
}

/// What an error returned by `open` means to the user.
pub fn failure_of(err: ffmpeg_next::Error) -> StreamFailure {
    match err {
        ffmpeg_next::Error::HttpUnauthorized | ffmpeg_next::Error::HttpForbidden => {
            StreamFailure::Login
        }
        ffmpeg_next::Error::HttpNotFound => StreamFailure::PathNotFound,
        // An operating system error: the connection was refused or timed out.
        ffmpeg_next::Error::Other { .. } => StreamFailure::Unreachable,
        _ => StreamFailure::Interrupted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_camera_codecs_are_allowed() {
        assert!(is_allowed_video(Id::H264) && is_allowed_video(Id::HEVC));
        assert!(!is_allowed_video(Id::VP9) && !is_allowed_video(Id::PNG));
        assert!(is_allowed_audio(Id::PCM_ALAW) && is_allowed_audio(Id::AAC));
        assert!(!is_allowed_audio(Id::MP3) && !is_allowed_audio(Id::H264));
    }

    #[test]
    fn the_decoder_allow_list_names_the_linked_decoders() {
        ffmpeg_next::init().expect("FFmpeg initializes");
        let names = decoder_names();
        for name in ["h264", "hevc", "pcm_alaw", "aac"] {
            assert!(
                names.split(',').any(|n| n == name),
                "{name} missing: {names}"
            );
        }
    }

    #[test]
    fn other_protocols_are_refused() {
        ffmpeg_next::init().expect("FFmpeg initializes");
        // A local file is the classic way to abuse a media URL: refused before
        // anything is read.
        let file = std::env::temp_dir().join("simple_rtsp_viewer_not_allowed.wav");
        std::fs::write(&file, tiny_wav()).expect("temp file written");
        let url = format!("file:{}", file.display());
        // Plain FFmpeg opens it (so the refusal below is the allow lists'
        // doing, not a bad file)...
        assert!(ffmpeg_next::format::input(&url).is_ok());
        // ...the app's `open` does not.
        assert!(open(&url, std::time::Duration::from_secs(1)).is_err());
        let _ = std::fs::remove_file(file);
    }

    /// A valid 8 kHz mono 16-bit WAV file with 100 ms of silence.
    fn tiny_wav() -> Vec<u8> {
        let samples = 800u32;
        let data_len = samples * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(wav.len() + data_len as usize, 0);
        wav
    }
}
