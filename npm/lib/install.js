'use strict';
// Downloads the oxmcp release tarball for this platform from GitHub Releases,
// verifies its SHA-256 against the published .sha256 file, and unpacks it into
// ../vendor (or, when the package directory is not writable, a per-user cache).
// Node built-ins only; unpacking uses the system `tar`.

const crypto = require('node:crypto');
const fs = require('node:fs');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const pkg = require('../package.json');
const REPO = 'anatolykoptev/oxmcp';
const ROOT = path.join(__dirname, '..');
const VENDOR = path.join(ROOT, 'vendor');

// The release workflow packs both binaries into every archive.
const REQUIRED = ['oxmcp', 'oxmcp-tool'];
const { glibcFloor: GLIBC_FLOOR, targets: TARGETS } = require('./platforms.json');
const DOWNLOAD_TIMEOUT_MS = 120000;

// Pure: the reason this Linux libc cannot run the release binaries, or null.
function libcProblem(header) {
  const glibc = header && header.glibcVersionRuntime;
  if (!glibc) {
    return (
      'oxmcp release binaries need glibc (musl, e.g. Alpine, is not supported). ' +
      `Build from source instead: cargo install oxmcp (https://github.com/${REPO}).`
    );
  }
  const [major, minor] = String(glibc).split('.').map(Number);
  const [fMajor, fMinor] = GLIBC_FLOOR;
  if (major < fMajor || (major === fMajor && minor < fMinor)) {
    return (
      `oxmcp release binaries need glibc ${fMajor}.${fMinor} or newer; this system has ${glibc}. ` +
      `Build from source instead: cargo install oxmcp (https://github.com/${REPO}).`
    );
  }
  return null;
}

function target() {
  const key = `${process.platform}-${process.arch}`;
  const t = TARGETS[key];
  if (!t) {
    throw new Error(
      `oxmcp has no prebuilt binary for ${key}. Supported: ${Object.keys(TARGETS).join(', ')}. ` +
        `Build from source instead: cargo install oxmcp (https://github.com/${REPO}).`,
    );
  }
  if (process.platform === 'linux') {
    const problem = libcProblem(process.report && process.report.getReport().header);
    if (problem) throw new Error(problem);
  }
  return t.target;
}

// Per-user, versioned: used when the package directory is not writable (a system-wide
// install with --ignore-scripts).
function cacheDir() {
  let base;
  if (process.platform === 'darwin') base = path.join(os.homedir(), 'Library', 'Caches');
  else base = process.env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache');
  return path.join(base, 'oxmcp', pkg.version);
}

function candidates() {
  return [VENDOR, cacheDir()];
}

function isComplete(dir) {
  return REQUIRED.every((f) => {
    try {
      return fs.statSync(path.join(dir, f)).isFile();
    } catch {
      return false;
    }
  });
}

// The installed oxmcp binary, wherever it landed, or null.
function installedBin(dirs = candidates()) {
  const dir = dirs.find(isComplete);
  return dir ? path.join(dir, 'oxmcp') : null;
}

// GET with one deadline for the whole exchange, redirects included.
function get(url, { timeoutMs = DOWNLOAD_TIMEOUT_MS, client = https, redirects = 5 } = {}) {
  return new Promise((resolve, reject) => {
    let req;
    let done = false;
    const finish = (fn, value) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (fn === reject && req) req.destroy();
      fn(value);
    };
    const timer = setTimeout(
      () => finish(reject, new Error(`timed out after ${timeoutMs} ms fetching ${url}`)),
      timeoutMs,
    );
    const step = (u, left) => {
      // client.get throws on a redirect to a scheme the client does not speak (https to http).
      try {
        req = client.get(u, { headers: { 'user-agent': `oxmcp-npm/${pkg.version}` } }, (res) => {
          if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
            res.resume();
            if (left === 0) return finish(reject, new Error(`too many redirects fetching ${url}`));
            return step(new URL(res.headers.location, u).href, left - 1);
          }
          if (res.statusCode !== 200) {
            res.resume();
            return finish(reject, new Error(`GET ${u} failed: HTTP ${res.statusCode}`));
          }
          const chunks = [];
          res.on('data', (c) => chunks.push(c));
          res.on('end', () => finish(resolve, Buffer.concat(chunks)));
          res.on('error', (e) => finish(reject, e));
          res.on('close', () =>
            finish(reject, new Error(`connection closed before ${u} was fully received`)),
          );
        });
        req.on('error', (e) => finish(reject, e));
      } catch (e) {
        finish(reject, e);
      }
    };
    step(url, redirects);
  });
}

// Unpacks `archive` into a private sibling of `dest`, checks both binaries are there, then
// renames it into place, so `dest` is either absent or complete. Throws when the directory
// cannot be written or the archive is bad.
function placeInto(dest, archive) {
  const parent = path.dirname(dest);
  fs.mkdirSync(parent, { recursive: true });
  const staging = fs.mkdtempSync(path.join(parent, '.oxmcp-staging-'));
  try {
    const tarball = `${staging}.tar.gz`;
    try {
      fs.writeFileSync(tarball, archive);
      const r = spawnSync('tar', ['-xzf', tarball, '-C', staging, '--strip-components=1'], {
        stdio: ['ignore', 'ignore', 'pipe'],
      });
      if (r.status !== 0) {
        const why = r.error ? r.error.message : String(r.stderr || '').trim();
        throw new Error(`tar failed to unpack the release archive${why ? `: ${why}` : ''}`);
      }
    } finally {
      fs.rmSync(tarball, { force: true });
    }
    if (!isComplete(staging)) {
      throw new Error(`the release archive lacks ${REQUIRED.join(' or ')}`);
    }
    for (const f of REQUIRED) fs.chmodSync(path.join(staging, f), 0o755);
    for (let attempt = 0; ; attempt++) {
      try {
        fs.renameSync(staging, dest);
        return;
      } catch (e) {
        if (e.code !== 'ENOTEMPTY' && e.code !== 'EEXIST') throw e;
        if (isComplete(dest)) return; // another installer won the race; reuse its copy
        if (attempt > 0) throw e;
        fs.rmSync(dest, { recursive: true, force: true }); // an interrupted older install
      }
    }
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

// Tries each location in turn; returns the one that took the archive.
function place(archive, dirs = candidates()) {
  let last;
  for (const dest of dirs) {
    try {
      placeInto(dest, archive);
      return dest;
    } catch (e) {
      if (!['EACCES', 'EPERM', 'EROFS', 'ENOENT'].includes(e.code)) throw e;
      last = e;
    }
  }
  throw new Error(`no writable install location (${dirs.join(', ')}): ${last && last.message}`);
}

// Returns the path of the installed oxmcp binary, downloading it first when needed.
async function install() {
  const present = installedBin();
  if (present) return present;

  const t = target();
  const name = `oxmcp-${pkg.version}-${t}`;
  const base = `https://github.com/${REPO}/releases/download/v${pkg.version}/${name}.tar.gz`;

  const [archive, sumFile] = await Promise.all([get(base), get(`${base}.sha256`)]);
  const expected = sumFile.toString('utf8').trim().split(/\s+/)[0].toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(expected)) {
    throw new Error(`malformed checksum file for ${name}.tar.gz`);
  }
  const actual = crypto.createHash('sha256').update(archive).digest('hex');
  if (actual !== expected) {
    throw new Error(`SHA-256 mismatch for ${name}.tar.gz: expected ${expected}, got ${actual}`);
  }

  return path.join(place(archive), 'oxmcp');
}

module.exports = { install, installedBin, get, place, isComplete, libcProblem, cacheDir };
