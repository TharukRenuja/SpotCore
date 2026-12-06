// Run from the repository root with Node 22+ and an installed browser:
// SPOTCORE_TEST_BROWSER=/path/to/chromium node crates/web/tests/js/minimal-browser.cjs
// Optional SPOTCORE_TEST_QT=1, SPOTCORE_TEST_SINGLE_PROCESS=1, and
// SPOTCORE_TEST_CASES=normal,reused,warm,slow,unknown,offline,live,live-throttled,live-high-latency.
// Profiles are disposable; no login, playback commands, or user profile is used.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { spawn, execFile } = require('node:child_process');
const { promisify } = require('node:util');
const run = promisify(execFile);
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

class Cdp {
  constructor(url) {
    this.ws = new WebSocket(url);
    this.sequence = 0;
    this.pending = new Map();
    this.listeners = [];
    this.ready = new Promise((resolve, reject) => {
      this.ws.onopen = resolve;
      this.ws.onerror = reject;
    });
    this.ws.onmessage = event => {
      const message = JSON.parse(event.data);
      const pending = this.pending.get(message.id);
      if (pending) {
        this.pending.delete(message.id);
        clearTimeout(pending.timer);
        if (message.error) pending.reject(new Error(message.error.message));
        else pending.resolve(message.result);
      } else {
        for (const listener of this.listeners) listener(message);
      }
    };
    this.ws.onclose = () => {
      for (const pending of this.pending.values()) {
        clearTimeout(pending.timer);
        pending.reject(new Error('test CDP connection closed'));
      }
      this.pending.clear();
    };
  }
  async call(method, params = {}) {
    await this.ready;
    const id = ++this.sequence;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`test CDP timeout: ${method}`));
      }, 30000);
      this.pending.set(id, { resolve, reject, timer });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  close() { this.ws.close(); }
}

async function freePort() {
  const server = net.createServer();
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return port;
}

async function scenario(browser, root, name) {
  const qt = process.env.SPOTCORE_TEST_QT === '1';
  const port = await freePort();
  const endpoint = `http://127.0.0.1:${port}`;
  const profile = path.join(root, 'profile');
  fs.mkdirSync(profile, { recursive: true });
  const logPath = path.join(root, `${name}.log`);
  const log = fs.openSync(logPath, 'a');
  const args = qt
    ? ['--profile-dir', profile, '--cdp-port', String(port), '--parent-pid', String(process.pid), '--services-only']
    : ['--headless=new', '--no-sandbox', '--disable-gpu', '--disable-extensions', '--no-first-run',
      `--remote-debugging-port=${port}`, `--user-data-dir=${profile}`, 'about:blank'];
  if (process.env.SPOTCORE_TEST_SINGLE_PROCESS === '1' && !qt) args.unshift('--single-process');
  if (process.env.SPOTCORE_TEST_MULTIPROCESS === '1' && qt) args.unshift('--multi-process');
  const child = spawn(browser, args, {
    detached: process.platform !== 'win32',
    stdio: ['ignore', 'ignore', log],
    env: { ...process.env, SPOTCORE_DEFER_PAGE: '1', QT_QPA_PLATFORM: 'offscreen', QT_OPENGL: 'software', QT_QPA_OFFSCREEN_NO_GLX: '1' },
  });
  fs.closeSync(log);
  let spawnError;
  child.on('error', error => { spawnError = error; });
  let cdp;
  const fixtureErrors = [];
  const started = Date.now();
  try {
    let pages;
    for (let attempt = 0; attempt < 150; attempt++) {
      if (spawnError) throw spawnError;
      if (child.exitCode !== null) throw new Error(`browser exited ${child.exitCode}; see ${logPath}`);
      try { pages = await (await fetch(`${endpoint}/json/list`)).json(); } catch {}
      if (pages?.some(page => page.type === 'page')) break;
      await sleep(100);
    }
    assert(pages?.some(page => page.type === 'page'), 'browser did not expose CDP');
    const version = await (await fetch(`${endpoint}/json/version`)).json();
    const target = pages.find(page => page.type === 'page' && page.url === 'about:blank') || pages.find(page => page.type === 'page');
    cdp = new Cdp(target.webSocketDebuggerUrl);
    // A killed test browser may restore its old fixture tab. Keep only the
    // explicitly selected tab in this disposable profile.
    for (const page of pages.filter(page => page.type === 'page' && page.id !== target.id)) {
      await cdp.call('Target.closeTarget', { targetId: page.id });
    }
    const live = name.startsWith('live');
    if (live) {
      await cdp.call('Network.enable');
      await cdp.call('Network.setBlockedURLs', { urls: ['*.png', '*.jpg', '*.jpeg', '*.webp', '*.gif', '*.svg', '*.woff', '*.woff2', '*.ttf', '*google-analytics.com*', '*branch.io*', '*recaptcha*'] });
    }
    if (name === 'live-throttled' || name === 'live-high-latency') {
      await cdp.call('Network.enable');
      await cdp.call('Network.emulateNetworkConditions', {
        offline: false, latency: name === 'live-high-latency' ? 1000 : 350,
        downloadThroughput: name === 'live-high-latency' ? 512 * 1024 : 1024 * 1024,
        uploadThroughput: 128 * 1024, connectionType: 'cellular3g',
      });
    }
    let recovered = false;
    if (!live) {
      const script = 'https://open.spotifycdn.com/cdn/build/web-player/web-player.fixture.js';
      const source = `/*${'x'.repeat(1024 * 1024)}*/async function TE(){return {getFeatureFlags(){return {}},getRegistry(){return {}}}};async function boot(){let o=await TE(),l=o.getFeatureFlags(),u=o.getRegistry();window.__fullUI=true};boot();`;
      cdp.listeners.push(async message => {
        if (message.method !== 'Fetch.requestPaused') return;
        const request = message.params;
        try {
          const bundle = request.request.url === script;
          if (bundle && name === 'slow') await sleep(18000);
          if (bundle && name === 'offline' && !recovered) {
            await cdp.call('Fetch.failRequest', { requestId: request.requestId, errorReason: 'InternetDisconnected' });
            return;
          }
          const body = bundle ? (name === 'unknown' && !recovered ? 'window.__fullUI=true;' : source) : `<!doctype html><script src="${script}"></script>`;
          await cdp.call('Fetch.fulfillRequest', {
            requestId: request.requestId, responseCode: 200,
            responseHeaders: [
              { name: 'Content-Type', value: bundle ? 'application/javascript' : 'text/html' },
              { name: 'Cache-Control', value: 'public, max-age=3600' },
            ],
            body: Buffer.from(body).toString('base64'),
          });
        } catch (error) { fixtureErrors.push(error.message); }
      });
      await cdp.call('Fetch.enable', { patterns: [
        { urlPattern: 'https://open.spotify.com/*', requestStage: 'Request' },
        { urlPattern: script, requestStage: 'Request' },
      ] });
      if (name === 'warm') {
        await cdp.call('Page.enable');
        await cdp.call('Page.navigate', { url: 'https://open.spotify.com/preferences' });
        let executed = false;
        for (let attempt = 0; attempt < 100; attempt++) {
          const result = await cdp.call('Runtime.evaluate', { expression: '!!window.__fullUI', returnByValue: true });
          if (result.result.value) { executed = true; break; }
          await sleep(100);
        }
        assert(executed, 'original bundle must execute before the warm-cache test');
      }
    }
    const failure = name === 'unknown' || name === 'offline';
    const test = failure ? 'real_browser_rejects_unusable_bootstrap' : 'real_browser_executes_minimal_bootstrap';
    const result = await run('cargo', ['test', '--locked', '-p', 'spotcore-web', '--lib', `page::tests::${test}`, '--', '--ignored', '--exact'], {
      env: { ...process.env, SPOTCORE_TEST_CDP: endpoint }, timeout: 200000, maxBuffer: 2 * 1024 * 1024,
    });
    assert.match(result.stdout, /1 passed/);
    if (failure) {
      recovered = true;
      const retry = await run('cargo', ['test', '--locked', '-p', 'spotcore-web', '--lib', 'page::tests::real_browser_executes_minimal_bootstrap', '--', '--ignored', '--exact'], {
        env: { ...process.env, SPOTCORE_TEST_CDP: endpoint }, timeout: 200000, maxBuffer: 2 * 1024 * 1024,
      });
      assert.match(retry.stdout, /1 passed/);
    }
    assert.deepEqual(fixtureErrors, []);
    console.log(JSON.stringify({ browser: version.Browser, scenario: name, status: 'passed', seconds: +((Date.now() - started) / 1000).toFixed(2) }));
  } catch (error) {
    if (cdp) {
      try {
        const result = await cdp.call('Runtime.evaluate', { expression: 'JSON.stringify({ready:document.readyState,minimal:!!window.__spotcorePlatform,full:!!document.querySelector("#main [data-testid]"),scripts:document.scripts.length})', returnByValue: true });
        console.error('Failure runtime:', result.result.value);
      } catch {}
    }
    throw error;
  } finally {
    cdp?.close();
    const exited = new Promise(resolve => { if (child.exitCode !== null) resolve(); else child.once('exit', resolve); });
    try {
      if (process.platform === 'win32') child.kill();
      else process.kill(-child.pid, 'SIGTERM');
    } catch {}
    await Promise.race([exited, sleep(3000)]);
    if (child.exitCode === null && child.signalCode === null) {
      try { if (process.platform === 'win32') child.kill('SIGKILL'); else process.kill(-child.pid, 'SIGKILL'); } catch {}
    }
  }
}

(async () => {
  const browser = process.env.SPOTCORE_TEST_BROWSER;
  assert(browser, 'set SPOTCORE_TEST_BROWSER to a browser executable');
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'spotcore-minimal-'));
  let passed = false;
  try {
    await run('cargo', ['test', '--locked', '-p', 'spotcore-web', '--lib', '--no-run'], { maxBuffer: 2 * 1024 * 1024 });
    for (const name of (process.env.SPOTCORE_TEST_CASES || 'normal,reused,warm,slow,unknown').split(',')) {
      assert(['normal', 'reused', 'warm', 'slow', 'unknown', 'offline', 'live', 'live-throttled', 'live-high-latency'].includes(name));
      await scenario(browser, root, name);
    }
    passed = true;
  } finally {
    if (passed) fs.rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    else console.error(`Isolated browser diagnostics retained at ${root}`);
  }
})().catch(error => {
  console.error(error.stdout || '', error.stderr || '', error.message);
  process.exitCode = 1;
});
