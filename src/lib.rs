//! SoundCloud add-on for Banana: protocol frames and the SoundCloud web search client.
//!
//! This crate is standalone. It shares no code with banana-music/banana; the protocol mirrors `docs/addons.md` in the
//! host repository and is checked against golden frames in the tests.

pub mod home;
pub mod library;
pub mod protocol;
pub mod soundcloud;
