//! Starts the built add-on executable and checks the stdio handshake and shutdown paths. No network call is made here:
//! only hello, shutdown, end of input and protocol violations are sent.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const HELLO_REPLY: &str = r#"{"type":"hello","protocol":1,"capabilities":["search","catalogSearch","resolve","browse","browseTracks","related","home"],"name":"SoundCloud (unofficial)"}"#;

const WINDOW_HELLO_REPLY: &str = r#"{"type":"hello","protocol":1,"capabilities":["search","catalogSearch","resolve","browse","browseTracks","related","account","library","home"],"name":"SoundCloud (unofficial)"}"#;

fn start() -> Child {
    Command::new(env!("CARGO_BIN_EXE_banana-soundcloud"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("add-on executable starts")
}

fn send(stdin: &mut ChildStdin, body: &str) {
    let bytes = body.as_bytes();
    stdin
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .unwrap();
    stdin.write_all(bytes).unwrap();
    stdin.flush().unwrap();
}

fn recv(stdout: &mut ChildStdout) -> String {
    let mut length = [0u8; 4];
    stdout.read_exact(&mut length).unwrap();
    let mut body = vec![0u8; u32::from_le_bytes(length) as usize];
    stdout.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
}

fn rest(stdout: &mut ChildStdout) -> Vec<u8> {
    let mut bytes = Vec::new();
    stdout.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn hello_is_answered_then_shutdown_exits_cleanly_with_no_more_output() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "shutdown exits with code 0");
    assert!(
        rest(&mut stdout).is_empty(),
        "nothing follows the hello frame"
    );
}

#[test]
fn account_frames_are_answered_when_the_host_offers_the_sign_in_window() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.2.0","signInWindow":true}"#,
    );
    assert_eq!(recv(&mut stdout), WINDOW_HELLO_REPLY);
    // Without an account there is nothing to list, and no request leaves the add-on.
    send(&mut stdin, r#"{"type":"library","id":9,"list":"likes"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":9,"code":"signedOut"}"#
    );
    // Before a token verifies, status and signIn say signed out and point back at the window.
    send(&mut stdin, r#"{"type":"account","id":1,"action":"status"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":1,"signedIn":false,"signInWindow":true}"#
    );
    send(&mut stdin, r#"{"type":"account","id":2,"action":"signIn"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":2,"signedIn":false,"signInWindow":true}"#
    );
    send(
        &mut stdin,
        r#"{"type":"account","id":3,"action":"signOut"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":3,"signedIn":false}"#
    );
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "shutdown exits with code 0");
    assert!(
        rest(&mut stdout).is_empty(),
        "nothing follows the last account answer"
    );
}

#[test]
fn artist_tracks_requests_are_routed_and_refused_before_any_network_call() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.3.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);
    // A link that is not a SoundCloud profile, and a cursor this add-on never made, are answered at once.
    send(
        &mut stdin,
        r#"{"type":"artistTracks","id":1,"ref":"https://evil.test/x"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":1,"code":"unsupported"}"#
    );
    send(
        &mut stdin,
        r#"{"type":"artistTracks","id":2,"ref":"https://soundcloud.com/uploader","cursor":"not-ours"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":2,"code":"unsupported"}"#
    );
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(rest(&mut stdout).is_empty());
}

#[test]
fn end_of_input_after_hello_exits_cleanly() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "stdin EOF exits with code 0");
    assert!(rest(&mut stdout).is_empty());
}

#[test]
fn a_request_before_hello_or_with_unknown_fields_is_refused_without_an_answer() {
    // First frame is not hello.
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    assert!(!child.wait().unwrap().success());
    assert!(
        rest(&mut stdout).is_empty(),
        "no protocol frame after a bad start"
    );

    // Unknown field on a search after a good hello.
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);
    send(
        &mut stdin,
        r#"{"type":"search","id":1,"query":"anything","extra":1}"#,
    );
    drop(stdin);
    assert!(
        !child.wait().unwrap().success(),
        "a malformed host frame ends the process"
    );
    assert!(
        rest(&mut stdout).is_empty(),
        "the bad request got no answer"
    );
}

/// A clean Windows has no Visual C++ runtime, and a program that needs it does not start there. `RUSTFLAGS` in the
/// environment replaces `.cargo/config.toml`, so the finished program is what counts.
#[cfg(windows)]
#[test]
fn the_program_needs_no_visual_c_runtime() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_banana-soundcloud")).unwrap();
    let needs = |name: &[u8]| {
        program
            .windows(name.len())
            .any(|bytes| bytes.eq_ignore_ascii_case(name))
    };
    assert!(needs(b"kernel32.dll"), "the names can be found");
    assert!(!needs(b"vcruntime140"));
    assert!(!needs(b"msvcp140"));
}

/// The same for a Mac: a library from anywhere but macOS, such as Homebrew, is missing on most of them.
#[cfg(target_os = "macos")]
#[test]
fn the_program_needs_only_the_libraries_of_macos() {
    let listed = Command::new("/usr/bin/otool")
        .arg("-L")
        .arg(env!("CARGO_BIN_EXE_banana-soundcloud"))
        .output()
        .expect("otool, from Apple's command line tools");
    let listed = String::from_utf8(listed.stdout).unwrap();
    // The first line names the program itself.
    let libraries: Vec<&str> = listed.lines().skip(1).map(str::trim).collect();
    assert!(
        libraries
            .iter()
            .any(|library| library.starts_with("/usr/lib/libSystem.")),
        "the names can be found"
    );
    for library in libraries {
        assert!(
            library.starts_with("/usr/lib/") || library.starts_with("/System/Library/"),
            "{library}"
        );
    }
}
