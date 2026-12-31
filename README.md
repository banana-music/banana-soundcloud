Unofficial. Use at your own risk.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banana-soundcloud-hero-dark.png" />
  <img src="docs/assets/banana-soundcloud-hero-light.png" alt="Banana plus SoundCloud: an optional add-on that brings SoundCloud to Banana. Use at your own risk." width="100%" />
</picture>

An optional add-on for [Banana](https://github.com/banana-music/banana) that searches for SoundCloud tracks, artists, albums and playlists, resolves pasted SoundCloud track links, and loads public artist and album/playlist pages without an account. If you sign in to SoundCloud in Banana, it also lists your own library.

> [!WARNING]
> Use at your own risk. This add-on is unofficial and not endorsed by SoundCloud. It calls SoundCloud's public web API, which SoundCloud probably forbids, and SoundCloud can change or block it at any time.

## What you get

- Search SoundCloud from Banana's search bar. The add-on returns up to 50 tracks per search; Banana may show fewer when text is long.
- Browse public SoundCloud artist profiles (tracks, albums, and playlists) and album/playlist pages. A Banana that can page song lists shows all of an artist's tracks and every song of an album or playlist, a page at a time. A Banana that can read song dates also gets the date of each song.
- With Autoplay on in Banana, the music goes on after your last SoundCloud song with songs SoundCloud considers similar. No account needed. Previews and songs SoundCloud's player can't play are left out, and SoundCloud often has none for a song it only previews.
- After you sign in, see your liked songs, your playlists, the playlists you liked and the artists you follow. This is read only. Private songs are left out, because SoundCloud's official player cannot play them.
- In a Banana that has SoundCloud on Home: SoundCloud's trending songs and the playlists it picks for everyone, and after you sign in the songs you played lately on SoundCloud, new songs from artists you follow and songs SoundCloud picks for you. Banana asks only while that part of Home is shown.
- The add-on also implements `resolve` for public SoundCloud track links, including `on.soundcloud.com` share links, refusing playlists, profiles, and other sites with `unsupported`. Banana does not call `resolve` yet; pasted links currently go through Banana's own code, which refuses `on.soundcloud.com` short links.
- This add-on handles no audio and scrapes no stream URLs. Banana plays every track through SoundCloud's official Widget at the original permalink, so the uploader keeps the play and the credit.

## Install

This works in Banana on Windows x64. A release that has the file `banana-soundcloud-macos` also holds the add-on for Macs with Apple silicon, from macOS 15 on. The steps are the same in a Banana for Mac that offers this add-on.

1. In Banana, open Settings (the Accounts tab), then the Add-ons group.
2. Find SoundCloud (unofficial) and press Install.
3. Turn it on. Newly installed add-ons start off.

Version 0.4.0 and later need a Banana that can ask for similar songs. An older Banana keeps the version you already have, and it can't install these versions from scratch.

To remove it, press Uninstall and then Confirm uninstall on the same card. That deletes the add-on and its saved data.

## For developers

### How search reaches SoundCloud

After the handshake, the add-on starts reading SoundCloud's public web player `client_id` from `soundcloud.com` and its JavaScript assets, keeps it in memory only, and sends search and resolve requests to `api-v2.soundcloud.com`. If the API answers `401` or `403`, it refreshes that id once. Nothing is written to disk. Search, links, artist pages and public playlists use no account. Tracks missing a title, uploader, or valid track permalink are dropped so no result carries a blank credit or a link Banana refuses.

Songs that SoundCloud only previews for 30 seconds, or blocks from playing, are left out of search, artist pages, albums, playlists, related songs and your own lists. An album or playlist made only of such songs is not shown by search or an artist page. Song counts on albums and playlists skip them, but an artist's total still includes them. A pasted link is not filtered.

### How your library reaches Banana

Banana opens SoundCloud's own sign-in page and hands the resulting web session to the add-on for the run. The add-on keeps it in memory and clears it when you sign out. It sends the session only to `https://api-v2.soundcloud.com`, over HTTPS, and never follows a redirect with it. It is used to check who is signed in, to read your four lists, and to open a private playlist from your own list. The code is in `src/library.rs`.

### Protocol

The add-on speaks the Banana add-on protocol on stdin and stdout: a 4-byte little-endian length followed by UTF-8 JSON. Host frames are capped at 64 KiB and add-on frames at 1 MiB, with unknown fields rejected in both directions. It answers `hello` with `protocol: 1` and capabilities `["search", "catalogSearch", "resolve", "browse", "browseTracks", "related", "home"]` (and `account` and `library` when the host offers the sign-in window), serves `search`, `catalogSearch`, `resolve`, `artist`, `collection`, `artistTracks`, `related` and `library` with `results`, `catalog`, `artist`, `collection`, `artistTracks`, `library`, or `error` (`offline`, `rateLimited` with optional `retryAfterMs` parsed from `Retry-After` delta seconds, `notFound`, `unsupported`, `failed`, and `signedOut` for `library` and for a private playlist it listed), and exits on `shutdown` or end of input. Search runs on its own worker, so it can finish before an earlier browse request. Each reply carries its request ID. The account's lists have a worker of their own too. All workers reuse the same HTTPS connection pool, and answers are downloaded compressed. Tracks come back as soon as they are ready. A separate `catalogSearch` request returns up to 10 artists and 10 albums or playlists in a `catalog` reply. Its three calls run in parallel for up to two seconds after they start. If a track search is already pending, catalog waits up to 1.5 seconds for the track reply before starting. While one catalog request runs, only the latest one after it is kept: an older one still waiting is answered with `failed`. Catalog search requires a Banana build that supports `catalogSearch`. HTTP calls are capped at 10 seconds with a 12-second total budget per request, staying under the host's 15-second timeout. Artist and collection answers return up to 50 tracks and 50 collections; An artist's `trackCount` is SoundCloud's total; an album's or playlist's leaves out its previews and blocked songs. When the word `trackDates` is in the `BANANA_ADDON_FEATURES` variable, a track also has `releaseDate` (SoundCloud's `release_date`) or, without one, `uploadDate` (its `display_date`, else `created_at`), as `YYYY-MM-DD`; any other Banana gets neither, because it would stop the add-on for a field it does not know. In the same way, when the word `artistBanner` is there, the artist of an `artist` answer has `bannerUrl`, the wide picture across the profile, if it has one, and with the word `isrc` a track has `isrc`, the code of its recording from the label's data, when SoundCloud has one in the right form, and with the word `uploaderVerified` a track has `uploaderVerified: true` when SoundCloud verified the account that uploaded it. `artistTracks` lists all of an artist's tracks, newest first and whether or not they are on a release, 30 to a page: the first request has no `cursor`, and each answer's `next` is the `cursor` of the page after it, left out after the last page. A cursor works only for the artist it was made for: for a link, the id in the cursor must be the one SoundCloud gives that link, and a pointer that leads back to a page the list already went through is not followed. When SoundCloud's own pointer to the next page cannot be followed (repeated, not SoundCloud's, or too long for a cursor) the answer has `incomplete: true` and no `next`, so the end of the list is never claimed by mistake. `related` takes one track's link, looks up its id and asks SoundCloud for its related tracks, without the account; that sends the link and the id to SoundCloud. Banana asks only when the last song in Up next is a SoundCloud song and Autoplay is on, or right after you pick a single SoundCloud song in search. The answer is a `results` frame of up to 50 songs, without the track itself, private songs, previews, blocked songs and songs other sites may not embed. `artistTracks` also takes the link of an album or playlist (or `soundcloud:playlists:<id>`) and then lists that release's songs in the release's own order, 50 to a page. Its cursor is only a place in the list (`set~50`) and names no release: every page reads the release it was asked for, from the link, so a cursor made for another release or another artist lists nothing of theirs and a cursor this add-on did not make is refused as unsupported. A page whose songs could not be read fails as a whole, and a song SoundCloud no longer lists is left out.

`library` lists one of `likes`, `playlists`, `likedPlaylists` and `following` for the signed-in account, up to 30 entries to a page, with the same `next` and `incomplete` as `artistTracks`. A cursor names its list and account, and one made for another is refused. A page still on its way when you sign out is thrown away.

`home` gives one shelf of Banana's Home: `trending` (`/charts`), `picks` (`/mixed-selections`, rows of playlists under SoundCloud's titles), `recent` (`/me/play-history/tracks`), `feed` (`/stream`, only what followed artists posted) and `forYou` (the songs of the lists in the account's own `/mixed-selections`). The first two use no account. The other three answer `signedOut` without a session, and nothing is sent. The answer is `home` with `tracks`, or `rows` for `picks`. Songs that don't play here are left out. The add-on lists `home` in `hello` and in `addon.json`, so it needs a Banana that knows it. The three account shelves have not been tried with a real account.

The full protocol is documented in Banana's [docs/addons.md](https://github.com/banana-music/banana/blob/main/docs/addons.md). This repository is standalone and shares no code or crates with Banana.

## Layout

```
addon.json                manifest; id soundcloud-web
src/protocol.rs           frames, host and add-on messages, limits, golden frame tests
src/home.rs               the shelves of Banana's Home
src/library.rs            the signed-in account's lists and the session they are read with
src/soundcloud.rs         client id discovery, search, resolve, related, artist, collection, mapping, tests
src/main.rs               hello handshake and request loop
tests/manifest.rs         manifest, README, and workflow checks
tests/fixtures/           recorded SoundCloud JSON shapes used by offline tests
tools/                    release index and signing helpers
scripts/make-release.ps1  local release build for Windows, hash, index, and sign
scripts/build-macos.sh    release program for macOS, and its checks
.github/workflows/        CI on pushes and pull requests; release on v* tags
```

## Build and test

Building requires Rust (`rust-toolchain.toml` pins 1.97.1), with the MSVC toolchain on Windows x64 or Apple's command line tools on a Mac. Node.js 22 is needed only for the release tools.

```
cargo build --release --locked
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
node --test tools/release-tools.test.mjs
```

On a Mac with Apple silicon, this builds the program that a release has for macOS. The script checks that it starts and needs nothing that macOS doesn't have:

```
bash scripts/build-macos.sh
```

Tests run offline against fixture JSON and a fake HTTP layer. One optional live test is ignored by default and runs only when requested:

```
cargo test --locked -- --ignored live_search_returns_tracks
```

It calls SoundCloud's public web pages and is not part of CI.

## Releases

Pushing a tag `v<version>` runs `.github/workflows/release.yml` as three jobs, with every GitHub Action pinned to a full commit SHA and the compiler pinned in `rust-toolchain.toml`.

1. The `build` job runs on `windows-latest` with read-only permissions and no secrets. It executes `cargo test --locked`, builds `banana-soundcloud.exe` in release mode, and uploads only the executable artifact.
2. The `build-macos` job does the same on `macos-15`. `scripts/build-macos.sh` builds and checks `banana-soundcloud-macos`.
3. The `release` job runs on `windows-latest` in the protected `release-sign` GitHub Environment, and only when both builds passed. It downloads the programs, stages them with `addon.json`, generates a file list for each system (failing on tag/version mismatch or size limits), signs the exact bytes of each list with Ed25519 into its `.sig`, verifies the signatures against `BANANA_ADDON_PUBLIC_KEY`, and uploads all eight files as a draft GitHub release to be published by hand.

| | Windows | macOS |
|---|---|---|
| File list | `banana-addon.json` | `banana-addon-macos.json` |
| Signature | `banana-addon.json.sig` | `banana-addon-macos.json.sig` |
| Manifest, installed as `addon.json` | `addon.json` | `addon-macos.json` |
| Program | `banana-soundcloud.exe`, installed as `bin/banana-soundcloud.exe` | `banana-soundcloud-macos`, installed as `bin/banana-soundcloud` |

`addon-macos.json` is made from `addon.json` during the release. Only the path of the program differs, so `addon.json` is the one manifest to edit.

The signing key lives in the `release-sign` secret `BANANA_ADDON_SIGNING_KEY`, paired with the `BANANA_ADDON_PUBLIC_KEY` variable. Both use 32 raw bytes encoded as 64 hex characters or base64. `scripts/make-release.ps1` runs the packaging steps for Windows locally into `dist/` for dry runs and skips signing when the secret is unset. Release `v0.1.0` was published on 2026-12-21.
