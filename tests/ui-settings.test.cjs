const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Settings: one page with every setting, its search, old addresses, and how it saves.
const read = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const app = read('app.js');
const piece = (start) => { const at = app.indexOf(start); assert.ok(at >= 0, `app.js no longer has ${start}`); const end = /^(async )?function/.test(start) ? app.indexOf('\n}\n', at) + 2 : app.indexOf('\n', at); return app.slice(at, end); };
const helpers = ['const esc = (v) =>', "const HIDDEN = '", 'const plural = (n, word', 'function fmt(n) {', 'const plain = (s) =>', 'const home = (path)'].map(piece).join('\n');

const SAVED = {
  host: '127.0.0.1', port: 8317, 'auth-dir': '~/.fusebox', tls: { enable: false, cert: '', key: '' }, 'api-keys': [], 'named-clients': [], 'management-key': '', 'management-allow-remote': null,
  routing: 'least-used', 'five-hour-reserve-percent': 30, 'banked-resets': false, 'banked-reset-policy': { 'expiry-priority-hours': 168, 'auto-redeem': false },
  'window-starter': { mode: 'off', accounts: [], model: 'claude-haiku-4-5-20251001', timezone: 'UTC', weekdays: [1, 2, 3, 4, 5], start: '08:00', end: '18:00' },
  'request-retry': 3, 'first-token-timeout-seconds': 120, 'latency-routing': false, 'session-affinity': true, 'session-affinity-idle-seconds': 86400, 'provider-session-idle-seconds': 1800, 'force-model-prefix': false,
  'prompt-cache': { scope: 'session', namespace: '', 'on-incompatible': 'drop' }, translation: { 'allow-service-tier': false }, embeddings: { concurrency: 1, 'cache-seconds': 0, 'cache-bytes': 16777216 },
  'request-limits': { 'text-body-bytes': 268435456, 'media-body-bytes': 268435456, 'max-in-flight': 0, 'max-in-flight-body-bytes': 0 },
  'stream-limits': { 'event-bytes': 16777216, 'media-event-bytes': 67108864, 'bootstrap-bytes': 2097152, 'pre-output-timeout-seconds': 0 },
  'proxy-url': '', 'codex-websockets': true, 'claude-cloak': true, 'claude-subscription-fast-mode': false, debug: false, 'log-format': 'text',
  notifications: { 'sign-in-expired': true, 'provider-exhausted': true, 'account-used-up': false, 'account-errors': false, 'client-new-address': true, 'banked-resets': true, renewals: true, 'renewals-day-before': false, webhooks: [] },
  'claude-api-key': [], 'codex-api-key': [], 'gemini-api-key': [{ 'api-key': 'AIzaSyD8vQ2mL0pX4rT6Qk3w' }], 'vertex-api-key': [], 'kimi-api-key': [], 'xai-api-key': [], 'meta-api-key': [], 'openai-compatibility': [],
  'model-groups': {}, 'background-model': null, 'oauth-model-alias': {}, 'oauth-excluded-models': {}, 'extra-models': {}, 'model-capabilities': {},
};
const clone = (v) => JSON.parse(JSON.stringify(v));

function settings(change = {}, { origin = 'http://127.0.0.1:8317', extra = {}, values = {} } = {}) {
  const sent = [], toasts = [];
  const url = new URL(origin);
  const saved = { ...clone(SAVED), ...values };
  const context = {
    S: { private: false, route: 'config', theme: 'system', accounts: [], models: [], overview: {}, key: '', push: { loaded: true, status: null },
      config: { values: { ...clone(saved), ...change }, saved, defaults: {}, revision: 'r0', path: '/home/maya/.fusebox/config.yaml', ignored: [], restart_fields: [], msg: null, busy: false, loading: false, q: '', hit: null, go: null,
        provider: 'claude', oauthProvider: 'claude', errors: {}, opens: {}, secrets: {}, raw: { text: null, saved: null }, review: null, webhooks: { draft: '', error: '', testing: null, results: {} } } },
    location: { origin, host: url.host, hostname: url.hostname, port: url.port, protocol: url.protocol, hash: '#/settings' }, URL, Intl, setTimeout,
    window: { fuseboxLanguage: { current: 'en', set: (l) => toasts.push(`language ${l}`) } }, store: { set: (k, v) => toasts.push(`${k}=${v}`), del: (k) => toasts.push(`${k} gone`) }, ws: { close() {} },
    ICON: { chev: '', search: '' }, MOD: 'Ctrl ', document: { addEventListener() {}, querySelectorAll: () => [], getElementById: () => null, querySelector: () => null }, CSS: { escape: (s) => s },
    acctLabel: (a) => a.label, noShortLimit: () => false, logo: () => '', pushDeviceHTML: () => '<h3>This device</h3>', PROVIDER: {},
    applyTheme() {}, togglePrivacy: () => toasts.push('privacy'), skeletonHTML: () => 'loading', trapFocus() {},
    render() {}, patch() {}, patchChanged() {}, refreshAccounts() {}, $: () => null, $$: () => [], toast: (t) => toasts.push(t), PAGE_HASH: { config: '#/settings', models: '#/models' },
    api: async (at, opts = {}) => {
      const body = opts.body ? JSON.parse(opts.body) : null;
      sent.push({ at, method: opts.method || 'GET', ...body });
      if (at !== '/config/settings') return {};
      if (body?.dry_run) return { before: 'port: 8317', after: 'port: 9000' };
      return { values: { ...clone(context.S.config.saved), ...(body?.changes || {}) }, defaults: {}, revision: 'r1' };
    },
    ...extra,
  };
  vm.createContext(context);
  vm.runInContext(`var SIDES = {};\n${helpers}\n${read('clients.js')}\n${read('config.js')}`, context);
  vm.runInContext('S.config.named = namedIdle()', context);
  const run = (code) => vm.runInContext(code, context);
  return { run, S: context.S, config: context.S.config, sent, toasts, json: (code) => JSON.parse(run(`JSON.stringify(${code})`)), text: (code = 'settingsListHTML()') => run(code).replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ') };
}

// Every setting the Config page had before the redesign, by its place in the file.
const BEFORE = ['host', 'port', 'auth-dir', 'tls.enable', 'tls.cert', 'tls.key', 'management-key', 'management-allow-remote', 'routing', 'five-hour-reserve-percent', 'banked-reset-policy.expiry-priority-hours', 'banked-reset-policy.auto-redeem',
  'request-retry', 'first-token-timeout-seconds', 'session-affinity', 'session-affinity-idle-seconds', 'provider-session-idle-seconds', 'prompt-cache.scope', 'prompt-cache.namespace', 'prompt-cache.on-incompatible', 'latency-routing',
  'window-starter.mode', 'window-starter.accounts', 'window-starter.model', 'window-starter.timezone', 'window-starter.weekdays', 'window-starter.start', 'window-starter.end', 'translation.allow-service-tier', 'force-model-prefix',
  'proxy-url', 'codex-websockets', 'claude-cloak', 'claude-subscription-fast-mode', 'client-identities', 'banked-resets', 'embeddings.concurrency', 'embeddings.cache-seconds', 'embeddings.cache-bytes',
  'stream-limits.pre-output-timeout-seconds', 'stream-limits.event-bytes', 'stream-limits.media-event-bytes', 'stream-limits.bootstrap-bytes', 'request-limits.text-body-bytes', 'request-limits.media-body-bytes', 'request-limits.max-in-flight', 'request-limits.max-in-flight-body-bytes',
  'push', 'notifications.webhooks', 'notifications.sign-in-expired', 'notifications.provider-exhausted', 'notifications.account-used-up', 'notifications.account-errors', 'notifications.client-new-address', 'notifications.banked-resets', 'notifications.renewals', 'notifications.renewals-day-before',
  'debug', 'log-format', 'provider-keys', 'ignored', 'yaml'];

test('every setting there was is still on the page, and drawn', () => {
  const page = settings({ routing: 'smart-quota', tls: { enable: true, cert: '', key: '' }, 'window-starter': { ...SAVED['window-starter'], mode: 'working-hours' } });
  const keys = page.json('SETTING_GROUPS.flatMap((g) => settingRows(g).map((r) => r.key))');
  assert.deepEqual(BEFORE.filter((k) => !keys.includes(k)), []);
  assert.equal(new Set(keys).size, keys.length, 'no setting twice');
  page.run('for (const g of SETTING_GROUPS) S.config.opens[`adv:${g.id}`] = true');
  const html = page.run('settingsListHTML()');
  for (const key of BEFORE) assert.ok(html.includes(`data-setting="${key}"`), key);
  assert.doesNotMatch(html, /undefined|NaN|\[object/);
  // Those of the Models page are named with the way there, not drawn.
  for (const key of ['model-groups', 'background-model', 'oauth-model-alias', 'oauth-excluded-models', 'extra-models', 'model-capabilities']) assert.ok(page.json('SETTINGS_ELSEWHERE').some(([, words, hash]) => words.includes(key) && hash === '#/models'), key);
});

test('folded groups are not drawn until they are opened', () => {
  const page = settings();
  assert.ok(!page.run('settingsListHTML()').includes('data-setting="yaml"'));
  assert.deepEqual(page.sent, [], 'the settings file is not read before someone wants it');
});

test('a setting is found by its new name, its old name, its key and what it says', () => {
  const page = settings();
  const find = (q) => { page.config.q = q; return page.run('settingsListHTML()'); };
  for (const q of ['Which account gets', 'round robin', 'routing', 'smart quota', 'Uses up'].slice(0, 4)) assert.ok(find(q).includes('data-setting="routing"'), q);
  for (const q of ['session affinity', 'session-affinity', 'Keep a conversation', 'limits last longer']) assert.ok(find(q).includes('data-setting="session-affinity"'), q);
  assert.ok(find('request_retry').includes('data-setting="request-retry"'));
  assert.ok(find('stream-limits.event-bytes').includes('data-setting="stream-limits.event-bytes"'), 'also one from a fold');
  assert.ok(!find('session affinity').includes('data-setting="port"'));
  assert.ok(find('usd-per-month').includes('href="#/clients"') && find('fallback').includes('href="#/models"'));
  assert.match(find('no such thing'), /Nothing found/);
});

test('Find anything gets every setting with an address that leads to it', () => {
  const page = settings();
  const index = page.json('settingsIndex()');
  assert.ok(index.length > 60);
  for (const { label, words, hash } of index) {
    assert.ok(label && words, hash);
    if (!hash.startsWith('#/settings/')) continue;
    page.run(`settingsGo(decodeURIComponent(${JSON.stringify(hash.slice(11))}))`);
    assert.ok(page.config.hit, hash);
    assert.ok(page.run('settingsListHTML()').includes(`data-setting="${page.config.hit}"`), `${hash} is on the page with its fold open`);
  }
});

test('the old sections and the links of notifications land in the right group', () => {
  const page = settings();
  const place = (name) => page.json(`settingPlace(${JSON.stringify(name)})?.group.id`);
  for (const [old, group] of [['server', 'server'], ['access', 'access'], ['routing', 'sharing'], ['connections', 'reach'], ['providers', 'keys'], ['notifications', 'notifications'], ['diagnostics', 'history'], ['yaml', 'file'], ['usage', 'history'], ['host', 'server'], ['tls', 'server']]) assert.equal(place(old), group, old);
  assert.equal(page.run('settingPlace("nonsense")'), null);
  page.run('settingsGo("gemini-api-key.0")');
  assert.equal(page.config.provider, 'gemini');
  assert.ok(page.config.opens['adv:keys'] && page.config.opens['gemini-api-key:0']);
  // The panel of an API key's account knows which entry is its own.
  assert.equal(page.run(`providerKeyHash({ kind: 'api-key', provider: 'gemini', label: 'AIzaSy…Qk3w' })`), '#/settings/gemini-api-key.0');
  assert.equal(page.run(`providerKeyHash({ kind: 'api-key', provider: 'xai', label: 'xai-K2…AbCd' })`), '#/settings/keys');
  // Old addresses of moved sections go to their pages.
  const parse = (hash) => vm.runInNewContext(`${piece('const ROUTES =')}\n${piece('const ALIAS =')}\n${piece('function parseHash()')}\nparseHash()`, { location: { hash }, URLSearchParams });
  for (const [hash, route, sub] of [['#/config/clients', 'clients', null], ['#/settings/models', 'models', null], ['#/config/routing', 'config', 'routing'], ['#/settings/notifications', 'config', 'notifications']]) { const r = parse(hash); assert.deepEqual([r.route, r.sub], [route, sub], hash); }
});

test('the bar counts changed settings, not parts of the file, and is gone without any', () => {
  const page = settings();
  assert.equal(page.run('configFootHTML()'), '');
  page.run("configSet(['routing'], 'round-robin'); configSet(['notifications', 'renewals'], false); configSet(['notifications', 'account-errors'], true)");
  assert.deepEqual(page.json('changedSettings().map((x) => x.group)'), ['sharing', 'notifications', 'notifications']);
  assert.match(page.text('configFootHTML()'), /^ ?3 changes not saved See changes Undo Save/);
  page.run("configSet(['model-groups'], { smart: ['a'] })");
  assert.ok(page.json('changedSettings()').some((x) => x.label === 'Model groups'), 'also one of the Models page');
  page.run('discardConfig()');
  assert.equal(page.run('configFootHTML()'), '');
});

test('an ordinary change is saved at once; one that needs a restart or decides who gets in is looked at first', async () => {
  let page = settings({ routing: 'round-robin' });
  await page.run('saveConfig()');
  assert.deepEqual(page.sent.map((s) => [s.method, !!s.dry_run, s.changes]), [['PATCH', false, { routing: 'round-robin' }]]);
  assert.deepEqual(page.toasts, ['Saved']);
  for (const [change, note] of [[{ port: 9000 }, /restart/], [{ debug: true }, /restart/], [{ 'management-key': 'new' }, /enter the new key/], [{ 'management-allow-remote': false }, /only open on the computer/], [{ 'auth-dir': '/new' }, /new folder/]]) {
    page = settings(change);
    await page.run('saveConfig()');
    assert.deepEqual(page.sent.map((s) => !!s.dry_run), [true], 'nothing is saved yet');
    assert.match(page.text('configReviewHTML()'), note);
    await page.run('confirmReview()');
    assert.deepEqual(page.sent.at(-1).changes, change);
    assert.equal(page.sent.at(-1).dry_run, undefined);
  }
  // From another computer it says when that locks you out.
  page = settings({ 'management-allow-remote': false }, { origin: 'https://box.example.ts.net' });
  await page.run('saveConfig()');
  assert.match(page.text('configReviewHTML()'), /you will be locked out/);
});

test('a new dashboard key keeps this browser signed in', async () => {
  const page = settings({ 'management-key': 'new-key' });
  await page.run('saveConfig()');
  await page.run('confirmReview()');
  assert.equal(page.S.key, 'new-key');
  assert.ok(page.toasts.includes('key=new-key'));
});

test('a value that can’t be is named with its setting, and its fold opens', () => {
  const page = settings({ 'request-retry': null });
  assert.equal(page.run('configValidate()'), false);
  assert.match(page.text('configFootHTML()'), /Accounts to try before giving up: Enter a number, 0 or more\./);
  assert.ok(page.config.opens['adv:reach']);
  for (const [change, message] of [[{ port: 70000 }, 'Port: Enter a number from 1 to 65535.'], [{ host: 'my-server' }, 'Address Fusebox listens on: Enter an IPv4 or IPv6 address.'], [{ 'auth-dir': ' ' }, 'Folder for sign-ins: Fill this in.'],
    [{ 'proxy-url': 'nonsense' }, 'Proxy: Use a complete HTTP, HTTPS or SOCKS5 URL.'], [{ 'session-affinity-idle-seconds': 5 }, 'Forget a quiet conversation after: Enter'], [{ 'window-starter': { ...SAVED['window-starter'], mode: 'always', model: 'gpt-6' } }, 'Model for the small request: Enter a Claude model']]) {
    const p = settings(change);
    assert.equal(p.run('configValidate()'), false, message);
    assert.ok(p.text('configFootHTML()').includes(message), p.text('configFootHTML()'));
  }
  // What the file already holds is never in the way of another change.
  assert.equal(settings({ routing: 'round-robin' }, { values: { 'request-retry': -1 } }).run('configValidate()'), true);
});

test('large values show in units people use and stay exact in the file', () => {
  const page = settings();
  page.run('for (const g of SETTING_GROUPS) S.config.opens[`adv:${g.id}`] = true');
  const html = page.run('settingsListHTML()');
  const input = (key) => new RegExp(`data-setting="${key}"[\\s\\S]*?<input[^>]*value="([^"]*)"`).exec(html)[1];
  assert.equal(input('stream-limits.event-bytes'), '16');
  assert.equal(input('session-affinity-idle-seconds'), '24');
  assert.equal(input('provider-session-idle-seconds'), '30');
  assert.equal(input('first-token-timeout-seconds'), '120');
});

test('saved resets are only used automatically with what that needs, and can always be switched off', () => {
  const auto = (change) => { const page = settings(change); return /data-setting="banked-reset-policy.auto-redeem"[\s\S]*?<button[^>]*>/.exec(page.run('settingsListHTML()'))[0]; };
  assert.match(auto({}), /“Resets soonest first” and “Show saved resets”[\s\S]* disabled/);
  assert.doesNotMatch(auto({ routing: 'smart-quota', 'banked-resets': true }), / disabled/);
  assert.match(auto({ routing: 'smart-quota', 'banked-resets': true }), /even if nothing was used/);
  assert.doesNotMatch(auto({ 'banked-reset-policy': { 'expiry-priority-hours': 168, 'auto-redeem': true } }), / disabled/);
});

test('a switch for something newer than the server is off until the file says otherwise', () => {
  const at = (page) => /data-setting="notifications.runs-out-early"[\s\S]*?aria-checked="(\w+)"/.exec(page.run('settingsListHTML()'))[1];
  assert.equal(at(settings()), 'false');
  assert.equal(at(settings({ notifications: { ...SAVED.notifications, 'runs-out-early': true } })), 'true');
});

test('looks act at once in this browser; another language waits for unsaved changes', () => {
  const page = settings();
  page.run("lookAction('look-theme', 'dark')");
  assert.ok(page.toasts.includes('theme=dark') && page.S.theme === 'dark');
  assert.equal(page.run('configDirty()'), false);
  page.run("configSet(['debug'], true); lookAction('look-language', 'zh')");
  assert.ok(!page.toasts.includes('language zh'));
  page.run("discardConfig(); lookAction('look-language', 'zh')");
  assert.ok(page.toasts.includes('language zh'));
});

test('privacy hides paths, the proxy and webhook hosts', () => {
  const page = settings({ 'proxy-url': 'http://user:pw@10.1.1.1:80', notifications: { ...SAVED.notifications, webhooks: ['https://chat.example.com/x'] } });
  page.S.private = true;
  page.run("for (const id of ['server', 'reach', 'file']) S.config.opens[`adv:${id}`] = true");
  const html = page.run('settingsListHTML()');
  assert.ok(!html.includes('chat.example.com') && !page.text().includes('.fusebox/config.yaml'));
  for (const key of ['proxy-url', 'auth-dir', 'host']) assert.match(html, new RegExp(`data-setting="${key}"[\\s\\S]*?<input[^>]*type="password"`), key);
  assert.ok(html.includes('stays hidden while emails and keys are'));
});

test('a change made elsewhere in the meantime is kept: another setting is fine, the same one is not', async () => {
  const world = (theirs) => {
    let now = { ...clone(SAVED), ...theirs }, revision = 'r9';
    const sent = [];
    const page = settings({ routing: 'round-robin', debug: true }, { extra: { api: async (at, opts = {}) => {
      if (opts.method !== 'PATCH') return { values: clone(now), defaults: {}, revision };
      const body = JSON.parse(opts.body);
      if (body.revision !== revision) throw Object.assign(new Error('The config changed since you opened it.'), { status: 409 });
      sent.push(body.changes); now = { ...now, ...body.changes }; revision = 'r10';
      return { values: clone(now), defaults: {}, revision };
    } } });
    return { page, sent, now: () => now };
  };
  // A new client, added by another tool: both changes end up in the file.
  const client = { id: 'whombat', label: 'Whombat', key: 'wbgw_1' };
  let w = world({ 'named-clients': [client] });
  await w.page.run("commitConfig({ routing: 'round-robin' })");
  assert.deepEqual(w.sent, [{ routing: 'round-robin' }]);
  assert.deepEqual(w.now()['named-clients'], [client]);
  assert.equal(w.page.config.values.debug, true, 'the edit that was not part of this save is still there');
  assert.equal(w.page.run('changedSettings().length'), 1);
  // The same setting changed: theirs stays, and it says so.
  w = world({ routing: 'fill-first' });
  await w.page.run("commitConfig({ routing: 'round-robin' })");
  assert.deepEqual(w.sent, []);
  assert.equal(w.page.config.values.routing, 'round-robin', 'nothing typed is lost');
  assert.match(w.page.text('configFootHTML()'), /changed since you opened it.*Read the file again/);
});
