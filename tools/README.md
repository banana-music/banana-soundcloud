# Tools

Small Node.js scripts used by the release workflow and `scripts/make-release.ps1`. They need Node.js 22 and no packages.

## make-index.mjs

```
node tools/make-index.mjs dist [vX.Y.Z] [--macos]
```

Reads `addon.json` and the staged `bin/banana-soundcloud.exe` from the folder, then writes `banana-addon.json` there. The index has `schema: 1`, the manifest `id` and `version`, and a `files` list with each asset name, target path, byte size and lowercase SHA-256 hex. The files are `banana-soundcloud.exe` and `addon.json`, in that order.

With `--macos` it writes `banana-addon-macos.json` instead, in the same form and with the same checks. It reads the staged `bin/banana-soundcloud-macos`, and makes `addon-macos.json` from `addon.json` by changing the path of the program. The files are `banana-soundcloud-macos` for `bin/banana-soundcloud`, and `addon-macos.json` for `addon.json`.

Checks enforced before writing the index:

- `addon.json` `id` must be `soundcloud-web`.
- `version` must be 1 to 20 characters of `[A-Za-z0-9.+-]`.
- When a tag is passed or `GITHUB_REF_NAME` is set, it must equal `v` followed by the manifest version.
- Each file must be at most 64 MiB and the total staged size at most 128 MiB.

## sign-index.mjs

```
BANANA_ADDON_SIGNING_KEY=<secret> BANANA_ADDON_PUBLIC_KEY=<pubkey> node tools/sign-index.mjs dist/banana-addon.json dist/banana-addon.json.sig --require-public-key
```

Signs the exact bytes of the index with Ed25519, verifies the signature, and writes the 64 raw signature bytes. The macOS index is signed the same way, with the same key. Keys come from the environment only and are never printed or stored in the repository.

- **Private key format (`BANANA_ADDON_SIGNING_KEY`)**: a 32-byte Ed25519 seed, written either as 64 hex characters or as base64 of the same 32 bytes (RFC 8032 / OpenSSL `genpkey -algorithm ED25519` seed).
- **Public key format (`BANANA_ADDON_PUBLIC_KEY`)**: the matching 32-byte raw Ed25519 public key as 64 hex characters or base64. Passing `--require-public-key` (used by `.github/workflows/release.yml`) fails the job if the variable is missing or does not match the signing key. Local dry runs via `scripts/make-release.ps1` do not pass `--require-public-key`, though they still verify against `BANANA_ADDON_PUBLIC_KEY` when set.

No signing key is committed to this repository. Release `v0.1.0` was published on 2026-12-21. The signing secret lives in the protected `release-sign` GitHub Environment (`BANANA_ADDON_SIGNING_KEY`), paired with the `BANANA_ADDON_PUBLIC_KEY` environment variable.
