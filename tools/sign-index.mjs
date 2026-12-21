// Signs the exact bytes of banana-addon.json with Ed25519 and verifies the signature.
//   BANANA_ADDON_SIGNING_KEY=<secret> node tools/sign-index.mjs <index> <sig> [--require-public-key]
// The secret is a 32-byte Ed25519 seed, either 64 hex characters or base64 of the 32 raw bytes.
// When BANANA_ADDON_PUBLIC_KEY is set (32-byte raw Ed25519 public key as 64 hex characters or base64),
// or --require-public-key is passed, the signature is verified against that expected public key.
// The output is the 64 raw signature bytes. Keys are read from the environment only, never printed or written.
import crypto from 'node:crypto';
import fs from 'node:fs';

function fail(message) {
  console.error('sign-index: ' + message);
  process.exit(1);
}

function decode32Bytes(raw, label) {
  const trimmed = raw.trim();
  const bytes = /^[0-9a-fA-F]{64}$/.test(trimmed)
    ? Buffer.from(trimmed, 'hex')
    : Buffer.from(trimmed.replace(/\s+/g, ''), 'base64');
  if (bytes.length !== 32) {
    fail(`${label} must be 32 raw bytes as 64 hex characters or base64`);
  }
  return bytes;
}

const args = process.argv.slice(2);
const requirePub = args.includes('--require-public-key');
const positional = args.filter(a => a !== '--require-public-key');
const [indexPath, sigPath] = positional;
if (!indexPath || !sigPath) {
  fail('usage: node tools/sign-index.mjs <banana-addon.json> <banana-addon.json.sig> [--require-public-key]');
}
const rawSecret = (process.env.BANANA_ADDON_SIGNING_KEY || '').trim();
if (!rawSecret) fail('BANANA_ADDON_SIGNING_KEY is not set');
const seed = decode32Bytes(rawSecret, 'signing key');

// PKCS#8 wrapper for an Ed25519 private key: fixed prefix plus the 32-byte seed.
const privPrefix = Buffer.from('302e020100300506032b657004220420', 'hex');
let key;
try {
  key = crypto.createPrivateKey({key: Buffer.concat([privPrefix, seed]), format: 'der', type: 'pkcs8'});
} catch {
  fail('signing key could not be loaded as Ed25519');
}

const indexBytes = fs.readFileSync(indexPath);
const signature = crypto.sign(null, indexBytes, key);
if (signature.length !== 64) fail('unexpected signature length');

const derivedPub = crypto.createPublicKey(key);
if (!crypto.verify(null, indexBytes, derivedPub, signature)) {
  fail('signature failed self-verification');
}

const rawPub = (process.env.BANANA_ADDON_PUBLIC_KEY || '').trim();
if (requirePub && !rawPub) {
  fail('BANANA_ADDON_PUBLIC_KEY is required to verify the signing key matches the published public key');
}
if (rawPub) {
  const pubBytes = decode32Bytes(rawPub, 'public key');
  // SPKI wrapper for an Ed25519 public key: fixed prefix plus the 32-byte key.
  const pubPrefix = Buffer.from('302a300506032b6570032100', 'hex');
  let expectedPub;
  try {
    expectedPub = crypto.createPublicKey({key: Buffer.concat([pubPrefix, pubBytes]), format: 'der', type: 'spki'});
  } catch {
    fail('public key could not be loaded as Ed25519');
  }
  if (!crypto.verify(null, indexBytes, expectedPub, signature)) {
    fail('signature does not match BANANA_ADDON_PUBLIC_KEY (wrong signing key secret)');
  }
}

fs.writeFileSync(sigPath, signature);
console.log(`sign-index: wrote ${pathBasename(sigPath)} (verified 64 byte Ed25519 signature over ${indexBytes.length} index bytes)`);

function pathBasename(p) {
  return String(p).split(/[\\/]/).pop();
}
