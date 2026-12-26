//! The stdio protocol between Banana and this add-on.
//!
//! Each frame is a 4-byte little-endian length, then that many bytes of UTF-8 JSON: one object with a `type`. Frames
//! from the host are at most 64 KiB, frames from the add-on at most 1 MiB. Unknown types and unknown fields are refused
//! in both directions. This mirrors `docs/addons.md` in banana-music/banana; the tests pin the golden frames from it.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};
use zeroize::Zeroizing;

pub const PROTOCOL: u32 = 1;
/// The largest frame the host sends to the add-on.
pub const MAX_TO_ADDON: usize = 64 * 1024;
/// The largest frame the add-on may send.
pub const MAX_FROM_ADDON: usize = 1024 * 1024;
/// The most tracks one answer may hold.
pub const MAX_TRACKS: usize = 50;
/// The most collections one artist answer may hold.
pub const MAX_COLLECTIONS: usize = 50;
/// A search query, trimmed, in bytes.
pub const MAX_QUERY_BYTES: usize = 120;
/// A pasted URL or browse reference, in bytes.
pub const MAX_URL_BYTES: usize = 500;
/// The limit for each optional list in a search answer.
pub const MAX_CATALOG_RESULTS: usize = 10;
/// The capabilities this add-on declares, in the order the hello frame lists them.
pub const CAPABILITIES: [&str; 9] = [
    "search",
    "catalogSearch",
    "resolve",
    "browse",
    "browseTracks",
    "related",
    "account",
    "library",
    "home",
];
/// The longest cursor for a page of a list, in bytes. Banana refuses a longer one.
/// The rows of playlists a `picks` shelf holds, and the playlists in one.
pub const MAX_HOME_ROWS: usize = 3;
pub const MAX_HOME_PICKS: usize = 20;
pub const MAX_CURSOR_BYTES: usize = 400;
/// The most account token bytes the add-on will accept.
pub const MAX_ACCOUNT_TOKEN_BYTES: usize = 4096;

/// A SoundCloud web session token from the host. Zeroized when dropped and never shown in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountToken(Zeroizing<String>);

impl AccountToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for AccountToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountToken(<redacted>)")
    }
}

impl<'de> Deserialize<'de> for AccountToken {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::new(value))
    }
}

/// Whether `token` is acceptable: 1 to [`MAX_ACCOUNT_TOKEN_BYTES`] printable ASCII bytes, no spaces.
pub fn is_account_token(token: &str) -> bool {
    (1..=MAX_ACCOUNT_TOKEN_BYTES).contains(&token.len())
        && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Banana to the add-on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HostMessage {
    Hello {
        protocol: u32,
        banana: String,
        /// True when this host can open its SoundCloud sign-in window and send `accountToken`. Omitted when false.
        #[serde(default)]
        sign_in_window: bool,
    },
    Search {
        id: u32,
        query: String,
    },
    CatalogSearch {
        id: u32,
        query: String,
    },
    /// The web session token Banana captured in its sign-in window. Answered with an `account` frame.
    AccountToken {
        id: u32,
        token: AccountToken,
    },
    /// Account state question, sign-in request or sign-out. Answered with an `account` frame.
    Account {
        id: u32,
        action: AccountAction,
    },
    Resolve {
        id: u32,
        url: String,
    },
    Artist {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
    },
    Collection {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
    },
    /// Songs SoundCloud considers similar to one track, named by its link. Answered with a `results` frame. Sent only
    /// because the hello listed `related`.
    Related {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
    },
    /// One page of all an artist's tracks, newest first. `cursor` is absent for the first page and otherwise the `next` of
    /// the page before. Sent only because the hello listed `browseTracks`.
    ArtistTracks {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
        #[serde(default)]
        cursor: Option<String>,
    },
    /// One page of a list of the signed-in account. `cursor` works as in `artistTracks`. Sent only because the hello listed
    /// `library`, and only while the account is signed in.
    Library {
        id: u32,
        list: LibraryList,
        #[serde(default)]
        cursor: Option<String>,
    },
    /// One shelf of Banana's Home. Sent only because the hello listed `home`.
    Home {
        id: u32,
        shelf: HomeShelf,
    },
    Shutdown,
}

/// A shelf of Home.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HomeShelf {
    /// SoundCloud's trending songs. No account.
    Trending,
    /// The playlists SoundCloud picks for everyone. No account.
    Picks,
    /// The songs the account played lately on SoundCloud.
    Recent,
    /// New songs from the artists the account follows.
    Feed,
    /// Songs SoundCloud picks for the account.
    ForYou,
}

/// A row of playlists under SoundCloud's own title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HomeRow {
    pub title: String,
    pub collections: Vec<CollectionSummary>,
}

/// A list of the signed-in account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LibraryList {
    /// Liked songs.
    Likes,
    /// The account's own playlists and albums, private ones included.
    Playlists,
    /// Liked playlists and albums of others.
    LikedPlaylists,
    /// Followed artists.
    Following,
}

impl LibraryList {
    /// The word for it on the wire, which also starts its cursors.
    pub fn word(self) -> &'static str {
        match self {
            Self::Likes => "likes",
            Self::Playlists => "playlists",
            Self::LikedPlaylists => "likedPlaylists",
            Self::Following => "following",
        }
    }
}

/// What the host asks about the account. `signIn` asks the add-on to start the window flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountAction {
    Status,
    SignIn,
    SignOut,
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
    /// The day it came out, `YYYY-MM-DD`. Like `upload_date` it is sent only to a Banana that reads it: any other stops an
    /// add-on for a field it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    /// The day it was put on SoundCloud, when no release day is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_date: Option<String>,
    /// The recording's ISRC from the label's data, in its one form (see [`clean_isrc`]), only for a Banana that reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// SoundCloud verified the account that uploaded it. Only for a Banana that reads it, and left out when it didn't.
    #[serde(default, skip_serializing_if = "is_false")]
    pub uploader_verified: bool,
}

/// An ISRC in its one form: two letters, three letters or digits, seven digits, upper case. Labels often write it with
/// dashes or in lower case; anything else is `None`.
pub fn clean_isrc(raw: &str) -> Option<String> {
    let code: String = raw
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let bytes = code.as_bytes();
    let fine = bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && bytes[5..].iter().all(u8::is_ascii_digit);
    fine.then_some(code)
}

/// Public profile metadata for an artist (SoundCloud user).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// The wide picture across the profile. Only an `artist` answer has it, and only for a Banana that reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followers_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
}

/// What kind of collection a SoundCloud set represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CollectionKind {
    Album,
    Ep,
    Single,
    Playlist,
}

/// Summary of an album or playlist listed on an artist page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CollectionSummary {
    pub id: String,
    pub title: String,
    pub kind: CollectionKind,
    pub artist: String,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
}

/// Metadata for a SoundCloud album or playlist page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Collection {
    pub id: String,
    pub title: String,
    pub kind: CollectionKind,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_permalink: Option<String>,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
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
    Catalog {
        id: u32,
        artists: Vec<Artist>,
        collections: Vec<CollectionSummary>,
    },
    Artist {
        id: u32,
        artist: Artist,
        tracks: Vec<Track>,
        collections: Vec<CollectionSummary>,
    },
    Collection {
        id: u32,
        collection: Collection,
        tracks: Vec<Track>,
    },
    /// A page of an artist's tracks. `next` is where the page after it starts, and is left out after the last page.
    ArtistTracks {
        id: u32,
        tracks: Vec<Track>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        /// True when the list goes on past what this add-on could reach, so the page does not take a missing `next` for the
        /// end. Left out when false.
        #[serde(default, skip_serializing_if = "is_false")]
        incomplete: bool,
    },
    /// A page of an account list, with `next` and `incomplete` as in `artistTracks`. `likes` fills `tracks`, `following` fills
    /// `artists` and the playlist lists fill `collections`; the lists that are not the one asked for are left out.
    Library {
        id: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tracks: Vec<Track>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        collections: Vec<CollectionSummary>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artists: Vec<Artist>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        incomplete: bool,
    },
    /// A shelf of Home: `picks` fills `rows`, every other shelf `tracks`. An empty shelf has neither.
    Home {
        id: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tracks: Vec<Track>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rows: Vec<HomeRow>,
    },
    /// Account state. `signInWindow: true` is sent only when the host hello had it, and only with `signedIn: false`.
    Account {
        id: u32,
        signed_in: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        sign_in_window: bool,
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
    /// Nobody is signed in, or SoundCloud no longer takes the session. Sent only in answer to `library`, or when a
    /// private playlist that `library` listed is opened: a Banana that does not know the code would stop the add-on.
    SignedOut,
}

/// Whether Banana takes `next` as a cursor.
fn is_cursor(next: &str) -> bool {
    (1..=MAX_CURSOR_BYTES).contains(&next.len())
        && next
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>' | b'"' | b'\''))
}

/// The variable that names the optional fields this Banana reads.
pub const FEATURES_ENV: &str = "BANANA_ADDON_FEATURES";

/// The optional fields a Banana reads. It stops an add-on that sends one it does not know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    /// `trackDates`: the days of a track.
    pub track_dates: bool,
    /// `artistBanner`: the wide picture of an artist.
    pub artist_banner: bool,
    /// `isrc`: the code of a track's recording.
    pub isrc: bool,
    /// `uploaderVerified`: whether the account behind a track is verified.
    pub uploader_verified: bool,
}

impl Reads {
    /// The fields in the features a Banana named.
    pub fn from_features(features: Option<&str>) -> Self {
        let has =
            |name| features.is_some_and(|words| words.split_whitespace().any(|word| word == name));
        Self {
            track_dates: has("trackDates"),
            artist_banner: has("artistBanner"),
            isrc: has("isrc"),
            uploader_verified: has("uploaderVerified"),
        }
    }
}

impl AddonMessage {
    /// The message with only the optional fields this Banana reads.
    pub fn for_banana(mut self, reads: Reads) -> Self {
        if !reads.artist_banner
            && let Self::Artist { artist, .. } = &mut self
        {
            artist.banner_url = None;
        }
        if reads.track_dates && reads.isrc && reads.uploader_verified {
            self
        } else {
            self.without_track_fields(reads)
        }
    }

    fn without_track_fields(mut self, reads: Reads) -> Self {
        // Every kind is named, so a new answer with songs does not compile until it is sorted here too.
        let tracks = match &mut self {
            Self::Results { tracks, .. }
            | Self::Artist { tracks, .. }
            | Self::Collection { tracks, .. }
            | Self::ArtistTracks { tracks, .. }
            | Self::Library { tracks, .. }
            | Self::Home { tracks, .. } => tracks,
            Self::Hello { .. }
            | Self::Catalog { .. }
            | Self::Account { .. }
            | Self::Error { .. } => return self,
        };
        for track in tracks {
            if !reads.track_dates {
                track.release_date = None;
                track.upload_date = None;
            }
            if !reads.isrc {
                track.isrc = None;
            }
            if !reads.uploader_verified {
                track.uploader_verified = false;
            }
        }
        self
    }

    /// True when the message stays inside the bounds the host checks.
    pub fn is_bounded(&self) -> bool {
        match self {
            Self::Hello {
                protocol,
                capabilities,
                name,
            } => {
                *protocol == PROTOCOL
                    && capabilities.len() <= CAPABILITIES.len()
                    && capabilities
                        .iter()
                        .all(|c| CAPABILITIES.contains(&c.as_str()))
                    && name.as_ref().is_none_or(|n| n.chars().count() <= 60)
            }
            Self::Results { tracks, .. } => tracks.len() <= MAX_TRACKS,
            Self::Catalog {
                artists,
                collections,
                ..
            } => artists.len() <= MAX_CATALOG_RESULTS && collections.len() <= MAX_CATALOG_RESULTS,
            Self::Artist {
                tracks,
                collections,
                ..
            } => tracks.len() <= MAX_TRACKS && collections.len() <= MAX_COLLECTIONS,
            Self::Collection { tracks, .. } => tracks.len() <= MAX_TRACKS,
            Self::ArtistTracks { tracks, next, .. } => {
                tracks.len() <= MAX_TRACKS && next.as_deref().is_none_or(is_cursor)
            }
            Self::Library {
                tracks,
                collections,
                artists,
                next,
                ..
            } => {
                tracks.len() <= MAX_TRACKS
                    && collections.len() <= MAX_COLLECTIONS
                    && artists.len() <= MAX_COLLECTIONS
                    && next.as_deref().is_none_or(is_cursor)
            }
            Self::Home { tracks, rows, .. } => {
                tracks.len() <= MAX_TRACKS
                    && rows.len() <= MAX_HOME_ROWS
                    && rows
                        .iter()
                        .all(|row| row.collections.len() <= MAX_HOME_PICKS)
            }
            Self::Account {
                signed_in,
                display,
                sign_in_window,
                ..
            } => {
                display.as_ref().is_none_or(|d| d.chars().count() <= 60)
                    && !(*sign_in_window && *signed_in)
            }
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
        Some("hello") => {
            let has_feature = object.contains_key("signInWindow");
            if object.len() != if has_feature { 4 } else { 3 }
                || !object
                    .keys()
                    .all(|k| ["type", "protocol", "banana", "signInWindow"].contains(&k.as_str()))
            {
                return Err(FrameError::Malformed);
            }
            return serde_json::from_value(value).map_err(|_| FrameError::Malformed);
        }
        Some("accountToken") => &["type", "id", "token"],
        Some("account") => &["type", "id", "action"],
        Some("search" | "catalogSearch") => &["type", "id", "query"],
        Some("resolve") => &["type", "id", "url"],
        Some("artist") => &["type", "id", "ref"],
        Some("collection" | "related") => &["type", "id", "ref"],
        Some(kind @ ("artistTracks" | "library")) => {
            // The cursor is left out of the first page's request, so both shapes are exact.
            let has_cursor = object.contains_key("cursor");
            let what = if kind == "library" { "list" } else { "ref" };
            if object.len() != if has_cursor { 4 } else { 3 }
                || !object
                    .keys()
                    .all(|k| ["type", "id", what, "cursor"].contains(&k.as_str()))
            {
                return Err(FrameError::Malformed);
            }
            return serde_json::from_value(value).map_err(|_| FrameError::Malformed);
        }
        Some("home") => &["type", "id", "shelf"],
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
    fn home_is_asked_one_shelf_at_a_time_and_nothing_else() {
        for (word, shelf) in [
            ("trending", HomeShelf::Trending),
            ("picks", HomeShelf::Picks),
            ("recent", HomeShelf::Recent),
            ("feed", HomeShelf::Feed),
            ("forYou", HomeShelf::ForYou),
        ] {
            let frame = format!(r#"{{"type":"home","id":4,"shelf":"{word}"}}"#);
            assert_eq!(
                decode_host(frame.as_bytes()).unwrap(),
                HostMessage::Home { id: 4, shelf }
            );
        }
        for bad in [
            r#"{"type":"home","id":4}"#,
            r#"{"type":"home","id":4,"shelf":"likes"}"#,
            r#"{"type":"home","id":4,"shelf":"recent","cursor":"x"}"#,
        ] {
            assert!(decode_host(bad.as_bytes()).is_err(), "{bad}");
        }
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
                banana: "0.1.0".into(),
                sign_in_window: false
            }
        );
        // The optional host capability is read when present and refused in any other shape.
        let offer = br#"{"type":"hello","protocol":1,"banana":"0.2.0","signInWindow":true}"#;
        assert_eq!(
            decode_host(offer).unwrap(),
            HostMessage::Hello {
                protocol: 1,
                banana: "0.2.0".into(),
                sign_in_window: true
            }
        );
        for bad in [
            br#"{"type":"hello","protocol":1,"banana":"0.2.0","signInWindow":"yes"}"#.as_slice(),
            br#"{"type":"hello","protocol":1,"banana":"0.2.0","signInWindow":true,"extra":1}"#,
            br#"{"type":"hello","protocol":1,"banana":"0.2.0","feature":true}"#,
        ] {
            assert_eq!(decode_host(bad), Err(FrameError::Malformed));
        }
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
        let expected_body = r#"{"type":"hello","protocol":1,"capabilities":["search","catalogSearch","resolve","browse","browseTracks","related","account","library","home"],"name":"SoundCloud (unofficial)"}"#;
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
    fn catalog_uses_a_separate_request_and_both_reply_lists_are_required() {
        assert_eq!(
            decode_host(br#"{"type":"catalogSearch","id":8,"query":"inoqx"}"#).unwrap(),
            HostMessage::CatalogSearch {
                id: 8,
                query: "inoqx".into()
            }
        );
        let body = r#"{"type":"catalog","id":8,"artists":[],"collections":[]}"#;
        let message = AddonMessage::Catalog {
            id: 8,
            artists: vec![],
            collections: vec![],
        };
        assert_eq!(encode_frame(&message).unwrap(), framed(body));
        assert_eq!(decode_addon(body.as_bytes()).unwrap(), message);
        assert!(decode_addon(br#"{"type":"catalog","id":8,"artists":[]}"#).is_err());
        assert!(decode_addon(br#"{"type":"results","id":7,"tracks":[],"artists":[]}"#).is_err());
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
            release_date: None,
            upload_date: None,
            isrc: None,
            uploader_verified: false,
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
                tracks: fifty,
            })
            .is_ok()
        );
        let mut over = vec![slim_track(); MAX_TRACKS];
        over.push(slim_track());
        assert_eq!(
            encode_frame(&AddonMessage::Results {
                id: 1,
                tracks: over,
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
            release_date: None,
            upload_date: None,
            isrc: None,
            uploader_verified: false,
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
    fn days_go_only_to_a_banana_that_names_them_and_in_every_answer_with_tracks() {
        for (features, track_dates, artist_banner) in [
            (Some("artists releaseDate trackDates"), true, false),
            (Some("trackDates artistBanner"), true, true),
            (Some("artists artistBanner"), false, true),
            (Some("artists releaseDate"), false, false),
            (Some("trackDatesLater artistBanners"), false, false),
            (Some(""), false, false),
            (None, false, false),
        ] {
            let reads = Reads {
                track_dates,
                artist_banner,
                isrc: false,
                uploader_verified: false,
            };
            assert_eq!(Reads::from_features(features), reads, "{features:?}");
        }
        let track = |release: Option<&str>, upload: Option<&str>| Track {
            release_date: release.map(str::to_owned),
            upload_date: upload.map(str::to_owned),
            ..slim_track()
        };
        let messages = |tracks: Vec<Track>| {
            [
                AddonMessage::Results {
                    id: 1,
                    tracks: tracks.clone(),
                },
                AddonMessage::ArtistTracks {
                    id: 1,
                    tracks: tracks.clone(),
                    next: None,
                    incomplete: false,
                },
                AddonMessage::Library {
                    id: 1,
                    tracks,
                    collections: Vec::new(),
                    artists: Vec::new(),
                    next: None,
                    incomplete: false,
                },
            ]
        };
        let dated = messages(vec![
            track(Some("2003-06-02"), None),
            track(None, Some("2007-09-22")),
        ]);
        let plain = messages(vec![slim_track(), slim_track()]);
        for (dated, plain) in dated.into_iter().zip(plain) {
            let body = serde_json::to_string(&dated).unwrap();
            assert!(body.contains(r#""releaseDate":"2003-06-02""#));
            assert!(body.contains(r#""uploadDate":"2007-09-22""#));
            let reads = Reads::from_features(Some("trackDates"));
            assert_eq!(dated.clone().for_banana(reads), dated);
            assert_eq!(dated.for_banana(Reads::default()), plain);
            assert!(!serde_json::to_string(&plain).unwrap().contains("Date"));
        }
    }

    #[test]
    fn an_isrc_goes_out_only_in_its_one_form_and_only_to_a_banana_that_reads_it() {
        assert_eq!(clean_isrc("usrc17607839").as_deref(), Some("USRC17607839"));
        assert_eq!(
            clean_isrc(" US-RC1-76-07839 ").as_deref(),
            Some("USRC17607839")
        );
        for bad in [
            "",
            "USRC1760783",
            "USRC176078390",
            "1SRC17607839",
            "USRC1760783X",
            "US RC17607839",
            "USRÇ17607839",
            "<script>xxxx",
        ] {
            assert_eq!(clean_isrc(bad), None, "{bad:?}");
        }
        assert!(Reads::from_features(Some("trackDates isrc")).isrc);
        for old in [Some("trackDates artistBanner"), Some("isrcs"), None] {
            assert!(!Reads::from_features(old).isrc, "{old:?}");
        }
        let coded = AddonMessage::Results {
            id: 1,
            tracks: vec![Track {
                isrc: Some("USRC17607839".into()),
                release_date: Some("2003-06-02".into()),
                ..slim_track()
            }],
        };
        let body = serde_json::to_string(&coded).unwrap();
        assert!(body.contains(r#""isrc":"USRC17607839""#));
        assert_eq!(decode_addon(body.as_bytes()).unwrap(), coded);
        let both = Reads::from_features(Some("trackDates isrc"));
        assert_eq!(coded.clone().for_banana(both), coded);
        let dated_only = AddonMessage::Results {
            id: 1,
            tracks: vec![Track {
                release_date: Some("2003-06-02".into()),
                ..slim_track()
            }],
        };
        assert_eq!(
            coded
                .clone()
                .for_banana(Reads::from_features(Some("trackDates"))),
            dated_only
        );
        let plain = coded.for_banana(Reads::default());
        assert!(!serde_json::to_string(&plain).unwrap().contains("isrc"));
    }

    #[test]
    fn a_verified_uploader_goes_only_to_a_banana_that_names_it() {
        let results = |uploader_verified| AddonMessage::Results {
            id: 1,
            tracks: vec![Track {
                uploader_verified,
                ..slim_track()
            }],
        };
        let verified = results(true);
        let body = serde_json::to_string(&verified).unwrap();
        assert!(body.contains(r#""uploaderVerified":true"#));
        assert_eq!(decode_addon(body.as_bytes()).unwrap(), verified);
        for named in ["uploaderVerified", "trackDates isrc uploaderVerified"] {
            let reads = Reads::from_features(Some(named));
            assert_eq!(verified.clone().for_banana(reads), verified, "{named}");
        }
        // Banana 0.2.4 and older don't know the field.
        for old in [
            Some(
                "artists releaseDate trackDates appearsOn playbackReason artistBanner outputReason isrc",
            ),
            Some("uploaderVerifiedLater"),
            None,
        ] {
            let sent = verified.clone().for_banana(Reads::from_features(old));
            assert_eq!(sent, results(false), "{old:?}");
        }
        // An account that isn't verified is not named to any Banana.
        let body = serde_json::to_string(&results(false)).unwrap();
        assert!(!body.contains("erified"));
    }

    #[test]
    fn a_banner_goes_only_to_a_banana_that_names_it() {
        let page = |banner: Option<&str>| AddonMessage::Artist {
            id: 1,
            artist: Artist {
                id: "soundcloud:users:1".into(),
                name: "Uploader".into(),
                permalink: "https://soundcloud.com/uploader".into(),
                avatar_url: None,
                banner_url: banner.map(str::to_owned),
                description: None,
                location: None,
                followers_count: None,
                track_count: None,
                playlist_count: None,
                verified: None,
            },
            tracks: Vec::new(),
            collections: Vec::new(),
        };
        let wide = page(Some("https://i1.sndcdn.com/visuals-1-original.jpg"));
        let body = serde_json::to_string(&wide).unwrap();
        assert!(body.contains(r#""bannerUrl":"https://i1.sndcdn.com/visuals-1-original.jpg""#));
        let reads = Reads::from_features(Some("artistBanner"));
        assert_eq!(wide.clone().for_banana(reads), wide);
        for old in [Some("artists releaseDate trackDates"), None] {
            assert_eq!(
                wide.clone().for_banana(Reads::from_features(old)),
                page(None)
            );
        }
        assert!(
            !serde_json::to_string(&page(None))
                .unwrap()
                .contains("banner")
        );
    }

    #[test]
    fn unknown_fields_and_unknown_types_are_refused_both_ways() {
        for bad in [
            r#"{"type":"hello","protocol":1,"banana":"0.1.0","extra":true}"#,
            r#"{"type":"search","id":1,"query":"a","limit":5}"#,
            r#"{"type":"resolve","id":1,"url":"https://soundcloud.com/a/b","extra":null}"#,
            r#"{"type":"shutdown","id":1}"#,
            r#"{"type":"account","id":1,"action":"refresh"}"#,
            r#"{"type":"account","id":1,"action":"status","extra":1}"#,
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
            r#"{"type":"account","id":1,"signedIn":true,"signInWindow":true}"#,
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

    #[test]
    fn library_golden_frames_round_trip() {
        for (word, list) in [
            ("likes", LibraryList::Likes),
            ("playlists", LibraryList::Playlists),
            ("likedPlaylists", LibraryList::LikedPlaylists),
            ("following", LibraryList::Following),
        ] {
            assert_eq!(list.word(), word);
            let first = format!(r#"{{"type":"library","id":3,"list":"{word}"}}"#);
            assert_eq!(
                decode_host(first.as_bytes()).unwrap(),
                HostMessage::Library {
                    id: 3,
                    list,
                    cursor: None
                }
            );
        }
        let next = br#"{"type":"library","id":4,"list":"likes","cursor":"likes~7~offset=1"}"#;
        assert!(matches!(
            decode_host(next).unwrap(),
            HostMessage::Library { cursor: Some(cursor), .. } if cursor == "likes~7~offset=1"
        ));
        for bad in [
            r#"{"type":"library","id":3}"#,
            r#"{"type":"library","id":3,"list":"reposts"}"#,
            r#"{"type":"library","id":3,"ref":"likes"}"#,
            r#"{"type":"library","id":3,"list":"likes","extra":1}"#,
            r#"{"type":"library","id":3,"list":"likes","cursor":7}"#,
        ] {
            assert_eq!(decode_host(bad.as_bytes()), Err(FrameError::Malformed));
        }

        let page = |tracks: Vec<Track>, next: Option<&str>, incomplete| AddonMessage::Library {
            id: 3,
            tracks,
            collections: Vec::new(),
            artists: Vec::new(),
            next: next.map(str::to_owned),
            incomplete,
        };
        let body = |message: &AddonMessage| {
            String::from_utf8(encode_frame(message).unwrap()[4..].to_vec()).unwrap()
        };
        assert_eq!(
            body(&page(Vec::new(), None, false)),
            r#"{"type":"library","id":3}"#
        );
        assert_eq!(
            body(&page(vec![slim_track()], Some("likes~7~offset=1"), true)),
            r#"{"type":"library","id":3,"tracks":[{"id":"soundcloud:tracks:1","title":"T","artist":"A","permalink":"https://soundcloud.com/a/t"}],"next":"likes~7~offset=1","incomplete":true}"#
        );
        assert!(encode_frame(&page(vec![slim_track(); 51], None, false)).is_err());
        assert!(encode_frame(&page(Vec::new(), Some("a b"), false)).is_err());
        let gone = AddonMessage::Error {
            id: 3,
            code: ErrorCode::SignedOut,
            retry_after_ms: None,
        };
        assert_eq!(body(&gone), r#"{"type":"error","id":3,"code":"signedOut"}"#);
    }

    #[test]
    fn artist_and_collection_golden_frames_round_trip() {
        let tracks_first =
            r#"{"type":"artistTracks","id":13,"ref":"https://soundcloud.com/uploader"}"#;
        assert_eq!(
            decode_host(tracks_first.as_bytes()).unwrap(),
            HostMessage::ArtistTracks {
                id: 13,
                target: "https://soundcloud.com/uploader".into(),
                cursor: None,
            }
        );
        let tracks_next = r#"{"type":"artistTracks","id":14,"ref":"https://soundcloud.com/uploader","cursor":"99~offset=1"}"#;
        assert_eq!(
            decode_host(tracks_next.as_bytes()).unwrap(),
            HostMessage::ArtistTracks {
                id: 14,
                target: "https://soundcloud.com/uploader".into(),
                cursor: Some("99~offset=1".into()),
            }
        );
        for bad in [
            r#"{"type":"artistTracks","id":13}"#,
            r#"{"type":"artistTracks","id":13,"ref":"x","extra":1}"#,
            r#"{"type":"artistTracks","id":13,"ref":"x","cursor":"a","extra":1}"#,
            r#"{"type":"artistTracks","id":13,"ref":"x","cursor":7}"#,
        ] {
            assert_eq!(
                decode_host(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }
        let page = AddonMessage::ArtistTracks {
            id: 13,
            tracks: Vec::new(),
            next: Some("99~offset=1".into()),
            incomplete: false,
        };
        let frame = encode_frame(&page).unwrap();
        assert_eq!(
            std::str::from_utf8(&frame[4..]).unwrap(),
            r#"{"type":"artistTracks","id":13,"tracks":[],"next":"99~offset=1"}"#
        );
        assert_eq!(decode_addon(&frame[4..]).unwrap(), page);
        let last = AddonMessage::ArtistTracks {
            id: 14,
            tracks: Vec::new(),
            next: None,
            incomplete: false,
        };
        let frame = encode_frame(&last).unwrap();
        assert_eq!(
            std::str::from_utf8(&frame[4..]).unwrap(),
            r#"{"type":"artistTracks","id":14,"tracks":[]}"#
        );
        let cut = AddonMessage::ArtistTracks {
            id: 15,
            tracks: Vec::new(),
            next: None,
            incomplete: true,
        };
        let frame = encode_frame(&cut).unwrap();
        assert_eq!(
            std::str::from_utf8(&frame[4..]).unwrap(),
            r#"{"type":"artistTracks","id":15,"tracks":[],"incomplete":true}"#
        );
        assert_eq!(decode_addon(&frame[4..]).unwrap(), cut);
        for bad in [
            r#"{"type":"artistTracks","id":13,"tracks":[],"next":""}"#,
            r#"{"type":"artistTracks","id":13,"tracks":[],"next":"a b"}"#,
        ] {
            assert_eq!(
                decode_addon(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }
        let long = format!(
            r#"{{"type":"artistTracks","id":13,"tracks":[],"next":"{}"}}"#,
            "a".repeat(MAX_CURSOR_BYTES + 1)
        );
        assert_eq!(decode_addon(long.as_bytes()), Err(FrameError::Malformed));
        let artist_req = r#"{"type":"artist","id":11,"ref":"https://soundcloud.com/uploader"}"#;
        assert_eq!(
            decode_host(artist_req.as_bytes()).unwrap(),
            HostMessage::Artist {
                id: 11,
                target: "https://soundcloud.com/uploader".into()
            }
        );
        let col_req =
            r#"{"type":"collection","id":12,"ref":"https://soundcloud.com/uploader/sets/ep"}"#;
        assert_eq!(
            decode_host(col_req.as_bytes()).unwrap(),
            HostMessage::Collection {
                id: 12,
                target: "https://soundcloud.com/uploader/sets/ep".into()
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"artist","id":11,"ref":"x","extra":1}"#),
            Err(FrameError::Malformed)
        );
        assert_eq!(
            decode_host(br#"{"type":"collection","id":12,"ref":"x","extra":1}"#),
            Err(FrameError::Malformed)
        );

        let artist_reply = AddonMessage::Artist {
            id: 11,
            artist: Artist {
                id: "soundcloud:users:42".into(),
                name: "Uploader".into(),
                permalink: "https://soundcloud.com/uploader".into(),
                avatar_url: Some("https://i1.sndcdn.com/avatars-1.jpg".into()),
                banner_url: None,
                description: Some("Bio".into()),
                location: Some("Warsaw, PL".into()),
                followers_count: Some(100),
                track_count: Some(5),
                playlist_count: Some(2),
                verified: Some(false),
            },
            tracks: vec![],
            collections: vec![CollectionSummary {
                id: "soundcloud:playlists:7".into(),
                title: "Night EP".into(),
                kind: CollectionKind::Ep,
                artist: "Uploader".into(),
                permalink: "https://soundcloud.com/uploader/sets/night-ep".into(),
                artwork_url: None,
                release_year: Some("2025".into()),
                track_count: Some(4),
            }],
        };
        let frame = encode_frame(&artist_reply).unwrap();
        assert_eq!(decode_addon(&frame[4..]).unwrap(), artist_reply);

        let col_reply = AddonMessage::Collection {
            id: 12,
            collection: Collection {
                id: "soundcloud:playlists:7".into(),
                title: "Night EP".into(),
                kind: CollectionKind::Ep,
                artist: "Uploader".into(),
                artist_permalink: Some("https://soundcloud.com/uploader".into()),
                permalink: "https://soundcloud.com/uploader/sets/night-ep".into(),
                artwork_url: Some("https://i1.sndcdn.com/artworks-1.jpg".into()),
                description: None,
                release_year: Some("2025".into()),
                track_count: Some(1),
            },
            tracks: vec![],
        };
        let frame = encode_frame(&col_reply).unwrap();
        assert_eq!(decode_addon(&frame[4..]).unwrap(), col_reply);
    }
}
