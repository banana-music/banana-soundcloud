use super::*;
use crate::protocol::AccountToken;
use crate::soundcloud::{HttpError, HttpResponse};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

const SECRET: &str = "made-up-session";
const HOME: &str = r#"<script src="https://a-v2.sndcdn.com/assets/app-def.js"></script>"#;
const APP_JS: &str = r#"var c={client_id:"0123456789abcdef0123456789abcdef"};"#;

type Hook = Box<dyn Fn()>;

/// Answers in order. Each request is noted with whether it carried the session.
#[derive(Clone, Default)]
struct Fake {
    replies: Rc<RefCell<VecDeque<(u16, String)>>>,
    seen: Rc<RefCell<Vec<(bool, String)>>>,
    /// Runs while a signed-in request, or one for the songs missing from a playlist, is on its way.
    during: Rc<RefCell<Option<Hook>>>,
}

impl Fake {
    fn new(replies: Vec<(u16, String)>) -> Self {
        let mut all = vec![(200, HOME.to_owned()), (200, APP_JS.to_owned())];
        all.extend(replies);
        Self {
            replies: Rc::new(RefCell::new(all.into())),
            ..Self::default()
        }
    }

    fn answer(&self, signed: bool, url: &str) -> Result<HttpResponse, HttpError> {
        self.seen.borrow_mut().push((signed, url.to_owned()));
        let (status, body) = self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("unexpected request");
        Ok(HttpResponse {
            status,
            retry_after: None,
            body: body.into_bytes(),
        })
    }

    /// The API requests, without the web client id.
    fn api(&self) -> Vec<(bool, String)> {
        self.seen
            .borrow()
            .iter()
            .filter(|(_, url)| url.starts_with(API_BASE))
            .map(|(signed, url)| {
                let url = url.trim_start_matches(API_BASE);
                (*signed, url.split("&client_id=").next().unwrap().to_owned())
            })
            .collect()
    }
}

impl Http for Fake {
    fn get(
        &self,
        url: &str,
        _timeout: Duration,
        _accept: &str,
        _max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        if url.contains("/tracks?ids=")
            && let Some(hook) = self.during.borrow().as_ref()
        {
            hook();
        }
        self.answer(false, url)
    }

    fn get_signed_in(
        &self,
        url: &str,
        _timeout: Duration,
        _max_bytes: usize,
        token: &AccountToken,
    ) -> Result<HttpResponse, HttpError> {
        assert_eq!(token.expose(), SECRET);
        if let Some(hook) = self.during.borrow().as_ref() {
            hook();
        }
        self.answer(true, url)
    }
}

fn session() -> Session {
    Session::new(AccountToken::new(SECRET), Some(7), Some("Nate".into()))
}

fn signed_in(replies: Vec<String>) -> (SoundCloud<Fake>, Fake) {
    let http = Fake::new(replies.into_iter().map(|body| (200, body)).collect());
    let cloud = SoundCloud::new(http.clone());
    cloud.account().sign_in(session());
    (cloud, http)
}

fn track(id: u64, sharing: &str) -> String {
    format!(
        r#"{{"id":{id},"kind":"track","title":"Song {id}","duration":1000,"sharing":"{sharing}","user":{{"username":"Uploader"}},"permalink_url":"https://soundcloud.com/uploader/song-{id}"}}"#
    )
}

fn playlist(id: u64, sharing: &str) -> String {
    format!(
        r#"{{"id":{id},"kind":"playlist","title":"Mix {id}","track_count":3,"sharing":"{sharing}","user":{{"username":"Nate"}},"permalink_url":"https://soundcloud.com/nate/sets/Mix-{id}","tracks":[]}}"#
    )
}

fn page(items: &[String], next: Option<&str>) -> String {
    let next = next.map_or("null".to_owned(), |next| format!("\"{next}\""));
    format!(
        r#"{{"collection":[{}],"next_href":{next}}}"#,
        items.join(",")
    )
}

const FIRST: &str = "limit=30&offset=0&linked_partitioning=1";

#[test]
fn likes_come_a_page_at_a_time_as_the_account_and_leave_private_songs_out() {
    let like = |inner: String| format!(r#"{{"created_at":"x","kind":"like","track":{inner}}}"#);
    let next = "https://api-v2.soundcloud.com/users/7/track_likes?offset=2020-01-01T00%3A00%3A00.000Z%2Cuser-track-likes%2C000-7&limit=30";
    let (mut cloud, http) = signed_in(vec![
        page(
            &[
                like(track(1, "public")),
                like(track(2, "private")),
                r#"{"kind":"like","playlist":{}}"#.to_owned(),
            ],
            Some(next),
        ),
        page(&[like(track(3, "public"))], None),
    ]);
    let first = cloud.library(LibraryList::Likes, None).unwrap();
    let titles = |page: &LibraryPage| -> Vec<String> {
        page.tracks.iter().map(|t| t.title.clone()).collect()
    };
    assert_eq!(titles(&first), ["Song 1"]);
    let cursor = first.next.clone().unwrap();
    assert!(cursor.starts_with("likes~7~offset=2020"), "{cursor}");
    let second = cloud.library(LibraryList::Likes, Some(&cursor)).unwrap();
    assert_eq!(titles(&second), ["Song 3"]);
    assert_eq!((second.next, second.incomplete), (None, false));
    let asked = http.api();
    assert_eq!(asked[0], (true, format!("/users/7/track_likes?{FIRST}")));
    assert!(asked[1].0 && asked[1].1.contains("offset=2020-01-01"));
}

#[test]
fn each_list_is_read_from_its_own_address_and_fills_its_own_kind() {
    let artist = r#"{"id":9,"kind":"user","username":"Forss","description":"bio","city":"Berlin","permalink_url":"https://soundcloud.com/forss"}"#;
    let liked = |inner: String| format!(r#"{{"kind":"like","playlist":{inner}}}"#);
    let (mut cloud, http) = signed_in(vec![
        page(&[playlist(1, "public"), playlist(2, "private")], None),
        page(
            &[liked(playlist(3, "public")), liked(playlist(4, "private"))],
            None,
        ),
        page(&[artist.to_owned()], None),
    ]);
    let own = cloud.library(LibraryList::Playlists, None).unwrap();
    // The account's own private playlist is listed; someone else's cannot be opened, so it is not.
    assert_eq!(own.collections.len(), 2);
    let liked = cloud.library(LibraryList::LikedPlaylists, None).unwrap();
    assert_eq!(liked.collections.len(), 1);
    let following = cloud.library(LibraryList::Following, None).unwrap();
    assert_eq!(following.artists[0].name, "Forss");
    assert_eq!(following.artists[0].description, None);
    assert_eq!(following.artists[0].location, None);
    let paths: Vec<String> = http.api().into_iter().map(|(_, url)| url).collect();
    assert_eq!(
        paths,
        [
            format!("/users/7/playlists?{FIRST}"),
            format!("/users/7/playlist_likes?{FIRST}"),
            format!("/users/7/followings?{FIRST}"),
        ]
    );
}

#[test]
fn only_the_accounts_own_private_playlist_is_opened_with_the_session() {
    let open = |id: u64, sharing: &str| {
        playlist(id, sharing).replace(
            r#""tracks":[]"#,
            &format!(
                r#""tracks":[{},{}]"#,
                track(10, "public"),
                track(11, "private")
            ),
        )
    };
    let (mut cloud, http) = signed_in(vec![
        page(&[playlist(1, "public"), playlist(2, "private")], None),
        open(1, "public"),
        open(2, "private"),
        open(2, "private"),
        open(2, "private"),
    ]);
    cloud.library(LibraryList::Playlists, None).unwrap();
    cloud
        .collection("https://soundcloud.com/nate/sets/Mix-1")
        .unwrap();
    let (_, tracks) = cloud
        .collection("https://soundcloud.com/nate/sets/mix-2")
        .unwrap();
    // The official player cannot play a private song, so it is not offered.
    assert_eq!(tracks.len(), 1);
    cloud
        .artist_tracks("https://soundcloud.com/nate/sets/Mix-2", None)
        .unwrap();
    cloud.account().sign_out();
    cloud
        .collection("https://soundcloud.com/nate/sets/Mix-2")
        .unwrap();
    let asked = http.api();
    let resolve =
        |id: u64| format!("/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fnate%2Fsets%2FMix-{id}");
    assert_eq!(asked[1], (false, resolve(1)));
    assert!(asked[2].0 && asked[2].1.starts_with("/playlists/2?client_id="));
    assert!(asked[3].0 && asked[3].1.starts_with("/playlists/2?client_id="));
    assert_eq!(asked[4], (false, resolve(2)), "signed out: asked as anyone");
}

#[test]
fn a_private_playlist_whose_songs_arrive_after_a_sign_out_is_thrown_away() {
    for paged in [false, true] {
        let stubs = playlist(2, "private").replace(r#""tracks":[]"#, r#""tracks":[{"id":10}]"#);
        let (mut cloud, http) = signed_in(vec![
            page(&[playlist(2, "private")], None),
            stubs,
            format!("[{}]", track(10, "public")),
        ]);
        cloud.library(LibraryList::Playlists, None).unwrap();
        let (account, seen) = (cloud.account(), Rc::clone(&http.seen));
        *http.during.borrow_mut() = Some(Box::new(move || {
            // Only once the playlist itself has arrived.
            if seen
                .borrow()
                .iter()
                .any(|(_, url)| url.contains("/playlists/2?"))
            {
                account.sign_out();
            }
        }));
        let link = "https://soundcloud.com/nate/sets/Mix-2";
        let failure = if paged {
            cloud.artist_tracks(link, None).unwrap_err()
        } else {
            cloud.collection(link).unwrap_err()
        };
        assert_eq!(failure.code, ErrorCode::SignedOut);
        assert_eq!(http.api().len(), 3);
    }
}

#[test]
fn a_private_playlists_secret_never_leaves_the_add_on_and_it_still_opens() {
    let secret = |sharing: &str| {
        playlist(2, sharing)
            .replace("sets/Mix-2", "sets/Mix-2/s-AbC123")
            .replace(
                r#""tracks":[]"#,
                &format!(r#""tracks":[{}]"#, track(10, "public")),
            )
    };
    let (mut cloud, http) = signed_in(vec![
        page(&[secret("private"), secret("public")], None),
        secret("private"),
    ]);
    let own = cloud.library(LibraryList::Playlists, None).unwrap();
    // Only a private playlist's link is read this way.
    assert_eq!(own.collections.len(), 1);
    let link = "https://soundcloud.com/nate/sets/Mix-2";
    assert_eq!(own.collections[0].permalink, link);
    let (opened, tracks) = cloud.collection(link).unwrap();
    assert_eq!((opened.permalink.as_str(), tracks.len()), (link, 1));
    let asked = http.api();
    assert!(asked[1].0 && asked[1].1.starts_with("/playlists/2?client_id="));
}

#[test]
fn a_cursor_of_another_list_or_account_or_a_made_up_one_is_refused_without_a_request() {
    let (mut cloud, http) = signed_in(Vec::new());
    for bad in [
        "",
        "likes",
        "likes~7~",
        "likes~8~offset=1",
        "likes~77~offset=1",
        "following~7~offset=1",
        "likedPlaylists~7~offset=1",
        "7~nate~offset=1",
        "likes~7~offset=1&_method=DELETE",
        "likes~7~offset=1&oauth_token=z",
    ] {
        let failure = cloud.library(LibraryList::Likes, Some(bad)).unwrap_err();
        assert_eq!(failure.code, ErrorCode::Unsupported, "{bad}");
    }
    assert!(http.seen.borrow().is_empty());
}

#[test]
fn a_pointer_that_cannot_be_followed_cuts_the_list_short_and_says_so() {
    for next in [
        "https://evil.test/users/7/followings?offset=1",
        "https://api-v2.soundcloud.com/users/8/followings?offset=1",
        "https://api-v2.soundcloud.com/users/7/followings?offset=1&oauth_token=z",
        "https://api-v2.soundcloud.com/users/7/followings?linked_partitioning=1&offset=0&limit=30",
        "",
    ] {
        let (mut cloud, _) = signed_in(vec![page(&[], Some(next))]);
        let got = cloud.library(LibraryList::Following, None).unwrap();
        assert_eq!((got.next, got.incomplete), (None, true), "{next}");
    }
}

#[test]
fn empty_pages_are_read_past_a_few_times_and_then_handed_on() {
    let next =
        |n: usize| format!("https://api-v2.soundcloud.com/users/7/followings?offset={n}&limit=30");
    let pages = (1..=MAX_EMPTY_REQUESTS)
        .map(|n| page(&[], Some(&next(n))))
        .collect();
    let (mut cloud, http) = signed_in(pages);
    let got = cloud.library(LibraryList::Following, None).unwrap();
    assert!(got.is_empty() && !got.incomplete);
    assert_eq!(got.next.as_deref(), Some("following~7~offset=4&limit=30"));
    assert_eq!(http.api().len(), MAX_EMPTY_REQUESTS);
}

#[test]
fn without_an_account_or_with_one_soundcloud_no_longer_takes_the_answer_is_signed_out() {
    let mut nobody = SoundCloud::new(Fake::default());
    let failure = nobody.library(LibraryList::Likes, None).unwrap_err();
    assert_eq!(failure.code, ErrorCode::SignedOut);

    // One 401 can be a web client id that ran out, so a fresh one is tried before the session is blamed.
    let http = Fake::new(vec![
        (401, String::new()),
        (200, HOME.to_owned()),
        (200, APP_JS.to_owned()),
        (401, String::new()),
    ]);
    let mut cloud = SoundCloud::new(http.clone());
    cloud.account().sign_in(session());
    let failure = cloud.library(LibraryList::Likes, None).unwrap_err();
    assert_eq!(failure.code, ErrorCode::SignedOut);
    assert_eq!(http.api().len(), 2);
    // The session itself is left alone: only Banana ends a sign-in.
    assert!(cloud.account().signed_in().is_some());

    for (status, code) in [
        (403, ErrorCode::Failed),
        (429, ErrorCode::RateLimited),
        (500, ErrorCode::Failed),
        (302, ErrorCode::Failed),
    ] {
        let mut cloud = SoundCloud::new(Fake::new(vec![(status, String::new())]));
        cloud.account().sign_in(session());
        let failure = cloud.library(LibraryList::Likes, None).unwrap_err();
        assert_eq!(failure.code, code, "{status}");
    }
}

#[test]
fn a_page_that_arrives_after_a_sign_out_or_another_sign_in_is_thrown_away() {
    for sign_in_again in [false, true] {
        let (mut cloud, http) = signed_in(vec![page(&[playlist(2, "private")], None)]);
        let account = cloud.account();
        *http.during.borrow_mut() = Some(Box::new(move || {
            account.sign_out();
            if sign_in_again {
                account.sign_in(session());
            }
        }));
        let failure = cloud.library(LibraryList::Playlists, None).unwrap_err();
        assert_eq!(failure.code, ErrorCode::SignedOut);
        let link = "https://soundcloud.com/nate/sets/Mix-2";
        assert!(cloud.account().private_set(None, Some(link)).is_none());
    }
}

#[test]
fn the_session_is_never_shown_when_the_account_is_printed() {
    let account = Account::default();
    account.sign_in(session());
    let shown = format!("{account:?} {:?}", session());
    assert!(
        !shown.contains(SECRET) && !shown.contains("Nate"),
        "{shown}"
    );
}
