//! Optional live checks. Ignored by default and never run in CI; they talk to SoundCloud's public web pages.
//!   cargo test --locked -- --ignored live_search_returns_tracks

use banana_soundcloud::soundcloud::{RealHttp, SoundCloud};

#[test]
#[ignore]
fn live_search_returns_tracks() {
    let mut cloud = SoundCloud::new(RealHttp::default());
    match cloud.search("daft punk") {
        Ok(tracks) => {
            assert!(!tracks.is_empty(), "live search returned no tracks");
            assert!(tracks.len() <= 50);
            for track in &tracks {
                assert!(track.permalink.starts_with("https://soundcloud.com/"));
                assert!(!track.title.trim().is_empty() && !track.artist.trim().is_empty());
            }
            assert!(cloud.cached_client_id().is_some());
        }
        Err(failure) => panic!(
            "live search failed: {:?} retryAfterMs={:?}",
            failure.code, failure.retry_after_ms
        ),
    }
}
