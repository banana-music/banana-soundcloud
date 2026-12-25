// Writes banana-addon.json (the release index, SPEC 13.2) for a staged release folder.
//   node tools/make-index.mjs [dist] [vX.Y.Z] [--macos]
// The staged folder must hold addon.json and bin/banana-soundcloud.exe. When a tag is given, or GITHUB_REF_NAME is set,
// it must equal v + addon.json version.
// With --macos it writes the macOS index instead, banana-addon-macos.json, for bin/banana-soundcloud-macos. It makes the
// manifest that goes with it, addon-macos.json, from addon.json.
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const EXPECTED_ID = 'soundcloud-web';
const VERSION_RE = /^[A-Za-z0-9.+-]{1,20}$/;
const MAX_FILE_BYTES = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES = 128 * 1024 * 1024;

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const macos = process.argv.includes('--macos');
const args = process.argv.slice(2).filter(arg => arg !== '--macos');
const out = path.resolve(root, args[0] || 'dist');
const tag = args[1] || process.env.GITHUB_REF_NAME || '';

function fail(message) {
  console.error('make-index: ' + message);
  process.exit(1);
}

if (!fs.existsSync(out)) fail('staged folder not found: ' + out);
const manifestPath = path.join(out, 'addon.json');
if (!fs.existsSync(manifestPath)) fail('addon.json is missing from ' + out);
const manifestText = fs.readFileSync(manifestPath, 'utf8');
const manifest = JSON.parse(manifestText);
if (manifest.id !== EXPECTED_ID) {
  fail(`addon.json id must be ${EXPECTED_ID} (got ${manifest.id})`);
}
if (typeof manifest.version !== 'string' || !VERSION_RE.test(manifest.version)) {
  fail(`addon.json version must be 1 to 20 characters of [A-Za-z0-9.+-] (got ${manifest.version})`);
}
const expectedTag = 'v' + manifest.version;
if (tag && tag !== expectedTag) {
  fail(`tag ${tag} does not match addon.json version (expected ${expectedTag})`);
}

// The macOS manifest is addon.json with the program's path changed and every other byte the same.
if (macos) {
  const text = manifestText.replace('"bin/banana-soundcloud.exe"', '"bin/banana-soundcloud"');
  if (JSON.parse(text).provider?.executable !== 'bin/banana-soundcloud') {
    fail('addon.json provider.executable must be bin/banana-soundcloud.exe');
  }
  fs.writeFileSync(path.join(out, 'addon-macos.json'), text);
}

// Asset names are the names on the GitHub release; paths are where Banana writes them inside the add-on folder. A file is
// staged at its path, or at `staged` when both systems have one for the same path.
const wanted = macos
  ? [
      {asset: 'banana-soundcloud-macos', path: 'bin/banana-soundcloud', staged: 'bin/banana-soundcloud-macos'},
      {asset: 'addon-macos.json', path: 'addon.json', staged: 'addon-macos.json'},
    ]
  : [
      {asset: 'banana-soundcloud.exe', path: 'bin/banana-soundcloud.exe'},
      {asset: 'addon.json', path: 'addon.json'},
    ];
let totalBytes = 0;
const files = wanted.map(({asset, path: rel, staged = rel}) => {
  const full = path.join(out, staged);
  if (!fs.existsSync(full)) fail('staged file is missing: ' + staged);
  const stat = fs.statSync(full);
  if (stat.size > MAX_FILE_BYTES) {
    fail(`${staged} exceeds 64 MiB limit (${stat.size} bytes)`);
  }
  const bytes = fs.readFileSync(full);
  totalBytes += bytes.length;
  return {
    asset,
    path: rel,
    size: bytes.length,
    sha256: crypto.createHash('sha256').update(bytes).digest('hex'),
  };
});
if (totalBytes > MAX_TOTAL_BYTES) {
  fail(`total staged size exceeds 128 MiB limit (${totalBytes} bytes)`);
}
if (files.length > 32) fail('too many files for one index');
const index = {schema: 1, id: manifest.id, version: manifest.version, files};
const name = macos ? 'banana-addon-macos.json' : 'banana-addon.json';
fs.writeFileSync(path.join(out, name), JSON.stringify(index, null, 2) + '\n');
console.log(`make-index: wrote ${name} for ${index.id} ${index.version} (${files.length} files, ${totalBytes} bytes)`);
