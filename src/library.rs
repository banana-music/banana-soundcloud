//! The signed-in account's own lists: liked songs, own playlists, liked playlists and followed artists.
//!
//! Read only: every request here is a `GET`. The session is sent to `https://api-v2.soundcloud.com` alone, on requests that
//! follow no redirect. It lives in memory for the run, and nothing read with it is written anywhere.

use crate::protocol::{
    AccountToken, Artist, CollectionSummary, ErrorCode, LibraryList, MAX_CURSOR_BYTES, Track,
};
use crate::soundcloud::{
    API_BASE, Failure, Http, MAX_API_BYTES, SoundCloud, append_client_id, map_artist,
    map_collection_summary, map_track, query_identity, sanitize_next_href, status_failure,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use url::Url;

/// How many entries one request to SoundCloud asks for, which is also the most a page holds: a page of long titles still
/// fits the one message Banana sends its page, so no entry is ever cut off the end of one.
const LIBRARY_PAGE: usize = 30;
/// SoundCloud drops removed and private entries after it has paged, so its own pages can be empty. This many are read before
/// an empty page is handed on with its cursor.
const MAX_EMPTY_REQUESTS: usize = 4;
/// The most private playlists remembered for opening. Past it the older ones are forgotten and open as not found.
const MAX_PRIVATE_SETS: usize = 2000;

/// The account this run is signed in to.
pub struct Session {
    token: AccountToken,
    /// SoundCloud's id for the account, from the check that accepted the token.
    user_id: Option<u64>,
    display: Option<String>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Session(<redacted>)")
    }
}

impl Session {
    pub fn new(token: AccountToken, user_id: Option<u64>, display: Option<String>) -> Self {
        Self {
            token,
            user_id,
            display,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    session: Option<Arc<Session>>,
    /// The account's own private playlists it was listed: the link in lowercase, and SoundCloud's id. Only these are opened
    /// with the session.
    private_sets: HashMap<String, u64>,
}

/// The session shared by the workers. Signing out takes effect for all of them at once: a list that is being read for the
/// old account is thrown away when it arrives.
#[derive(Clone, Debug, Default)]
pub struct Account(Arc<Mutex<State>>);

impl Account {
    pub fn sign_in(&self, session: Session) {
        *self.0.lock().expect("account state") = State {
            session: Some(Arc::new(session)),
            private_sets: HashMap::new(),
        };
    }

    pub fn sign_out(&self) {
        *self.0.lock().expect("account state") = State::default();
    }

    /// Whether someone is signed in, and the name to show for them.
    pub fn signed_in(&self) -> Option<Option<String>> {
        let state = self.0.lock().expect("account state");
        state
            .session
            .as_ref()
            .map(|session| session.display.clone())
    }

    pub(crate) fn session(&self) -> Option<Arc<Session>> {
        self.0.lock().expect("account state").session.clone()
    }

    pub(crate) fn is_current(&self, session: &Arc<Session>) -> bool {
        self.0
            .lock()
            .expect("account state")
            .session
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, session))
    }

    /// Remembers the private playlists of a page, unless the account changed since it was asked for.
    fn remember_private(&self, session: &Arc<Session>, sets: Vec<(String, u64)>) {
        let mut state = self.0.lock().expect("account state");
        if !state
            .session
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, session))
        {
            return;
        }
        if state.private_sets.len() + sets.len() > MAX_PRIVATE_SETS {
            state.private_sets.clear();
        }
        state.private_sets.extend(sets);
    }

    /// The session and id to open a playlist with, when it is one of the account's own private ones.
    pub(crate) fn private_set(
        &self,
        id: Option<u64>,
        permalink: Option<&str>,
    ) -> Option<(Arc<Session>, u64)> {
        let state = self.0.lock().expect("account state");
        let found = match (id, permalink) {
            (Some(id), _) => state
                .private_sets
                .values()
                .any(|own| *own == id)
                .then_some(id),
            (None, Some(link)) => state.private_sets.get(&link.to_ascii_lowercase()).copied(),
            (None, None) => None,
        }?;
        Some((state.session.clone()?, found))
    }
}

/// Whether SoundCloud marks a track or playlist as private. The official player cannot play a private track, so Banana never
/// lists one.
pub(crate) fn is_private(value: &Value) -> bool {
    value.get("sharing").and_then(Value::as_str) == Some("private")
}

/// One page of an account list. Only the kind the list holds is filled in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryPage {
    pub tracks: Vec<Track>,
    pub collections: Vec<CollectionSummary>,
    pub artists: Vec<Artist>,
    pub next: Option<String>,
    pub incomplete: bool,
}

impl LibraryPage {
    fn is_empty(&self) -> bool {
        self.tracks.is_empty() && self.collections.is_empty() && self.artists.is_empty()
    }
}

/// SoundCloud's address for a list of user `user_id`.
fn list_path(list: LibraryList, user_id: u64) -> String {
    let name = match list {
        LibraryList::Likes => "track_likes",
        LibraryList::Playlists => "playlists",
        LibraryList::LikedPlaylists => "playlist_likes",
        LibraryList::Following => "followings",
    };
    format!("/users/{user_id}/{name}")
}

/// Whether a query holds only what SoundCloud's own pointers for these lists hold, so a cursor cannot add anything else to a
/// request that carries the session.
fn is_paging(query: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes())
        .all(|(name, _)| matches!(&*name, "offset" | "limit" | "linked_partitioning"))
}

/// The cursor of the page that starts at SoundCloud's `query`: the list, the account and that query. `None` when it is too
/// long for Banana or asks for more than a page.
fn library_cursor(list: LibraryList, user_id: u64, query: &str) -> Option<String> {
    let cursor = format!("{}~{user_id}~{query}", list.word());
    (cursor.len() <= MAX_CURSOR_BYTES && is_paging(query)).then_some(cursor)
}

/// The query a cursor stands for, or `None` for one that was made for another list or another account, or that this add-on
/// never made. The query goes through the same host and path check as SoundCloud's own pointers.
fn parse_library_cursor(cursor: &str, list: LibraryList, user_id: u64) -> Option<String> {
    let query = cursor
        .strip_prefix(list.word())?
        .strip_prefix('~')?
        .strip_prefix(&user_id.to_string())?
        .strip_prefix('~')?;
    if query.is_empty() || cursor.len() > MAX_CURSOR_BYTES || !is_paging(query) {
        return None;
    }
    let path = list_path(list, user_id);
    let clean = sanitize_next_href(&format!("{API_BASE}{path}?{query}"), &path)?;
    Url::parse(&clean).ok()?.query().map(str::to_owned)
}

impl<H: Http> SoundCloud<H> {
    /// One page of a list of the signed-in account, in SoundCloud's own order (newest first). `cursor` is `None` for the first
    /// page and otherwise the `next` of the page before. Without a session, or when SoundCloud no longer takes it, the answer
    /// is `signedOut`.
    pub fn library(
        &mut self,
        list: LibraryList,
        cursor: Option<&str>,
    ) -> Result<LibraryPage, Failure> {
        self.unless_told_to_wait(|cloud| cloud.library_now(list, cursor))
    }

    fn library_now(
        &mut self,
        list: LibraryList,
        cursor: Option<&str>,
    ) -> Result<LibraryPage, Failure> {
        let signed_out = || Failure::code(ErrorCode::SignedOut);
        let session = self.account.session().ok_or_else(signed_out)?;
        let user_id = session
            .user_id
            .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
        let mut query = match cursor {
            Some(cursor) => parse_library_cursor(cursor, list, user_id)
                .ok_or_else(|| Failure::code(ErrorCode::Unsupported))?,
            None => format!("limit={LIBRARY_PAGE}&offset=0&linked_partitioning=1"),
        };
        let deadline = Instant::now() + self.budget;
        let path = list_path(list, user_id);
        let mut page = LibraryPage::default();
        for _ in 0..MAX_EMPTY_REQUESTS {
            let base = format!("{API_BASE}{path}?{query}");
            let body = self.signed_get(&base, &session, deadline)?;
            let value: Value =
                serde_json::from_slice(&body).map_err(|_| Failure::code(ErrorCode::Failed))?;
            let items = value
                .get("collection")
                .and_then(Value::as_array)
                .ok_or_else(|| Failure::code(ErrorCode::Failed))?;
            self.fill(&mut page, list, items, &session);
            let href = match value.get("next_href") {
                None | Some(Value::Null) => {
                    page.next = None;
                    return Ok(page);
                }
                Some(href) => href.as_str(),
            };
            // A pointer that cannot be followed, or that leads back to this page, is not the end of the list: the page says so.
            let following = href
                .and_then(|href| sanitize_next_href(href, &path))
                .and_then(|href| Url::parse(&href).ok()?.query().map(str::to_owned))
                .filter(|following| query_identity(following) != query_identity(&query));
            page.next = following
                .as_deref()
                .and_then(|following| library_cursor(list, user_id, following));
            let Some(following) = following.filter(|_| page.next.is_some()) else {
                page.incomplete = true;
                return Ok(page);
            };
            if !page.is_empty() || Instant::now() >= deadline {
                return Ok(page);
            }
            query = following;
        }
        Ok(page)
    }

    /// Maps SoundCloud's entries into the page. A like holds its song or playlist inside it.
    fn fill(
        &self,
        page: &mut LibraryPage,
        list: LibraryList,
        items: &[Value],
        session: &Arc<Session>,
    ) {
        // SoundCloud decides how many entries it sends, and Banana refuses a page that is too long.
        let items = items.iter().take(crate::protocol::MAX_TRACKS);
        match list {
            LibraryList::Likes => page.tracks.extend(
                items
                    .filter_map(|item| item.get("track"))
                    .filter(|track| !is_private(track))
                    .filter_map(map_track),
            ),
            LibraryList::Playlists => {
                let mut private = Vec::new();
                for item in items {
                    let Some(summary) = map_collection_summary(item) else {
                        continue;
                    };
                    if is_private(item)
                        && let Some(id) = item.get("id").and_then(Value::as_u64)
                    {
                        private.push((summary.permalink.to_ascii_lowercase(), id));
                    }
                    page.collections.push(summary);
                }
                self.account.remember_private(session, private);
            }
            // Someone else's private playlist cannot be opened without its secret link, which is never kept.
            LibraryList::LikedPlaylists => page.collections.extend(
                items
                    .filter_map(|item| item.get("playlist"))
                    .filter(|playlist| !is_private(playlist))
                    .filter_map(map_collection_summary),
            ),
            LibraryList::Following => {
                page.artists.extend(items.filter_map(|item| {
                    let artist = map_artist(item)?;
                    // A row in a list shows no profile text.
                    Some(Artist {
                        description: None,
                        location: None,
                        ..artist
                    })
                }));
            }
        }
    }

    /// Reads an API address with the account's session. The answer counts only while that account is still the one signed in.
    pub(crate) fn signed_get(
        &mut self,
        base: &str,
        session: &Arc<Session>,
        deadline: Instant,
    ) -> Result<Vec<u8>, Failure> {
        let mut refreshed = false;
        loop {
            let client_id = self.client_id(deadline)?;
            if !self.account.is_current(session) {
                return Err(Failure::code(ErrorCode::SignedOut));
            }
            let response = self.fetch_signed_in(
                &append_client_id(base, &client_id),
                deadline,
                MAX_API_BYTES,
                &session.token,
            )?;
            if !self.account.is_current(session) {
                return Err(Failure::code(ErrorCode::SignedOut));
            }
            match response.status {
                200 => return Ok(response.body),
                // SoundCloud answers 401 both for a web client id it no longer knows and for a session it no longer takes.
                401 if !refreshed => {
                    refreshed = true;
                    self.forget_client_id(&client_id);
                }
                401 => return Err(Failure::code(ErrorCode::SignedOut)),
                status => return Err(status_failure(status, response.retry_after.as_deref())),
            }
        }
    }
}

#[cfg(test)]
mod tests;
