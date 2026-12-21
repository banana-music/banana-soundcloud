// Signs the exact bytes of banana-addon.json with Ed25519.
//   BANANA_ADDON_SIGNING_KEY=<secret> node tools/sign-index.mjs <index> <sig>
// The secret is a 32-byte Ed25519 seed, either 64 hex characters or base64 of the 32 raw bytes. The output is the
// 64 raw signature bytes. The key is read from the environment only, never printed and never written here.
import crypto from 'node:crypto';
import fs from 'node:fs';

function fail(message) {
  console.error('sign-index: ' + message);
  process.exit(1);
}

const [indexPath, sigPath] = process.argv.slice(2);
if (!indexPath || !sigPath) fail('usage: node tools/sign-index.mjs <banana-addon.json> <banana-addon.json.sig>');
const raw = (process.env.BANANA_ADDON_SIGNING_KEY || '').trim();
if (!raw) fail('BANANA_ADDON_SIGNING_KEY is not set');

let seed;
if (/^[0-9a-fA-F]{64}$/.test(raw)) seed = Buffer.from(raw, 'hex');
else seed = Buffer.from(raw.replace(/\s+/g, ''), 'base64');
if (seed.length !== 32) fail('signing key must be a 32-byte Ed25519 seed as 64 hex characters or base64');

// PKCS#8 wrapper for an Ed25519 private key: fixed prefix plus the 32-byte seed.
const prefix = Buffer.from('302e020100300506032b657004220420', 'hex');
let key;
try {
  key = crypto.createPrivateKey({key: Buffer.concat([prefix, seed]), format: 'der', type: 'pkcs8'});
} catch {
  fail('signing key could not be loaded as Ed25519');
}
const indexBytes = fs.readFileSync(indexPath);
const signature = crypto.sign(null, indexBytes, key);
if (signature.length !== 64) fail('unexpected signature length');
fs.writeFileSync(sigPath, signature);
console.log(`sign-index: wrote ${pathBasename(sigPath)} (64 byte Ed25519 signature over ${indexBytes.length} index bytes)`);

function pathBasename(p) {
  return String(p).split(/[\\/]/).pop();
}
