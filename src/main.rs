//! banana-soundcloud: stdio add-on for Banana. Speaks the length-prefixed JSON protocol on stdin and stdout.
//! Only protocol frames go to stdout. Logs, if any, go to stderr, which the host discards.

use banana_soundcloud::protocol::{
    AccountAction, AccountToken, AddonMessage, CAPABILITIES, FrameError, FrameReader, HostMessage,
    MAX_TO_ADDON, PROTOCOL, decode_host, encode_frame, write_frame,
};
use banana_soundcloud::soundcloud::{RealHttp, SoundCloud};
use std::io::{self, BufReader, BufWriter, Write};
use std::process::ExitCode;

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

use banana_soundcloud::soundcloud::verify_web_session;

fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = FrameReader::new(BufReader::new(stdin.lock()), MAX_TO_ADDON);
    let mut writer = BufWriter::new(stdout.lock());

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
    send(&mut writer, &hello)?;

    let mut cloud = SoundCloud::new(RealHttp);
    // The verified session lasts only for this run. The token zeroizes on drop and is never written anywhere.
    let mut session: Option<(AccountToken, Option<String>)> = None;
    let signed_out = |host_offers_window: bool| AddonMessage::Account {
        id: 0,
        signed_in: false,
        display: None,
        sign_in_window: host_offers_window,
    };
    loop {
        let Some(frame) = reader.next_frame().map_err(read_error)? else {
            // Standard input closed: the host is gone, so exit cleanly.
            return Ok(());
        };
        let message = decode_host(&frame).map_err(|_| "malformed host message".to_string())?;
        let answer = match message {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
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
            HostMessage::Search { id, query } => match cloud.search(&query) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => failure.into_message(id),
            },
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
            HostMessage::Collection { id, target } => match cloud.collection(&target) {
                Ok((collection, tracks)) => AddonMessage::Collection {
                    id,
                    collection,
                    tracks,
                },
                Err(failure) => failure.into_message(id),
            },
        };
        send(&mut writer, &answer)?;
    }
}

fn read_error(error: FrameError) -> String {
    format!("input frame: {error}")
}

fn send(writer: &mut impl Write, message: &AddonMessage) -> Result<(), String> {
    let frame = encode_frame(message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(writer, &frame).map_err(|error| format!("write frame: {error}"))
}
