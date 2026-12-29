//! SoundCloud web search and link resolve.
//!
//! No account and no user API key: the public web player's `client_id` is read at runtime from soundcloud.com's own JS
//! assets, kept in memory only, and refreshed once when the API answers 401 or 403. Every answer is mapped to the
//! add-on's `Track` shape. No audio is fetched: Banana plays each track through SoundCloud's official Widget.

use crate::library::{Account, Session, is_private};
use crate::protocol::{
    AccountToken, AddonMessage, Artist, Collection, CollectionKind, CollectionSummary, ErrorCode,
    MAX_CATALOG_RESULTS, MAX_COLLECTIONS, MAX_QUERY_BYTES, MAX_TRACKS, MAX_URL_BYTES, Track,
    clean_isrc,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use ureq::config::IpFamily;
use url::Url;

pub const API_BASE: &str = "https://api-v2.soundcloud.com";
pub const HOME_URL: &str = "https://soundcloud.com/";
/// The most one HTTP request may take. Kept under the host's 15 s answer timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The most one search or resolve may take in total, discovery included.
pub const OPERATION_BUDGET: Duration = Duration::from_secs(12);
pub const MAX_HTML_BYTES: usize = 1024 * 1024;
pub const MAX_SCRIPT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_API_BYTES: usize = 4 * 1024 * 1024;
/// The host keeps a track's duration only up to 24 hours.
pub const MAX_DURATION_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_TEXT_BYTES: usize = 512;
const MAX_DESCRIPTION_BYTES: usize = 1000;
const MAX_PERMALINK_BYTES: usize = 512;
const MAX_ARTWORK_BYTES: usize = 512;
const MAX_SCRIPT_FETCHES: usize = 16;
const MAX_BROWSE_PAGES: usize = 4;
/// A page of an artist's tracks is filled from as many of SoundCloud's own pages as it takes to reach this many tracks, which
/// is fewer than a search answer holds so that a page of long titles still fits the one frame Banana accepts.
const TRACKS_PAGE: usize = 30;
/// How many tracks one request to SoundCloud asks for. A page is complete once it holds [`TRACKS_PAGE`], so it never holds more
/// than one request's worth over that, which stays within [`MAX_TRACKS`] and so never needs a track left out.
const TRACKS_PER_REQUEST: usize = 20;
/// The songs of an album or playlist in one page: what one message may hold, and what one request for their details reads.
const RELEASE_PAGE: usize = MAX_TRACKS;
/// The most requests to SoundCloud one page of an artist's tracks may make. SoundCloud's own pages are often short and
/// sometimes empty (a profile of 76 tracks needed 12 requests), because it drops private and removed tracks after it has paged.
const MAX_TRACKS_REQUESTS: usize = 10;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const RESERVED_OWNERS: [&str; 9] = [
    "discover", "search", "you", "pages", "settings", "upload", "stream", "charts", "stations",
];
const RESERVED_SLUGS: [&str; 8] = [
    "albums",
    "tracks",
    "sets",
    "reposts",
    "likes",
    "followers",
    "following",
    "popular-tracks",
];

/// One failed search or resolve, ready to become an `error` answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: ErrorCode,
    pub retry_after_ms: Option<u64>,
}

impl Failure {
    pub fn code(code: ErrorCode) -> Self {
        Self {
            code,
            retry_after_ms: None,
        }
    }

    pub fn into_message(self, id: u32) -> AddonMessage {
        AddonMessage::Error {
            id,
            code: self.code,
            retry_after_ms: self.retry_after_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// Connection failed, was refused or timed out.
    Network,
    /// The response could not be read within the size allowed for it.
    Protocol,
}

pub trait Http {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        accept: &str,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError>;

    /// The same for an address of SoundCloud's API that is read as the signed-in account. The session goes to
    /// `https://api-v2.soundcloud.com` only: any other address is refused before a request is made, and no redirect is
    /// followed.
    fn get_signed_in(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
        token: &AccountToken,
    ) -> Result<HttpResponse, HttpError>;
}

/// Windows judges the certificates, as for Banana's own downloads. A virus scanner or a work network that reads HTTPS
/// signs with its own certificate, which is in the Windows store and in no built-in list.
fn windows_certificates() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build()
}

/// Banana's sandbox on the Mac refuses IPv6, and a refused address ends the call before the next one is tried.
const IP_FAMILY: IpFamily = if cfg!(target_os = "macos") {
    IpFamily::Ipv4Only
} else {
    IpFamily::Any
};

/// HTTPS client for the public SoundCloud pages and API.
#[derive(Clone, Debug)]
pub struct RealHttp {
    agent: ureq::Agent,
    /// Follows no redirect, which could carry the session to another host.
    account: ureq::Agent,
}

impl Default for RealHttp {
    fn default() -> Self {
        let agent = |redirects| {
            ureq::Agent::config_builder()
                .https_only(true)
                .ip_family(IP_FAMILY)
                .tls_config(windows_certificates())
                .max_redirects(redirects)
                .max_response_header_size(32 * 1024)
                // Keep a connection for each parallel search endpoint and one for browsing.
                .max_idle_connections_per_host(5)
                .http_status_as_error(false)
                .user_agent(USER_AGENT)
                .build()
                .new_agent()
        };
        Self {
            agent: agent(3),
            account: agent(0),
        }
    }
}

/// Whether the account's session may be sent to `url`: SoundCloud's API over HTTPS and nothing else.
fn takes_session(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api-v2.soundcloud.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// Reads a response whole, or fails when it is longer than `max_bytes`.
fn read_response(
    response: ureq::http::Response<ureq::Body>,
    max_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| HttpError::Network)?;
    if body.len() > max_bytes {
        return Err(HttpError::Protocol);
    }
    Ok(HttpResponse {
        status,
        retry_after,
        body,
    })
}

impl Http for RealHttp {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        accept: &str,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let response = self
            .agent
            .get(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Accept", accept)
            .call()
            .map_err(|_| HttpError::Network)?;
        read_response(response, max_bytes)
    }

    fn get_signed_in(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
        token: &AccountToken,
    ) -> Result<HttpResponse, HttpError> {
        let session = token.expose();
        if !takes_session(url)
            || !crate::protocol::is_account_token(session)
            || session.contains(';')
        {
            return Err(HttpError::Protocol);
        }
        // The same two headers as the check that accepted this session (`verify_web_session`).
        let response = self
            .account
            .get(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Accept", "application/json")
            .header("Authorization", &format!("OAuth {session}"))
            .header("Cookie", &format!("oauth_token={session}"))
            .call()
            .map_err(|_| HttpError::Network)?;
        read_response(response, max_bytes)
    }
}

/// SoundCloud client with an in-memory web client id shared by its workers.
pub struct SoundCloud<H: Http> {
    http: H,
    client_id: Arc<Mutex<Option<String>>>,
    pub(crate) budget: Duration,
    tracks: Arc<Mutex<TracksState>>,
    pub(crate) account: Account,
    /// Until when Home and the account's lists ask nothing, after SoundCloud said to slow down.
    quiet_until: Arc<Mutex<Option<Instant>>>,
}

/// How long to stay quiet when SoundCloud says to slow down without saying for how long.
const QUIET_DEFAULT: Duration = Duration::from_secs(30);

/// What the add-on itself found out while listing an artist's tracks, shared by its workers. A cursor comes from the host
/// and is only believed as far as this says: the artist behind a permalink is the one SoundCloud named for it, and a
/// pointer that leads back to a page already asked for never goes round again.
#[derive(Default)]
struct TracksState {
    /// The user id SoundCloud gave a permalink's owner (lowercase), whenever this add-on resolved one.
    users: HashMap<String, u64>,
    /// The queries asked for each user's list, in order, as far as the list has been followed.
    chains: HashMap<u64, Vec<String>>,
}

/// The owner in a user permalink (the last part of its path), lowercase, as SoundCloud treats permalinks.
fn permalink_owner(permalink: &str) -> String {
    permalink
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// How many artists and how many pages of one artist's list are remembered. Past either, a list is cut short, not followed.
const TRACKS_STATE_USERS: usize = 64;
const TRACKS_STATE_PAGES: usize = 2000;

impl<H: Http> SoundCloud<H> {
    pub fn new(http: H) -> Self {
        Self {
            http,
            client_id: Arc::default(),
            budget: OPERATION_BUDGET,
            tracks: Arc::default(),
            account: Account::default(),
            quiet_until: Arc::default(),
        }
    }

    /// Runs `read` unless SoundCloud said to slow down a moment ago, and remembers when it says so now.
    pub(crate) fn unless_told_to_wait<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let left = self
            .quiet_until
            .lock()
            .expect("quiet time")
            .and_then(|until| until.checked_duration_since(Instant::now()));
        if let Some(left) = left {
            return Err(Failure {
                code: ErrorCode::RateLimited,
                retry_after_ms: u64::try_from(left.as_millis()).ok(),
            });
        }
        let answer = read(self);
        if let Err(failure) = &answer
            && failure.code == ErrorCode::RateLimited
        {
            let wait = failure
                .retry_after_ms
                .map_or(QUIET_DEFAULT, Duration::from_millis);
            *self.quiet_until.lock().expect("quiet time") = Instant::now().checked_add(wait);
        }
        answer
    }

    /// The account this client reads its library as, shared with every copy made by [`Self::share`].
    pub fn account(&self) -> Account {
        self.account.clone()
    }

    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    pub fn cached_client_id(&self) -> Option<String> {
        self.client_id.lock().expect("client id cache").clone()
    }

    pub fn share(&self) -> Self
    where
        H: Clone,
    {
        Self {
            http: self.http.clone(),
            client_id: Arc::clone(&self.client_id),
            budget: self.budget,
            tracks: Arc::clone(&self.tracks),
            account: self.account.clone(),
            quiet_until: Arc::clone(&self.quiet_until),
        }
    }

    pub fn warm_client_id(&self, budget: Duration) -> Result<(), Failure> {
        self.client_id(Instant::now() + budget).map(|_| ())
    }

    pub(crate) fn client_id(&self, deadline: Instant) -> Result<String, Failure> {
        // Only discovery holds the lock across I/O. Requests using the id can run concurrently.
        let mut cached = self.client_id.lock().expect("client id cache");
        if let Some(id) = cached.as_ref() {
            return Ok(id.clone());
        }
        let id = self.discover(deadline)?;
        *cached = Some(id.clone());
        Ok(id)
    }

    /// Drops the web client id SoundCloud no longer takes, unless another worker already read a fresh one.
    pub(crate) fn forget_client_id(&self, used: &str) {
        let mut cached = self.client_id.lock().expect("client id cache");
        if cached.as_deref() == Some(used) {
            *cached = None;
        }
    }

    /// Searches tracks for a 1 to 120 byte query. Tracks missing a title, uploader or canonical permalink are dropped.
    pub fn search(&mut self, query: &str) -> Result<Vec<Track>, Failure> {
        self.search_until(query, Instant::now() + self.budget)
    }

    pub fn search_until(&self, query: &str, deadline: Instant) -> Result<Vec<Track>, Failure> {
        self.search_tracks(&encode_search_query(query)?, deadline)
    }

    fn search_tracks(&self, query: &str, deadline: Instant) -> Result<Vec<Track>, Failure> {
        parse_search(&self.search_body("tracks", query, MAX_TRACKS, deadline)?)
    }

    fn search_body(
        &self,
        endpoint: &str,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>, Failure> {
        self.api_get(
            |client_id| format!("{API_BASE}/search/{endpoint}?q={query}&client_id={client_id}&limit={limit}&offset=0"),
            deadline,
            MAX_API_BYTES,
        )
    }

    /// Resolves a pasted public SoundCloud track link (or on.soundcloud.com share link) to that one track.
    pub fn resolve(&mut self, url: &str) -> Result<Vec<Track>, Failure> {
        let raw = url.trim();
        if raw.is_empty() || raw.len() > MAX_URL_BYTES {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let target =
            canonicalize_pasted(raw).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
        let deadline = Instant::now() + self.budget;
        let body = self.api_get(
            |client_id| {
                format!(
                    "{API_BASE}/resolve?url={}&client_id={client_id}",
                    encode_component(&target)
                )
            },
            deadline,
            MAX_API_BYTES,
        )?;
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
        if value.get("kind").and_then(Value::as_str) != Some("track") {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        // A pasted link names one song, so it is answered even when SoundCloud holds it back: nothing is listed here.
        let track = map_any_track(&value).ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        Ok(vec![track])
    }

    /// The songs SoundCloud considers similar to the track at `url`, without signing in. Only songs the official player
    /// can play in full are kept: previews, blocked, private and non-embeddable ones are left out, and so is the track
    /// itself. SoundCloud often has none for a song it only previews, so an empty list is an ordinary answer.
    pub fn related(&mut self, url: &str) -> Result<Vec<Track>, Failure> {
        let target =
            canonical_permalink(url.trim()).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
        let deadline = Instant::now() + self.budget;
        let body = self.api_get(
            |client_id| {
                format!(
                    "{API_BASE}/resolve?url={}&client_id={client_id}",
                    encode_component(&target)
                )
            },
            deadline,
            MAX_API_BYTES,
        )?;
        let seed: Value =
            serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
        if seed.get("kind").and_then(Value::as_str) != Some("track") {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let id = seed
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        let body = self.api_get(
            |client_id| {
                format!(
                    "{API_BASE}/tracks/{id}/related?client_id={client_id}&limit={MAX_TRACKS}&offset=0"
                )
            },
            deadline,
            MAX_API_BYTES,
        )?;
        parse_related(&body, id)
    }

    /// Fetches public artist profile info, recent tracks and albums/playlists for a SoundCloud user permalink or id.
    pub fn artist(
        &mut self,
        target: &str,
    ) -> Result<(Artist, Vec<Track>, Vec<CollectionSummary>), Failure>
    where
        H: Clone + Send,
    {
        let raw = target.trim();
        if raw.is_empty() || raw.len() > MAX_URL_BYTES {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let user_ref = parse_user_ref(raw).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
        let deadline = Instant::now() + self.budget;
        let user_body = match user_ref {
            UserRef::Id(id) => self.api_get(
                |client_id| format!("{API_BASE}/users/{id}?client_id={client_id}"),
                deadline,
                MAX_API_BYTES,
            )?,
            UserRef::Permalink(permalink) => self.api_get(
                |client_id| {
                    format!(
                        "{API_BASE}/resolve?url={}&client_id={client_id}",
                        encode_component(&permalink)
                    )
                },
                deadline,
                MAX_API_BYTES,
            )?,
        };
        let user_value: Value =
            serde_json::from_slice(&user_body).map_err(|_| Failure::code(ErrorCode::Failed))?;
        if user_value.get("kind").and_then(Value::as_str) != Some("user") {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let user_id = user_value
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        let mut artist = map_artist(&user_value).ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        artist.banner_url = profile_banner(&user_value);

        // The playlists need only the user's id, so they are read while the songs are.
        let mut side = self.share();
        let (tracks, collections) = thread::scope(|scope| {
            let collections = scope.spawn(move || {
                let playlists_path = format!("/users/{user_id}/playlists");
                side.fetch_paged(
                    &format!("{playlists_path}?limit={MAX_COLLECTIONS}&offset=0"),
                    &playlists_path,
                    MAX_COLLECTIONS,
                    deadline,
                    map_found_collection,
                    |item| item.id.clone(),
                    &mut HashSet::new(),
                )
            });

            let mut seen_tracks = HashSet::new();
            let top_path = format!("/users/{user_id}/toptracks");
            let mut tracks = self.fetch_paged(
                &format!("{top_path}?limit={MAX_TRACKS}&offset=0"),
                &top_path,
                MAX_TRACKS,
                deadline,
                map_track,
                |track| track.id.clone(),
                &mut seen_tracks,
            );
            if tracks.len() < MAX_TRACKS && Instant::now() < deadline {
                let tracks_path = format!("/users/{user_id}/tracks");
                let more = self.fetch_paged(
                    &format!("{tracks_path}?limit={MAX_TRACKS}&offset=0"),
                    &tracks_path,
                    MAX_TRACKS - tracks.len(),
                    deadline,
                    map_track,
                    |track| track.id.clone(),
                    &mut seen_tracks,
                );
                tracks.extend(more);
            }
            (tracks, collections.join().unwrap_or_default())
        });

        Ok((artist, tracks, collections))
    }

    /// One page of all an artist's tracks, newest first, whether or not they are on any album or playlist. The first page
    /// (no `cursor`) finds the user from `target`; the second and later ones come from the cursor of the page before,
    /// which holds the user's id and where SoundCloud's own paging left off, so they cost one request each. The cursor
    /// comes back as `None` after the last page. A failed request fails the page, so the one before it stays on screen.
    pub fn artist_tracks(
        &mut self,
        target: &str,
        cursor: Option<&str>,
    ) -> Result<ArtistTracksPage, Failure> {
        let deadline = Instant::now() + self.budget;
        let raw = target.trim();
        if raw.is_empty() || raw.len() > MAX_URL_BYTES {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        // An album or playlist link lists that release's songs, in its own order, a page at a time.
        if let Some(col_ref) = parse_collection_ref(raw) {
            return self.collection_tracks(col_ref, cursor, deadline);
        }
        let user_ref = parse_user_ref(raw).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
        // The owner in a permalink target is kept in the cursor, so a cursor made for one artist is never used for another.
        let owner = match &user_ref {
            UserRef::Permalink(permalink) => permalink.rsplit('/').next().unwrap_or("").to_owned(),
            UserRef::Id(_) => String::new(),
        };
        let (user_id, mut query) = match cursor {
            Some(cursor) => {
                let (user_id, cursor_owner, query) = parse_tracks_cursor(cursor)
                    .ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
                let same = match &user_ref {
                    UserRef::Id(id) => *id == user_id,
                    // The cursor names an owner and an id, and both come from the caller. The id is believed only when
                    // SoundCloud gave it for this permalink: the one this add-on resolved, or resolves now.
                    UserRef::Permalink(permalink) => {
                        cursor_owner.eq_ignore_ascii_case(&owner)
                            && self.resolved_user(permalink, deadline)? == user_id
                    }
                };
                if !same {
                    return Err(Failure::code(ErrorCode::Unsupported));
                }
                (user_id, query)
            }
            None => {
                let id = match &user_ref {
                    UserRef::Id(id) => *id,
                    UserRef::Permalink(permalink) => self.resolve_user(permalink, deadline)?,
                };
                (
                    id,
                    format!("limit={TRACKS_PER_REQUEST}&linked_partitioning=1"),
                )
            }
        };
        let path = format!("/users/{user_id}/tracks");
        let mut tracks: Vec<Track> = Vec::new();
        // A list asked for from the start begins a new chain of pages. A page that carries on joins the chain it came from, at
        // the page it names: pages after it are asked for again (a retry), and the ones before it are what a pointer must
        // never lead back to, also when that pointer comes a page later.
        self.begin_chain(user_id, cursor.is_some().then_some(query.as_str()));
        for _ in 0..MAX_TRACKS_REQUESTS {
            if !self.extend_chain(user_id, &query) {
                return Ok(ArtistTracksPage::cut_short(tracks));
            }
            let base = format!("{API_BASE}{path}?{query}");
            let body = match self.api_get(
                |client_id| append_client_id(&base, client_id),
                deadline,
                MAX_API_BYTES,
            ) {
                Ok(body) => body,
                // What was fetched is kept, and the next page starts again from the request that failed.
                Err(_) if !tracks.is_empty() => {
                    return Ok(ArtistTracksPage::more(tracks, user_id, &owner, &query));
                }
                Err(failure) => return Err(failure),
            };
            let value: Value =
                serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
            let items = value
                .get("collection")
                .and_then(Value::as_array)
                .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
            tracks.extend(items.iter().filter_map(map_track));
            // No `next_href` is the end of the list. One that cannot be followed is not: the list goes on past what
            // this add-on can reach, and the page is told so.
            let href = match value.get("next_href") {
                None | Some(Value::Null) => return Ok(ArtistTracksPage::end(tracks)),
                Some(Value::String(href)) => Some(href.as_str()),
                // A pointer that is there but is not text is not an end.
                Some(_) => None,
            };
            let following = href
                .and_then(|href| sanitize_next_href(href, &path))
                .and_then(|href| Url::parse(&href).ok()?.query().map(str::to_owned))
                .filter(|following| !self.chain_has(user_id, following));
            let Some(following) = following else {
                return Ok(ArtistTracksPage::cut_short(tracks));
            };
            query = following;
            if tracks.len() >= TRACKS_PAGE || Instant::now() >= deadline {
                break;
            }
        }
        // A page may be empty and still have more after it, when SoundCloud's own pages ran out the requests it was given.
        Ok(ArtistTracksPage::more(tracks, user_id, &owner, &query))
    }

    /// The id SoundCloud gives the owner of a user permalink, remembered so a later page of that artist's list can check the
    /// id its cursor names against something this add-on was told, not something the caller said.
    fn resolve_user(&mut self, permalink: &str, deadline: Instant) -> Result<u64, Failure> {
        let body = self.api_get(
            |client_id| {
                format!(
                    "{API_BASE}/resolve?url={}&client_id={client_id}",
                    encode_component(permalink)
                )
            },
            deadline,
            MAX_API_BYTES,
        )?;
        let user: Value =
            serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
        if user.get("kind").and_then(Value::as_str) != Some("user") {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let id = user
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        let mut state = self.tracks.lock().expect("tracks state");
        if state.users.len() >= TRACKS_STATE_USERS {
            state.users.clear();
        }
        state.users.insert(permalink_owner(permalink), id);
        Ok(id)
    }

    /// The id resolved for a permalink's owner earlier, or one more lookup when this add-on has none.
    fn resolved_user(&mut self, permalink: &str, deadline: Instant) -> Result<u64, Failure> {
        let known = self
            .tracks
            .lock()
            .expect("tracks state")
            .users
            .get(&permalink_owner(permalink))
            .copied();
        match known {
            Some(id) => Ok(id),
            None => self.resolve_user(permalink, deadline),
        }
    }

    /// Starts the chain of queries a list is followed by. From the start it is empty. From a cursor it keeps what was asked
    /// before the page the cursor names, and forgets the page itself and any after it, which are about to be asked again.
    fn begin_chain(&self, user_id: u64, from: Option<&str>) {
        let mut state = self.tracks.lock().expect("tracks state");
        if !state.chains.contains_key(&user_id) && state.chains.len() >= TRACKS_STATE_USERS {
            state.chains.clear();
        }
        let chain = state.chains.entry(user_id).or_default();
        match from {
            None => chain.clear(),
            Some(query) => {
                let query = query_identity(query);
                if let Some(at) = chain.iter().position(|asked| *asked == query) {
                    chain.truncate(at);
                }
            }
        }
    }

    /// Notes a query that is about to be asked. False when the chain is as long as this add-on follows.
    fn extend_chain(&self, user_id: u64, query: &str) -> bool {
        let mut state = self.tracks.lock().expect("tracks state");
        let chain = state.chains.entry(user_id).or_default();
        if chain.len() >= TRACKS_STATE_PAGES {
            return false;
        }
        chain.push(query_identity(query));
        true
    }

    /// Whether a query was already asked in the chain being followed, which a pointer must not lead back to.
    fn chain_has(&self, user_id: u64, query: &str) -> bool {
        let query = query_identity(query);
        let state = self.tracks.lock().expect("tracks state");
        state
            .chains
            .get(&user_id)
            .is_some_and(|chain| chain.contains(&query))
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_paged<T>(
        &mut self,
        initial_path_and_query: &str,
        expected_path: &str,
        max_items: usize,
        deadline: Instant,
        map: impl Fn(&Value) -> Option<T>,
        key: impl Fn(&T) -> String,
        seen: &mut HashSet<String>,
    ) -> Vec<T> {
        let mut out = Vec::new();
        if max_items == 0 {
            return out;
        }
        let mut next_base = Some(format!("{API_BASE}{initial_path_and_query}"));
        for _ in 0..MAX_BROWSE_PAGES {
            let Some(base) = next_base.take() else {
                break;
            };
            if out.len() >= max_items || Instant::now() >= deadline {
                break;
            }
            let Ok(body) = self.api_get(
                |client_id| append_client_id(&base, client_id),
                deadline,
                MAX_API_BYTES,
            ) else {
                break;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&body) else {
                break;
            };
            if let Some(items) = value.get("collection").and_then(Value::as_array) {
                for item in items {
                    if out.len() >= max_items {
                        break;
                    }
                    if let Some(mapped) = map(item)
                        && seen.insert(key(&mapped))
                    {
                        out.push(mapped);
                    }
                }
            }
            if out.len() >= max_items {
                break;
            }
            next_base = value
                .get("next_href")
                .and_then(Value::as_str)
                .and_then(|href| sanitize_next_href(href, expected_path));
        }
        out
    }

    /// Fetches public album or playlist metadata and its tracks (hydrating SoundCloud's stub track entries).
    pub fn collection(&mut self, target: &str) -> Result<(Collection, Vec<Track>), Failure> {
        let raw = target.trim();
        if raw.is_empty() || raw.len() > MAX_URL_BYTES {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        let col_ref =
            parse_collection_ref(raw).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?;
        let deadline = Instant::now() + self.budget;
        let (value, session) = self.playlist(col_ref, deadline)?;
        let collection = map_collection(&value).ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        let raw_tracks = playlist_entries(&value);
        let (tracks, _) =
            self.entries_to_tracks(&raw_tracks[..raw_tracks.len().min(MAX_TRACKS)], deadline);
        self.still_signed_in(session.as_ref())?;
        Ok((collection, tracks))
    }

    /// One page of the songs of an album or playlist, in the release's own order. The first page (no `cursor`) is the
    /// first songs of the release; the cursor of a page says where the page after it starts, as a place in the list. The
    /// release is read again for every page, from the link the page was asked for, so a cursor never decides which
    /// release is listed. A release that changed between pages is read as it is now.
    fn collection_tracks(
        &mut self,
        col_ref: CollectionRef,
        cursor: Option<&str>,
        deadline: Instant,
    ) -> Result<ArtistTracksPage, Failure> {
        let offset = match cursor {
            Some(cursor) => {
                parse_release_cursor(cursor).ok_or_else(|| Failure::code(ErrorCode::Unsupported))?
            }
            None => 0,
        };
        let (value, session) = self.playlist(col_ref, deadline)?;
        let entries = playlist_entries(&value);
        // A place past the end is where the list ended, also when the release has become shorter since.
        if offset >= entries.len() {
            return Ok(ArtistTracksPage::end(Vec::new()));
        }
        let end = entries.len().min(offset + RELEASE_PAGE);
        let (tracks, hydrate_failed) = self.entries_to_tracks(&entries[offset..end], deadline);
        self.still_signed_in(session.as_ref())?;
        // A page whose songs could not be read fails as a whole, so Banana asks for it again and the list has no gap.
        if hydrate_failed {
            return Err(Failure::code(ErrorCode::Failed));
        }
        let next = (end < entries.len()).then(|| release_cursor(end));
        Ok(ArtistTracksPage {
            tracks,
            next,
            incomplete: false,
        })
    }

    /// The album or playlist a reference names, as SoundCloud gives it. One of the signed-in account's own private playlists,
    /// which nobody else can read, is asked for with its session, and that session comes back with it.
    fn playlist(
        &mut self,
        col_ref: CollectionRef,
        deadline: Instant,
    ) -> Result<(Value, Option<Arc<Session>>), Failure> {
        let private = match &col_ref {
            CollectionRef::Id(id) => self.account.private_set(Some(*id), None),
            CollectionRef::Permalink(link) => self.account.private_set(None, Some(link)),
        };
        let session = private.as_ref().map(|(session, _)| Arc::clone(session));
        let body = match col_ref {
            _ if private.is_some() => {
                let (session, id) = private.expect("checked");
                self.signed_get(&format!("{API_BASE}/playlists/{id}"), &session, deadline)?
            }
            CollectionRef::Id(id) => self.api_get(
                |client_id| format!("{API_BASE}/playlists/{id}?client_id={client_id}"),
                deadline,
                MAX_API_BYTES,
            )?,
            CollectionRef::Permalink(permalink) => self.api_get(
                |client_id| {
                    format!(
                        "{API_BASE}/resolve?url={}&client_id={client_id}",
                        encode_component(&permalink)
                    )
                },
                deadline,
                MAX_API_BYTES,
            )?,
        };
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
        if value.get("kind").and_then(Value::as_str) != Some("playlist") {
            return Err(Failure::code(ErrorCode::Unsupported));
        }
        Ok((value, session))
    }

    /// Fails when `session` read a private playlist and its account signed out while the songs were still being read.
    fn still_signed_in(&self, session: Option<&Arc<Session>>) -> Result<(), Failure> {
        match session {
            Some(session) if !self.account.is_current(session) => {
                Err(Failure::code(ErrorCode::SignedOut))
            }
            _ => Ok(()),
        }
    }

    /// The tracks of some entries of a playlist, in their order: the ones SoundCloud sent whole, and the others (it sends
    /// only an id for most of a long playlist) read in one request. An entry that cannot be read is left out. The flag
    /// is true when that request was needed and failed, which is not the same as an entry that is gone.
    pub(crate) fn entries_to_tracks(
        &mut self,
        items: &[&Value],
        deadline: Instant,
    ) -> (Vec<Track>, bool) {
        enum Slot {
            Ready(Box<Track>),
            Stub(u64),
        }

        let mut slots = Vec::new();
        let mut missing_ids = Vec::new();
        for item in items {
            // Only the owner's own playlist can name one, and the official player cannot play it.
            if is_private(item) {
                continue;
            }
            if let Some(track) = map_track(item) {
                slots.push(Slot::Ready(Box::new(track)));
            } else if let Some(id) = item.get("id").and_then(Value::as_u64) {
                slots.push(Slot::Stub(id));
                if !missing_ids.contains(&id) {
                    missing_ids.push(id);
                }
            }
        }

        let mut hydrated: HashMap<u64, Track> = HashMap::new();
        let mut failed = false;
        if !missing_ids.is_empty() {
            let csv = missing_ids
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let read = if Instant::now() < deadline {
                self.api_get(
                    |client_id| format!("{API_BASE}/tracks?ids={csv}&client_id={client_id}"),
                    deadline,
                    MAX_API_BYTES,
                )
                .ok()
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            } else {
                None
            };
            match read.as_ref().and_then(Value::as_array) {
                Some(array) => {
                    for item in array {
                        if let (Some(id), Some(track)) =
                            (item.get("id").and_then(Value::as_u64), map_track(item))
                        {
                            hydrated.insert(id, track);
                        }
                    }
                }
                None => failed = true,
            }
        }

        let mut tracks = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                Slot::Ready(track) => tracks.push(*track),
                Slot::Stub(id) => {
                    if let Some(track) = hydrated.get(&id) {
                        tracks.push(track.clone());
                    }
                }
            }
        }
        (tracks, failed)
    }

    fn fetch(
        &self,
        url: &str,
        deadline: Instant,
        accept: &str,
        max_bytes: usize,
    ) -> Result<HttpResponse, Failure> {
        let now = Instant::now();
        if now >= deadline {
            return Err(Failure::code(ErrorCode::Offline));
        }
        let timeout = deadline.saturating_duration_since(now).min(REQUEST_TIMEOUT);
        match self.http.get(url, timeout, accept, max_bytes) {
            Ok(response) => Ok(response),
            Err(HttpError::Network) => Err(Failure::code(ErrorCode::Offline)),
            Err(HttpError::Protocol) => Err(Failure::code(ErrorCode::Failed)),
        }
    }

    pub(crate) fn fetch_signed_in(
        &self,
        url: &str,
        deadline: Instant,
        max_bytes: usize,
        token: &AccountToken,
    ) -> Result<HttpResponse, Failure> {
        let now = Instant::now();
        if now >= deadline {
            return Err(Failure::code(ErrorCode::Offline));
        }
        let timeout = deadline.saturating_duration_since(now).min(REQUEST_TIMEOUT);
        self.http
            .get_signed_in(url, timeout, max_bytes, token)
            .map_err(|error| {
                Failure::code(match error {
                    HttpError::Network => ErrorCode::Offline,
                    HttpError::Protocol => ErrorCode::Failed,
                })
            })
    }

    /// Reads the public web client id from soundcloud.com's page and its JS assets.
    fn discover(&self, deadline: Instant) -> Result<String, Failure> {
        let home = self.fetch(
            HOME_URL,
            deadline,
            "text/html,application/xhtml+xml",
            MAX_HTML_BYTES,
        )?;
        if home.status != 200 {
            return Err(status_failure(home.status, home.retry_after.as_deref()));
        }
        let html = String::from_utf8_lossy(&home.body).into_owned();
        if let Some(id) = extract_client_id(&html) {
            return Ok(id);
        }
        let mut scripts = script_urls(&html);
        // The app bundle usually carries the client id, so try it before the numbered chunks. The sort is stable.
        scripts.sort_by_key(|url| !script_name(url).contains("app"));
        scripts.truncate(MAX_SCRIPT_FETCHES);
        for src in scripts {
            let response = self.fetch(&src, deadline, "*/*", MAX_SCRIPT_BYTES)?;
            if response.status == 429 {
                return Err(Failure {
                    code: ErrorCode::RateLimited,
                    retry_after_ms: retry_after_ms(response.retry_after.as_deref()),
                });
            }
            if response.status != 200 {
                continue;
            }
            let js = String::from_utf8_lossy(&response.body);
            if let Some(id) = extract_client_id(&js) {
                return Ok(id);
            }
        }
        Err(Failure::code(ErrorCode::Failed))
    }

    pub(crate) fn api_get(
        &self,
        make_url: impl Fn(&str) -> String,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Vec<u8>, Failure> {
        let mut refreshed = false;
        loop {
            let client_id = self.client_id(deadline)?;
            let response = self.fetch(
                &make_url(&client_id),
                deadline,
                "application/json",
                max_bytes,
            )?;
            match response.status {
                200 => return Ok(response.body),
                // The cached id stopped working: forget it, read a fresh one and try the same request once more.
                401 | 403 if !refreshed => {
                    refreshed = true;
                    self.forget_client_id(&client_id);
                }
                401 | 403 => return Err(Failure::code(ErrorCode::Failed)),
                status => return Err(status_failure(status, response.retry_after.as_deref())),
            }
        }
    }
}

fn encode_search_query(query: &str) -> Result<String, Failure> {
    let query = query.trim();
    if query.is_empty() || query.len() > MAX_QUERY_BYTES {
        return Err(Failure::code(ErrorCode::Unsupported));
    }
    Ok(encode_component(query))
}

const CATALOG_BUDGET: Duration = Duration::from_secs(2);

struct CatalogJob {
    query: String,
    deadline: Instant,
    reply: mpsc::Sender<(Instant, Result<CatalogReply, Failure>)>,
}

enum CatalogReply {
    Artists(Vec<Artist>),
    Albums(Vec<CollectionSummary>),
    Playlists(Vec<CollectionSummary>),
}

pub struct CatalogSearch {
    workers: Vec<mpsc::SyncSender<CatalogJob>>,
}

impl CatalogSearch {
    pub fn new<H: Http + Clone + Send + 'static>(cloud: &SoundCloud<H>) -> std::io::Result<Self> {
        let mut workers = Vec::new();
        for endpoint in ["users", "albums", "playlists_without_albums"] {
            let (send, jobs) = mpsc::sync_channel::<CatalogJob>(1);
            let cloud = cloud.share();
            thread::Builder::new()
                .name(format!("soundcloud-search-{endpoint}"))
                .spawn(move || {
                    for job in jobs {
                        let result = cloud
                            .search_body(endpoint, &job.query, MAX_CATALOG_RESULTS, job.deadline)
                            .and_then(|body| {
                                parse_catalog(endpoint, &body)
                                    .ok_or_else(|| Failure::code(ErrorCode::Failed))
                            });
                        let _ = job.reply.send((Instant::now(), result));
                    }
                })?;
            workers.push(send);
        }
        Ok(Self { workers })
    }

    pub fn search<H: Http>(
        &self,
        cloud: &SoundCloud<H>,
        id: u32,
        query: &str,
        deadline: Instant,
    ) -> Result<AddonMessage, Failure> {
        let query = encode_search_query(query)?;
        if Instant::now() >= deadline {
            return Err(Failure::code(ErrorCode::Failed));
        }
        cloud.client_id(deadline)?;
        let cutoff = deadline.min(Instant::now() + CATALOG_BUDGET);
        let (reply, results) = mpsc::channel();
        for worker in &self.workers {
            if worker
                .try_send(CatalogJob {
                    query: query.clone(),
                    deadline: cutoff,
                    reply: reply.clone(),
                })
                .is_err()
            {
                let _ = reply.send((Instant::now(), Err(Failure::code(ErrorCode::Failed))));
            }
        }
        drop(reply);

        let mut artists = Vec::new();
        let mut albums = Vec::new();
        let mut playlists = Vec::new();
        let mut answered = false;
        let mut first_failure = None;
        while let Ok((finished, result)) =
            results.recv_timeout(cutoff.saturating_duration_since(Instant::now()))
        {
            if finished > cutoff {
                continue;
            }
            match result {
                Ok(items) => {
                    answered = true;
                    match items {
                        CatalogReply::Artists(items) => artists = items,
                        CatalogReply::Albums(items) => albums = items,
                        CatalogReply::Playlists(items) => playlists = items,
                    }
                }
                Err(failure) => {
                    first_failure.get_or_insert(failure);
                }
            }
        }
        // Without one good answer, empty lists would say that nothing was found.
        if !answered {
            return Err(first_failure.unwrap_or_else(|| Failure::code(ErrorCode::Failed)));
        }

        // Share the ten slots between albums and playlists while keeping each endpoint's order.
        let mut albums = albums.into_iter();
        let mut playlists = playlists.into_iter();
        let collections = std::iter::from_fn(|| Some([albums.next(), playlists.next()]))
            .take_while(|pair| pair.iter().any(Option::is_some))
            .flatten()
            .flatten()
            .take(MAX_CATALOG_RESULTS)
            .collect();
        Ok(AddonMessage::Catalog {
            id,
            artists,
            collections,
        })
    }
}

fn parse_catalog(endpoint: &str, body: &[u8]) -> Option<CatalogReply> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let items = value.get("collection")?.as_array()?.iter();
    let limit = MAX_CATALOG_RESULTS;
    Some(match endpoint {
        "users" => CatalogReply::Artists(
            items
                .filter_map(|value| {
                    let mut artist = map_artist(value)?;
                    artist.description = None;
                    artist.location = None;
                    Some(artist)
                })
                .take(limit)
                .collect(),
        ),
        "albums" => CatalogReply::Albums(
            items
                .filter_map(|value| {
                    let mut album = map_found_collection(value)?;
                    if album.kind == CollectionKind::Playlist {
                        album.kind = CollectionKind::Album;
                        album.release_year = extract_release_year(value, album.kind);
                    }
                    Some(album)
                })
                .take(limit)
                .collect(),
        ),
        "playlists_without_albums" => CatalogReply::Playlists(
            items
                .filter_map(|value| {
                    let mut playlist = map_found_collection(value)?;
                    playlist.kind = CollectionKind::Playlist;
                    playlist.release_year = None;
                    Some(playlist)
                })
                .take(limit)
                .collect(),
        ),
        _ => return None,
    })
}

pub(crate) fn status_failure(status: u16, retry_after: Option<&str>) -> Failure {
    match status {
        429 => Failure {
            code: ErrorCode::RateLimited,
            retry_after_ms: retry_after_ms(retry_after),
        },
        404 => Failure::code(ErrorCode::NotFound),
        _ => Failure::code(ErrorCode::Failed),
    }
}

/// `Retry-After` as delta seconds, turned into milliseconds and capped at one day. An HTTP-date is ignored.
pub fn retry_after_ms(header: Option<&str>) -> Option<u64> {
    let seconds = header?.trim().parse::<u64>().ok()?;
    seconds.checked_mul(1000).map(|ms| ms.min(86_400_000))
}

/// Parses a `search/tracks` response and maps its `collection` to at most 50 valid tracks.
pub fn parse_search(body: &[u8]) -> Result<Vec<Track>, Failure> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| Failure::code(ErrorCode::Failed))?;
    let collection = value
        .get("collection")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
    Ok(collection
        .iter()
        .filter_map(map_track)
        .take(MAX_TRACKS)
        .collect())
}

fn parse_related(body: &[u8], seed: u64) -> Result<Vec<Track>, Failure> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| Failure::code(ErrorCode::Failed))?;
    let collection = value
        .get("collection")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
    Ok(collection
        .iter()
        .filter(|track| track.get("id").and_then(Value::as_u64) != Some(seed))
        .filter(|track| plays_in_full(track))
        .filter_map(map_track)
        .take(MAX_TRACKS)
        .collect())
}

/// Whether the official player plays the whole song for a listener here. SoundCloud marks a 30-second preview `SNIP`
/// and a song it withholds in this country `BLOCK`.
pub(crate) fn plays_in_full(track: &Value) -> bool {
    let text = |key: &str| track.get(key).and_then(Value::as_str);
    !is_private(track)
        && !is_withheld(track)
        && track.get("streamable").and_then(Value::as_bool) != Some(false)
        && text("embeddable_by").is_none_or(|by| by == "all")
}

/// Whether SoundCloud holds a track back: it gives a 30-second preview of it (`SNIP`) or no sound at all (`BLOCK`).
/// One that says nothing about it is not taken for either.
fn is_withheld(track: &Value) -> bool {
    matches!(
        track.get("policy").and_then(Value::as_str),
        Some("SNIP" | "BLOCK")
    )
}

/// Maps one api-v2 track object of a list. `None` for a preview or a blocked song, which no list holds, and as
/// [`map_any_track`].
pub fn map_track(value: &Value) -> Option<Track> {
    if is_withheld(value) {
        return None;
    }
    map_any_track(value)
}

/// Maps one api-v2 track object to a `Track`, or `None` when a required field is missing or fails the host's rules.
fn map_any_track(value: &Value) -> Option<Track> {
    let id = value.get("id").and_then(Value::as_u64)?;
    let title = clean_text(value.get("title")?.as_str()?)?;
    let artist = clean_text(value.get("user")?.get("username")?.as_str()?)?;
    let permalink = canonical_permalink(value.get("permalink_url")?.as_str()?)?;
    let album = value
        .pointer("/publisher_metadata/album_title")
        .and_then(Value::as_str)
        .and_then(clean_text);
    let isrc = value
        .pointer("/publisher_metadata/isrc")
        .and_then(Value::as_str)
        .and_then(clean_isrc);
    let duration_ms = value
        .get("duration")
        .and_then(Value::as_u64)
        .filter(|ms| (1..=MAX_DURATION_MS).contains(ms))
        .and_then(|ms| u32::try_from(ms).ok());
    let artwork_url = value
        .get("artwork_url")
        .and_then(Value::as_str)
        .and_then(clean_artwork_url)
        .or_else(|| {
            value
                .pointer("/user/avatar_url")
                .and_then(Value::as_str)
                .and_then(clean_artwork_url)
        });
    let (release_date, upload_date) = track_days(value);
    let uploader_verified = value.pointer("/user/verified").and_then(Value::as_bool) == Some(true);
    Some(Track {
        id: format!("soundcloud:tracks:{id}"),
        title,
        artist,
        album,
        duration_ms,
        permalink,
        artwork_url,
        release_date,
        upload_date,
        isrc,
        uploader_verified,
    })
}

pub(crate) fn clean_text(raw: &str) -> Option<String> {
    clean_bounded_text(raw, MAX_TEXT_BYTES)
}

fn clean_description(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() <= MAX_DESCRIPTION_BYTES {
        return Some(cleaned.to_owned());
    }
    let mut end = MAX_DESCRIPTION_BYTES;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let cut = cleaned[..end].trim();
    (!cut.is_empty()).then(|| cut.to_owned())
}

fn clean_bounded_text(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// Parses a `users/{id}/playlists` response and maps its `collection` to at most 50 valid summaries.
pub fn parse_collection_summaries(body: &[u8]) -> Result<Vec<CollectionSummary>, Failure> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| Failure::code(ErrorCode::Failed))?;
    let collection = value
        .get("collection")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
    Ok(collection
        .iter()
        .filter_map(map_collection_summary)
        .take(MAX_COLLECTIONS)
        .collect())
}

/// Maps one api-v2 user object to an `Artist`.
pub fn map_artist(value: &Value) -> Option<Artist> {
    let id = value.get("id").and_then(Value::as_u64)?;
    let name = clean_text(value.get("username")?.as_str()?)?;
    let permalink = canonical_user_permalink(value.get("permalink_url")?.as_str()?)?;
    let avatar_url = value
        .get("avatar_url")
        .and_then(Value::as_str)
        .and_then(clean_artwork_url);
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .and_then(clean_description);
    let city = value
        .get("city")
        .and_then(Value::as_str)
        .and_then(clean_text);
    let country = value
        .get("country_code")
        .and_then(Value::as_str)
        .and_then(clean_text);
    let location = match (city, country) {
        (Some(c), Some(cc)) => clean_text(&format!("{c}, {cc}")),
        (Some(c), None) => Some(c),
        (None, Some(cc)) => Some(cc),
        (None, None) => None,
    };
    let followers_count = value.get("followers_count").and_then(Value::as_u64);
    let track_count = value.get("track_count").and_then(Value::as_u64);
    let playlist_count = value.get("playlist_count").and_then(Value::as_u64);
    let verified = value.get("verified").and_then(Value::as_bool);
    Some(Artist {
        id: format!("soundcloud:users:{id}"),
        name,
        permalink,
        avatar_url,
        banner_url: None,
        description,
        location,
        followers_count,
        track_count,
        playlist_count,
        verified,
    })
}

/// The wide picture a user put across their profile. A profile without one has `visuals: null`.
fn profile_banner(user: &Value) -> Option<String> {
    let visuals = user.get("visuals")?;
    if visuals.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    visuals
        .get("visuals")?
        .as_array()?
        .iter()
        .find_map(|one| clean_artwork_url(one.get("visual_url")?.as_str()?))
}

fn map_collection_kind(value: &Value) -> CollectionKind {
    match value
        .get("set_type")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ep") => CollectionKind::Ep,
        Some("single") => CollectionKind::Single,
        Some("album") | Some("compilation") => CollectionKind::Album,
        _ if value.get("is_album").and_then(Value::as_bool) == Some(true) => CollectionKind::Album,
        _ => CollectionKind::Playlist,
    }
}

/// The day a track came out, or the day it was put on SoundCloud when it has no release date. `display_date` can be either
/// kind of day, so it never counts as the release.
fn track_days(value: &Value) -> (Option<String>, Option<String>) {
    let day = |key: &str| value.get(key).and_then(Value::as_str).and_then(day_of);
    let release = day("release_date");
    let upload = match release {
        Some(_) => None,
        None => day("display_date").or_else(|| day("created_at")),
    };
    (release, upload)
}

/// The `YYYY-MM-DD` that SoundCloud's UTC times start with. Banana checks that the day exists.
fn day_of(time: &str) -> Option<String> {
    let day = time.trim().get(..10)?;
    let shaped = day.bytes().enumerate().all(|(at, byte)| match at {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    (shaped && ("1900".."2101").contains(&&day[..4])).then(|| day.to_owned())
}

fn extract_release_year(value: &Value, kind: CollectionKind) -> Option<String> {
    if kind == CollectionKind::Playlist {
        return None;
    }
    for key in ["release_date", "display_date"] {
        let Some(raw) = value.get(key).and_then(Value::as_str) else {
            continue;
        };
        let prefix: String = raw.trim().chars().take(4).collect();
        if prefix.len() == 4
            && prefix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(year) = prefix.parse::<u32>()
            && (1900..=2100).contains(&year)
        {
            return Some(prefix);
        }
    }
    None
}

fn collection_artwork(value: &Value) -> Option<String> {
    if let Some(url) = value
        .get("artwork_url")
        .and_then(Value::as_str)
        .and_then(clean_artwork_url)
    {
        return Some(url);
    }
    value
        .get("tracks")
        .and_then(Value::as_array)
        .and_then(|tracks| {
            tracks.iter().find_map(|track| {
                track
                    .get("artwork_url")
                    .and_then(Value::as_str)
                    .and_then(clean_artwork_url)
            })
        })
}

/// The link of a playlist object. SoundCloud can end a private one's link in its secret (`/s-...`), which opens it for anyone.
/// The secret is dropped here, so it never reaches Banana: the owner's session opens the playlist by its id instead.
fn set_permalink(value: &Value) -> Option<String> {
    let link = value.get("permalink_url")?.as_str()?;
    canonical_set_permalink(link).or_else(|| {
        let link = link.split(['?', '#']).next()?.trim_end_matches('/');
        let (open, secret) = link.rsplit_once('/')?;
        (is_private(value) && secret.starts_with("s-") && is_slug(secret))
            .then(|| canonical_set_permalink(open))?
    })
}

/// The songs of an album or playlist that are held back. SoundCloud marks them also on the entries it sends only an id
/// for.
fn withheld_in(playlist: &Value) -> u64 {
    all_entries(playlist)
        .iter()
        .filter(|entry| is_withheld(entry))
        .count() as u64
}

/// How many songs an album or playlist says it has, without the ones held back.
fn listed_count(playlist: &Value) -> Option<u32> {
    let count = playlist.get("track_count").and_then(Value::as_u64)?;
    u32::try_from(count.saturating_sub(withheld_in(playlist))).ok()
}

/// An album or playlist found by a search or on an artist's page: left out when every one of its songs is held back.
pub(crate) fn map_found_collection(value: &Value) -> Option<CollectionSummary> {
    let withheld = withheld_in(value);
    let count = value.get("track_count").and_then(Value::as_u64);
    if withheld > 0 && count.is_some_and(|count| withheld >= count) {
        return None;
    }
    map_collection_summary(value)
}

/// Maps one api-v2 playlist object to a `CollectionSummary`.
pub fn map_collection_summary(value: &Value) -> Option<CollectionSummary> {
    let id = value.get("id").and_then(Value::as_u64)?;
    let title = clean_text(value.get("title")?.as_str()?)?;
    let artist = clean_text(value.get("user")?.get("username")?.as_str()?)?;
    let permalink = set_permalink(value)?;
    let kind = map_collection_kind(value);
    let artwork_url = collection_artwork(value);
    let release_year = extract_release_year(value, kind);
    let track_count = listed_count(value);
    Some(CollectionSummary {
        id: format!("soundcloud:playlists:{id}"),
        title,
        kind,
        artist,
        permalink,
        artwork_url,
        release_year,
        track_count,
    })
}

/// Maps one api-v2 playlist object to a `Collection`.
pub fn map_collection(value: &Value) -> Option<Collection> {
    let id = value.get("id").and_then(Value::as_u64)?;
    let title = clean_text(value.get("title")?.as_str()?)?;
    let user = value.get("user")?;
    let artist = clean_text(user.get("username")?.as_str()?)?;
    let artist_permalink = user
        .get("permalink_url")
        .and_then(Value::as_str)
        .and_then(canonical_user_permalink);
    let permalink = set_permalink(value)?;
    let kind = map_collection_kind(value);
    let artwork_url = collection_artwork(value);
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .and_then(clean_description);
    let release_year = extract_release_year(value, kind);
    let track_count = listed_count(value);
    Some(Collection {
        id: format!("soundcloud:playlists:{id}"),
        title,
        kind,
        artist,
        artist_permalink,
        permalink,
        artwork_url,
        description,
        release_year,
        track_count,
    })
}

fn clean_artwork_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_ARTWORK_BYTES {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !(host == "sndcdn.com" || host.ends_with(".sndcdn.com")) {
        return None;
    }
    if url.path().to_ascii_lowercase().contains("default_avatar") {
        return None;
    }
    Some(raw.to_owned())
}

/// Canonical form of a SoundCloud track permalink: `https://soundcloud.com/<owner>/<slug>`, with no query or fragment.
/// Playlists, profiles, other hosts and reserved paths are `None`.
pub fn canonical_permalink(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() || raw.len() > MAX_PERMALINK_BYTES {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) {
        return None;
    }
    canonical_track_path(url.path())
}

fn canonical_track_path(path: &str) -> Option<String> {
    let rest = path.trim_end_matches('/').strip_prefix('/')?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 2 {
        return None;
    }
    let (owner, slug) = (parts[0], parts[1]);
    if !is_slug(owner)
        || !is_slug(slug)
        || RESERVED_OWNERS.contains(&owner)
        || RESERVED_SLUGS.contains(&slug)
    {
        return None;
    }
    Some(format!("https://soundcloud.com/{owner}/{slug}"))
}

fn parse_soundcloud_url(input: &str) -> Option<Url> {
    let raw = input.trim();
    if raw.is_empty() || raw.len() > MAX_PERMALINK_BYTES {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) {
        return None;
    }
    Some(url)
}

/// Canonical form of a SoundCloud user permalink: `https://soundcloud.com/<owner>`.
pub fn canonical_user_permalink(input: &str) -> Option<String> {
    let url = parse_soundcloud_url(input)?;
    let rest = url.path().trim_end_matches('/').strip_prefix('/')?;
    if rest.contains('/') {
        return None;
    }
    let owner = rest;
    if !is_slug(owner) || RESERVED_OWNERS.contains(&owner) {
        return None;
    }
    Some(format!("https://soundcloud.com/{owner}"))
}

/// Canonical form of a SoundCloud set (album/playlist) permalink: `https://soundcloud.com/<owner>/sets/<slug>`.
pub fn canonical_set_permalink(input: &str) -> Option<String> {
    let url = parse_soundcloud_url(input)?;
    let rest = url.path().trim_end_matches('/').strip_prefix('/')?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 || parts[1] != "sets" {
        return None;
    }
    let (owner, slug) = (parts[0], parts[2]);
    if !is_slug(owner) || !is_slug(slug) || RESERVED_OWNERS.contains(&owner) {
        return None;
    }
    Some(format!("https://soundcloud.com/{owner}/sets/{slug}"))
}

enum UserRef {
    Id(u64),
    Permalink(String),
}

fn parse_user_ref(input: &str) -> Option<UserRef> {
    if let Some(rest) = input.strip_prefix("soundcloud:users:") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.parse::<u64>().ok().map(UserRef::Id);
        }
        return None;
    }
    canonical_user_permalink(input).map(UserRef::Permalink)
}

enum CollectionRef {
    Id(u64),
    Permalink(String),
}

fn parse_collection_ref(input: &str) -> Option<CollectionRef> {
    if let Some(rest) = input.strip_prefix("soundcloud:playlists:") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.parse::<u64>().ok().map(CollectionRef::Id);
        }
        return None;
    }
    canonical_set_permalink(input).map(CollectionRef::Permalink)
}

fn is_slug(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// A pasted link, accepted with or without a scheme, with `www.` or `m.`, query or a trailing slash, and normalized to
/// the URL sent to the API. Playlists and profiles are refused here, before any network call. An `on.soundcloud.com`
/// share link is kept as is and resolved through the API.
pub fn canonicalize_pasted(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() || raw.len() > MAX_URL_BYTES || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let with_scheme = match raw.find("://") {
        Some(at) => {
            let scheme = raw[..at].to_ascii_lowercase();
            if scheme != "https" && scheme != "http" {
                return None;
            }
            format!("{scheme}{}", &raw[at..])
        }
        None => format!("https://{raw}"),
    };
    let url = Url::parse(&with_scheme).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) {
        return canonical_track_path(url.path());
    }
    if host == "on.soundcloud.com" {
        let code = url.path().trim_matches('/');
        if !code.is_empty() && !code.contains('/') && is_slug(code) {
            return Some(format!("https://on.soundcloud.com/{code}"));
        }
    }
    None
}

/// Script asset URLs on SoundCloud's own page, in page order.
pub fn script_urls(html: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for prefix in [
        "https://a-v2.sndcdn.com/assets/",
        "https://soundcloud.com/assets/",
    ] {
        let mut from = 0;
        while let Some(offset) = html[from..].find(prefix) {
            let start = from + offset;
            let end = html[start..]
                .find(['"', '\'', '>', '<', ' ', '\n', '\r', '\t'])
                .map(|at| start + at)
                .unwrap_or(html.len());
            let url = &html[start..end];
            if url.ends_with(".js") && !out.iter().any(|seen| seen == url) {
                out.push(url.to_owned());
            }
            from = end.max(start + prefix.len());
            if from >= html.len() {
                break;
            }
        }
    }
    out
}

fn script_name(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

/// Finds a public web client id in page HTML or JS: `client_id:"..."`, `"client_id":"..."` or `client_id=...`.
/// A SoundCloud client id is 32 ASCII letters and digits.
pub fn extract_client_id(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let needle = b"client_id";
    let mut from = 0;
    while let Some(offset) = source[from..].find("client_id") {
        let after = from + offset + needle.len();
        let mut i = after;
        while i < bytes.len()
            && matches!(
                bytes[i],
                b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b':' | b'=' | b'\\'
            )
        {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        if i - start == 32 {
            return Some(source[start..i].to_owned());
        }
        from = after;
    }
    None
}

pub(crate) fn append_client_id(base: &str, client_id: &str) -> String {
    if base.contains('?') {
        format!("{base}&client_id={client_id}")
    } else {
        format!("{base}?client_id={client_id}")
    }
}

/// Keeps a `next_href` only when it points to `https://api-v2.soundcloud.com` with the exact expected path, stripping
/// any `client_id` parameter so the caller always attaches its own current `client_id`.
pub(crate) fn sanitize_next_href(next_href: &str, expected_path: &str) -> Option<String> {
    let raw = next_href.trim();
    if raw.is_empty() || raw.len() > 2048 {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url
            .host_str()?
            .eq_ignore_ascii_case("api-v2.soundcloud.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != expected_path
    {
        return None;
    }
    let mut clean = Url::parse(&format!("{API_BASE}{expected_path}")).ok()?;
    {
        let mut pairs = clean.query_pairs_mut();
        for (k, v) in url.query_pairs() {
            if k != "client_id" {
                pairs.append_pair(&k, &v);
            }
        }
    }
    Some(clean.into())
}

/// What a query asks for, whatever the order of its parameters and however its values are written. Pages already asked for
/// are remembered by this, so a pointer back to one is caught when SoundCloud lists the same parameters in another order.
/// The query that is sent is never rewritten: this is only compared.
pub(crate) fn query_identity(query: &str) -> String {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// One page of an artist's tracks: the tracks, where the page after starts, and whether the list goes on past what this
/// add-on could reach (a pointer from SoundCloud that was too long, led back to a page already read, or was not SoundCloud's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistTracksPage {
    pub tracks: Vec<Track>,
    pub next: Option<String>,
    pub incomplete: bool,
}

impl ArtistTracksPage {
    /// The real end of the list.
    fn end(tracks: Vec<Track>) -> Self {
        Self {
            tracks,
            next: None,
            incomplete: false,
        }
    }

    /// The list goes on, but not where this add-on can follow it.
    fn cut_short(tracks: Vec<Track>) -> Self {
        Self {
            tracks,
            next: None,
            incomplete: true,
        }
    }

    /// The page after starts at SoundCloud's `query`. A cursor too long for Banana cuts the list short instead.
    fn more(tracks: Vec<Track>, user_id: u64, owner: &str, query: &str) -> Self {
        match tracks_cursor(user_id, owner, query) {
            Some(next) => Self {
                tracks,
                next: Some(next),
                incomplete: false,
            },
            None => Self::cut_short(tracks),
        }
    }
}

/// The cursor for the page that starts at SoundCloud's `query` (taken from a `next_href` that [`sanitize_next_href`] checked
/// and stripped of `client_id`): the user's id, the owner in the link the page was asked for (empty for an id), then that
/// query. `None` when it is too long for Banana.
fn tracks_cursor(user_id: u64, owner: &str, query: &str) -> Option<String> {
    let cursor = format!("{user_id}~{owner}~{query}");
    (cursor.len() <= crate::protocol::MAX_CURSOR_BYTES).then_some(cursor)
}

/// The user, the owner and the query a cursor stands for, or `None` for anything this add-on did not make: Banana hands a
/// cursor back unchanged, but the page it came through is not trusted. The query is rebuilt through the same host and path
/// check as a `next_href`, so no cursor can point the request anywhere but this user's tracks on SoundCloud's API. The caller
/// compares the user and owner with the artist it was asked about.
fn parse_tracks_cursor(cursor: &str) -> Option<(u64, String, String)> {
    let (id, rest) = cursor.split_once('~')?;
    let (owner, query) = rest.split_once('~')?;
    if !owner
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let user_id: u64 = id.parse().ok()?;
    if query.is_empty() || query.len() > crate::protocol::MAX_CURSOR_BYTES {
        return None;
    }
    let path = format!("/users/{user_id}/tracks");
    let clean = sanitize_next_href(&format!("{API_BASE}{path}?{query}"), &path)?;
    let query = Url::parse(&clean).ok()?.query()?.to_owned();
    Some((user_id, owner.to_owned(), query))
}

/// The songs of a playlist as SoundCloud lists them: whole tracks for the first few and an id alone for the rest.
fn all_entries(playlist: &Value) -> &[Value] {
    playlist
        .get("tracks")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The entries of an album or playlist that are listed, in its order. Held back songs are dropped before the list is cut
/// into pages, so a page is full and none is read for nothing.
fn playlist_entries(playlist: &Value) -> Vec<&Value> {
    all_entries(playlist)
        .iter()
        .filter(|entry| !is_withheld(entry))
        .collect()
}

/// The cursor for the page of a release that starts at place `offset` of its list.
fn release_cursor(offset: usize) -> String {
    format!("set~{offset}")
}

/// The place a release cursor stands for, or `None` for anything this add-on did not make. It names no release: the release
/// is always the one the page was asked for.
fn parse_release_cursor(cursor: &str) -> Option<usize> {
    let digits = cursor.strip_prefix("set~")?;
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Clone)]
    enum Reply {
        Ok(u16, Option<&'static str>, &'static str),
        Network,
    }

    #[derive(Clone)]
    struct FakeHttp {
        replies: Arc<Mutex<VecDeque<Reply>>>,
        /// Answers to an artist's playlists, which are asked for while the songs are, so they have no place in the queue.
        playlists: Arc<Mutex<VecDeque<Reply>>>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl FakeHttp {
        fn new(replies: Vec<Reply>) -> Self {
            Self {
                replies: Arc::new(Mutex::new(replies.into())),
                playlists: Arc::default(),
                seen: Arc::default(),
            }
        }

        fn with_playlists(self, replies: Vec<Reply>) -> Self {
            self.playlists.lock().unwrap().extend(replies);
            self
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Http for FakeHttp {
        fn get(
            &self,
            url: &str,
            _timeout: Duration,
            _accept: &str,
            _max_bytes: usize,
        ) -> Result<HttpResponse, HttpError> {
            self.seen.lock().unwrap().push(url.to_owned());
            let queue = if url.contains("/playlists?") {
                &self.playlists
            } else {
                &self.replies
            };
            match queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request")
            {
                Reply::Ok(status, retry_after, body) => Ok(HttpResponse {
                    status,
                    retry_after: retry_after.map(str::to_owned),
                    body: body.as_bytes().to_vec(),
                }),
                Reply::Network => Err(HttpError::Network),
            }
        }

        fn get_signed_in(
            &self,
            _url: &str,
            _timeout: Duration,
            _max_bytes: usize,
            _token: &AccountToken,
        ) -> Result<HttpResponse, HttpError> {
            panic!("no session is ever sent for a search, a link or a public page")
        }
    }

    #[test]
    fn windows_judges_the_certificates() {
        let http = RealHttp::default();
        for agent in [&http.agent, &http.account] {
            assert!(matches!(
                agent.config().tls_config().root_certs(),
                ureq::tls::RootCerts::PlatformVerifier
            ));
        }
    }

    #[test]
    fn only_the_mac_leaves_ipv6_out() {
        let http = RealHttp::default();
        let session = session_agent(Duration::from_secs(1));
        for agent in [&http.agent, &http.account, &session] {
            let family = agent.config().ip_family();
            #[cfg(target_os = "macos")]
            assert_eq!(family, IpFamily::Ipv4Only);
            #[cfg(not(target_os = "macos"))]
            assert_eq!(family, IpFamily::Any);
        }
    }

    #[test]
    fn the_session_goes_to_soundclouds_api_and_nowhere_else() {
        assert!(takes_session(
            "https://api-v2.soundcloud.com/users/1/track_likes?limit=30"
        ));
        for url in [
            "http://api-v2.soundcloud.com/me",
            "https://api-v2.soundcloud.com:8443/me",
            "https://soundcloud.com/me",
            "https://api-v2.soundcloud.com.evil.test/me",
            "https://api-v2.soundcloud.com@evil.test/me",
            "https://user:pass@api-v2.soundcloud.com/me",
            "not an address",
        ] {
            assert!(!takes_session(url), "{url}");
            let sent = RealHttp::default().get_signed_in(
                url,
                Duration::from_millis(1),
                10,
                &AccountToken::new("made-up"),
            );
            assert_eq!(sent, Err(HttpError::Protocol), "{url}");
        }
    }

    const HOME: &str = r#"<html><head><script crossorigin src="https://a-v2.sndcdn.com/assets/0-abc.js"></script><script crossorigin src="https://a-v2.sndcdn.com/assets/app-def.js"></script></head></html>"#;
    const APP_JS: &str = r#"var c={client_id:"0123456789abcdef0123456789abcdef"};"#;
    const FRESH_JS: &str = r#"var c={"client_id":"fedcba9876543210fedcba9876543210"};"#;
    const SEARCH_FIXTURE: &str = include_str!("../tests/fixtures/search_tracks.json");
    const RESOLVE_FIXTURE: &str = include_str!("../tests/fixtures/resolve_track.json");
    const OLD_ID: &str = "0123456789abcdef0123456789abcdef";
    const NEW_ID: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn workers_share_warmed_and_refreshed_client_id() {
        let mut search = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, SEARCH_FIXTURE),
        ]));
        let browse = search.share();
        search.warm_client_id(Duration::from_secs(2)).unwrap();
        assert_eq!(browse.cached_client_id().as_deref(), Some(OLD_ID));
        assert!(!search.search("night drive").unwrap().is_empty());

        let mut refresh = SoundCloud {
            http: FakeHttp::new(vec![
                Reply::Ok(401, None, ""),
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, FRESH_JS),
                Reply::Ok(200, None, SEARCH_FIXTURE),
            ]),
            client_id: Arc::clone(&browse.client_id),
            budget: OPERATION_BUDGET,
            tracks: Arc::default(),
            account: Account::default(),
            quiet_until: Arc::default(),
        };
        assert!(!refresh.search("night drive").unwrap().is_empty());
        assert_eq!(search.cached_client_id().as_deref(), Some(NEW_ID));
    }

    #[test]
    fn permalinks_are_canonical_public_track_links() {
        for (input, want) in [
            (
                "https://soundcloud.com/uploader/night-drive",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "https://www.soundcloud.com/uploader/night-drive/",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "http://m.soundcloud.com/Uploader_1/song-2?si=abc#t=3",
                Some("https://soundcloud.com/Uploader_1/song-2"),
            ),
            ("https://soundcloud.com/a/b/c", None),
            ("https://soundcloud.com/uploader/sets/night-drive", None),
            ("https://soundcloud.com/uploader", None),
            ("https://soundcloud.com/discover/night-drive", None),
            ("https://soundcloud.com/uploader/tracks", None),
            ("https://soundcloud.com/uploader/likes", None),
            ("https://soundcloud.com/uploader/night%20drive", None),
            ("https://soundcloud.com/uploader/", None),
            (
                "https://soundcloud.com.evil.test/uploader/night-drive",
                None,
            ),
            (
                "https://evil.test/soundcloud.com/uploader/night-drive",
                None,
            ),
            ("https://user@soundcloud.com/uploader/night-drive", None),
            ("https://soundcloud.com:8443/uploader/night-drive", None),
            ("ftp://soundcloud.com/uploader/night-drive", None),
            ("https://on.soundcloud.com/abc123", None),
            ("not a url", None),
            ("", None),
        ] {
            assert_eq!(canonical_permalink(input).as_deref(), want, "{input}");
        }
    }

    #[test]
    fn pasted_links_are_canonicalized_and_reject_playlists_profiles_and_other_hosts() {
        for (input, want) in [
            (
                "https://soundcloud.com/uploader/night-drive",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "  http://www.soundcloud.com/uploader/night-drive/?utm_source=share  ",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "soundcloud.com/uploader/night-drive",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "www.soundcloud.com/uploader/night-drive/",
                Some("https://soundcloud.com/uploader/night-drive"),
            ),
            (
                "https://on.soundcloud.com/AbC123",
                Some("https://on.soundcloud.com/AbC123"),
            ),
            ("https://soundcloud.com/uploader/sets/night-drive", None),
            ("https://soundcloud.com/uploader", None),
            ("https://soundcloud.com/uploader/tracks", None),
            ("https://on.soundcloud.com/a/b", None),
            (
                "https://m.soundcloud.com.evil.test/uploader/night-drive",
                None,
            ),
            ("javascript:alert(1)", None),
            ("https://example.com/uploader/night-drive", None),
            ("https://soundcloud.com/uploader/night drive", None),
            ("soundcloud.com/uploader/night-drive with words", None),
            ("", None),
        ] {
            assert_eq!(canonicalize_pasted(input).as_deref(), want, "{input}");
        }
    }

    #[derive(Clone)]
    struct CatalogHttp {
        failures: usize,
    }

    impl Http for CatalogHttp {
        fn get(
            &self,
            url: &str,
            _timeout: Duration,
            _accept: &str,
            _max_bytes: usize,
        ) -> Result<HttpResponse, HttpError> {
            let parsed = Url::parse(url).unwrap();
            let query: HashMap<_, _> = parsed.query_pairs().collect();
            assert_eq!(query["q"], "white space");
            assert_eq!(query["offset"], "0");
            for (index, endpoint) in [
                "/search/albums",
                "/search/users",
                "/search/playlists_without_albums",
            ]
            .iter()
            .enumerate()
            {
                if index < self.failures && parsed.path() == *endpoint {
                    return Err(HttpError::Network);
                }
            }
            let body = match parsed.path() {
                "/search/tracks" => {
                    assert_eq!(query["limit"], "50");
                    SEARCH_FIXTURE.as_bytes().to_vec()
                }
                "/search/users" => {
                    assert_eq!(query["limit"], "10");
                    let items: Vec<_> = (1..=11).map(|id| serde_json::json!({
                        "id": id, "username": format!("Artist {id}"),
                        "permalink_url": format!("https://soundcloud.com/artist-{id}"),
                        "avatar_url": "https://a1.sndcdn.com/images/default_avatar_large.png",
                        "description": "Do not send this", "city": "Do not send this either",
                        "followers_count": 8041, "track_count": 12, "playlist_count": 4, "verified": true
                    })).collect();
                    serde_json::to_vec(&serde_json::json!({"collection": items})).unwrap()
                }
                "/search/albums" | "/search/playlists_without_albums" => {
                    assert_eq!(query["limit"], "10");
                    let album = parsed.path().ends_with("/albums");
                    let range = if album { 1..=8 } else { 9..=16 };
                    let items: Vec<_> = range.map(|id| serde_json::json!({
                        "id": id, "title": format!("Set {id}"),
                        "user": {"username": "Artist 1"},
                        "permalink_url": format!("https://soundcloud.com/artist-1/sets/set-{id}"),
                        "set_type": if album { "compilation" } else { "playlist" },
                        "display_date": "2025-04-03", "track_count": 5
                    })).collect();
                    serde_json::to_vec(&serde_json::json!({"collection": items})).unwrap()
                }
                other => panic!("unexpected endpoint {other}"),
            };
            Ok(HttpResponse {
                status: 200,
                retry_after: None,
                body,
            })
        }

        fn get_signed_in(
            &self,
            _: &str,
            _: Duration,
            _: usize,
            _: &AccountToken,
        ) -> Result<HttpResponse, HttpError> {
            unreachable!("a search never uses the account")
        }
    }

    fn catalog_reply(failures: usize) -> Result<Value, Failure> {
        let cloud = SoundCloud::new(CatalogHttp { failures });
        *cloud.client_id.lock().unwrap() = Some("a".repeat(32));
        let catalog = CatalogSearch::new(&cloud).unwrap();
        let answer = catalog.search(
            &cloud,
            7,
            " white space ",
            Instant::now() + OPERATION_BUDGET,
        )?;
        assert!(answer.is_bounded());
        Ok(serde_json::to_value(answer).unwrap())
    }

    #[test]
    fn search_sends_bounded_catalog_results_in_the_host_shape() {
        let reply = catalog_reply(0).unwrap();
        assert_eq!(reply["type"], "catalog");
        assert_eq!(reply["id"], 7);
        assert!(reply.get("tracks").is_none());
        assert_eq!(reply["artists"].as_array().unwrap().len(), 10);
        assert_eq!(
            reply["artists"][0],
            serde_json::json!({
                "id": "soundcloud:users:1", "name": "Artist 1",
                "permalink": "https://soundcloud.com/artist-1", "followersCount": 8041,
                "trackCount": 12, "playlistCount": 4, "verified": true
            })
        );
        assert_eq!(reply["artists"][9]["id"], "soundcloud:users:10");
        let collections = reply["collections"].as_array().unwrap();
        assert_eq!(collections.len(), 10);
        assert_eq!(
            collections[0],
            serde_json::json!({
                "id": "soundcloud:playlists:1", "title": "Set 1", "kind": "album",
                "artist": "Artist 1", "permalink": "https://soundcloud.com/artist-1/sets/set-1",
                "releaseYear": "2025", "trackCount": 5
            })
        );
        assert_eq!(collections[1]["id"], "soundcloud:playlists:9");
        assert_eq!(collections[1]["kind"], "playlist");
        assert!(collections[1].get("releaseYear").is_none());
        assert_eq!(collections[8]["id"], "soundcloud:playlists:5");
        assert_eq!(collections[9]["id"], "soundcloud:playlists:13");
    }

    #[test]
    fn failed_catalog_endpoints_keep_other_results_and_report_total_failure() {
        let complete = catalog_reply(0).unwrap();
        let partial = catalog_reply(1).unwrap();
        assert_eq!(partial["artists"], complete["artists"]);
        let playlists = partial["collections"].as_array().unwrap();
        assert_eq!(playlists.len(), 8);
        assert!(playlists.iter().all(|item| item["kind"] == "playlist"));
        let two_failures = catalog_reply(2).unwrap();
        assert_eq!(two_failures["artists"], serde_json::json!([]));
        assert_eq!(two_failures["collections"], partial["collections"]);
        let failure = catalog_reply(3).unwrap_err();
        assert_eq!(failure.code, ErrorCode::Offline);
    }

    #[derive(Clone)]
    struct StalledHttp;

    impl Http for StalledHttp {
        fn get(
            &self,
            url: &str,
            _: Duration,
            _: &str,
            _: usize,
        ) -> Result<HttpResponse, HttpError> {
            if !url.contains("/search/users?") {
                return Err(HttpError::Network);
            }
            std::thread::sleep(Duration::from_millis(600));
            Ok(HttpResponse {
                status: 200,
                retry_after: None,
                body: br#"{"collection":[]}"#.to_vec(),
            })
        }

        fn get_signed_in(
            &self,
            _: &str,
            _: Duration,
            _: usize,
            _: &AccountToken,
        ) -> Result<HttpResponse, HttpError> {
            unreachable!("a search never uses the account")
        }
    }

    #[test]
    fn a_catalog_with_no_answer_in_time_says_why_instead_of_nothing_found() {
        let cloud = SoundCloud::new(StalledHttp);
        *cloud.client_id.lock().unwrap() = Some("a".repeat(32));
        let catalog = CatalogSearch::new(&cloud).unwrap();
        let failure = catalog
            .search(&cloud, 7, "x", Instant::now() + Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Offline);
    }

    #[test]
    fn search_fixture_maps_good_tracks_and_drops_incomplete_or_unsafe_ones() {
        let tracks = parse_search(SEARCH_FIXTURE.as_bytes()).unwrap();
        assert_eq!(
            tracks.len(),
            2,
            "only the two complete, canonical tracks survive"
        );
        assert_eq!(
            tracks[0],
            Track {
                id: "soundcloud:tracks:123456789".into(),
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
            }
        );
        assert_eq!(
            tracks[1],
            Track {
                id: "soundcloud:tracks:42".into(),
                title: "Second Track".into(),
                artist: "Other".into(),
                album: None,
                duration_ms: None,
                permalink: "https://soundcloud.com/other/second-track".into(),
                artwork_url: None,
                release_date: None,
                upload_date: None,
                isrc: None,
                uploader_verified: false,
            }
        );
        // A response that is not a search answer is failed, not empty.
        assert_eq!(parse_search(b"{}").unwrap_err().code, ErrorCode::Failed);
        assert_eq!(parse_search(b"nope").unwrap_err().code, ErrorCode::Failed);
        // At most 50 tracks are returned even when more arrive.
        let many = format!(
            r#"{{"collection":[{}]}}"#,
            (0..70)
                .map(|i| format!(
                    r#"{{"id":{i},"title":"T{i}","user":{{"username":"U"}},"permalink_url":"https://soundcloud.com/u/t{i}"}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        let capped = parse_search(many.as_bytes()).unwrap();
        assert_eq!(capped.len(), MAX_TRACKS);
        assert_eq!(capped[49].id, "soundcloud:tracks:49");
    }

    #[test]
    fn search_discovers_a_client_id_caches_it_and_refreshes_once_on_401() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(401, None, ""),
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, FRESH_JS),
            Reply::Ok(200, None, SEARCH_FIXTURE),
        ]));
        let tracks = cloud.search("night drive").unwrap();
        assert_eq!(tracks.len(), 2);
        let seen = cloud.http.seen();
        assert_eq!(seen.len(), 6);
        assert_eq!(seen[0], HOME_URL);
        assert_eq!(
            seen[1], "https://a-v2.sndcdn.com/assets/app-def.js",
            "app bundle first"
        );
        assert_eq!(
            seen[2],
            format!(
                "{API_BASE}/search/tracks?q=night%20drive&client_id={OLD_ID}&limit=50&offset=0"
            )
        );
        assert_eq!(seen[3], HOME_URL, "a 401 sends discovery back to the page");
        assert_eq!(seen[4], "https://a-v2.sndcdn.com/assets/app-def.js");
        assert_eq!(
            seen[5],
            format!(
                "{API_BASE}/search/tracks?q=night%20drive&client_id={NEW_ID}&limit=50&offset=0"
            )
        );
        assert_eq!(cloud.cached_client_id().as_deref(), Some(NEW_ID));
        // The next search reuses the fresh id without visiting soundcloud.com again.
        cloud
            .http
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Ok(200, None, SEARCH_FIXTURE));
        let again = cloud.search("night drive").unwrap();
        assert_eq!(again.len(), 2);
        let seen = cloud.http.seen();
        assert_eq!(seen.len(), 7);
        assert_eq!(
            seen[6],
            format!(
                "{API_BASE}/search/tracks?q=night%20drive&client_id={NEW_ID}&limit=50&offset=0"
            )
        );
    }

    #[test]
    fn a_second_401_gives_up_instead_of_looping() {
        for status in [401u16, 403] {
            let mut cloud = SoundCloud::new(FakeHttp::new(vec![
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, APP_JS),
                Reply::Ok(status, None, ""),
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, FRESH_JS),
                Reply::Ok(status, None, ""),
            ]));
            assert_eq!(
                cloud.search("music").unwrap_err(),
                Failure::code(ErrorCode::Failed)
            );
            assert_eq!(cloud.http.seen().len(), 6);
            assert_eq!(cloud.cached_client_id().as_deref(), Some(NEW_ID));
        }
    }

    #[test]
    fn http_statuses_become_the_right_error_codes_and_retry_after() {
        let run = |status: u16, retry: Option<&'static str>| {
            let mut cloud = SoundCloud::new(FakeHttp::new(vec![
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, APP_JS),
                Reply::Ok(status, retry, ""),
            ]));
            cloud.search("x").unwrap_err()
        };
        assert_eq!(
            run(429, Some("7")),
            Failure {
                code: ErrorCode::RateLimited,
                retry_after_ms: Some(7000)
            }
        );
        assert_eq!(
            run(429, None),
            Failure {
                code: ErrorCode::RateLimited,
                retry_after_ms: None
            }
        );
        assert_eq!(
            run(429, Some("Wed, 21 Oct 2026 07:28:00 GMT")).retry_after_ms,
            None
        );
        assert_eq!(run(404, None), Failure::code(ErrorCode::NotFound));
        assert_eq!(run(500, None), Failure::code(ErrorCode::Failed));
        assert_eq!(run(503, None), Failure::code(ErrorCode::Failed));
        assert_eq!(retry_after_ms(Some(" 3 ")), Some(3000));
        assert_eq!(retry_after_ms(Some("999999999999999999999")), None);
        assert_eq!(retry_after_ms(Some("-1")), None);
        assert_eq!(retry_after_ms(None), None);
    }

    #[test]
    fn network_failures_are_offline_at_every_step() {
        // Home page unreachable.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![Reply::Network]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Offline)
        );
        // JS asset unreachable during discovery.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Network,
        ]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Offline)
        );
        // API unreachable after discovery.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Network,
        ]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Offline)
        );
        // One failed script does not stop discovery.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(404, None, ""),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, SEARCH_FIXTURE),
        ]));
        assert_eq!(cloud.search("x").unwrap().len(), 2);
    }

    #[test]
    fn discovery_reports_rate_limits_and_missing_ids_honestly() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![Reply::Ok(429, Some("12"), "")]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure {
                code: ErrorCode::RateLimited,
                retry_after_ms: Some(12000)
            }
        );
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(
                200,
                None,
                r#"<html><script src="https://a-v2.sndcdn.com/assets/0-abc.js"></script></html>"#,
            ),
            Reply::Ok(200, None, "var nothing = 1;"),
        ]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Failed)
        );
        assert_eq!(cloud.cached_client_id(), None);
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![Reply::Ok(
            200,
            None,
            "<html>no scripts</html>",
        )]));
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Failed)
        );
        assert_eq!(
            cloud.http.seen().len(),
            1,
            "no script requests when the page names none"
        );
    }

    #[test]
    fn discovery_keeps_reading_scripts_past_the_first_eight() {
        // SoundCloud's own page currently lists nine chunks and only the last one carries the client id.
        const NINE_SCRIPTS: &str = "<html><script src='https://a-v2.sndcdn.com/assets/a-1.js'></script><script src='https://a-v2.sndcdn.com/assets/a-2.js'></script><script src='https://a-v2.sndcdn.com/assets/a-3.js'></script><script src='https://a-v2.sndcdn.com/assets/a-4.js'></script><script src='https://a-v2.sndcdn.com/assets/a-5.js'></script><script src='https://a-v2.sndcdn.com/assets/a-6.js'></script><script src='https://a-v2.sndcdn.com/assets/a-7.js'></script><script src='https://a-v2.sndcdn.com/assets/a-8.js'></script><script src='https://a-v2.sndcdn.com/assets/a-9.js'></script></html>";
        let mut replies = vec![Reply::Ok(200, None, NINE_SCRIPTS)];
        for _ in 0..8 {
            replies.push(Reply::Ok(200, None, "var none = 1;"));
        }
        replies.push(Reply::Ok(200, None, FRESH_JS));
        replies.push(Reply::Ok(200, None, SEARCH_FIXTURE));
        let mut cloud = SoundCloud::new(FakeHttp::new(replies));
        assert_eq!(cloud.search("x").unwrap().len(), 2);
        assert_eq!(cloud.cached_client_id().as_deref(), Some(NEW_ID));
        assert_eq!(
            cloud.http.seen().len(),
            11,
            "page, nine scripts, one API call"
        );
    }

    #[test]
    fn queries_and_urls_are_checked_before_any_network_call() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![]));
        assert_eq!(
            cloud.search("   ").unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        let long_query = "q".repeat(MAX_QUERY_BYTES + 1);
        assert_eq!(
            cloud.search(&long_query).unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/a/sets/b")
                .unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        assert_eq!(
            cloud.resolve("https://soundcloud.com/a").unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        assert_eq!(
            cloud.resolve("https://example.com/a/b").unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        assert_eq!(
            cloud.resolve("").unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        assert!(cloud.http.seen().is_empty());
        // An exhausted budget is offline before a request goes out.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![])).with_budget(Duration::ZERO);
        assert_eq!(
            cloud.search("x").unwrap_err(),
            Failure::code(ErrorCode::Offline)
        );
        assert!(cloud.http.seen().is_empty());
        // A query of exactly 120 bytes after trimming is allowed.
        assert_eq!("q".repeat(MAX_QUERY_BYTES).len(), MAX_QUERY_BYTES);
    }

    #[test]
    fn related_keeps_only_other_songs_that_play_in_full() {
        const RELATED: &str = r#"{"collection":[
            {"id":987,"title":"The seed","user":{"username":"A"},"permalink_url":"https://soundcloud.com/a/seed","policy":"ALLOW"},
            {"id":1,"title":"Full","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/full","policy":"ALLOW","streamable":true,"embeddable_by":"all","sharing":"public"},
            {"id":2,"title":"Ads","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/ads","policy":"MONETIZE"},
            {"id":3,"title":"Preview","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/preview","policy":"SNIP"},
            {"id":4,"title":"Blocked","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/blocked","policy":"BLOCK"},
            {"id":5,"title":"Not streamable","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/no-stream","streamable":false},
            {"id":6,"title":"Owner embeds only","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/no-embed","embeddable_by":"me"},
            {"id":7,"title":"Private","user":{"username":"B"},"permalink_url":"https://soundcloud.com/b/private","sharing":"private"}
        ]}"#;
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, RESOLVE_FIXTURE),
            Reply::Ok(200, None, RELATED),
        ]));
        let tracks = cloud
            .related("https://soundcloud.com/artist-name/resolved-song")
            .unwrap();
        let titles: Vec<&str> = tracks.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(titles, ["Full", "Ads"]);
        assert_eq!(
            cloud.http.seen()[3],
            format!("{API_BASE}/tracks/987/related?client_id={OLD_ID}&limit=50&offset=0")
        );
        assert_eq!(
            cloud
                .related("https://soundcloud.com/artist-name")
                .unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
    }

    #[test]
    fn resolve_maps_a_track_and_reports_playlists_profiles_and_missing_links() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, RESOLVE_FIXTURE),
        ]));
        let tracks = cloud
            .resolve("http://www.soundcloud.com/artist-name/resolved-song/?si=share")
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0],
            Track {
                id: "soundcloud:tracks:987".into(),
                title: "Resolved Song".into(),
                artist: "Artist Name".into(),
                album: None,
                duration_ms: Some(180000),
                permalink: "https://soundcloud.com/artist-name/resolved-song".into(),
                artwork_url: None,
                release_date: None,
                upload_date: None,
                isrc: None,
                uploader_verified: false,
            }
        );
        let seen = cloud.http.seen();
        assert_eq!(
            seen[2],
            format!(
                "{API_BASE}/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fartist-name%2Fresolved-song&client_id={OLD_ID}"
            )
        );
        // A playlist or user object from resolve is unsupported, not a track.
        cloud.http.replies.lock().unwrap().push_back(Reply::Ok(
            200,
            None,
            r#"{"kind":"playlist","id":5}"#,
        ));
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/artist-name/resolved-song")
                .unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        cloud.http.replies.lock().unwrap().push_back(Reply::Ok(
            200,
            None,
            r#"{"kind":"user","id":5}"#,
        ));
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/artist-name/resolved-song")
                .unwrap_err(),
            Failure::code(ErrorCode::Unsupported)
        );
        // A private or deleted track is 404.
        cloud
            .http
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Ok(404, None, ""));
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/artist-name/resolved-song")
                .unwrap_err(),
            Failure::code(ErrorCode::NotFound)
        );
        // A track that cannot be mapped (no uploader) is failed, never an empty success.
        cloud.http.replies.lock().unwrap().push_back(Reply::Ok(
            200,
            None,
            r#"{"kind":"track","id":9,"title":"T","permalink_url":"https://soundcloud.com/a/t"}"#,
        ));
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/artist-name/resolved-song")
                .unwrap_err(),
            Failure::code(ErrorCode::Failed)
        );
        // Malformed JSON is failed.
        cloud
            .http
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Ok(200, None, "not json"));
        assert_eq!(
            cloud
                .resolve("https://soundcloud.com/artist-name/resolved-song")
                .unwrap_err(),
            Failure::code(ErrorCode::Failed)
        );
        // An on.soundcloud.com share link is sent to resolve as is.
        cloud
            .http
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Ok(200, None, RESOLVE_FIXTURE));
        assert_eq!(
            cloud
                .resolve("https://on.soundcloud.com/AbC123")
                .unwrap()
                .len(),
            1
        );
        let seen = cloud.http.seen();
        assert_eq!(
            seen.last().unwrap(),
            &format!(
                "{API_BASE}/resolve?url=https%3A%2F%2Fon.soundcloud.com%2FAbC123&client_id={OLD_ID}"
            )
        );
    }

    #[test]
    fn client_id_extraction_and_script_listing_handle_the_usual_shapes() {
        assert_eq!(extract_client_id(APP_JS).as_deref(), Some(OLD_ID));
        assert_eq!(extract_client_id(FRESH_JS).as_deref(), Some(NEW_ID));
        assert_eq!(
            extract_client_id("x?client_id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&x=1").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            extract_client_id(r#"{"client_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#).as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(
            extract_client_id(
                "client_id:\"tooshort\" then client_id:\"cccccccccccccccccccccccccccccccc\""
            )
            .as_deref(),
            Some("cccccccccccccccccccccccccccccccc")
        );
        assert_eq!(
            extract_client_id(
                "client_id:\"tooshort\" client_id:\"dddddddddddddddddddddddddddddddd\""
            )
            .as_deref(),
            Some("dddddddddddddddddddddddddddddddd")
        );
        assert_eq!(extract_client_id("client_id:\"short\" no ids here"), None);
        let html = r#"<script src="https://a-v2.sndcdn.com/assets/app-1.js"></script><script src='https://a-v2.sndcdn.com/assets/2-abc.js'></script><script src="https://evil.test/assets/x.js"></script><script src="https://a-v2.sndcdn.com/assets/app-1.js"></script>"#;
        assert_eq!(
            script_urls(html),
            vec![
                "https://a-v2.sndcdn.com/assets/app-1.js".to_owned(),
                "https://a-v2.sndcdn.com/assets/2-abc.js".to_owned()
            ]
        );
    }

    #[test]
    fn fixture_files_are_the_recorded_shapes() {
        let search: Value = serde_json::from_str(SEARCH_FIXTURE).unwrap();
        assert_eq!(search["collection"].as_array().unwrap().len(), 11);
        let resolve: Value = serde_json::from_str(RESOLVE_FIXTURE).unwrap();
        assert_eq!(resolve["kind"], "track");
    }

    #[test]
    fn overlong_titles_bad_durations_and_non_sndcdn_artwork_are_cleaned_or_dropped() {
        let long_title = format!(
            r#"{{"collection":[{{"id":1,"title":"{}","user":{{"username":"A"}},"permalink_url":"https://soundcloud.com/a/t"}}]}}"#,
            "x".repeat(513)
        );
        assert!(parse_search(long_title.as_bytes()).unwrap().is_empty());
        let value: Value = serde_json::from_str(
            r#"{"id":2,"title":"Long\nMix","duration":90000000,"user":{"username":"A\nB"},"permalink_url":"https://soundcloud.com/a/t","artwork_url":"https://evil.test/x.jpg"}"#,
        )
        .unwrap();
        let track = map_track(&value).unwrap();
        assert_eq!(track.title, "Long Mix");
        assert_eq!(track.artist, "A B");
        assert_eq!(track.duration_ms, None, "over 24 hours is left out");
        assert_eq!(track.artwork_url, None, "only sndcdn artwork is passed on");
        let just_over = format!(
            r#"{{"id":3,"title":"T","duration":{},"user":{{"username":"A"}},"permalink_url":"https://soundcloud.com/a/t"}}"#,
            MAX_DURATION_MS + 1
        );
        let over: Value = serde_json::from_str(&just_over).unwrap();
        assert_eq!(
            map_track(&over).unwrap().duration_ms,
            None,
            "over 24 hours is left out"
        );
        let at_limit = format!(
            r#"{{"id":4,"title":"T","duration":{},"user":{{"username":"A"}},"permalink_url":"https://soundcloud.com/a/t"}}"#,
            MAX_DURATION_MS
        );
        let at_limit: Value = serde_json::from_str(&at_limit).unwrap();
        assert_eq!(map_track(&at_limit).unwrap().duration_ms, Some(86_400_000));
    }

    #[test]
    fn a_track_has_its_release_day_and_only_without_one_the_day_of_its_upload() {
        let days = |extra: &str| {
            let raw = format!(
                r#"{{"id":1,"title":"T","user":{{"username":"A"}},"permalink_url":"https://soundcloud.com/a/t"{extra}}}"#
            );
            let track = map_track(&serde_json::from_str(&raw).unwrap()).unwrap();
            (track.release_date, track.upload_date)
        };
        let day = |day: &str| Some(day.to_owned());
        let uploaded =
            r#","display_date":"2007-09-22T14:45:46Z","created_at":"2007-09-21T14:45:46Z""#;
        assert_eq!(
            days(&format!(
                r#","release_date":"2003-06-02T00:00:00Z"{uploaded}"#
            )),
            (day("2003-06-02"), None)
        );
        for none in [r#","release_date":null"#, r#","release_date":"""#, ""] {
            assert_eq!(
                days(&format!("{none}{uploaded}")),
                (None, day("2007-09-22")),
                "{none}"
            );
        }
        assert_eq!(
            days(r#","display_date":null,"created_at":"2012-05-23T01:02:03Z""#),
            (None, day("2012-05-23"))
        );
        for bad in [
            "0001-01-01T00:00:00Z",
            "2012/05/23 01:02",
            "2012",
            "soon",
            "ääääääää",
        ] {
            assert_eq!(
                days(&format!(r#","release_date":"{bad}","created_at":"{bad}""#)),
                (None, None),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_track_carries_the_isrc_of_its_label_data_in_its_one_form() {
        let isrc = |metadata: &str| {
            let raw = format!(
                r#"{{"id":1,"title":"T","user":{{"username":"A"}},"permalink_url":"https://soundcloud.com/a/t"{metadata}}}"#
            );
            map_track(&serde_json::from_str(&raw).unwrap())
                .unwrap()
                .isrc
        };
        assert_eq!(
            isrc(r#","publisher_metadata":{"isrc":"usrc1-76-07839","album_title":"X"}"#).as_deref(),
            Some("USRC17607839")
        );
        for none in [
            "",
            r#","publisher_metadata":null"#,
            r#","publisher_metadata":{"isrc":null}"#,
            r#","publisher_metadata":{"isrc":""}"#,
            r#","publisher_metadata":{"isrc":12}"#,
            r#","publisher_metadata":{"isrc":"n/a"}"#,
            r#","isrc":"USRC17607839""#,
        ] {
            assert_eq!(isrc(none), None, "{none}");
        }
    }

    #[test]
    fn a_track_says_when_its_uploader_is_verified() {
        for (user, verified) in [
            (r#","verified":true"#, true),
            (r#","verified":false"#, false),
            (r#","verified":null"#, false),
            (r#","verified":"true""#, false),
            (r#","badges":{"verified":true}"#, false),
            ("", false),
        ] {
            let raw = format!(
                r#"{{"id":1,"title":"T","user":{{"username":"A"{user}}},"permalink_url":"https://soundcloud.com/a/t"}}"#
            );
            let track = map_track(&serde_json::from_str(&raw).unwrap()).unwrap();
            assert_eq!(track.uploader_verified, verified, "{user}");
        }
    }

    #[test]
    fn track_artwork_falls_back_to_uploader_avatar_and_drops_default_or_unsafe_avatars() {
        // Real track artwork wins over the uploader's avatar.
        let both: Value = serde_json::from_str(
            r#"{"id":1,"title":"T","artwork_url":"https://i1.sndcdn.com/artworks-1-large.jpg","user":{"username":"A","avatar_url":"https://i1.sndcdn.com/avatars-1-large.jpg"},"permalink_url":"https://soundcloud.com/a/t"}"#,
        )
        .unwrap();
        assert_eq!(
            map_track(&both).unwrap().artwork_url.as_deref(),
            Some("https://i1.sndcdn.com/artworks-1-large.jpg")
        );

        // Missing or refused track artwork falls back to a valid sndcdn uploader avatar.
        let missing_art: Value = serde_json::from_str(
            r#"{"id":2,"title":"T","artwork_url":null,"user":{"username":"kono","avatar_url":"https://i1.sndcdn.com/avatars-BZVFTBYglZN2j41F-xXIADg-large.jpg"},"permalink_url":"https://soundcloud.com/kono/screaming"}"#,
        )
        .unwrap();
        assert_eq!(
            map_track(&missing_art).unwrap().artwork_url.as_deref(),
            Some("https://i1.sndcdn.com/avatars-BZVFTBYglZN2j41F-xXIADg-large.jpg")
        );

        let refused_art: Value = serde_json::from_str(
            r#"{"id":3,"title":"T","artwork_url":"https://evil.test/art.jpg","user":{"username":"kono","avatar_url":"https://i1.sndcdn.com/avatars-abc-large.jpg"},"permalink_url":"https://soundcloud.com/kono/t"}"#,
        )
        .unwrap();
        assert_eq!(
            map_track(&refused_art).unwrap().artwork_url.as_deref(),
            Some("https://i1.sndcdn.com/avatars-abc-large.jpg")
        );

        // SoundCloud's default avatar pictures are dropped so Banana keeps its placeholder.
        for default_url in [
            "https://a1.sndcdn.com/images/default_avatar_large.png",
            "https://i1.sndcdn.com/images/DEFAULT_AVATAR_t500x500.png",
        ] {
            let value = serde_json::json!({
                "id": 4,
                "title": "T",
                "artwork_url": null,
                "user": {"username": "A", "avatar_url": default_url},
                "permalink_url": "https://soundcloud.com/a/t"
            });
            assert_eq!(
                map_track(&value).unwrap().artwork_url,
                None,
                "{default_url}"
            );
        }

        // Non-sndcdn uploader avatars are dropped.
        let bad_host: Value = serde_json::from_str(
            r#"{"id":5,"title":"T","user":{"username":"A","avatar_url":"https://evil.test/avatar.jpg"},"permalink_url":"https://soundcloud.com/a/t"}"#,
        )
        .unwrap();
        assert_eq!(map_track(&bad_host).unwrap().artwork_url, None);
    }

    #[test]
    fn user_and_set_permalinks_canonicalize_and_reject_invalid_paths() {
        assert_eq!(
            canonical_user_permalink("https://www.soundcloud.com/Uploader_1/?si=abc"),
            Some("https://soundcloud.com/Uploader_1".into())
        );
        assert_eq!(
            canonical_user_permalink("https://soundcloud.com/discover"),
            None
        );
        assert_eq!(
            canonical_user_permalink("https://soundcloud.com/uploader/track"),
            None
        );
        assert_eq!(
            canonical_set_permalink("https://m.soundcloud.com/uploader/sets/night-ep/"),
            Some("https://soundcloud.com/uploader/sets/night-ep".into())
        );
        assert_eq!(
            canonical_set_permalink("https://soundcloud.com/uploader/night-ep"),
            None
        );
        assert_eq!(
            canonical_set_permalink("https://soundcloud.com/discover/sets/top"),
            None
        );
    }

    #[test]
    fn artist_fetches_profile_tracks_and_collections() {
        let user_json = r#"{
            "kind":"user","id":42,"username":"Uploader","permalink_url":"https://soundcloud.com/uploader",
            "avatar_url":"https://i1.sndcdn.com/avatars-42-large.jpg","description":"Synth producer",
            "city":"Warsaw","country_code":"PL","followers_count":1200,"track_count":3,"playlist_count":1,"verified":false,
            "visuals":{"urn":"soundcloud:users:42","enabled":true,"visuals":[{"urn":"soundcloud:visuals:7","entry_time":0,
                "visual_url":"https://i1.sndcdn.com/visuals-000000000042-AbCdEf-original.jpg"}],"tracking":null}
        }"#;
        let top_tracks_json = r#"{"collection":[
            {"id":101,"title":"Top One","duration":180000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/top-one"}
        ]}"#;
        let tracks_json = r#"{"collection":[
            {"id":101,"title":"Top One","duration":180000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/top-one"},
            {"id":102,"title":"Track Two","duration":190000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/track-two"}
        ]}"#;
        let playlists_json = r#"{"collection":[
            {"id":501,"title":"Night Album","is_album":true,"set_type":"album","track_count":6,"release_date":"2024-05-01T00:00:00Z",
             "permalink_url":"https://soundcloud.com/uploader/sets/night-album","artwork_url":"https://i1.sndcdn.com/artworks-501-large.jpg",
             "user":{"username":"Uploader"}},
            {"id":502,"title":"Chill Mix","is_album":false,"set_type":"","track_count":3,"created_at":"2023-02-01T00:00:00Z",
             "permalink_url":"https://soundcloud.com/uploader/sets/chill-mix","user":{"username":"Uploader"}}
        ]}"#;
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, user_json),
            Reply::Ok(200, None, top_tracks_json),
            Reply::Ok(200, None, tracks_json),
        ])
        .with_playlists(vec![Reply::Ok(200, None, playlists_json)]);
        let mut cloud = SoundCloud::new(http);
        let (artist, tracks, collections) =
            cloud.artist("https://soundcloud.com/uploader").unwrap();
        assert_eq!(artist.id, "soundcloud:users:42");
        assert_eq!(artist.name, "Uploader");
        assert_eq!(artist.location.as_deref(), Some("Warsaw, PL"));
        assert_eq!(artist.followers_count, Some(1200));
        assert_eq!(
            artist.banner_url.as_deref(),
            Some("https://i1.sndcdn.com/visuals-000000000042-AbCdEf-original.jpg")
        );
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["Top One", "Track Two"]);
        assert_eq!(collections.len(), 2);
        assert_eq!(collections[0].kind, CollectionKind::Album);
        assert_eq!(collections[0].release_year.as_deref(), Some("2024"));
        assert_eq!(collections[1].kind, CollectionKind::Playlist);
        assert_eq!(
            collections[1].release_year, None,
            "ordinary playlists do not report created_at as releaseYear"
        );
    }

    #[test]
    fn a_profile_without_a_usable_banner_has_none() {
        const LINK: &str = "https://i1.sndcdn.com/visuals-1-original.jpg";
        let banner = |visuals: Value| profile_banner(&serde_json::json!({ "visuals": visuals }));
        let one =
            |link: &str| serde_json::json!({"enabled": true, "visuals": [{"visual_url": link}]});
        assert_eq!(banner(one(LINK)).as_deref(), Some(LINK));
        assert_eq!(profile_banner(&serde_json::json!({})), None);
        for none in [
            Value::Null,
            serde_json::json!({"enabled": false, "visuals": [{"visual_url": LINK}]}),
            serde_json::json!({"enabled": true, "visuals": []}),
            serde_json::json!({"enabled": true, "visuals": [{"visual_url": null}]}),
            serde_json::json!([LINK]),
            one("https://evil.test/visuals-1-original.jpg"),
            one("http://i1.sndcdn.com/visuals-1-original.jpg"),
        ] {
            assert_eq!(banner(none.clone()), None, "{none}");
        }
    }

    #[test]
    fn artist_follows_next_href_past_empty_first_page_and_rejects_unsafe_hrefs() {
        let user_json = r#"{
            "kind":"user","id":99,"username":"BigArtist","permalink_url":"https://soundcloud.com/bigartist"
        }"#;
        let top_empty =
            r#"{"collection":[],"next_href":"https://evil.test/users/99/toptracks?offset=50"}"#;
        let tracks_page1 = r#"{"collection":[],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset=50&limit=50&client_id=stale"}"#;
        let tracks_page2 = r#"{"collection":[
            {"id":201,"title":"Page Two Track","duration":150000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/page-two-track"}
        ]}"#;
        let playlists_page1 = r#"{"collection":[],"next_href":"https://api-v2.soundcloud.com/users/99/playlists?offset=50&limit=50"}"#;
        let playlists_page2 = r#"{"collection":[
            {"id":601,"title":"Page Two Album","is_album":true,"set_type":"album","display_date":"2022-09-01T00:00:00Z",
             "permalink_url":"https://soundcloud.com/bigartist/sets/page-two-album","user":{"username":"BigArtist"}}
        ]}"#;
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, user_json),
            Reply::Ok(200, None, top_empty),
            Reply::Ok(200, None, tracks_page1),
            Reply::Ok(200, None, tracks_page2),
        ])
        .with_playlists(vec![
            Reply::Ok(200, None, playlists_page1),
            Reply::Ok(200, None, playlists_page2),
        ]);
        let mut cloud = SoundCloud::new(http);
        let (artist, tracks, collections) = cloud.artist("soundcloud:users:99").unwrap();
        assert_eq!(artist.name, "BigArtist");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Page Two Track");
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].title, "Page Two Album");
        assert_eq!(collections[0].release_year.as_deref(), Some("2022"));
        let seen = cloud.http.seen();
        assert!(
            !seen.iter().any(|u| u.contains("evil.test")),
            "unsafe next_href must never be requested"
        );
        assert!(
            seen.iter().any(|u| u.contains(
                "/users/99/tracks?offset=50&limit=50&client_id=0123456789abcdef0123456789abcdef"
            )),
            "next_href must replace stale client_id with current id, saw: {seen:?}"
        );
    }

    const USER_99: &str = r#"{"kind":"user","id":99,"username":"BigArtist","permalink_url":"https://soundcloud.com/bigartist"}"#;
    /// SoundCloud pages an artist's tracks sparsely: some pages hold two tracks, some none (a profile of 76 tracks took 12).
    const TRACKS_SHORT_PAGE: &str = r#"{"collection":[
        {"id":301,"title":"Newest","duration":150000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/newest"},
        {"id":302,"title":"Not Public","duration":1000,"user":{"username":"BigArtist"}},
        {"id":303,"title":"Older","duration":160000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/older"}
    ],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset=2023-01-05T10%3A00%3A00.000Z&limit=20&linked_partitioning=1&client_id=stale"}"#;
    const TRACKS_EMPTY_PAGE: &str = r#"{"collection":[],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset=2022-06-01T00%3A00%3A00.000Z&limit=20&linked_partitioning=1"}"#;
    const TRACKS_LAST_PAGE: &str = r#"{"collection":[
        {"id":304,"title":"Oldest","duration":170000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/oldest"}
    ],"next_href":null}"#;

    /// An empty page of SoundCloud's whose `next_href` starts the one after at `offset`.
    fn empty_page(offset: &str) -> &'static str {
        Box::leak(
            format!(
                r#"{{"collection":[],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset={offset}&limit=20&linked_partitioning=1"}}"#
            )
            .into_boxed_str(),
        )
    }

    /// A page of SoundCloud's with `count` public tracks and a `next_href` that says where the one after starts.
    fn full_tracks_page(count: usize, offset: &str) -> &'static str {
        let items: Vec<String> = (0..count)
            .map(|n| {
                format!(
                    r#"{{"id":{id},"title":"Track {offset} {n}","duration":100000,"user":{{"username":"BigArtist"}},"permalink_url":"https://soundcloud.com/bigartist/track-{offset}-{n}"}}"#,
                    id = 1000 + n
                )
            })
            .collect();
        Box::leak(
            format!(
                r#"{{"collection":[{}],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset={offset}&limit=20&linked_partitioning=1"}}"#,
                items.join(",")
            )
            .into_boxed_str(),
        )
    }

    #[test]
    fn artist_tracks_fill_a_page_from_short_and_empty_pages_of_soundcloud_and_end_with_the_last() {
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, USER_99),
            Reply::Ok(200, None, TRACKS_SHORT_PAGE),
            Reply::Ok(200, None, TRACKS_EMPTY_PAGE),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]);
        let mut cloud = SoundCloud::new(http);
        let ArtistTracksPage {
            tracks,
            next,
            incomplete,
        } = cloud
            .artist_tracks("https://soundcloud.com/bigartist", None)
            .unwrap();
        // A track with no public page is left out, and the order SoundCloud gave (newest first) is kept.
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Newest", "Older", "Oldest"]);
        assert_eq!(next, None, "no next_href is the end of the list");
        assert!(!incomplete);

        let seen = cloud.http.seen();
        assert_eq!(seen.len(), 6, "{seen:?}");
        assert!(
            seen[2].contains("/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fbigartist&client_id=")
        );
        assert!(
            seen[3].ends_with(&format!(
                "/users/99/tracks?limit=20&linked_partitioning=1&client_id={OLD_ID}"
            )),
            "{seen:?}"
        );
        // Each later request is SoundCloud's own next_href, with the current client id in place of a stale one.
        assert!(
            seen[4].ends_with(&format!(
                "/users/99/tracks?offset=2023-01-05T10%3A00%3A00.000Z&limit=20&linked_partitioning=1&client_id={OLD_ID}"
            )),
            "{seen:?}"
        );
        assert!(
            seen[5].contains("offset=2022-06-01T00%3A00%3A00.000Z"),
            "{seen:?}"
        );
    }

    #[test]
    fn artist_tracks_stop_at_a_full_page_and_the_cursor_carries_on_without_a_second_lookup() {
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, USER_99),
            Reply::Ok(200, None, full_tracks_page(20, "a")),
            Reply::Ok(200, None, full_tracks_page(20, "b")),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]);
        let mut cloud = SoundCloud::new(http);
        let ArtistTracksPage {
            tracks,
            next,
            incomplete,
        } = cloud
            .artist_tracks("https://soundcloud.com/bigartist", None)
            .unwrap();
        // Two requests of 20 are 40, which is more than a page and fewer than a frame holds.
        assert_eq!(tracks.len(), 40);
        assert!(tracks.len() <= crate::protocol::MAX_TRACKS);
        let cursor = next.expect("another page follows");
        assert_eq!(
            cursor,
            "99~bigartist~offset=b&limit=20&linked_partitioning=1"
        );
        assert!(!incomplete);
        assert_eq!(
            cloud.http.seen().len(),
            5,
            "the page stopped once it was full"
        );

        let ArtistTracksPage {
            tracks,
            next,
            incomplete,
        } = cloud
            .artist_tracks("https://soundcloud.com/bigartist", Some(&cursor))
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Oldest");
        assert_eq!(next, None);
        assert!(!incomplete);
        let seen = cloud.http.seen();
        assert_eq!(
            seen.len(),
            6,
            "the cursor's page costs one request and no lookup: {seen:?}"
        );
        assert!(
            seen[5].ends_with(&format!(
                "/users/99/tracks?offset=b&limit=20&linked_partitioning=1&client_id={OLD_ID}"
            )),
            "{seen:?}"
        );
    }

    #[test]
    fn artist_tracks_that_take_too_many_requests_give_a_cursor_so_the_next_page_carries_on() {
        let mut replies = vec![Reply::Ok(200, None, HOME), Reply::Ok(200, None, APP_JS)];
        replies.extend(
            (1..=MAX_TRACKS_REQUESTS).map(|n| Reply::Ok(200, None, empty_page(&format!("p{n}")))),
        );
        let mut cloud = SoundCloud::new(FakeHttp::new(replies));
        let ArtistTracksPage {
            tracks,
            next,
            incomplete,
        } = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert!(tracks.is_empty());
        assert_eq!(
            next.as_deref(),
            Some("99~~offset=p10&limit=20&linked_partitioning=1"),
            "an empty page with more after it is not the end"
        );
        assert!(!incomplete);
        let seen = cloud.http.seen();
        assert!(!seen.iter().any(|url| url.contains("/resolve")), "{seen:?}");
        assert_eq!(seen.len(), 2 + MAX_TRACKS_REQUESTS, "{seen:?}");
    }

    #[test]
    fn artist_tracks_keep_what_was_fetched_when_a_later_request_fails() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, TRACKS_SHORT_PAGE),
            Reply::Network,
        ]));
        let ArtistTracksPage {
            tracks,
            next,
            incomplete,
        } = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            next.as_deref(),
            Some("99~~offset=2023-01-05T10%3A00%3A00.000Z&limit=20&linked_partitioning=1"),
            "the next page starts again from the request that failed"
        );
        assert!(!incomplete);
    }

    #[test]
    fn artist_tracks_cursors_that_this_add_on_did_not_make_are_refused_before_any_request() {
        for cursor in [
            "",
            "offset=1",
            "99~offset=1",
            "abc~bigartist~offset=1",
            "~bigartist~offset=1",
            "99~bigartist~",
            "99~big artist~offset=1",
            "99999999999999999999999~bigartist~offset=1",
            "-1~bigartist~offset=1",
        ] {
            let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
            let failure = cloud
                .artist_tracks("https://soundcloud.com/bigartist", Some(cursor))
                .unwrap_err();
            assert_eq!(failure.code, ErrorCode::Unsupported, "{cursor:?}");
            assert!(
                cloud.http.seen().is_empty(),
                "{cursor:?} reached the network"
            );
        }
        // However it is written, a cursor only ever asks for this user's tracks on SoundCloud's API: the host, the path
        // and any client id are the add-on's own.
        for (cursor, expected) in [
            (
                "99~~offset=5&client_id=stolen",
                format!("/users/99/tracks?offset=5&client_id={OLD_ID}"),
            ),
            (
                "99~~@evil.test/x?offset=5",
                format!("/users/99/tracks?%40evil.test%2Fx%3Foffset=5&client_id={OLD_ID}"),
            ),
        ] {
            let http = FakeHttp::new(vec![
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, APP_JS),
                Reply::Ok(200, None, r#"{"collection":[]}"#),
            ]);
            let mut cloud = SoundCloud::new(http);
            let parsed = cloud.artist_tracks("soundcloud:users:99", Some(cursor));
            assert!(parsed.is_ok(), "{cursor:?}");
            let seen = cloud.http.seen();
            let asked = seen.last().unwrap();
            assert!(asked.starts_with(API_BASE), "{asked}");
            assert!(asked.ends_with(&expected), "{asked} should end {expected}");
            assert!(
                !asked.contains("stolen") && !asked.contains("evil.test/"),
                "{asked}"
            );
        }
    }

    #[test]
    fn a_cursor_only_carries_on_the_artist_it_was_made_for() {
        // Made for the permalink bigartist, whatever id it holds.
        let cursor = "99~bigartist~offset=5&limit=20&linked_partitioning=1";
        for target in [
            "https://soundcloud.com/another",
            "https://soundcloud.com/bigartist2",
            "soundcloud:users:98",
        ] {
            let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
            let failure = cloud.artist_tracks(target, Some(cursor)).unwrap_err();
            assert_eq!(failure.code, ErrorCode::Unsupported, "{target}");
            assert!(cloud.http.seen().is_empty(), "{target} reached the network");
        }
        // The same artist by id carries on without a lookup, when the id is the cursor's.
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]);
        let mut cloud = SoundCloud::new(http);
        assert!(
            cloud
                .artist_tracks("soundcloud:users:99", Some(cursor))
                .is_ok()
        );
        assert!(!cloud.http.seen().iter().any(|url| url.contains("/resolve")));
        // By link, the id in the cursor is believed only when SoundCloud gives the same id for that link. A cursor that says
        // 99 for a link SoundCloud says is 77 asks for nothing.
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(
                200,
                None,
                r#"{"kind":"user","id":77,"username":"BigArtist","permalink_url":"https://soundcloud.com/bigartist"}"#,
            ),
        ]);
        let mut cloud = SoundCloud::new(http);
        let failure = cloud
            .artist_tracks("https://soundcloud.com/BigArtist", Some(cursor))
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Unsupported);
        let seen = cloud.http.seen();
        assert!(seen.iter().any(|url| url.contains("/resolve")), "{seen:?}");
        assert!(
            !seen.iter().any(|url| url.contains("/users/99/tracks")),
            "the cursor's id was not used: {seen:?}"
        );
        // When it is the same id, the page carries on, and the link is looked up once for the whole list.
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, USER_99),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]);
        let mut cloud = SoundCloud::new(http);
        assert!(
            cloud
                .artist_tracks("https://soundcloud.com/BigArtist", Some(cursor))
                .is_ok()
        );
        assert!(
            cloud
                .artist_tracks("https://soundcloud.com/bigartist", Some(cursor))
                .is_ok()
        );
        let resolves = cloud
            .http
            .seen()
            .iter()
            .filter(|url| url.contains("/resolve"))
            .count();
        assert_eq!(resolves, 1, "the id SoundCloud gave is remembered");
        // A cursor made for an id is for that id's links too: it names no owner, so a link cannot take it over.
        let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
        let failure = cloud
            .artist_tracks("https://soundcloud.com/bigartist", Some("99~~offset=5"))
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Unsupported);
    }

    #[test]
    fn a_pointer_that_leads_back_or_cannot_be_followed_cuts_the_list_short_and_says_so() {
        // A next_href that repeats the request just made would fetch the same page for ever.
        let repeat = r#"{"collection":[
            {"id":301,"title":"Newest","duration":150000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/newest"}
        ],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?limit=20&linked_partitioning=1"}"#;
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, repeat),
        ]));
        let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.next, None);
        assert!(
            page.incomplete,
            "the list goes on, so the end is not claimed"
        );
        assert_eq!(
            cloud.http.seen().len(),
            3,
            "the repeated pointer was not followed"
        );

        // A pointer to another host or another path is not the end either.
        for body in [
            r#"{"collection":[],"next_href":"https://evil.test/users/99/tracks?offset=5"}"#,
            r#"{"collection":[],"next_href":"https://api-v2.soundcloud.com/users/1/tracks?offset=5"}"#,
        ] {
            let mut cloud = SoundCloud::new(FakeHttp::new(vec![
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, APP_JS),
                Reply::Ok(200, None, body),
            ]));
            let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
            assert_eq!(page.next, None);
            assert!(page.incomplete, "{body}");
        }

        // A full page whose next pointer is too long to hand back as a cursor is cut short, not ended.
        let long = "x".repeat(crate::protocol::MAX_CURSOR_BYTES);
        let items: Vec<String> = (0..TRACKS_PAGE)
            .map(|n| {
                format!(
                    r#"{{"id":{id},"title":"Track {n}","duration":100000,"user":{{"username":"BigArtist"}},"permalink_url":"https://soundcloud.com/bigartist/track-{n}"}}"#,
                    id = 1000 + n
                )
            })
            .collect();
        let body: &'static str = Box::leak(
            format!(
                r#"{{"collection":[{}],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset={long}"}}"#,
                items.join(",")
            )
            .into_boxed_str(),
        );
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, body),
        ]));
        let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert_eq!(page.tracks.len(), TRACKS_PAGE);
        assert_eq!(page.next, None);
        assert!(page.incomplete);
    }

    #[test]
    fn a_pointer_that_leads_back_to_an_earlier_page_is_caught_across_pages_and_a_retry_is_not_a_loop()
     {
        let page_of = |count: usize, from: usize, next: &str| -> &'static str {
            let items: Vec<String> = (0..count)
                .map(|n| {
                    format!(
                        r#"{{"id":{id},"title":"Track {n}","duration":100000,"user":{{"username":"BigArtist"}},"permalink_url":"https://soundcloud.com/bigartist/track-{id}"}}"#,
                        id = from + n
                    )
                })
                .collect();
            Box::leak(
                format!(
                    r#"{{"collection":[{}],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?{next}"}}"#,
                    items.join(",")
                )
                .into_boxed_str(),
            )
        };
        let first = "limit=20&linked_partitioning=1";
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(
                200,
                None,
                page_of(TRACKS_PAGE, 1000, "offset=a&limit=20&linked_partitioning=1"),
            ),
            // The second page's pointer goes back to the very first request.
            Reply::Ok(200, None, page_of(1, 2000, first)),
            // The same page asked for again, with a pointer that goes on.
            Reply::Ok(
                200,
                None,
                page_of(1, 2000, "offset=c&limit=20&linked_partitioning=1"),
            ),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]));
        let one = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert_eq!(one.tracks.len(), TRACKS_PAGE);
        let cursor = one.next.clone().expect("a full page names the next");
        assert_eq!(cursor, "99~~offset=a&limit=20&linked_partitioning=1");

        let two = cloud
            .artist_tracks("soundcloud:users:99", Some(&cursor))
            .unwrap();
        assert_eq!(two.tracks.len(), 1);
        assert_eq!(two.next, None, "a loop over two pages is not followed");
        assert!(two.incomplete, "and the end is not claimed");

        // Asking for the page again (a retry) is not mistaken for the loop: what came after it is forgotten.
        let retry = cloud
            .artist_tracks("soundcloud:users:99", Some(&cursor))
            .unwrap();
        assert!(!retry.incomplete);
        assert_eq!(retry.next, None);
        assert_eq!(retry.tracks.len(), 2, "it went on to the last page");
    }

    #[test]
    fn a_pointer_to_an_earlier_page_is_caught_whatever_order_its_parameters_are_in() {
        // The same request again, with the same parameters written in another order, is still the same page.
        let reordered = r#"{"collection":[
            {"id":301,"title":"Newest","duration":150000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/newest"}
        ],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?linked_partitioning=1&limit=20"}"#;
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, reordered),
        ]));
        let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.next, None);
        assert!(
            page.incomplete,
            "the list goes on, so the end is not claimed"
        );
        assert_eq!(
            cloud.http.seen().len(),
            3,
            "the same page was not fetched again"
        );

        // A pointer that differs in a value is another page, and goes out as SoundCloud wrote it.
        let other = r#"{"collection":[
            {"id":301,"title":"Newest","duration":150000,"user":{"username":"BigArtist"},"permalink_url":"https://soundcloud.com/bigartist/newest"}
        ],"next_href":"https://api-v2.soundcloud.com/users/99/tracks?offset=5&linked_partitioning=1&limit=20"}"#;
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, other),
            Reply::Ok(200, None, TRACKS_LAST_PAGE),
        ]));
        let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
        assert!(!page.incomplete);
        assert!(
            cloud.http.seen()[3].contains("offset=5&linked_partitioning=1&limit=20&client_id="),
            "{:?}",
            cloud.http.seen()
        );
    }

    #[test]
    fn a_next_pointer_that_is_empty_or_not_text_is_not_the_end_but_a_missing_or_null_one_is() {
        for (pointer, incomplete) in [
            (r#""next_href":null"#, false),
            (r#""other":1"#, false),
            (r#""next_href":"""#, true),
            (r#""next_href":"   ""#, true),
            (r#""next_href":5"#, true),
            (r#""next_href":false"#, true),
            (r#""next_href":{}"#, true),
            (
                r#""next_href":["https://api-v2.soundcloud.com/users/99/tracks?offset=5"]"#,
                true,
            ),
        ] {
            let body: &'static str = Box::leak(
                format!(
                    r#"{{"collection":[{{"id":301,"title":"Newest","duration":150000,"user":{{"username":"BigArtist"}},"permalink_url":"https://soundcloud.com/bigartist/newest"}}],{pointer}}}"#
                )
                .into_boxed_str(),
            );
            let mut cloud = SoundCloud::new(FakeHttp::new(vec![
                Reply::Ok(200, None, HOME),
                Reply::Ok(200, None, APP_JS),
                Reply::Ok(200, None, body),
            ]));
            let page = cloud.artist_tracks("soundcloud:users:99", None).unwrap();
            assert_eq!(page.tracks.len(), 1, "{pointer}");
            assert_eq!(page.next, None, "{pointer}");
            assert_eq!(page.incomplete, incomplete, "{pointer}");
        }
    }

    #[test]
    fn artist_tracks_that_cannot_be_fetched_fail_the_page() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Network,
        ]));
        let failure = cloud
            .artist_tracks("soundcloud:users:99", None)
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Offline);
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, "not json"),
        ]));
        let failure = cloud
            .artist_tracks("soundcloud:users:99", None)
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Failed);
        for target in ["", "https://soundcloud.com/discover", "https://evil.test/x"] {
            let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
            assert_eq!(
                cloud.artist_tracks(target, None).unwrap_err().code,
                ErrorCode::Unsupported
            );
        }
    }

    #[test]
    fn artist_and_collection_keep_loaded_data_when_followup_requests_fail() {
        let user_json = r#"{
            "kind":"user","id":55,"username":"Partial","permalink_url":"https://soundcloud.com/partial"
        }"#;
        let top_tracks_json = r#"{"collection":[
            {"id":301,"title":"Loaded Track","duration":120000,"user":{"username":"Partial"},"permalink_url":"https://soundcloud.com/partial/loaded"}
        ]}"#;
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, user_json),
            Reply::Ok(200, None, top_tracks_json),
            Reply::Ok(404, None, ""),
        ])
        .with_playlists(vec![Reply::Ok(429, Some("10"), "")]);
        let mut cloud = SoundCloud::new(http);
        let (artist, tracks, collections) = cloud.artist("https://soundcloud.com/partial").unwrap();
        assert_eq!(artist.name, "Partial");
        assert_eq!(tracks.len(), 1);
        assert!(collections.is_empty());

        let playlist_json = r#"{
            "kind":"playlist","id":702,"title":"Partial Album","is_album":true,"set_type":"album",
            "permalink_url":"https://soundcloud.com/partial/sets/partial-album",
            "user":{"username":"Partial","permalink_url":"https://soundcloud.com/partial"},
            "tracks":[
                {"id":301,"title":"Loaded Track","duration":120000,"user":{"username":"Partial"},"permalink_url":"https://soundcloud.com/partial/loaded"},
                {"id":302}
            ]
        }"#;
        let http2 = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, playlist_json),
            Reply::Network,
        ]);
        let mut cloud2 = SoundCloud::new(http2);
        let (col, col_tracks) = cloud2
            .collection("https://soundcloud.com/partial/sets/partial-album")
            .unwrap();
        assert_eq!(col.title, "Partial Album");
        assert_eq!(col_tracks.len(), 1);
        assert_eq!(col_tracks[0].title, "Loaded Track");
    }

    #[test]
    fn collection_hydrates_stub_tracks_in_original_order() {
        let playlist_json = r#"{
            "kind":"playlist","id":701,"title":"Midnight EP","is_album":true,"set_type":"ep",
            "track_count":3,"display_date":"2025-01-10T00:00:00Z",
            "permalink_url":"https://soundcloud.com/uploader/sets/midnight-ep",
            "artwork_url":"https://i1.sndcdn.com/artworks-701-large.jpg",
            "user":{"username":"Uploader","permalink_url":"https://soundcloud.com/uploader"},
            "tracks":[
                {"id":101,"title":"Intro","duration":60000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/intro"},
                {"id":102},
                {"id":103}
            ]
        }"#;
        // SoundCloud /tracks?ids= may return tracks in a different order than requested.
        let hydrated_json = r#"[
            {"id":103,"title":"Outro","duration":90000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/outro"},
            {"id":102,"title":"Main","duration":200000,"user":{"username":"Uploader"},"permalink_url":"https://soundcloud.com/uploader/main"}
        ]"#;
        let http = FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, playlist_json),
            Reply::Ok(200, None, hydrated_json),
        ]);
        let mut cloud = SoundCloud::new(http);
        let (collection, tracks) = cloud
            .collection("https://soundcloud.com/uploader/sets/midnight-ep")
            .unwrap();
        assert_eq!(collection.id, "soundcloud:playlists:701");
        assert_eq!(collection.kind, CollectionKind::Ep);
        assert_eq!(
            collection.artist_permalink.as_deref(),
            Some("https://soundcloud.com/uploader")
        );
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["Intro", "Main", "Outro"]);
        let seen = cloud.http.seen();
        assert!(
            seen.iter()
                .any(|u| u.contains("/tracks?ids=102,103&client_id=")),
            "expected stub hydration request, saw: {seen:?}"
        );
    }

    const LONG_MIX: &str = "https://soundcloud.com/uploader/sets/long-mix";

    /// A playlist of `total` songs the way SoundCloud sends a long one: the first three whole, the rest an id alone.
    fn long_playlist(total: u64) -> &'static str {
        let entries: Vec<String> = (1..=total)
            .map(|n| {
                if n <= 3 {
                    format!(
                        r#"{{"id":{n},"title":"Song {n}","duration":100000,"user":{{"username":"Uploader"}},"permalink_url":"https://soundcloud.com/uploader/song-{n}"}}"#
                    )
                } else {
                    format!(r#"{{"id":{n}}}"#)
                }
            })
            .collect();
        Box::leak(
            format!(
                r#"{{"kind":"playlist","id":800,"title":"Long Mix","permalink_url":"{LONG_MIX}","user":{{"username":"Uploader","permalink_url":"https://soundcloud.com/uploader"}},"tracks":[{}]}}"#,
                entries.join(",")
            )
            .into_boxed_str(),
        )
    }

    /// What `/tracks?ids=` answers for songs `from` to `to`, in the order SoundCloud tends to use: not the one asked for.
    fn songs(from: u64, to: u64) -> &'static str {
        let items: Vec<String> = (from..=to)
            .rev()
            .map(|n| {
                format!(
                    r#"{{"id":{n},"title":"Song {n}","duration":100000,"user":{{"username":"Uploader"}},"permalink_url":"https://soundcloud.com/uploader/song-{n}"}}"#
                )
            })
            .collect();
        Box::leak(format!("[{}]", items.join(",")).into_boxed_str())
    }

    fn ids(from: u64, to: u64) -> String {
        (from..=to)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn a_release_is_listed_a_page_at_a_time_in_its_own_order() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(74)),
            Reply::Ok(200, None, songs(4, 50)),
            Reply::Ok(200, None, long_playlist(74)),
            Reply::Ok(200, None, songs(51, 74)),
        ]));
        let one = cloud.artist_tracks(LONG_MIX, None).unwrap();
        let titles: Vec<String> = one.tracks.iter().map(|t| t.title.clone()).collect();
        assert_eq!(
            titles,
            (1..=50).map(|n| format!("Song {n}")).collect::<Vec<_>>(),
            "the release's own order, not the one SoundCloud answered in"
        );
        assert_eq!(one.next.as_deref(), Some("set~50"));
        assert!(!one.incomplete);

        let two = cloud.artist_tracks(LONG_MIX, one.next.as_deref()).unwrap();
        let titles: Vec<String> = two.tracks.iter().map(|t| t.title.clone()).collect();
        assert_eq!(
            titles,
            (51..=74).map(|n| format!("Song {n}")).collect::<Vec<_>>()
        );
        assert_eq!(two.next, None, "the last page names no next one");
        assert!(!two.incomplete);

        let seen = cloud.http.seen();
        assert!(
            seen[3].contains(&format!("/tracks?ids={}&client_id=", ids(4, 50))),
            "{seen:?}"
        );
        assert!(
            seen[5].contains(&format!("/tracks?ids={}&client_id=", ids(51, 74))),
            "only the songs of the page are read: {seen:?}"
        );
        assert!(
            seen[2].contains("/resolve?url="),
            "the release is read from its link each time"
        );
        assert!(seen[4].contains("/resolve?url="));
    }

    #[test]
    fn a_short_release_is_one_page_and_a_release_given_by_id_is_read_by_id() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(3)),
        ]));
        let page = cloud
            .artist_tracks("soundcloud:playlists:800", None)
            .unwrap();
        assert_eq!(page.tracks.len(), 3);
        assert_eq!(page.next, None);
        assert!(!page.incomplete);
        let seen = cloud.http.seen();
        assert!(seen[2].contains("/playlists/800?client_id="), "{seen:?}");
        assert_eq!(
            seen.len(),
            3,
            "whole songs need no request for their details"
        );
    }

    /// A playlist entry of a whole song, or of a held back one when `policy` is `SNIP` or `BLOCK`.
    fn entry(n: u64, policy: &str) -> String {
        format!(
            r#"{{"id":{n},"title":"Song {n}","policy":"{policy}","user":{{"username":"U"}},"permalink_url":"https://soundcloud.com/uploader/song-{n}"}}"#
        )
    }

    fn set_of(count: u64, entries: &[String]) -> Value {
        serde_json::from_str(&format!(
            r#"{{"kind":"playlist","id":800,"title":"Mix","track_count":{count},"permalink_url":"{LONG_MIX}","user":{{"username":"Uploader"}},"tracks":[{}]}}"#,
            entries.join(",")
        ))
        .unwrap()
    }

    #[test]
    fn a_list_holds_no_preview_or_blocked_song_and_a_track_that_says_nothing_stays() {
        let body = format!(
            r#"{{"collection":[{},{},{},{{"id":4,"title":"Unsaid","user":{{"username":"U"}},"permalink_url":"https://soundcloud.com/uploader/unsaid"}}]}}"#,
            entry(1, "ALLOW"),
            entry(2, "SNIP"),
            entry(3, "BLOCK")
        );
        let titles: Vec<String> = parse_search(body.as_bytes())
            .unwrap()
            .into_iter()
            .map(|track| track.title)
            .collect();
        assert_eq!(titles, ["Song 1", "Unsaid"]);
    }

    #[test]
    fn a_pasted_link_to_a_preview_is_answered_as_before() {
        const LINK: &str = r#"{"kind":"track","id":5,"title":"Short","policy":"SNIP","user":{"username":"U"},"permalink_url":"https://soundcloud.com/uploader/short"}"#;
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, LINK),
        ]));
        let tracks = cloud
            .resolve("https://soundcloud.com/uploader/short")
            .unwrap();
        assert_eq!(tracks.len(), 1);
    }

    #[test]
    fn a_release_counts_without_its_previews_and_one_of_only_previews_is_not_found() {
        let some = set_of(
            3,
            &[
                entry(1, "SNIP"),
                r#"{"id":2,"policy":"SNIP"}"#.into(),
                entry(3, "ALLOW"),
            ],
        );
        assert_eq!(map_found_collection(&some).unwrap().track_count, Some(1));
        assert_eq!(map_collection(&some).unwrap().track_count, Some(1));

        let only = set_of(
            2,
            &[entry(1, "SNIP"), r#"{"id":2,"policy":"BLOCK"}"#.into()],
        );
        assert_eq!(map_found_collection(&only), None);
        // The listener's own lists keep it, with an honest count.
        assert_eq!(map_collection_summary(&only).unwrap().track_count, Some(0));

        // Not every entry was sent, so nothing says the rest are previews.
        let unsure = set_of(9, &[entry(1, "SNIP")]);
        assert_eq!(map_found_collection(&unsure).unwrap().track_count, Some(8));
        let empty = set_of(0, &[]);
        assert!(map_found_collection(&empty).is_some());
    }

    #[test]
    fn a_release_page_is_full_of_songs_that_play_and_asks_for_no_preview() {
        // Sixty previews, sent by id alone as SoundCloud does, and then two whole songs.
        let mut entries: Vec<String> = (1..=60)
            .map(|n| format!(r#"{{"id":{n},"policy":"SNIP"}}"#))
            .collect();
        entries.extend([entry(61, "ALLOW"), entry(62, "MONETIZE")]);
        let body: &'static str = Box::leak(set_of(62, &entries).to_string().into_boxed_str());
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, body),
        ]));
        let page = cloud.artist_tracks(LONG_MIX, None).unwrap();
        assert_eq!(page.tracks.len(), 2);
        assert_eq!(page.next, None);
        assert_eq!(cloud.http.seen().len(), 3, "no preview is asked for");
    }

    #[test]
    fn an_artist_with_only_previews_ends_with_an_empty_list() {
        const USER: &str = r#"{"kind":"user","id":9,"username":"U","permalink_url":"https://soundcloud.com/uploader"}"#;
        let body: &'static str = Box::leak(
            format!(
                r#"{{"collection":[{}],"next_href":null}}"#,
                entry(1, "SNIP")
            )
            .into_boxed_str(),
        );
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, USER),
            Reply::Ok(200, None, body),
        ]));
        let page = cloud
            .artist_tracks("https://soundcloud.com/uploader", None)
            .unwrap();
        assert!(page.tracks.is_empty());
        assert_eq!(page.next, None);
        assert!(!page.incomplete);
    }

    #[test]
    fn a_release_cursor_is_only_a_place_in_the_release_the_page_asked_for() {
        // Not a cursor this add-on made, and an artist's cursor, are refused before anything is asked.
        for bad in [
            "set~",
            "set~x",
            "set~-1",
            "set~1234567",
            "50",
            "99~~offset=5",
            "set~5~6",
        ] {
            let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
            let failure = cloud.artist_tracks(LONG_MIX, Some(bad)).unwrap_err();
            assert_eq!(failure.code, ErrorCode::Unsupported, "{bad}");
            assert!(cloud.http.seen().is_empty(), "{bad} reached the network");
        }
        // A release's cursor is no use for an artist.
        let mut cloud = SoundCloud::new(FakeHttp::new(Vec::new()));
        let failure = cloud
            .artist_tracks("https://soundcloud.com/uploader", Some("set~50"))
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Unsupported);
        assert!(cloud.http.seen().is_empty());

        // The release listed is the one the page was asked for, whatever the cursor was made for.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(60)),
            Reply::Ok(200, None, songs(51, 60)),
        ]));
        let page = cloud
            .artist_tracks("https://soundcloud.com/other/sets/another", Some("set~50"))
            .unwrap();
        assert_eq!(page.tracks.len(), 10);
        let seen = cloud.http.seen();
        assert!(seen[2].contains("another"), "{seen:?}");
    }

    #[test]
    fn a_place_past_the_end_of_a_release_is_its_end() {
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(10)),
        ]));
        let page = cloud.artist_tracks(LONG_MIX, Some("set~50")).unwrap();
        assert!(page.tracks.is_empty());
        assert_eq!(page.next, None);
        assert!(!page.incomplete);
    }

    #[test]
    fn a_page_of_a_release_whose_songs_cannot_be_read_fails_and_a_removed_song_is_left_out() {
        // The request for the details failed: the page fails, so the list has no gap and the page can be asked for again.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(20)),
            Reply::Network,
        ]));
        assert!(cloud.artist_tracks(LONG_MIX, None).is_err());

        // A song SoundCloud no longer lists is not a failure: it is just not there.
        let mut cloud = SoundCloud::new(FakeHttp::new(vec![
            Reply::Ok(200, None, HOME),
            Reply::Ok(200, None, APP_JS),
            Reply::Ok(200, None, long_playlist(6)),
            Reply::Ok(200, None, songs(4, 5)),
        ]));
        let page = cloud.artist_tracks(LONG_MIX, None).unwrap();
        let titles: Vec<&str> = page.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Song 1", "Song 2", "Song 3", "Song 4", "Song 5"]);
        assert!(!page.incomplete);
    }
}

/// What SoundCloud's own account endpoint said about a web session token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountCheck {
    pub signed_in: bool,
    pub display: Option<String>,
    /// SoundCloud's id for the account, which names its lists.
    pub user_id: Option<u64>,
}

/// Reads the answer of `GET https://api-v2.soundcloud.com/me` (the endpoint SoundCloud's own web player uses with
/// `Authorization: OAuth <oauth_token>`). Only 401 and 403 reject the session and mean signed out. A 200 with a
/// username or permalink is signed in. Any other status, a rate limit, and a 200 whose body is not an account
/// with a usable name are temporary failures, so the caller keeps the session and can retry later.
pub fn parse_account_check(status: u16, body: &[u8]) -> Result<AccountCheck, Failure> {
    let failed = || Failure::code(crate::protocol::ErrorCode::Failed);
    match status {
        401 | 403 => {
            return Ok(AccountCheck {
                signed_in: false,
                display: None,
                user_id: None,
            });
        }
        429 => {
            return Err(Failure {
                code: crate::protocol::ErrorCode::RateLimited,
                retry_after_ms: None,
            });
        }
        200 => {}
        _ => return Err(failed()),
    }
    let value = serde_json::from_slice::<serde_json::Value>(body).map_err(|_| failed())?;
    let name = value
        .get("username")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("permalink").and_then(serde_json::Value::as_str));
    let display = name
        .map(|raw| {
            raw.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect::<String>()
        })
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(failed)?;
    Ok(AccountCheck {
        signed_in: true,
        display: Some(display),
        user_id: value.get("id").and_then(serde_json::Value::as_u64),
    })
}

/// The client that checks a web session.
fn session_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .https_only(true)
        .ip_family(IP_FAMILY)
        .tls_config(windows_certificates())
        // A redirect could carry the token to another host, so none is followed.
        .max_redirects(0)
        .max_response_header_size(32 * 1024)
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .new_agent()
}

/// Checks a SoundCloud web session token against `api-v2.soundcloud.com/me`. The token is sent only to that host, as
/// the `oauth_token` cookie and an `Authorization: OAuth` header, on a request that never follows redirects. It is
/// never logged, stored or cloned beyond the frame that delivered it. Only a 401 or 403 from SoundCloud means the
/// session is signed out; every other unexpected status, a rate limit, a timeout or a transport failure returns an
/// error, so the caller keeps the token and can try again later.
pub fn verify_web_session(
    token: &crate::protocol::AccountToken,
    timeout: std::time::Duration,
) -> Result<AccountCheck, Failure> {
    use std::io::Read as _;
    let failed = || Failure::code(crate::protocol::ErrorCode::Failed);
    let offline = || Failure::code(crate::protocol::ErrorCode::Offline);
    let exposed = token.expose();
    if !crate::protocol::is_account_token(exposed)
        || exposed.bytes().any(|b| matches!(b, b';' | b'\r' | b'\n'))
    {
        return Ok(AccountCheck {
            signed_in: false,
            display: None,
            user_id: None,
        });
    }
    let response = session_agent(timeout)
        .get("https://api-v2.soundcloud.com/me")
        .header("Accept", "application/json")
        .header("Authorization", &format!("OAuth {exposed}"))
        .header("Cookie", &format!("oauth_token={exposed}"))
        .call()
        .map_err(|_| offline())?;
    let status = response.status().as_u16();
    match status {
        200 | 401 | 403 | 429 => {}
        _ => return Err(failed()),
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(256 * 1024 + 1)
        .read_to_end(&mut body)
        .map_err(|_| offline())?;
    if body.len() > 256 * 1024 {
        return Err(failed());
    }
    parse_account_check(status, &body)
}

#[cfg(test)]
mod account_check_tests {
    use super::*;
    use crate::protocol::ErrorCode;

    #[test]
    fn account_check_reads_the_display_name_and_trims_it() {
        let check =
            parse_account_check(200, br#"{"id":1,"username":"  Nate  ","permalink":"nate"}"#)
                .unwrap();
        assert!(check.signed_in);
        assert_eq!(check.display.as_deref(), Some("Nate"));
        assert_eq!(check.user_id, Some(1));
        let fallback = parse_account_check(200, br#"{"permalink":"nate"}"#).unwrap();
        assert!(fallback.signed_in);
        assert_eq!(fallback.user_id, None);
        assert_eq!(fallback.display.as_deref(), Some("nate"));
        let long = parse_account_check(
            200,
            format!(r#"{{"username":"{}"}}"#, "n".repeat(80)).as_bytes(),
        )
        .unwrap();
        assert_eq!(long.display.as_ref().map(|d| d.chars().count()), Some(60));
    }

    #[test]
    fn only_unauthorized_and_forbidden_mean_signed_out() {
        for status in [401, 403] {
            let check = parse_account_check(status, br#"{"error":"nope"}"#).unwrap();
            assert!(!check.signed_in, "{status}");
            assert_eq!(check.display, None, "{status}");
        }
    }

    #[test]
    fn other_failures_and_junk_are_temporary_errors() {
        for status in [404, 400, 418, 302, 500, 502, 503] {
            let error = parse_account_check(status, b"").unwrap_err();
            assert_eq!(error.code, ErrorCode::Failed, "{status}");
        }
        for body in [
            &b"not json"[..],
            b"",
            b"{}",
            br#"{"username":"   "}"#,
            br#"{"username":42}"#,
        ] {
            let error = parse_account_check(200, body).unwrap_err();
            assert_eq!(error.code, ErrorCode::Failed);
        }
        let limited = parse_account_check(429, b"").unwrap_err();
        assert_eq!(limited.code, ErrorCode::RateLimited);
    }
}
