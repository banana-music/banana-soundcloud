//! What Banana's Home shows from SoundCloud, one shelf to a request.
//!
//! `trending` and `picks` are SoundCloud's own public lists and need no account. `recent`, `feed` and `forYou` read what
//! SoundCloud keeps about the signed-in account, so without a session they are refused and nothing is sent. Every
//! request here is a `GET`, and a shelf makes one, or two when songs have to be looked up by their numbers.

use crate::protocol::{ErrorCode, HomeRow, HomeShelf, MAX_HOME_PICKS, MAX_HOME_ROWS, Track};
use crate::soundcloud::{
    API_BASE, Failure, Http, MAX_API_BYTES, SoundCloud, clean_text, map_found_collection,
    map_track, plays_in_full,
};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Instant;

/// How many songs a shelf holds. More are asked for, because some never play here.
const SHELF_SONGS: usize = 30;
const ASKED: usize = 50;
/// SoundCloud's rows of "trending by genre" lists. Banana cannot open those lists.
const BY_GENRE: &str = "trending-by-genre";

/// One shelf. `trending` and the account shelves fill `tracks`, `picks` fills `rows`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomePage {
    pub tracks: Vec<Track>,
    pub rows: Vec<HomeRow>,
}

/// The songs among `items` that play here, each once. `song` finds the track inside an entry.
fn songs<'a>(items: &'a [Value], song: impl Fn(&'a Value) -> Option<&'a Value>) -> Vec<Track> {
    let mut seen = HashSet::new();
    items
        .iter()
        .filter_map(song)
        .filter(|track| plays_in_full(track))
        .filter_map(map_track)
        .filter(|track| seen.insert(track.id.clone()))
        .take(SHELF_SONGS)
        .collect()
}

fn collection(body: &[u8]) -> Result<Vec<Value>, Failure> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|mut value| value.get_mut("collection").map(Value::take))
        .and_then(|list| match list {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .ok_or_else(|| Failure::code(ErrorCode::Failed))
}

/// The entries of one row of `mixed-selections`.
fn entries(selection: &Value) -> &[Value] {
    selection
        .pointer("/items/collection")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn is_by_genre(value: &Value) -> bool {
    value
        .get("urn")
        .and_then(Value::as_str)
        .is_some_and(|urn| urn.contains(BY_GENRE))
}

fn kind(value: &Value) -> Option<&str> {
    value.get("kind").and_then(Value::as_str)
}

impl<H: Http> SoundCloud<H> {
    /// One shelf of Home.
    pub fn home(&mut self, shelf: HomeShelf) -> Result<HomePage, Failure> {
        self.unless_told_to_wait(|cloud| cloud.home_now(shelf))
    }

    fn home_now(&mut self, shelf: HomeShelf) -> Result<HomePage, Failure> {
        let deadline = Instant::now() + self.budget;
        match shelf {
            HomeShelf::Trending => {
                let body = self.api_get(
                    |client_id| {
                        format!(
                            "{API_BASE}/charts?kind=trending&genre=soundcloud%3Agenres%3Aall-music&limit={ASKED}&client_id={client_id}"
                        )
                    },
                    deadline,
                    MAX_API_BYTES,
                )?;
                let items = collection(&body)?;
                Ok(HomePage {
                    tracks: songs(&items, |item| item.get("track")),
                    rows: Vec::new(),
                })
            }
            HomeShelf::Picks => {
                let body = self.api_get(
                    |client_id| {
                        format!("{API_BASE}/mixed-selections?limit=10&client_id={client_id}")
                    },
                    deadline,
                    MAX_API_BYTES,
                )?;
                Ok(HomePage {
                    tracks: Vec::new(),
                    rows: playlist_rows(&collection(&body)?),
                })
            }
            HomeShelf::Recent | HomeShelf::Feed | HomeShelf::ForYou => {
                let signed_out = || Failure::code(ErrorCode::SignedOut);
                let session = self.account.session().ok_or_else(signed_out)?;
                let path = match shelf {
                    HomeShelf::Recent => "/me/play-history/tracks",
                    HomeShelf::Feed => "/stream",
                    _ => "/mixed-selections",
                };
                let limit = if shelf == HomeShelf::ForYou {
                    10
                } else {
                    ASKED
                };
                let body = self.signed_get(
                    &format!("{API_BASE}{path}?limit={limit}"),
                    &session,
                    deadline,
                )?;
                let items = collection(&body)?;
                let tracks = match shelf {
                    HomeShelf::Recent => songs(&items, |item| item.get("track")),
                    // Only what a followed artist posted. Reposts and playlists are left out.
                    HomeShelf::Feed => songs(&items, |item| {
                        (item.get("type").and_then(Value::as_str) == Some("track"))
                            .then(|| item.get("track"))
                            .flatten()
                    }),
                    _ => self.made_for_you(&items, deadline),
                };
                if !self.account.is_current(&session) {
                    return Err(signed_out());
                }
                Ok(HomePage {
                    tracks,
                    rows: Vec::new(),
                })
            }
        }
    }

    /// The songs of the lists SoundCloud built for this account, in its own order.
    fn made_for_you(&mut self, selections: &[Value], deadline: Instant) -> Vec<Track> {
        let mut seen = HashSet::new();
        let stubs: Vec<&Value> = selections
            .iter()
            .filter(|selection| !is_by_genre(selection))
            .flat_map(entries)
            .filter(|entry| kind(entry) == Some("system-playlist") && !is_by_genre(entry))
            .filter_map(|entry| entry.get("tracks").and_then(Value::as_array))
            .flatten()
            .filter(|track| {
                track
                    .get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| seen.insert(id))
            })
            .take(SHELF_SONGS)
            .collect();
        self.entries_to_tracks(&stubs, deadline).0
    }
}

/// SoundCloud's rows of playlists, under its own titles.
fn playlist_rows(selections: &[Value]) -> Vec<HomeRow> {
    selections
        .iter()
        .filter(|selection| !is_by_genre(selection))
        .filter_map(|selection| {
            let title = clean_text(selection.get("title")?.as_str()?)?;
            let collections: Vec<_> = entries(selection)
                .iter()
                .filter(|entry| kind(entry) == Some("playlist"))
                .filter_map(map_found_collection)
                .take(MAX_HOME_PICKS)
                .collect();
            (!collections.is_empty()).then_some(HomeRow { title, collections })
        })
        .take(MAX_HOME_ROWS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Session;
    use crate::protocol::AccountToken;
    use crate::soundcloud::{HOME_URL, HttpError, HttpResponse};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Answers every API request with the same status and body, and notes what was asked and whether with the session.
    #[derive(Clone)]
    struct Fake {
        status: u16,
        body: &'static str,
        asked: Arc<Mutex<Vec<(String, bool)>>>,
    }

    impl Fake {
        fn answer(&self, url: &str, signed: bool) -> Result<HttpResponse, HttpError> {
            if url == HOME_URL {
                return Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: b"client_id:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
                });
            }
            self.asked.lock().unwrap().push((url.into(), signed));
            Ok(HttpResponse {
                status: self.status,
                retry_after: None,
                body: self.body.as_bytes().to_vec(),
            })
        }
    }

    impl Http for Fake {
        fn get(
            &self,
            url: &str,
            _: Duration,
            _: &str,
            _: usize,
        ) -> Result<HttpResponse, HttpError> {
            self.answer(url, false)
        }

        fn get_signed_in(
            &self,
            url: &str,
            _: Duration,
            _: usize,
            _: &AccountToken,
        ) -> Result<HttpResponse, HttpError> {
            self.answer(url, true)
        }
    }

    fn cloud(status: u16, body: &'static str) -> (SoundCloud<Fake>, Fake) {
        let fake = Fake {
            status,
            body,
            asked: Arc::default(),
        };
        (SoundCloud::new(fake.clone()), fake)
    }

    fn signed_in(cloud: &SoundCloud<Fake>) {
        let token: AccountToken = serde_json::from_str("\"made-up-token\"").unwrap();
        cloud.account().sign_in(Session::new(token, Some(7), None));
    }

    fn titles(page: &HomePage) -> Vec<&str> {
        page.tracks
            .iter()
            .map(|track| track.title.as_str())
            .collect()
    }

    const CHART: &str = r#"{"collection":[
        {"track":{"id":1,"title":"Whole","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/whole"}},
        {"track":{"id":2,"title":"Preview","policy":"SNIP","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/preview"}},
        {"track":{"id":3,"title":"Blocked","policy":"BLOCK","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/blocked"}},
        {"track":{"id":4,"title":"Closed","embeddable_by":"me","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/closed"}},
        {"track":{"id":1,"title":"Whole","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/whole"}}]}"#;

    #[test]
    fn trending_holds_only_songs_that_play_here_each_once_and_uses_no_account() {
        let (mut cloud, fake) = cloud(200, CHART);
        signed_in(&cloud);
        let page = cloud.home(HomeShelf::Trending).unwrap();
        assert_eq!(titles(&page), ["Whole"]);
        let asked = fake.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].0.contains("/charts?kind=trending") && !asked[0].1);
    }

    #[test]
    fn picks_are_rows_of_playlists_without_the_lists_banana_cannot_open() {
        let (mut cloud, _) = cloud(
            200,
            r#"{"collection":[
            {"urn":"soundcloud:selections:buzzing","title":"Artists to watch","items":{"collection":[
              {"kind":"playlist","id":5,"title":"Buzzing","permalink_url":"https://soundcloud.com/u/sets/buzzing","user":{"username":"U"},"calculated_artwork_url":null,"artwork_url":"https://i1.sndcdn.com/artworks-1-large.jpg","track_count":3}]}},
            {"urn":"soundcloud:selections:trending-by-genre-playlists","title":"Trending by genre","items":{"collection":[
              {"kind":"system-playlist","urn":"soundcloud:system-playlists:trending-by-genre:trap","title":"Trap"}]}},
            {"urn":"soundcloud:selections:empty","title":"Nothing","items":{"collection":[]}}]}"#,
        );
        let page = cloud.home(HomeShelf::Picks).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].title, "Artists to watch");
        assert_eq!(page.rows[0].collections[0].title, "Buzzing");
    }

    #[test]
    fn an_account_shelf_without_a_session_is_refused_and_nothing_is_sent() {
        let (mut cloud, fake) = cloud(200, r#"{"collection":[]}"#);
        for shelf in [HomeShelf::Recent, HomeShelf::Feed, HomeShelf::ForYou] {
            let failure = cloud.home(shelf).unwrap_err();
            assert_eq!(failure.code, ErrorCode::SignedOut, "{shelf:?}");
        }
        assert!(fake.asked.lock().unwrap().is_empty());
    }

    #[test]
    fn the_account_shelves_are_read_with_the_session_and_the_feed_keeps_only_posts() {
        const FEED: &str = r#"{"collection":[
            {"type":"track-repost","track":{"id":1,"title":"Reposted","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/reposted"}},
            {"type":"track","track":{"id":2,"title":"Posted","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/posted"}},
            {"type":"playlist","playlist":{"id":3}}]}"#;
        let (mut feed, fake) = cloud(200, FEED);
        signed_in(&feed);
        assert_eq!(titles(&feed.home(HomeShelf::Feed).unwrap()), ["Posted"]);
        assert!(fake.asked.lock().unwrap()[0].0.contains("/stream?limit=50"));
        assert!(fake.asked.lock().unwrap()[0].1);

        let (mut recent, fake) = cloud(200, FEED);
        signed_in(&recent);
        assert_eq!(
            titles(&recent.home(HomeShelf::Recent).unwrap()),
            ["Reposted", "Posted"]
        );
        assert!(
            fake.asked.lock().unwrap()[0]
                .0
                .contains("/me/play-history/tracks?")
        );
    }

    #[test]
    fn made_for_you_takes_the_songs_of_the_personal_lists() {
        let (mut cloud, fake) = cloud(
            200,
            r#"{"collection":[
            {"urn":"soundcloud:selections:trending-by-genre-playlists","items":{"collection":[
              {"kind":"system-playlist","urn":"soundcloud:system-playlists:trending-by-genre:trap","tracks":[{"id":9,"title":"Genre","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/genre"}]}]}},
            {"urn":"soundcloud:selections:more-of-what-you-like","items":{"collection":[
              {"kind":"system-playlist","urn":"soundcloud:system-playlists:personalized-tracks:7","tracks":[{"id":1,"title":"Yours","user":{"username":"U"},"permalink_url":"https://soundcloud.com/u/yours"}]}]}}]}"#,
        );
        signed_in(&cloud);
        assert_eq!(titles(&cloud.home(HomeShelf::ForYou).unwrap()), ["Yours"]);
        assert_eq!(fake.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn after_too_many_requests_no_other_shelf_or_list_is_asked_for() {
        let (mut cloud, fake) = cloud(429, "");
        signed_in(&cloud);
        let mut worker = cloud.share();
        assert!(cloud.home(HomeShelf::Recent).is_err());
        let asked = fake.asked.lock().unwrap().len();
        for failure in [
            cloud.home(HomeShelf::Trending).unwrap_err(),
            worker.home(HomeShelf::Feed).unwrap_err(),
            worker
                .library(crate::protocol::LibraryList::Likes, None)
                .unwrap_err(),
        ] {
            assert_eq!(failure.code, ErrorCode::RateLimited);
            assert!(failure.retry_after_ms.is_some_and(|ms| ms <= 30_000));
        }
        assert_eq!(fake.asked.lock().unwrap().len(), asked);
    }

    #[test]
    fn a_refusal_stops_the_shelf() {
        for status in [401, 403, 429] {
            let (mut cloud, fake) = cloud(status, "");
            signed_in(&cloud);
            assert!(cloud.home(HomeShelf::Recent).is_err(), "{status}");
            // 401 and 403 are tried once more with a fresh client id, as everywhere in this add-on.
            assert!(fake.asked.lock().unwrap().len() <= 2, "{status}");
        }
    }
}
