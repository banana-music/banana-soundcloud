//! banana-soundcloud: stdio add-on for Banana. Speaks the length-prefixed JSON protocol on stdin and stdout.
//! Only protocol frames go to stdout. Logs, if any, go to stderr, which the host discards.

use banana_soundcloud::library::{Account, Session};
use banana_soundcloud::protocol::{
    AccountAction, AddonMessage, CAPABILITIES, ErrorCode, FEATURES_ENV, FrameError, FrameReader,
    HomeShelf, HostMessage, LibraryList, MAX_TO_ADDON, PROTOCOL, decode_host, encode_frame,
    reads_track_dates, write_frame,
};
use banana_soundcloud::soundcloud::{
    CatalogSearch, Failure, Http, OPERATION_BUDGET, RealHttp, SoundCloud, verify_web_session,
};
use std::io::{self, BufReader, BufWriter, Write};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const NAME: &str = "SoundCloud (unofficial)";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("banana-soundcloud: {reason}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = FrameReader::new(BufReader::new(stdin.lock()), MAX_TO_ADDON);
    let writer = Arc::new(Mutex::new(BufWriter::new(stdout)));

    let first = reader
        .next_frame()
        .map_err(read_error)?
        .ok_or("input ended before hello")?;
    let host_offers_window = match decode_host(&first).map_err(|_| "malformed hello".to_string())? {
        HostMessage::Hello {
            protocol,
            sign_in_window,
            ..
        } if protocol == PROTOCOL => sign_in_window,
        HostMessage::Hello { protocol, .. } => {
            return Err(format!("host protocol {protocol} is not supported"));
        }
        _ => return Err("expected hello before any request".into()),
    };
    // The account and its library are offered only when this host said it supports the sign-in window, so older hosts
    // without the hello flag keep today's search-only behavior and never see an account answer.
    let hello = AddonMessage::Hello {
        protocol: PROTOCOL,
        capabilities: CAPABILITIES
            .iter()
            .filter(|c| !matches!(**c, "account" | "library") || host_offers_window)
            .map(|c| c.to_string())
            .collect(),
        name: Some(NAME.into()),
    };
    send(&writer, &hello)?;

    let cloud = SoundCloud::new(RealHttp::default());
    let account = cloud.account();
    let mut searches = start_search_workers(&cloud, &writer)?;
    // The account's lists and Home have a worker of their own, so neither holds up a page the user opens or a sign-out.
    // It takes one request at a time.
    let mut list_cloud = cloud.share();
    let list_writer = Arc::clone(&writer);
    let (lists, wanted) = mpsc::sync_channel::<(u32, Listing)>(16);
    thread::Builder::new()
        .name("soundcloud-library".into())
        .spawn(move || {
            for (id, listing) in wanted {
                let answer = match listing {
                    Listing::Library(list, cursor) => list_cloud
                        .library(list, cursor.as_deref())
                        .map(|page| AddonMessage::Library {
                            id,
                            tracks: page.tracks,
                            collections: page.collections,
                            artists: page.artists,
                            next: page.next,
                            incomplete: page.incomplete,
                        }),
                    Listing::Home(shelf) => list_cloud.home(shelf).map(|page| AddonMessage::Home {
                        id,
                        tracks: page.tracks,
                        rows: page.rows,
                    }),
                }
                .unwrap_or_else(|failure| failure.into_message(id));
                if send(&list_writer, &answer).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("start library worker: {error}"))?;
    let general_writer = Arc::clone(&writer);
    let general_account = account.clone();
    let (requests, general) = mpsc::sync_channel::<HostMessage>(8);
    thread::Builder::new()
        .name("soundcloud-browse".into())
        .spawn(move || {
            if let Err(error) = serve_general(
                general,
                cloud,
                &general_account,
                host_offers_window,
                &general_writer,
            ) {
                eprintln!("banana-soundcloud: {error}");
            }
        })
        .map_err(|error| format!("start browse worker: {error}"))?;

    while let Some(frame) = reader.next_frame().map_err(read_error)? {
        match decode_host(&frame).map_err(|_| "malformed host message".to_string())? {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
            HostMessage::Search { id, query } => searches.tracks(id, query, &writer)?,
            HostMessage::CatalogSearch { id, query } => searches.catalog(id, query, &writer)?,
            HostMessage::Library { id, list, cursor } => {
                send_listing(&lists, id, Listing::Library(list, cursor), &writer)?;
            }
            HostMessage::Home { id, shelf } => {
                send_listing(&lists, id, Listing::Home(shelf), &writer)?;
            }
            HostMessage::Account {
                id,
                action: AccountAction::SignOut,
            } => {
                // The session goes at once, also while the browse worker is still busy with a page.
                account.sign_out();
                send_general(
                    &requests,
                    HostMessage::Account {
                        id,
                        action: AccountAction::SignOut,
                    },
                    &writer,
                )?;
            }
            other => send_general(&requests, other, &writer)?,
        }
    }
    Ok(())
}

/// What the list worker is asked for.
enum Listing {
    Library(LibraryList, Option<String>),
    Home(HomeShelf),
}

/// Hands a request to the list worker, and answers it as failed when too many wait already.
fn send_listing(
    lists: &mpsc::SyncSender<(u32, Listing)>,
    id: u32,
    listing: Listing,
    writer: &Mutex<impl Write>,
) -> Result<(), String> {
    match lists.try_send((id, listing)) {
        Ok(()) => Ok(()),
        Err(mpsc::TrySendError::Full(_)) => {
            send(writer, &Failure::code(ErrorCode::Failed).into_message(id))
        }
        Err(mpsc::TrySendError::Disconnected(_)) => Err("library worker stopped".into()),
    }
}

/// Hands a request to the browse worker. With its queue full, as on a very slow connection, the request is answered as
/// failed and the ones before it go on.
fn send_general(
    requests: &mpsc::SyncSender<HostMessage>,
    message: HostMessage,
    writer: &Mutex<impl Write>,
) -> Result<(), String> {
    let refused = match requests.try_send(message) {
        Ok(()) => return Ok(()),
        Err(mpsc::TrySendError::Full(refused)) => refused,
        Err(mpsc::TrySendError::Disconnected(_)) => return Err("browse worker stopped".into()),
    };
    match refused {
        // A sign-in that waits in the queue would undo a sign-out that is left out. Ending forgets both.
        HostMessage::Account {
            action: AccountAction::SignOut,
            ..
        } => Err("browse worker queue is full at a sign-out".into()),
        HostMessage::Search { id, .. }
        | HostMessage::CatalogSearch { id, .. }
        | HostMessage::AccountToken { id, .. }
        | HostMessage::Account { id, .. }
        | HostMessage::Resolve { id, .. }
        | HostMessage::Artist { id, .. }
        | HostMessage::Collection { id, .. }
        | HostMessage::Related { id, .. }
        | HostMessage::ArtistTracks { id, .. }
        | HostMessage::Library { id, .. }
        | HostMessage::Home { id, .. } => {
            send(writer, &Failure::code(ErrorCode::Failed).into_message(id))
        }
        HostMessage::Hello { .. } | HostMessage::Shutdown => Ok(()),
    }
}

const CATALOG_TRACK_WAIT: Duration = Duration::from_millis(1500);

#[derive(Default)]
struct TrackTurn {
    done: Mutex<bool>,
    finished: Condvar,
}

impl TrackTurn {
    fn wait(&self, deadline: Instant) {
        let done = self.done.lock().expect("track turn");
        let _wait = self
            .finished
            .wait_timeout_while(
                done,
                deadline.saturating_duration_since(Instant::now()),
                |done| !*done,
            )
            .expect("track turn");
    }

    fn finish(&self) {
        *self.done.lock().expect("track turn") = true;
        self.finished.notify_all();
    }
}

// Track requests run in order. The latest accepted turn covers both running and queued work.
struct SearchLanes {
    tracks: mpsc::SyncSender<SearchRequest>,
    catalog_ready: mpsc::SyncSender<()>,
    catalog_pending: Arc<Mutex<Option<SearchRequest>>>,
    latest_track: Option<Arc<TrackTurn>>,
}

impl SearchLanes {
    fn tracks(&mut self, id: u32, query: String, writer: &Mutex<impl Write>) -> Result<(), String> {
        let turn = Arc::new(TrackTurn::default());
        if dispatch_search(&self.tracks, id, query, Some(Arc::clone(&turn)), writer)? {
            self.latest_track = Some(turn);
        }
        Ok(())
    }

    fn catalog(&self, id: u32, query: String, writer: &Mutex<impl Write>) -> Result<(), String> {
        let superseded = {
            let mut pending = self.catalog_pending.lock().expect("pending catalog");
            let received = Instant::now();
            let superseded = pending.replace(SearchRequest {
                id,
                query,
                deadline: received + OPERATION_BUDGET,
                received,
                track_turn: self.latest_track.clone(),
            });
            match self.catalog_ready.try_send(()) {
                Ok(()) | Err(mpsc::TrySendError::Full(())) => superseded,
                Err(mpsc::TrySendError::Disconnected(())) => {
                    return Err("catalog worker stopped".into());
                }
            }
        };
        if let Some(request) = superseded {
            send(
                writer,
                &Failure::code(ErrorCode::Failed).into_message(request.id),
            )?;
        }
        Ok(())
    }
}

struct SearchRequest {
    id: u32,
    query: String,
    deadline: Instant,
    received: Instant,
    track_turn: Option<Arc<TrackTurn>>,
}

fn start_search_workers<H, W>(
    cloud: &SoundCloud<H>,
    writer: &Arc<Mutex<W>>,
) -> Result<SearchLanes, String>
where
    H: Http + Clone + Send + 'static,
    W: Write + Send + 'static,
{
    let track_cloud = cloud.share();
    let tracks = start_search_worker("soundcloud-search", 8, writer, move |pending, writer| {
        // Warm the shared client id before the first track request.
        let _ = track_cloud.warm_client_id(Duration::from_secs(2));
        serve_track_searches(pending, writer, |request| {
            track_cloud
                .search_until(&request.query, request.deadline)
                .map(|tracks| AddonMessage::Results {
                    id: request.id,
                    tracks,
                })
        });
    })?;
    let catalog_cloud = cloud.share();
    let catalog =
        CatalogSearch::new(cloud).map_err(|error| format!("start catalog endpoint: {error}"))?;
    let catalog_pending = Arc::new(Mutex::new(None::<SearchRequest>));
    let pending = Arc::clone(&catalog_pending);
    let worker_writer = Arc::clone(writer);
    let (catalog_ready, ready) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("soundcloud-catalog".into())
        .spawn(move || {
            for () in ready {
                let request = pending.lock().expect("pending catalog").take();
                let Some(request) = request else { continue };
                if let Some(turn) = &request.track_turn {
                    turn.wait(request.received + CATALOG_TRACK_WAIT);
                }
                let answer = catalog
                    .search(&catalog_cloud, request.id, &request.query, request.deadline)
                    .unwrap_or_else(|failure| failure.into_message(request.id));
                if send(&worker_writer, &answer).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("start soundcloud-catalog worker: {error}"))?;
    Ok(SearchLanes {
        tracks,
        catalog_ready,
        catalog_pending,
        latest_track: None,
    })
}

fn start_search_worker<W: Write + Send + 'static>(
    name: &str,
    capacity: usize,
    writer: &Arc<Mutex<W>>,
    run: impl FnOnce(mpsc::Receiver<SearchRequest>, &Mutex<W>) + Send + 'static,
) -> Result<mpsc::SyncSender<SearchRequest>, String> {
    let (requests, pending) = mpsc::sync_channel(capacity);
    let writer = Arc::clone(writer);
    thread::Builder::new()
        .name(name.into())
        .spawn(move || run(pending, &writer))
        .map_err(|error| format!("start {name} worker: {error}"))?;
    Ok(requests)
}

fn serve_track_searches(
    pending: mpsc::Receiver<SearchRequest>,
    writer: &Mutex<impl Write>,
    answer: impl Fn(&SearchRequest) -> Result<AddonMessage, Failure>,
) {
    for request in pending {
        let message = answer(&request).unwrap_or_else(|failure| failure.into_message(request.id));
        let sent = send(writer, &message);
        if let Some(turn) = request.track_turn {
            turn.finish();
        }
        if sent.is_err() {
            break;
        }
    }
}

fn dispatch_search(
    lane: &mpsc::SyncSender<SearchRequest>,
    id: u32,
    query: String,
    track_turn: Option<Arc<TrackTurn>>,
    writer: &Mutex<impl Write>,
) -> Result<bool, String> {
    let received = Instant::now();
    let request = SearchRequest {
        id,
        query,
        deadline: received + OPERATION_BUDGET,
        received,
        track_turn,
    };
    match lane.try_send(request) {
        Ok(()) => Ok(true),
        Err(mpsc::TrySendError::Full(_)) => {
            send(writer, &Failure::code(ErrorCode::Failed).into_message(id))?;
            Ok(false)
        }
        Err(mpsc::TrySendError::Disconnected(_)) => Err("search worker stopped".into()),
    }
}

fn serve_general(
    requests: mpsc::Receiver<HostMessage>,
    mut cloud: SoundCloud<RealHttp>,
    account: &Account,
    host_offers_window: bool,
    writer: &Mutex<BufWriter<io::Stdout>>,
) -> Result<(), String> {
    // The verified session lasts only for this run, in `account`. The token zeroizes on drop and is never written anywhere.
    let signed_out = |host_offers_window: bool| AddonMessage::Account {
        id: 0,
        signed_in: false,
        display: None,
        sign_in_window: host_offers_window,
    };
    for message in requests {
        let answer = match message {
            HostMessage::Account { id, action } => match action {
                AccountAction::Status | AccountAction::SignIn => match account.signed_in() {
                    Some(display) => AddonMessage::Account {
                        id,
                        signed_in: true,
                        display,
                        sign_in_window: false,
                    },
                    None => {
                        let mut answer = signed_out(host_offers_window);
                        if let AddonMessage::Account { id: slot, .. } = &mut answer {
                            *slot = id;
                        }
                        answer
                    }
                },
                AccountAction::SignOut => {
                    account.sign_out();
                    let mut answer = signed_out(false);
                    if let AddonMessage::Account { id: slot, .. } = &mut answer {
                        *slot = id;
                    }
                    answer
                }
            },
            // The token is checked against api-v2.soundcloud.com/me and kept for the run only when SoundCloud
            // confirms it. A rejected session answers signed out; any other failure keeps the session as it was.
            HostMessage::AccountToken { id, token } => {
                match verify_web_session(&token, std::time::Duration::from_secs(10)) {
                    Ok(check) if check.signed_in => {
                        let display = check.display.clone();
                        account.sign_in(Session::new(token, check.user_id, display.clone()));
                        AddonMessage::Account {
                            id,
                            signed_in: true,
                            display,
                            sign_in_window: false,
                        }
                    }
                    Ok(_) => {
                        account.sign_out();
                        let mut answer = signed_out(host_offers_window);
                        if let AddonMessage::Account { id: slot, .. } = &mut answer {
                            *slot = id;
                        }
                        answer
                    }
                    Err(failure) => failure.into_message(id),
                }
            }
            HostMessage::Hello { .. }
            | HostMessage::Shutdown
            | HostMessage::Search { .. }
            | HostMessage::CatalogSearch { .. }
            | HostMessage::Library { .. }
            | HostMessage::Home { .. } => {
                unreachable!("the frame reader handles these messages")
            }
            HostMessage::Resolve { id, url } => match cloud.resolve(&url) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => failure.into_message(id),
            },
            HostMessage::Artist { id, target } => match cloud.artist(&target) {
                Ok((artist, tracks, collections)) => AddonMessage::Artist {
                    id,
                    artist,
                    tracks,
                    collections,
                },
                Err(failure) => failure.into_message(id),
            },
            HostMessage::Related { id, target } => match cloud.related(&target) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => failure.into_message(id),
            },
            HostMessage::ArtistTracks { id, target, cursor } => {
                match cloud.artist_tracks(&target, cursor.as_deref()) {
                    Ok(page) => AddonMessage::ArtistTracks {
                        id,
                        tracks: page.tracks,
                        next: page.next,
                        incomplete: page.incomplete,
                    },
                    Err(failure) => failure.into_message(id),
                }
            }
            HostMessage::Collection { id, target } => match cloud.collection(&target) {
                Ok((collection, tracks)) => AddonMessage::Collection {
                    id,
                    collection,
                    tracks,
                },
                Err(failure) => failure.into_message(id),
            },
        };
        send(writer, &answer)?;
    }
    Ok(())
}

fn read_error(error: FrameError) -> String {
    format!("input frame: {error}")
}

/// Whether this Banana reads the days of a track. It says so in a variable, because released add-ons refuse a new field in
/// `hello`, and it stops an add-on that sends a field it does not know.
static TRACK_DATES: LazyLock<bool> =
    LazyLock::new(|| reads_track_dates(std::env::var(FEATURES_ENV).ok().as_deref()));

fn send(writer: &Mutex<impl Write>, message: &AddonMessage) -> Result<(), String> {
    let undated;
    let message = if *TRACK_DATES {
        message
    } else {
        undated = message.clone().without_track_dates();
        &undated
    };
    let frame = encode_frame(message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(&mut *writer.lock().expect("stdout writer"), &frame)
        .map_err(|error| format!("write frame: {error}"))
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use banana_soundcloud::protocol::{AccountToken, decode_addon};
    use banana_soundcloud::soundcloud::{HOME_URL, HttpError, HttpResponse};

    #[derive(Clone)]
    struct MockHttp {
        blocked: &'static str,
        gate: Arc<(Mutex<bool>, Condvar)>,
        entered: mpsc::Sender<()>,
        catalog_started: mpsc::Sender<()>,
    }

    impl Http for MockHttp {
        fn get(
            &self,
            url: &str,
            _: Duration,
            _: &str,
            _: usize,
        ) -> Result<HttpResponse, HttpError> {
            if url.contains("/search/") && !url.contains("/search/tracks?") {
                let _ = self.catalog_started.send(());
            }
            if !self.blocked.is_empty() && url.contains(self.blocked) {
                let _ = self.entered.send(());
                let (lock, wake) = &*self.gate;
                let _guard = wake
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(8), |released| {
                        !*released
                    })
                    .unwrap();
            }
            let body = if url == HOME_URL {
                "client_id:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            } else {
                r#"{"collection":[]}"#
            };
            Ok(HttpResponse {
                status: 200,
                retry_after: None,
                body: body.as_bytes().to_vec(),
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

    struct FrameSink(mpsc::Sender<AddonMessage>);

    impl Write for FrameSink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let answer = decode_addon(&bytes[4..]).expect("complete add-on frame");
            self.0.send(answer).map_err(io::Error::other)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Harness {
        lanes: SearchLanes,
        writer: Arc<Mutex<FrameSink>>,
        answers: mpsc::Receiver<AddonMessage>,
        entered: mpsc::Receiver<()>,
        catalog_started: mpsc::Receiver<()>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Harness {
        fn new(blocked: &'static str) -> Self {
            let (frames, answers) = mpsc::channel();
            let (entered_tx, entered) = mpsc::channel();
            let (catalog_tx, catalog_started) = mpsc::channel();
            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let cloud = SoundCloud::new(MockHttp {
                blocked,
                gate: Arc::clone(&gate),
                entered: entered_tx,
                catalog_started: catalog_tx,
            });
            let writer = Arc::new(Mutex::new(FrameSink(frames)));
            let lanes = start_search_workers(&cloud, &writer).unwrap();
            Self {
                lanes,
                writer,
                answers,
                entered,
                catalog_started,
                gate,
            }
        }

        fn tracks(&mut self, id: u32) {
            self.lanes.tracks(id, "inoqx".into(), &self.writer).unwrap();
        }

        fn catalog(&self, id: u32) {
            self.lanes
                .catalog(id, "inoqx".into(), &self.writer)
                .unwrap();
        }

        fn next(&self) -> AddonMessage {
            self.answers
                .recv_timeout(Duration::from_secs(6))
                .expect("reply")
        }

        fn release(&self) {
            let (lock, wake) = &*self.gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.release();
        }
    }

    #[test]
    fn a_page_that_finds_the_queue_full_fails_and_the_add_on_goes_on() {
        let (frames, answers) = mpsc::channel();
        let writer = Mutex::new(FrameSink(frames));
        let (requests, pending) = mpsc::sync_channel(1);
        let page = |id| HostMessage::Artist {
            id,
            target: "https://soundcloud.com/artist".into(),
        };
        for id in [1, 2] {
            send_general(&requests, page(id), &writer).unwrap();
        }
        assert!(matches!(
            answers.try_recv(),
            Ok(AddonMessage::Error { id: 2, .. })
        ));
        assert!(matches!(
            pending.try_recv(),
            Ok(HostMessage::Artist { id: 1, .. })
        ));
        assert!(answers.try_recv().is_err(), "one answer");

        // A sign-out is never left out: a sign-in before it in the queue would win.
        send_general(&requests, page(4), &writer).unwrap();
        let sign_out = HostMessage::Account {
            id: 5,
            action: AccountAction::SignOut,
        };
        assert!(send_general(&requests, sign_out, &writer).is_err());
        assert!(answers.try_recv().is_err());
        drop(pending);
        assert!(send_general(&requests, page(3), &writer).is_err());
    }

    #[test]
    fn a_third_catalog_query_replaces_the_second_while_the_first_runs() {
        let h = Harness::new("/search/albums?");
        h.catalog(1);
        h.entered.recv_timeout(Duration::from_secs(6)).unwrap();
        h.catalog(2);
        h.catalog(3);
        assert!(matches!(h.next(), AddonMessage::Error { id: 2, .. }));
        h.release();
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 1, .. }));
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 3, .. }));
        assert!(matches!(
            h.answers.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    #[test]
    fn tracks_reply_while_catalog_hangs_and_a_late_endpoint_cannot_reply_twice() {
        let mut h = Harness::new("/search/albums?");
        let start = Instant::now();
        h.catalog(8);
        h.entered.recv_timeout(Duration::from_secs(6)).unwrap();
        h.tracks(7);
        assert!(matches!(h.next(), AddonMessage::Results { id: 7, .. }));
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 8, .. }));
        assert!(start.elapsed() >= Duration::from_secs(2));
        h.release();
        assert!(matches!(
            h.answers.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    #[test]
    fn the_track_wait_cap_releases_catalog_while_tracks_are_still_blocked() {
        let mut h = Harness::new("/search/tracks?");
        h.tracks(7);
        let start = Instant::now();
        h.catalog(8);
        h.entered.recv_timeout(Duration::from_secs(6)).unwrap();
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 8, .. }));
        assert!(start.elapsed() >= CATALOG_TRACK_WAIT);
        h.release();
        assert!(matches!(h.next(), AddonMessage::Results { id: 7, .. }));
    }

    #[test]
    fn catalog_waits_for_tracks_registered_at_dispatch() {
        let mut h = Harness::new("/search/tracks?");
        h.tracks(7);
        h.catalog(8);
        h.entered.recv_timeout(Duration::from_secs(6)).unwrap();
        assert!(matches!(
            h.catalog_started.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        h.release();
        assert!(matches!(h.next(), AddonMessage::Results { id: 7, .. }));
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 8, .. }));
    }

    #[test]
    fn catalog_can_reply_without_a_track_search() {
        let h = Harness::new("");
        h.catalog(8);
        assert!(matches!(h.next(), AddonMessage::Catalog { id: 8, .. }));
    }

    #[test]
    fn no_catalog_endpoint_finishing_before_cutoff_returns_failed_once() {
        let h = Harness::new("/search/");
        h.catalog(8);
        for _ in 0..3 {
            h.entered.recv_timeout(Duration::from_secs(6)).unwrap();
        }
        assert!(matches!(
            h.next(),
            AddonMessage::Error {
                id: 8,
                code: ErrorCode::Failed,
                ..
            }
        ));
        h.release();
        assert!(matches!(
            h.answers.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }
}
