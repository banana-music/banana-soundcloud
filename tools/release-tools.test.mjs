import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import {spawnSync} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const MAKE_INDEX = path.join(ROOT, 'tools', 'make-index.mjs');
const SIGN_INDEX = path.join(ROOT, 'tools', 'sign-index.mjs');
const VERSION = JSON.parse(fs.readFileSync(path.join(ROOT, 'addon.json'), 'utf8')).version;
const TAG = `v${VERSION}`;
const PRIV_PREFIX = Buffer.from('302e020100300506032b657004220420', 'hex');

function makeKeypair() {
  const seed = crypto.randomBytes(32);
  const priv = crypto.createPrivateKey({key: Buffer.concat([PRIV_PREFIX, seed]), format: 'der', type: 'pkcs8'});
  const pub = crypto.createPublicKey(priv);
  const spki = pub.export({format: 'der', type: 'spki'});
  const pubRaw = spki.subarray(spki.length - 32);
  return {seed, pub, pubRaw};
}

function stage(dir, manifestOverrides = {}, exeBytes = Buffer.from([0x4d, 0x5a, 0x90, 0x00])) {
  const base = JSON.parse(fs.readFileSync(path.join(ROOT, 'addon.json'), 'utf8'));
  const manifest = {...base, ...manifestOverrides};
  fs.mkdirSync(path.join(dir, 'bin'), {recursive: true});
  fs.writeFileSync(path.join(dir, 'addon.json'), JSON.stringify(manifest, null, 2) + '\n');
  fs.writeFileSync(path.join(dir, 'bin', 'banana-soundcloud.exe'), exeBytes);
}

function runNode(script, args, extraEnv = {}) {
  const env = {...process.env};
  delete env.GITHUB_REF_NAME;
  delete env.BANANA_ADDON_SIGNING_KEY;
  delete env.BANANA_ADDON_PUBLIC_KEY;
  for (const [k, v] of Object.entries(extraEnv)) {
    if (v === undefined) delete env[k];
    else env[k] = v;
  }
  return spawnSync(process.execPath, [script, ...args], {cwd: ROOT, env, encoding: 'utf8'});
}

test('make-index writes valid schema 1 index and rejects wrong id, bad version, tag mismatch, and oversize files', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'banana-sc-tools-'));
  try {
    const okDir = path.join(tmp, 'ok');
    stage(okDir);
    const ok = runNode(MAKE_INDEX, [okDir, TAG]);
    assert.equal(ok.status, 0, ok.stderr);
    const idx = JSON.parse(fs.readFileSync(path.join(okDir, 'banana-addon.json'), 'utf8'));
    assert.equal(idx.schema, 1);
    assert.equal(idx.id, 'soundcloud-web');
    assert.equal(idx.version, VERSION);
    assert.equal(idx.files.length, 2);
    for (const file of idx.files) {
      const bytes = fs.readFileSync(path.join(okDir, file.path));
      assert.equal(file.size, bytes.length);
      assert.equal(file.sha256, crypto.createHash('sha256').update(bytes).digest('hex'));
    }

    const mismatch = runNode(MAKE_INDEX, [okDir, 'v9.9.9']);
    assert.notEqual(mismatch.status, 0);
    assert.match(mismatch.stderr, /does not match/);

    const badIdDir = path.join(tmp, 'bad-id');
    stage(badIdDir, {id: 'other-addon'});
    const badId = runNode(MAKE_INDEX, [badIdDir, TAG]);
    assert.notEqual(badId.status, 0);
    assert.match(badId.stderr, /id must be soundcloud-web/);

    const badVerDir = path.join(tmp, 'bad-ver');
    stage(badVerDir, {version: '0.1.0 bad'});
    const badVer = runNode(MAKE_INDEX, [badVerDir]);
    assert.notEqual(badVer.status, 0);
    assert.match(badVer.stderr, /version must be/);

    const bigDir = path.join(tmp, 'big');
    stage(bigDir);
    fs.truncateSync(path.join(bigDir, 'bin', 'banana-soundcloud.exe'), 64 * 1024 * 1024 + 1);
    const big = runNode(MAKE_INDEX, [bigDir, TAG]);
    assert.notEqual(big.status, 0);
    assert.match(big.stderr, /exceeds 64 MiB/);
  } finally {
    fs.rmSync(tmp, {recursive: true, force: true});
  }
});

test('sign-index verifies matching key (hex and base64), rejects missing public key with flag, and rejects wrong public key', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'banana-sc-sign-'));
  try {
    stage(tmp);
    const mk = runNode(MAKE_INDEX, [tmp, TAG]);
    assert.equal(mk.status, 0, mk.stderr);

    const indexPath = path.join(tmp, 'banana-addon.json');
    const sigHexPath = path.join(tmp, 'hex.sig');
    const sigB64Path = path.join(tmp, 'b64.sig');
    const {seed, pub, pubRaw} = makeKeypair();
    const wrong = makeKeypair();

    // Missing public key fails when --require-public-key is set.
    const missingPub = runNode(SIGN_INDEX, [indexPath, sigHexPath, '--require-public-key'], {
      BANANA_ADDON_SIGNING_KEY: seed.toString('hex'),
    });
    assert.notEqual(missingPub.status, 0);
    assert.match(missingPub.stderr, /BANANA_ADDON_PUBLIC_KEY is required/);
    assert.equal(fs.existsSync(sigHexPath), false);

    // Wrong public key fails and writes no signature.
    const wrongPub = runNode(SIGN_INDEX, [indexPath, sigHexPath, '--require-public-key'], {
      BANANA_ADDON_SIGNING_KEY: seed.toString('hex'),
      BANANA_ADDON_PUBLIC_KEY: wrong.pubRaw.toString('hex'),
    });
    assert.notEqual(wrongPub.status, 0);
    assert.match(wrongPub.stderr, /does not match BANANA_ADDON_PUBLIC_KEY/);
    assert.equal(fs.existsSync(sigHexPath), false);

    // Matching key passes in hex and base64 formats and verifies with the public key.
    const okHex = runNode(SIGN_INDEX, [indexPath, sigHexPath, '--require-public-key'], {
      BANANA_ADDON_SIGNING_KEY: seed.toString('hex'),
      BANANA_ADDON_PUBLIC_KEY: pubRaw.toString('hex'),
    });
    assert.equal(okHex.status, 0, okHex.stderr);

    const okB64 = runNode(SIGN_INDEX, [indexPath, sigB64Path, '--require-public-key'], {
      BANANA_ADDON_SIGNING_KEY: seed.toString('base64'),
      BANANA_ADDON_PUBLIC_KEY: pubRaw.toString('base64'),
    });
    assert.equal(okB64.status, 0, okB64.stderr);

    const indexBytes = fs.readFileSync(indexPath);
    const sigHex = fs.readFileSync(sigHexPath);
    const sigB64 = fs.readFileSync(sigB64Path);
    assert.equal(sigHex.length, 64);
    assert.equal(sigHex.equals(sigB64), true);
    assert.equal(crypto.verify(null, indexBytes, pub, sigHex), true);
  } finally {
    fs.rmSync(tmp, {recursive: true, force: true});
  }
});
