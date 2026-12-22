//! banana-soundcloud: stdio add-on for Banana. Speaks the length-prefixed JSON protocol on stdin and stdout.
//! Only protocol frames go to stdout. Logs, if any, go to stderr, which the host discards.

use banana_soundcloud::protocol::{
    AccountAction, AccountToken, AddonMessage, CAPABILITIES, ErrorCode, FEATURES_ENV, FrameError,
    FrameReader, HostMessage, MAX_TO_ADDON, PROTOCOL, decode_host, encode_frame, reads_track_dates,
    write_frame,
};
use banana_soundcloud::soundcloud::{Failure, RealHttp, SoundCloud, verify_web_session};
use std::io::{self, BufReader, BufWriter, Write};
use std::process::ExitCode;
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::Duration;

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
    // The account capability is offered only when this host said it supports the sign-in window, so older hosts
    // without the hello flag keep today's search-only behavior and never see an account answer.
    let hello = AddonMessage::Hello {
        protocol: PROTOCOL,
        capabilities: CAPABILITIES
            .iter()
            .filter(|c| **c != "account" || host_offers_window)
            .map(|c| c.to_string())
            .collect(),
        name: Some(NAME.into()),
    };
    send(&mut *writer.lock().expect("stdout writer"), &hello)?;

    let cloud = SoundCloud::new(RealHttp::default());
    let mut search_cloud = cloud.share();
    let search_writer = Arc::clone(&writer);
    // Banana matches replies by id, so browse and account replies can pass a running search.
    // Keep the search backlog bounded even if the caller does not enforce its own limit.
    let (searches, pending) = mpsc::sync_channel::<(u32, String)>(8);
    thread::Builder::new()
        .name("soundcloud-search".into())
        .spawn(move || {
            // A failed warmup leaves discovery to the next request. Its short budget keeps a
            // search received immediately after hello within Banana's answer timeout.
            let _ = search_cloud.warm_client_id(Duration::from_secs(2));
            for (id, query) in pending {
                let answer = match search_cloud.search(&query) {
                    Ok(tracks) => AddonMessage::Results { id, tracks },
                    Err(failure) => failure.into_message(id),
                };
                if send(&mut *search_writer.lock().expect("stdout writer"), &answer).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("start search worker: {error}"))?;
    let general_writer = Arc::clone(&writer);
    let (requests, general) = mpsc::sync_channel::<HostMessage>(8);
    thread::Builder::new()
        .name("soundcloud-browse".into())
        .spawn(move || {
            if let Err(error) = serve_general(general, cloud, host_offers_window, &general_writer) {
                eprintln!("banana-soundcloud: {error}");
            }
        })
        .map_err(|error| format!("start browse worker: {error}"))?;

    while let Some(frame) = reader.next_frame().map_err(read_error)? {
        match decode_host(&frame).map_err(|_| "malformed host message".to_string())? {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
            HostMessage::Search { id, query } => match searches.try_send((id, query)) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    let answer = Failure::code(ErrorCode::Failed).into_message(id);
                    send(&mut *writer.lock().expect("stdout writer"), &answer)?;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("search worker stopped".into());
                }
            },
            other => requests.try_send(other).map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "browse worker queue is full",
                mpsc::TrySendError::Disconnected(_) => "browse worker stopped",
            })?,
        }
    }
    Ok(())
}

fn serve_general(
    requests: mpsc::Receiver<HostMessage>,
    mut cloud: SoundCloud<RealHttp>,
    host_offers_window: bool,
    writer: &Mutex<BufWriter<io::Stdout>>,
) -> Result<(), String> {
    // The verified session lasts only for this run. The token zeroizes on drop and is never written anywhere.
    let mut session: Option<(AccountToken, Option<String>)> = None;
    let signed_out = |host_offers_window: bool| AddonMessage::Account {
        id: 0,
        signed_in: false,
        display: None,
        sign_in_window: host_offers_window,
    };
    for message in requests {
        let answer = match message {
            HostMessage::Account { id, action } => match action {
                AccountAction::Status | AccountAction::SignIn => match &session {
                    Some((_, display)) => AddonMessage::Account {
                        id,
                        signed_in: true,
                        display: display.clone(),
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
                    session = None;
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
                        session = Some((token, display.clone()));
                        AddonMessage::Account {
                            id,
                            signed_in: true,
                            display,
                            sign_in_window: false,
                        }
                    }
                    Ok(_) => {
                        session = None;
                        let mut answer = signed_out(host_offers_window);
                        if let AddonMessage::Account { id: slot, .. } = &mut answer {
                            *slot = id;
                        }
                        answer
                    }
                    Err(failure) => failure.into_message(id),
                }
            }
            HostMessage::Hello { .. } | HostMessage::Shutdown | HostMessage::Search { .. } => {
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
        send(&mut *writer.lock().expect("stdout writer"), &answer)?;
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

fn send(writer: &mut impl Write, message: &AddonMessage) -> Result<(), String> {
    let undated;
    let message = if *TRACK_DATES {
        message
    } else {
        undated = message.clone().without_track_dates();
        &undated
    };
    let frame = encode_frame(message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(writer, &frame).map_err(|error| format!("write frame: {error}"))
}
