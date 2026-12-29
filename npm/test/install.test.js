'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const https = require('node:https');
const { EventEmitter } = require('node:events');
const { spawnSync } = require('node:child_process');

const { get, place, installedBin, libcProblem } = require('../lib/install.js');

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'oxmcp-test-'));
const cleanup = (...dirs) => dirs.forEach((d) => fs.rmSync(d, { recursive: true, force: true }));

// A release-shaped archive: one top-level directory holding both binaries.
function archive(dir, { files = ['oxmcp', 'oxmcp-tool'], bigLast = false } = {}) {
  const top = path.join(dir, 'oxmcp-0.0.0-test');
  fs.mkdirSync(top);
  files.forEach((f, i) => {
    const big = bigLast && i === files.length - 1;
    fs.writeFileSync(path.join(top, f), big ? crypto.randomBytes(600 * 1024) : '#!/bin/sh\nexit 0\n');
  });
  const out = path.join(dir, 'a.tar.gz');
  const r = spawnSync('tar', ['-C', dir, '-czf', out, ...files.map((f) => `oxmcp-0.0.0-test/${f}`)]);
  assert.equal(r.status, 0);
  return fs.readFileSync(out);
}

test('a failed extraction leaves no reusable install', () => {
  const work = tmp();
  try {
    const full = archive(work, { bigLast: true });
    const dest = path.join(work, 'vendor');
    assert.throws(() => place(full.subarray(0, Math.floor(full.length / 2)), [dest]), /tar failed/);
    assert.equal(fs.existsSync(dest), false);
    assert.equal(installedBin([dest]), null);
    assert.deepEqual(fs.readdirSync(work).filter((n) => n.startsWith('.oxmcp-')), []);
  } finally {
    cleanup(work);
  }
});

test('an archive without the helper binary is refused', () => {
  const work = tmp();
  try {
    const dest = path.join(work, 'vendor');
    assert.throws(() => place(archive(work, { files: ['oxmcp'] }), [dest]), /lacks oxmcp or oxmcp-tool/);
    assert.equal(fs.existsSync(dest), false);
  } finally {
    cleanup(work);
  }
});

test('a complete install is published with executable binaries', () => {
  const work = tmp();
  try {
    const dest = path.join(work, 'vendor');
    assert.equal(place(archive(work), [dest]), dest);
    assert.equal(installedBin([dest]), path.join(dest, 'oxmcp'));
    assert.equal(fs.statSync(path.join(dest, 'oxmcp-tool')).mode & 0o111, 0o111);
    assert.deepEqual(fs.readdirSync(work).filter((n) => n.startsWith('.oxmcp-')), []);
  } finally {
    cleanup(work);
  }
});

test('repair publishes both files together and preserves a concurrent winner', () => {
  const work = tmp();
  const stat = fs.statSync;
  try {
    const dest = path.join(work, 'vendor');
    fs.mkdirSync(dest);
    fs.writeFileSync(path.join(dest, 'oxmcp'), 'partial');
    assert.equal(installedBin([dest]), null);
    const a = archive(work);

    // Return a stale observation to the first installer after a second one has published.
    let winner;
    fs.statSync = function (file, ...args) {
      if (file !== path.join(dest, 'oxmcp-tool')) return stat(file, ...args);
      fs.statSync = stat;
      assert.throws(() => stat(file), { code: 'ENOENT' });
      const published = place(a, [dest]);
      winner = path.join(published, 'oxmcp');
      assert.equal(fs.readFileSync(winner, 'utf8'), '#!/bin/sh\nexit 0\n');
      fs.writeFileSync(winner, 'winner');
      throw Object.assign(new Error('not found'), { code: 'ENOENT' });
    };
    const used = place(a, [dest]);
    assert.ok(winner);
    assert.equal(path.join(used, 'oxmcp'), winner);
    assert.equal(installedBin([dest]), winner);
    assert.equal(fs.readFileSync(winner, 'utf8'), 'winner');
    assert.equal(fs.statSync(path.join(used, 'oxmcp-tool')).mode & 0o111, 0o111);
    assert.equal(place(a, [dest]), used);
    assert.equal(fs.readFileSync(winner, 'utf8'), 'winner');
  } finally {
    fs.statSync = stat;
    cleanup(work);
  }
});

test('an unwritable package directory falls back to the next location', (t) => {
  if (process.platform === 'win32' || process.getuid() === 0) return t.skip('permissions are not enforced');
  const work = tmp();
  const locked = path.join(work, 'locked');
  try {
    fs.mkdirSync(locked);
    fs.chmodSync(locked, 0o555);
    const first = path.join(locked, 'vendor');
    const second = path.join(work, 'cache', '0.0.0');
    assert.equal(place(archive(work), [first, second]), second);
    assert.equal(installedBin([first, second]), path.join(second, 'oxmcp'));
    assert.equal(fs.existsSync(first), false);
  } finally {
    fs.chmodSync(locked, 0o755);
    cleanup(work);
  }
});

function server(handler) {
  return new Promise((resolve) => {
    const s = http.createServer(handler);
    s.listen(0, '127.0.0.1', () => resolve(s));
  });
}
const stall = (req, res) => {
  res.writeHead(200, { 'content-length': '100' });
  res.write('x');
};

test('a stalled download is aborted at the deadline', async () => {
  const s = await server(stall);
  try {
    const t0 = Date.now();
    await assert.rejects(
      get(`http://127.0.0.1:${s.address().port}/a`, { timeoutMs: 300, client: http }),
      /timed out after 300 ms/,
    );
    assert.ok(Date.now() - t0 < 3000);
  } finally {
    s.closeAllConnections?.();
    s.close();
  }
});

test('the deadline covers the redirect chain', async () => {
  const stalled = await server(stall);
  const redirector = await server((req, res) => {
    res.writeHead(302, { location: `http://127.0.0.1:${stalled.address().port}/b` });
    res.end();
  });
  try {
    await assert.rejects(
      get(`http://127.0.0.1:${redirector.address().port}/a`, { timeoutMs: 300, client: http }),
      /timed out after 300 ms/,
    );
  } finally {
    for (const s of [stalled, redirector]) {
      s.closeAllConnections?.();
      s.close();
    }
  }
});

test('the deadline is one clock for the whole redirect chain', async () => {
  let now = 0;
  const pending = new Map();
  const clock = {
    setTimeout(fn, ms) {
      pending.set(fn, now + ms);
      return fn;
    },
    clearTimeout(fn) {
      pending.delete(fn);
    },
    advance(time) {
      now = time;
      for (const [fn, due] of pending) {
        if (due <= now) {
          pending.delete(fn);
          fn();
        }
      }
    },
  };
  const requests = [];
  let answer;
  const client = {
    get(url, opts, cb) {
      requests.push(url);
      answer = (location) => cb({ statusCode: 302, headers: { location }, resume() {} });
      return Object.assign(new EventEmitter(), { destroy() {} });
    },
  };
  let outcome;
  const done = get('https://one.test/a', { timeoutMs: 500, client, clock }).then(
    () => { outcome = 'resolved'; },
    (error) => { outcome = error.message; },
  );
  clock.advance(200);
  answer('https://two.test/b');
  clock.advance(400);
  answer('/c');
  clock.advance(499);
  await Promise.resolve();
  assert.equal(outcome, undefined);
  clock.advance(500);
  await Promise.resolve();
  assert.match(outcome, /timed out after 500 ms/);
  answer('/late');
  assert.deepEqual(requests, ['https://one.test/a', 'https://two.test/b', 'https://two.test/c']);
  assert.equal(pending.size, 0);
  await done;
});

test('a malformed redirect rejects the download without escaping the callback', async () => {
  const client = {
    get(url, opts, cb) {
      setImmediate(() => cb({ statusCode: 302, headers: { location: 'https://[' }, resume() {} }));
      return Object.assign(new EventEmitter(), { destroy() {} });
    },
  };
  await assert.rejects(get('https://one.test/a', { timeoutMs: 500, client }), {
    code: 'ERR_INVALID_URL',
  });
});

test('a redirect to http rejects instead of throwing out of the response callback', async () => {
  let first = true;
  const client = {
    get(url, opts, cb) {
      if (!first) return https.get(url, opts, cb);
      first = false;
      const res = Object.assign(new EventEmitter(), {
        statusCode: 302,
        headers: { location: 'http://127.0.0.1:1/b' },
        resume() {},
      });
      setImmediate(() => cb(res));
      return Object.assign(new EventEmitter(), { destroy() {} });
    },
  };
  await assert.rejects(get('https://127.0.0.1:1/a', { timeoutMs: 5000, client }), {
    code: 'ERR_INVALID_PROTOCOL',
  });
});

test('a download that completes in time resolves with the body', async () => {
  const s = await server((req, res) => res.end('hello'));
  try {
    const body = await get(`http://127.0.0.1:${s.address().port}/a`, { timeoutMs: 5000, client: http });
    assert.equal(body.toString(), 'hello');
  } finally {
    s.closeAllConnections?.();
    s.close();
  }
});

test('glibc below the release floor is refused', () => {
  assert.match(libcProblem({}), /musl/);
  assert.match(libcProblem({ glibcVersionRuntime: '2.31' }), /glibc 2\.35 or newer; this system has 2\.31/);
  assert.match(libcProblem({ glibcVersionRuntime: '1.99' }), /2\.35 or newer/);
  assert.equal(libcProblem({ glibcVersionRuntime: '2.35' }), null);
  assert.equal(libcProblem({ glibcVersionRuntime: '2.39' }), null);
  assert.equal(libcProblem({ glibcVersionRuntime: '3.0' }), null);
});

test('the launcher dies of the child signal instead of exiting 0', (t) => {
  if (process.platform === 'win32') return t.skip('POSIX signals');
  const work = tmp();
  try {
    const pkgDir = path.join(work, 'pkg');
    fs.cpSync(path.join(__dirname, '..', 'bin'), path.join(pkgDir, 'bin'), { recursive: true });
    fs.cpSync(path.join(__dirname, '..', 'lib'), path.join(pkgDir, 'lib'), { recursive: true });
    fs.copyFileSync(path.join(__dirname, '..', 'package.json'), path.join(pkgDir, 'package.json'));
    const vendor = path.join(pkgDir, 'vendor');
    fs.mkdirSync(vendor);
    fs.writeFileSync(path.join(vendor, 'oxmcp'), '#!/bin/sh\nkill -TERM $$\nsleep 5\n', { mode: 0o755 });
    fs.writeFileSync(path.join(vendor, 'oxmcp-tool'), '#!/bin/sh\n', { mode: 0o755 });
    const r = spawnSync(process.execPath, [path.join(pkgDir, 'bin', 'oxmcp.js')], { timeout: 10000 });
    assert.equal(r.signal, 'SIGTERM');
  } finally {
    cleanup(work);
  }
});
