//! The stdio protocol between Banana and this add-on.
//!
//! Each frame is a 4-byte little-endian length, then that many bytes of UTF-8 JSON: one object with a `type`. Frames
//! from the host are at most 64 KiB, frames from the add-on at most 1 MiB. Unknown types and unknown fields are refused
//! in both directions. This mirrors `docs/addons.md` in banana-music/banana; the tests pin the golden frames from it.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};

pub const PROTOCOL: u32 = 1;
/// The largest frame the host sends to the add-on.
pub const MAX_TO_ADDON: usize = 64 * 1024;
/// The largest frame the add-on may send.
pub const MAX_FROM_ADDON: usize = 1024 * 1024;
/// The most tracks one answer may hold.
pub const MAX_TRACKS: usize = 50;
/// A search query, trimmed, in bytes.
pub const MAX_QUERY_BYTES: usize = 120;
/// A pasted URL, in bytes.
pub const MAX_URL_BYTES: usize = 500;
/// The capabilities this add-on declares, in the order the hello frame lists them.
pub const CAPABILITIES: [&str; 2] = ["search", "resolve"];

/// Banana to the add-on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HostMessage {
    Hello { protocol: u32, banana: String },
    Search { id: u32, query: String },
    Resolve { id: u32, url: String },
    Shutdown,
}

/// One track in a `results` answer. A SoundCloud track always carries its canonical public `permalink`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
}

/// The add-on to Banana.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AddonMessage {
    Hello {
        protocol: u32,
        capabilities: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Results {
        id: u32,
        tracks: Vec<Track>,
    },
    Error {
        id: u32,
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    Offline,
    RateLimited,
    NotFound,
    Unsupported,
    Failed,
}

impl AddonMessage {
    /// True when the message stays inside the bounds the host checks.
    pub fn is_bounded(&self) -> bool {
        match self {
            Self::Hello {
                protocol,
                capabilities,
                name,
            } => {
                *protocol == PROTOCOL
                    && capabilities.len() <= 8
                    && capabilities
                        .iter()
                        .all(|c| CAPABILITIES.contains(&c.as_str()))
                    && name.as_ref().is_none_or(|n| n.chars().count() <= 60)
            }
            Self::Results { tracks, .. } => tracks.len() <= MAX_TRACKS,
            Self::Error { .. } => true,
        }
    }
}

/// Decodes one add-on frame body the way the host does: one known message within its bounds.
pub fn decode_addon(body: &[u8]) -> Result<AddonMessage, FrameError> {
    let message: AddonMessage = serde_json::from_slice(body).map_err(|_| FrameError::Malformed)?;
    if message.is_bounded() {
        Ok(message)
    } else {
        Err(FrameError::Malformed)
    }
}

/// Decodes one host frame body: one known message with exactly its documented fields and no others. The key check is
/// explicit because serde's `deny_unknown_fields` does not refuse extra keys on a unit variant such as `shutdown`.
pub fn decode_host(body: &[u8]) -> Result<HostMessage, FrameError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| FrameError::Malformed)?;
    let object = value.as_object().ok_or(FrameError::Malformed)?;
    let expected: &[&str] = match object.get("type").and_then(serde_json::Value::as_str) {
        Some("hello") => &["type", "protocol", "banana"],
        Some("search") => &["type", "id", "query"],
        Some("resolve") => &["type", "id", "url"],
        Some("shutdown") => &["type"],
        _ => return Err(FrameError::Malformed),
    };
    if object.len() != expected.len() || !object.keys().all(|key| expected.contains(&key.as_str()))
    {
        return Err(FrameError::Malformed);
    }
    serde_json::from_value(value).map_err(|_| FrameError::Malformed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The stream ended inside a frame, or could not be read.
    Broken,
    /// A frame longer than allowed.
    TooLarge,
    /// Not one valid message.
    Malformed,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broken => f.write_str("broken frame"),
            Self::TooLarge => f.write_str("frame too large"),
            Self::Malformed => f.write_str("malformed message"),
        }
    }
}

/// A frame ready to write: length, then body. Refuses a message that breaks the protocol bounds.
pub fn encode_frame(message: &AddonMessage) -> Result<Vec<u8>, FrameError> {
    if !message.is_bounded() {
        return Err(FrameError::Malformed);
    }
    let body = serde_json::to_vec(message).map_err(|_| FrameError::Malformed)?;
    if body.len() > MAX_FROM_ADDON {
        return Err(FrameError::TooLarge);
    }
    let length = u32::try_from(body.len()).map_err(|_| FrameError::TooLarge)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Reads frames from the host's standard input.
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    max: usize,
}

impl<R: Read> FrameReader<R> {
    pub fn new(inner: R, max: usize) -> Self {
        Self { inner, max }
    }

    /// The next frame's body. `Ok(None)` when the stream ended between frames.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        let mut length = [0u8; 4];
        let mut filled = 0;
        while filled < length.len() {
            match self.inner.read(&mut length[filled..]) {
                Ok(0) if filled == 0 => return Ok(None),
                Ok(0) => return Err(FrameError::Broken),
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(FrameError::Broken),
            }
        }
        let length = u32::from_le_bytes(length) as usize;
        if length > self.max {
            return Err(FrameError::TooLarge);
        }
        let mut body = vec![0u8; length];
        self.inner
            .read_exact(&mut body)
            .map_err(|_| FrameError::Broken)?;
        Ok(Some(body))
    }
}

/// Writes one frame and flushes.
pub fn write_frame(writer: &mut impl Write, frame: &[u8]) -> io::Result<()> {
    writer.write_all(frame)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(body: &str) -> Vec<u8> {
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        frame
    }

    #[test]
    fn host_hello_golden_frame_decodes_from_the_documented_shape() {
        let body = r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#;
        let frame = framed(body);
        let mut reader = FrameReader::new(frame.as_slice(), MAX_TO_ADDON);
        let got = reader.next_frame().unwrap().unwrap();
        assert_eq!(got, body.as_bytes());
        assert_eq!(
            decode_host(&got).unwrap(),
            HostMessage::Hello {
                protocol: 1,
                banana: "0.1.0".into()
            }
        );
        assert_eq!(reader.next_frame().unwrap(), None);
        // One read at a time returns the same body, so short reads cannot lose bytes.
        let mut short = FrameReader::new(Chunked(&frame, 1), MAX_TO_ADDON);
        assert_eq!(short.next_frame().unwrap().unwrap(), body.as_bytes());
        assert_eq!(short.next_frame().unwrap(), None);
    }

    struct Chunked<'a>(&'a [u8], usize);

    impl Read for Chunked<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let n = self.1.min(buf.len()).min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn host_search_resolve_and_shutdown_golden_frames_decode() {
        let search = framed(r#"{"type":"search","id":7,"query":"night drive"}"#);
        let mut reader = FrameReader::new(search.as_slice(), MAX_TO_ADDON);
        let body = reader.next_frame().unwrap().unwrap();
        assert_eq!(
            decode_host(&body).unwrap(),
            HostMessage::Search {
                id: 7,
                query: "night drive".into()
            }
        );
        let resolve = framed(
            r#"{"type":"resolve","id":4294967295,"url":"https://soundcloud.com/uploader/night-drive"}"#,
        );
        let mut reader = FrameReader::new(resolve.as_slice(), MAX_TO_ADDON);
        let body = reader.next_frame().unwrap().unwrap();
        assert_eq!(
            decode_host(&body).unwrap(),
            HostMessage::Resolve {
                id: u32::MAX,
                url: "https://soundcloud.com/uploader/night-drive".into()
            }
        );
        let shutdown = framed(r#"{"type":"shutdown"}"#);
        let mut reader = FrameReader::new(shutdown.as_slice(), MAX_TO_ADDON);
        let body = reader.next_frame().unwrap().unwrap();
        assert_eq!(decode_host(&body).unwrap(), HostMessage::Shutdown);
    }

    #[test]
    fn addon_hello_golden_frame_matches_the_documented_shape() {
        let message = AddonMessage::Hello {
            protocol: PROTOCOL,
            capabilities: CAPABILITIES.iter().map(|c| c.to_string()).collect(),
            name: Some("SoundCloud (unofficial)".into()),
        };
        let expected_body = r#"{"type":"hello","protocol":1,"capabilities":["search","resolve"],"name":"SoundCloud (unofficial)"}"#;
        assert_eq!(encode_frame(&message).unwrap(), framed(expected_body));
        assert_eq!(decode_addon(expected_body.as_bytes()).unwrap(), message);
        // Name is optional.
        let bare = r#"{"type":"hello","protocol":1,"capabilities":["search","resolve"]}"#;
        assert_eq!(
            decode_addon(bare.as_bytes()).unwrap(),
            AddonMessage::Hello {
                protocol: 1,
                capabilities: vec!["search".into(), "resolve".into()],
                name: None
            }
        );
    }

    #[test]
    fn results_golden_frame_carries_the_documented_track_fields() {
        let track = Track {
            id: "soundcloud:tracks:123".into(),
            title: "Night Drive".into(),
            artist: "Uploader".into(),
            album: Some("Optional".into()),
            duration_ms: Some(215000),
            permalink: "https://soundcloud.com/uploader/night-drive".into(),
            artwork_url: Some("https://i1.sndcdn.com/artworks-abc-large.jpg".into()),
        };
        let message = AddonMessage::Results {
            id: 5,
            tracks: vec![track.clone()],
        };
        let expected_body = r#"{"type":"results","id":5,"tracks":[{"id":"soundcloud:tracks:123","title":"Night Drive","artist":"Uploader","album":"Optional","durationMs":215000,"permalink":"https://soundcloud.com/uploader/night-drive","artworkUrl":"https://i1.sndcdn.com/artworks-abc-large.jpg"}]}"#;
        assert_eq!(encode_frame(&message).unwrap(), framed(expected_body));
        assert_eq!(decode_addon(expected_body.as_bytes()).unwrap(), message);
        // Optional fields are left out, not sent as null.
        let slim = AddonMessage::Results {
            id: 5,
            tracks: vec![Track {
                album: None,
                duration_ms: None,
                artwork_url: None,
                ..track
            }],
        };
        let body = serde_json::to_string(&slim).unwrap();
        assert_eq!(
            body,
            r#"{"type":"results","id":5,"tracks":[{"id":"soundcloud:tracks:123","title":"Night Drive","artist":"Uploader","permalink":"https://soundcloud.com/uploader/night-drive"}]}"#
        );
        // A full answer of 50 tracks is fine; 51 is refused.
        let fifty = vec![slim_track(); MAX_TRACKS];
        assert!(
            encode_frame(&AddonMessage::Results {
                id: 1,
                tracks: fifty
            })
            .is_ok()
        );
        let mut over = vec![slim_track(); MAX_TRACKS];
        over.push(slim_track());
        assert_eq!(
            encode_frame(&AddonMessage::Results {
                id: 1,
                tracks: over
            }),
            Err(FrameError::Malformed)
        );
    }

    fn slim_track() -> Track {
        Track {
            id: "soundcloud:tracks:1".into(),
            title: "T".into(),
            artist: "A".into(),
            album: None,
            duration_ms: None,
            permalink: "https://soundcloud.com/a/t".into(),
            artwork_url: None,
        }
    }

    #[test]
    fn error_golden_frame_uses_camel_case_code_and_optional_retry() {
        let rate = AddonMessage::Error {
            id: 9,
            code: ErrorCode::RateLimited,
            retry_after_ms: Some(30000),
        };
        let expected = r#"{"type":"error","id":9,"code":"rateLimited","retryAfterMs":30000}"#;
        assert_eq!(encode_frame(&rate).unwrap(), framed(expected));
        assert_eq!(decode_addon(expected.as_bytes()).unwrap(), rate);
        for (code, name) in [
            (ErrorCode::Offline, "offline"),
            (ErrorCode::NotFound, "notFound"),
            (ErrorCode::Unsupported, "unsupported"),
            (ErrorCode::Failed, "failed"),
        ] {
            let message = AddonMessage::Error {
                id: 1,
                code,
                retry_after_ms: None,
            };
            let body = serde_json::to_string(&message).unwrap();
            assert_eq!(
                body,
                format!(r#"{{"type":"error","id":1,"code":"{name}"}}"#)
            );
            assert_eq!(decode_addon(body.as_bytes()).unwrap(), message);
        }
    }

    #[test]
    fn unknown_fields_and_unknown_types_are_refused_both_ways() {
        for bad in [
            r#"{"type":"hello","protocol":1,"banana":"0.1.0","extra":true}"#,
            r#"{"type":"search","id":1,"query":"a","limit":5}"#,
            r#"{"type":"resolve","id":1,"url":"https://soundcloud.com/a/b","extra":null}"#,
            r#"{"type":"shutdown","id":1}"#,
            r#"{"type":"account","id":1,"action":"status"}"#,
            r#"{"type":"play","id":1}"#,
            r#"{"type":"unknown"}"#,
            r#"{}"#,
            r#"[]"#,
            r#"not json"#,
        ] {
            assert_eq!(
                decode_host(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }
        for bad in [
            r#"{"type":"hello","protocol":1,"capabilities":["search"],"extra":1}"#,
            r#"{"type":"results","id":1,"tracks":[],"extra":1}"#,
            r#"{"type":"error","id":1,"code":"failed","extra":1}"#,
            r#"{"type":"results","id":1,"tracks":[{"id":"a","title":"t","artist":"a","permalink":"https://soundcloud.com/a/b","extra":1}]}"#,
            r#"{"type":"results","id":1,"tracks":[{"id":"a","title":"t","permalink":"https://soundcloud.com/a/b"}]}"#,
            r#"{"type":"error","id":1,"code":"teapot"}"#,
            r#"{"type":"account","id":1,"signedIn":false}"#,
            r#"{"type":"hello","protocol":2,"capabilities":["search"]}"#,
            r#"{"type":"hello","protocol":1,"capabilities":["play"]}"#,
        ] {
            assert_eq!(
                decode_addon(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }
        let long_name = "n".repeat(61);
        assert!(
            decode_addon(
                format!(
                    r#"{{"type":"hello","protocol":1,"capabilities":[],"name":"{long_name}"}}"#
                )
                .as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn frames_over_the_limit_truncated_or_oversized_fail() {
        // A 64 KiB limit frame is read; one byte more is refused before reading the body.
        let oversized = (MAX_TO_ADDON as u32 + 1).to_le_bytes();
        let mut reader = FrameReader::new(oversized.as_slice(), MAX_TO_ADDON);
        assert_eq!(reader.next_frame(), Err(FrameError::TooLarge));
        let short_length = [0u8, 1, 0];
        let mut reader = FrameReader::new(short_length.as_slice(), MAX_TO_ADDON);
        assert_eq!(reader.next_frame(), Err(FrameError::Broken));
        let truncated = [5u8, 0, 0, 0, b'{', b'}'];
        let mut reader = FrameReader::new(truncated.as_slice(), MAX_TO_ADDON);
        assert_eq!(reader.next_frame(), Err(FrameError::Broken));
        // Non-UTF-8 body is not a message.
        let bad_utf8 = [2u8, 0, 0, 0, 0xff, 0xfe];
        let mut reader = FrameReader::new(bad_utf8.as_slice(), MAX_TO_ADDON);
        let body = reader.next_frame().unwrap().unwrap();
        assert_eq!(decode_host(&body), Err(FrameError::Malformed));
        // Length prefix is little-endian: 256 bytes is 00 01 00 00.
        let body = vec![b' '; 256];
        let mut frame = vec![0u8, 1, 0, 0];
        frame.extend_from_slice(&body);
        let mut reader = FrameReader::new(frame.as_slice(), MAX_TO_ADDON);
        assert_eq!(reader.next_frame().unwrap().unwrap().len(), 256);
        // An empty body is malformed, not an empty message.
        let empty = [0u8, 0, 0, 0];
        let mut reader = FrameReader::new(empty.as_slice(), MAX_TO_ADDON);
        let body = reader.next_frame().unwrap().unwrap();
        assert_eq!(decode_host(&body), Err(FrameError::Malformed));
    }
}
