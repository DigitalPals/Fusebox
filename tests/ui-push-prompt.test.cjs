const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Home's "Turn on notifications?", run from the dashboard's own sources: it shows
// while this device can get notifications and doesn't, and stays away once answered.
const source = fs.readFileSync(path.join(__dirname, '../ui/app.js'), 'utf8');
function piece(start) {
  const at = source.indexOf(start);
  assert.ok(at >= 0, `app.js no longer has ${start}`);
  const end = /^(async )?function/.test(start) ? source.indexOf('\n}\n', at) + 2 : source.indexOf('\n', at);
  return source.slice(at, end);
}

const DAY = 86400e3;
function device({ saved = {}, permission = 'default', answer = 'granted', push = true, secure = true, mine = false, storage = true } = {}) {
  const calls = [];
  const kept = { ...saved };
  const clock = { now: Date.parse('2026-12-23T12:00:00Z') };
  const subscription = { endpoint: 'https://push.example/me', options: {}, toJSON: () => ({ endpoint: 'https://push.example/me', keys: {} }), unsubscribe: async () => { browser.sub = null; } };
  const browser = { sub: mine ? subscription : null };
  const server = { subscriptions: mine ? [{ id: 'me', endpoint: subscription.endpoint, label: 'Phone' }] : [], down: false };
  const pushManager = { getSubscription: async () => browser.sub, subscribe: async () => (browser.sub = subscription) };
  const registration = { pushManager };
  const elements = { 'ov-push': { innerHTML: '' } };
  const Notification = { permission, requestPermission: async () => (Notification.permission = answer) };
  const context = {
    S: { push: { loaded: false, loading: false, status: null, endpoint: null, busy: false, msg: null, later: false } },
    store: {
      get: (k) => (storage && k in kept ? kept[k] : null),
      set: (k, v) => { if (storage) kept[k] = v; },
      del: (k) => { delete kept[k]; },
    },
    Date: class extends Date { static now() { return clock.now; } },
    window: { isSecureContext: secure, Notification, ...(push ? { PushManager: {} } : {}) },
    navigator: { serviceWorker: { getRegistration: async () => registration, register: async () => registration, ready: Promise.resolve(registration) } },
    Notification,
    location: { origin: 'https://box.example' },
    first: false,
    firstRun: () => context.first,
    esc: (s) => String(s ?? '').replaceAll('&', '&amp;').replaceAll('<', '&lt;'),
    patch: () => {},
    privateText: (s) => String(s ?? ''),
    patchChanged: (id, fn) => { elements[id].innerHTML = fn(); },
    pushDeviceInner: () => '', deviceLabel: () => 'Phone', pushKey: () => new Uint8Array(1), sameBytes: () => true,
    toast: (s) => calls.push(s),
    api: async (url, options) => {
      if (server.down) throw new Error('Fusebox is away');
      calls.push(`${options?.method || 'GET'} ${url}`);
      if (options?.method === 'POST') server.subscriptions = [{ id: 'me', endpoint: subscription.endpoint, label: 'Phone' }];
      if (options?.method === 'DELETE') server.subscriptions = [];
      return { public_key: 'key', subscriptions: server.subscriptions };
    },
  };
  vm.createContext(context);
  vm.runInContext([
    'const pushReady =', 'const pushMine =', 'async function loadPush(', 'function patchPush(', 'const PUSH_ASK_AGAIN =',
    'function pushAskable(', 'function pushAskHTML(', 'function pushLater(', 'async function pushOn(', 'async function pushOff(', 'async function pushAction(',
  ].map(piece).join('\n'), context);
  return { context, calls, kept, clock, server, browser, prompt: () => elements['ov-push'].innerHTML, open: () => context.loadPush() };
}

test('a device without notifications is asked, once the server has answered', async () => {
  const d = device();
  assert.equal(d.context.pushAskHTML(), '', 'nothing is known yet');
  await d.open();
  assert.match(d.prompt(), /Turn on notifications\?/);
  assert.match(d.prompt(), /data-act="push-later"[^>]*>Not now/);
  assert.match(d.prompt(), /data-act="push-on"[^>]*>Turn on/);

  await d.context.pushAction('push-on');
  assert.equal(d.prompt(), '', 'on: nothing left to ask');
  assert.ok(d.calls.includes('POST /push/subscriptions'));
  assert.ok(d.calls.includes('Notifications are on'));
});

test('a device is not asked when it has them, cannot have them, or the server is away', async () => {
  for (const [why, options] of [['on already', { mine: true }], ['blocked', { permission: 'denied' }], ['no push', { push: false }], ['no HTTPS', { secure: false }]]) {
    const d = device(options);
    await d.open();
    assert.equal(d.prompt(), '', why);
  }
  const away = device();
  away.server.down = true;
  await away.open();
  assert.equal(away.prompt(), '', 'unknown is not off');
});

test('connecting the first client comes before the question', async () => {
  const d = device();
  d.context.first = true;
  await d.open();
  assert.equal(d.prompt(), '');
  d.context.first = false;
  d.context.patchPush();
  assert.match(d.prompt(), /Turn on notifications\?/);
});

test('"Not now" waits 30 days, also after a reload', async () => {
  const d = device();
  await d.open();
  d.context.pushLater();
  assert.equal(d.prompt(), '');
  assert.ok(d.calls.includes('You can turn them on in Settings, under Notifications'));

  const later = async (days) => {
    const next = device({ saved: d.kept });
    next.clock.now += days * DAY;
    await next.open();
    return next.prompt();
  };
  assert.equal(await later(0), '');
  assert.equal(await later(29), '');
  assert.match(await later(30), /Turn on notifications\?/);

  const forgetful = device({ storage: false });
  await forgetful.open();
  forgetful.context.pushLater();
  assert.equal(forgetful.prompt(), '', 'without browser storage it still goes for this visit');
});

test('turning notifications off is an answer; turning them on again clears it', async () => {
  const d = device({ mine: true });
  await d.open();
  await d.context.pushAction('push-off');
  assert.equal(d.prompt(), '', 'not asked right after saying no');
  const next = device({ saved: d.kept });
  next.clock.now += 400 * DAY;
  await next.open();
  assert.equal(next.prompt(), '');

  await next.context.pushAction('push-on');
  assert.equal('push-ask' in next.kept, false);
  next.server.subscriptions = [];
  await next.open();
  assert.match(next.prompt(), /Turn on notifications\?/, 'a lost subscription is asked about');
});

test('closing the browser\'s own question keeps the prompt and says so; blocking ends it', async () => {
  const closed = device({ answer: 'default' });
  await closed.open();
  await closed.context.pushAction('push-on');
  assert.match(closed.prompt(), /role="alert">Notifications were not allowed\./);
  assert.match(closed.prompt(), /data-act="push-on" >Turn on/, 'and it can be tried again');

  const blocked = device({ answer: 'denied' });
  await blocked.open();
  await blocked.context.pushAction('push-on');
  assert.equal(blocked.prompt(), '');
});
