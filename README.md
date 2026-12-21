Using this code to connect to SoundCloud's API is probably forbidden by them. Use at your own risk.

# Banana SoundCloud add-on (unofficial)

An optional add-on for [Banana](https://github.com/banana-music/banana) that searches SoundCloud and resolves pasted SoundCloud track links without an account and without a user API key. It is unofficial, not endorsed by SoundCloud, and off until you turn it on in Banana's Settings.

## What it does

- `search`: turns a query of 1 to 120 bytes into up to 50 tracks. Each track carries its title, uploader, optional album and duration, a canonical public `https://soundcloud.com/<owner>/<slug>` permalink, and artwork when SoundCloud's own cover image is available.
- `resolve`: takes a pasted public SoundCloud track link (with or without `https://`, `www.` or `m.`, extra query text or a trailing slash) or an `on.soundcloud.com` share link, and returns that one track. Playlists, profiles and other sites are refused with `unsupported`.
- Tracks missing a title, uploader or valid track permalink are dropped, so no result ever has a blank credit or a link Banana would refuse.

### No audio

The add-on handles no audio and scrapes no stream URLs. It only returns metadata. Banana plays every result through SoundCloud's official Widget at the original permalink, so the uploader keeps the play and credit and SoundCloud's mark stays on the song.

### How search reaches SoundCloud

The add-on reads SoundCloud's public web player `client_id` at runtime from `soundcloud.com` and its own JS assets, keeps it in memory only, and asks `api-v2.soundcloud.com` for search results. It refreshes that id once on a `401` or `403`. Nothing is written to disk; no account, token or key from you is used. SoundCloud can change or block this public web path at any time, and that is part of the risk above.

### Protocol

The add-on speaks the Banana add-on protocol on stdin and stdout: 4-byte little-endian length and UTF-8 JSON, host frames at most 64 KiB and add-on frames at most 1 MiB, unknown fields refused both ways. It answers `hello` with `protocol: 1` and capabilities `["search", "resolve"]`, serves `search` and `resolve` with `results` or `error` (`offline`, `rateLimited` with `retryAfterMs` when SoundCloud sent `Retry-After` seconds, `notFound`, `unsupported`, `failed`), and exits cleanly on `shutdown` or when input ends. One request is served at a time and every request gets exactly one answer. Each request is kept under the host's 15 second timeout, with a 10 second cap per HTTP call and a 12 second total budget per search or resolve.

The protocol is documented in Banana's [docs/addons.md](https://github.com/banana-music/banana/blob/main/docs/addons.md). This repository is standalone and shares no code or crates with Banana.

## Layout

```
addon.json              manifest; id soundcloud-web, version 0.1.0
src/protocol.rs         frames, host and add-on messages, limits, golden frame tests
src/soundcloud.rs       client id discovery, search, resolve, mapping, error mapping, tests
src/main.rs             hello handshake and request loop
tests/manifest.rs       manifest and README checks
tests/fixtures/         recorded SoundCloud JSON shapes used by the offline tests
tools/                  release index and signing helpers, plus their notes
scripts/make-release.ps1  local release build, hash, index and sign
.github/workflows/      CI on pushes and pull requests; release on v* tags
```

## Build and test

Needs Rust with the MSVC toolchain on Windows x64 and Node.js 22 only for the release tools.

```
cargo build --release --locked
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Tests are offline. They use fixture JSON and a fake HTTP layer, never the live service. One optional live check is ignored by default and only runs when you ask for it:

```
cargo test --locked -- --ignored live_search_returns_tracks
```

It talks to SoundCloud's public web pages. If SoundCloud is unreachable or blocks the request, it reports that; it is not part of CI.

## Releases

Pushing a tag `v<version>` runs `.github/workflows/release.yml` as two separate jobs on `windows-latest`, with every GitHub Action pinned to a full commit SHA and the compiler pinned in `rust-toolchain.toml`:

1. **`build` job** (read-only permissions, no secrets): runs `cargo test --locked`, builds `banana-soundcloud.exe` in release mode, and uploads only the executable artifact.
2. **`release` job** (protected `release-sign` GitHub Environment with required reviewer): starts from a clean checkout, downloads the built executable, stages `bin/banana-soundcloud.exe` with `addon.json`, writes `banana-addon.json` (schema 1, `id`, `version`, and each file's asset name, path, size and SHA-256, failing on tag/version mismatch or size limits), signs the exact index bytes with Ed25519 into `banana-addon.json.sig`, verifies the signature against `BANANA_ADDON_PUBLIC_KEY`, and uploads all four files as a **draft** GitHub release (`--draft`) to be published by hand.

The signing key lives only in the `release-sign` environment secret `BANANA_ADDON_SIGNING_KEY` (shared with the other official add-on) and is never committed, paired with the `BANANA_ADDON_PUBLIC_KEY` variable. Both use 32 raw bytes written as 64 hex characters or base64. `scripts/make-release.ps1` does the same steps locally into `dist/` for dry runs and skips signing when the secret is not set. Release `v0.1.0` was published on 2026-12-21.
