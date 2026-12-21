# Tools

Small Node.js scripts used by the release workflow and `scripts/make-release.ps1`. They need Node.js 22 and no packages.

## make-index.mjs

```
node tools/make-index.mjs dist [vX.Y.Z]
```

Reads `addon.json` and the staged `bin/banana-soundcloud.exe` from the folder, then writes `banana-addon.json` there. The index has `schema: 1`, the manifest `id` and `version`, and a `files` list with each asset name, target path, byte size and lowercase SHA-256 hex. The files are `banana-soundcloud.exe` and `addon.json`, in that order. When a tag is passed or `GITHUB_REF_NAME` is set, it must equal `v` followed by the manifest version.

## sign-index.mjs

```
BANANA_ADDON_SIGNING_KEY=<secret> node tools/sign-index.mjs dist/banana-addon.json dist/banana-addon.json.sig
```

Signs the exact bytes of the index with Ed25519 and writes the 64 raw signature bytes. The key comes from the environment only and is never printed or stored here.

**Assumed private key format:** a 32-byte Ed25519 seed, written either as 64 hex characters or as base64 of the same 32 bytes. That is the seed form of RFC 8032 / OpenSSL `genpkey -algorithm ED25519`, not a 64-byte expanded key or a PEM file. If the shared Banana add-on key turns out to be stored differently, change only the seed parsing in `sign-index.mjs`; the signature format stays 64 raw bytes over the index file.

No signing key is committed to this repository. The real secret is the `BANANA_ADDON_SIGNING_KEY` Actions secret and is not available yet, so no release has been published.
