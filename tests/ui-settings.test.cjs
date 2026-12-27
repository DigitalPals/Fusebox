const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Settings: one page with every setting, its search, old addresses, and how it saves.
const read = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const app = read('app.js');
const piece = (start) => { const at = app.indexOf(start); assert.ok(at >= 0, `app.js no longer has ${start}`); const end = /^(async )?function/.test(start) ? app.indexOf('\n}\n', at) + 2 : app.indexOf('\n', at); return app.slice(at, end); };
const helpers = ['const esc = (v) =>', "const HIDDEN = '", 'const EMAIL =', 'const KEY_ENDS =', 'const hideEmails =', 'const who =', 'const plural = (n, word', 'function fmt(n) {', 'const plain = (s) =>', 'const home = (path)'].map(piece).join('\n');
const messages = (() => { const s = read('requests.js'); const at = s.indexOf("// A provider's or Fusebox's own message"), to = s.indexOf('// Why it failed or stopped'); assert.ok(at >= 0 && to > at); return s.slice(at, to); })();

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
  vm.runInContext(`var SIDES = {};\n${helpers}\n${messages}\nconst ownAddress = () => (S.private ? HIDDEN : location.host);\nconst editsWaiting = () => configDirty() || rawDirty() || draftsWaiting();\n${read('clients.js')}\n${read('config.js')}`, context);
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

// One settings file and what a server does with it: a save needs the revision it was made against.
function world(edits, theirs = null) {
  const w = { now: clone(SAVED), revision: 0, sent: [] };
  w.api = async (at, opts = {}) => {
    if (at === '/config' && opts.method === 'PUT') { const b = JSON.parse(opts.body); if (b.revision !== `r${w.revision}`) throw Object.assign(new Error('The config changed since you opened it.'), { status: 409 }); return { revision: 'x' }; }
    if (opts.method !== 'PATCH') return { values: clone(w.now), defaults: {}, revision: `r${w.revision}` };
    const body = JSON.parse(opts.body);
    if (body.revision !== `r${w.revision}`) throw Object.assign(new Error('The config changed since you opened it.'), { status: 409 });
    if (body.dry_run) return { before: 'a: 1', after: 'a: 2' };
    w.sent.push(body.changes);
    Object.assign(w.now, clone(body.changes)); w.revision++;
    return { values: clone(w.now), defaults: {}, revision: `r${w.revision}` };
  };
  w.page = settings(edits, { extra: { api: w.api } });
  if (theirs) { Object.assign(w.now, clone(theirs)); w.revision++; }
  w.save = () => w.page.run('saveConfig()');
  return w;
}
const events = (change) => ({ ...SAVED.notifications, ...change });

test('someone else saved another setting meanwhile: both are kept, also inside one block of the file', async () => {
  // A new client, added by another tool, and a switch next to the one that was changed here.
  const client = { id: 'whombat', label: 'Whombat', key: 'wbgw_1' };
  const w = world({ routing: 'round-robin', notifications: events({ renewals: false }) }, { 'named-clients': [client], notifications: events({ 'account-errors': true }) });
  await w.save();
  assert.deepEqual(w.now['named-clients'], [client]);
  assert.equal(w.now.routing, 'round-robin');
  assert.deepEqual([w.now.notifications.renewals, w.now.notifications['account-errors']], [false, true]);
  assert.equal(w.page.run('configDirty()'), false);
});

test('someone else saved the same setting meanwhile: nothing is written over until it is said', async () => {
  for (const [edits, theirs, name, read] of [
    [{ routing: 'round-robin' }, { routing: 'fill-first' }, 'Which account gets the next conversation', (v) => v.routing],
    [{ 'embeddings': { ...SAVED.embeddings, 'cache-seconds': 60 } }, { embeddings: { ...SAVED.embeddings, 'cache-seconds': 90, concurrency: 4 } }, 'Keep embedding results for', (v) => v.embeddings],
    [{ 'gemini-api-key': [{ 'api-key': 'mine' }] }, { 'gemini-api-key': [{ 'api-key': 'theirs' }] }, 'Gemini keys', (v) => v['gemini-api-key']],
    [{ 'oauth-excluded-models': { claude: ['a'] } }, { 'oauth-excluded-models': { claude: ['b'] } }, 'Hidden models', (v) => v['oauth-excluded-models']],
  ]) {
    const w = world(edits, theirs);
    const key = Object.keys(edits)[0];
    const before = clone(w.now);
    await w.save();
    assert.deepEqual(w.sent, [], name);
    assert.deepEqual(w.now, before, 'theirs is untouched');
    assert.match(w.page.text('configFootHTML()'), new RegExp(`“${name}” was changed somewhere else too\\. +Save again to use yours, or undo to keep theirs\\.`));
    // Undo shows theirs.
    const kept = clone(w.page.config.values);
    w.page.run('discardConfig()');
    assert.deepEqual(clone(read(w.page.config.values)), read(before));
    // Saving again is a choice, and still keeps what only they changed.
    w.page.config.values = kept;
    await w.save();
    assert.deepEqual(clone(w.now[key]), clone(kept[key]));
    if (key === 'embeddings') assert.deepEqual(w.now.embeddings, { ...SAVED.embeddings, 'cache-seconds': 60, concurrency: 4 });
  }
});

test('a newer file that came in with another save counts as well, whoever took it in', async () => {
  const w = world({ routing: 'round-robin' });
  Object.assign(w.now, { routing: 'fill-first' }); w.revision++;
  // A client saved here takes in the newer settings on its way.
  await w.page.run("saveClients(() => ({ 'named-clients': [{ id: 'a', label: 'A', key: 'k' }] }), 'Saved')");
  assert.deepEqual(w.sent, [{ 'named-clients': [{ id: 'a', label: 'A', key: 'k' }] }]);
  await w.save();
  assert.equal(w.now.routing, 'fill-first');
  assert.match(w.page.text('configFootHTML()'), /was changed somewhere else too/);
  await w.save();
  assert.equal(w.now.routing, 'round-robin');
});

test('a sheet that was open while they saved shows theirs first', async () => {
  const w = world({ port: 9000 });
  await w.save();
  assert.ok(w.page.config.review);
  Object.assign(w.now, { port: 7000 }); w.revision++;
  await w.page.run('confirmReview()');
  assert.equal(w.now.port, 7000);
  assert.match(w.page.text('configFootHTML()'), /“Port” was changed somewhere else too/);
  await w.save();
  assert.equal(w.now.port, 7000, 'this one is looked at once more');
  await w.page.run('confirmReview()');
  assert.equal(w.now.port, 9000);
});

test('the settings file as text is never written over a newer one', async () => {
  const w = world({}, { routing: 'fill-first' });
  Object.assign(w.page.config.raw, { text: 'port: 1', saved: 'port: 2', revision: 'r0' });
  await w.save();
  await w.page.run('confirmReview()');
  assert.match(w.page.text('configFootHTML()'), /changed since you opened it.*Read the file again/);
  assert.equal(w.page.config.raw.text, 'port: 1');
});

// The same page with listeners that can be fired, and one form that stays while its content changes.
function live(change = {}, options = {}) {
  const on = { document: {}, window: {}, form: {} };
  const listen = (to) => (type, f) => { (on[to][type] ||= []).push(f); };
  const form = { addEventListener: listen('form') };
  const page = settings(change, { ...options, extra: {
    window: { addEventListener: listen('window'), fuseboxLanguage: { current: 'en' } },
    document: { addEventListener: listen('document'), querySelectorAll: () => [], getElementById: () => null, querySelector: () => null },
    $: (sel) => (sel === '#config-form' ? form : sel === '.review' ? page.sheet : null), scrollTo() {},
    trapFocus: (e, root) => { if (!root) throw new Error('no dialog'); page.trapped = true; }, ...options.extra } });
  page.S.config.opens = {};
  Object.assign(page, { sheet: null, trapped: false, fire: (to, type, e) => { for (const f of on[to][type] || []) f({ preventDefault() {}, stopImmediatePropagation() {}, ...e }); }, on, listen });
  return page;
}

test('typing in the settings file counts whichever text area shows it: after a fold, after a search', () => {
  const page = live();
  Object.assign(page.config.raw, { text: 'port: 1', saved: 'port: 1', revision: 'r0' });
  page.config.opens['adv:file'] = true;
  page.run('bindConfig()'); // once, as a render does
  const area = (value) => ({ id: 'cfg-yaml', value, closest: () => null, selectionStart: 0, selectionEnd: 0, readOnly: false, setRangeText(t) { this.value = t + this.value; } });
  // The fold closed and opened again, which draws another text area.
  page.config.opens['adv:file'] = false;
  page.config.opens['adv:file'] = true;
  page.fire('form', 'input', { target: area('port: 2') });
  assert.equal(page.run('rawDirty()'), true);
  assert.match(page.text('configFootHTML()'), /settings file has changes that aren’t saved/);
  // A search and back: the edit is what is drawn.
  page.config.q = 'config.yaml';
  assert.ok(page.run('settingsListHTML()').includes('>port: 2</textarea>'));
  page.config.q = '';
  assert.ok(page.run('settingsListHTML()').includes('>port: 2</textarea>'));
  const again = area('port: 2');
  page.fire('form', 'keydown', { target: again, key: 'Tab', shiftKey: false });
  assert.equal(page.config.raw.text, '  port: 2');
  page.fire('form', 'keydown', { target: { ...area('x'), id: 'other' }, key: 'Tab' });
  assert.equal(page.config.raw.text, '  port: 2');
});

test('a review sheet ends with its page, a late preview opens none, and Tab is only kept in a sheet that shows', async () => {
  let answer;
  const page = live({ port: 9000 }, { extra: { api: () => new Promise((done) => { answer = () => done({ before: 'a', after: 'b' }); }) } });
  const leave = () => { page.S.route = 'overview'; page.fire('window', 'hashchange', {}); };
  const asked = page.run('saveConfig()');
  leave();
  answer();
  await asked;
  assert.equal(page.config.review, null, 'the answer came too late');
  assert.equal(page.config.busy, false);
  page.fire('document', 'keydown', { key: 'Tab', target: {} });
  page.S.route = 'config';
  const second = page.run('saveConfig()');
  answer();
  await second;
  assert.ok(page.config.review);
  page.fire('document', 'keydown', { key: 'Tab', target: {} }); // not drawn: nothing to keep the focus in
  assert.equal(page.trapped, false);
  page.sheet = {};
  page.fire('document', 'keydown', { key: 'Tab', target: {} });
  assert.equal(page.trapped, true);
  leave();
  assert.equal(page.config.review, null);
  assert.equal(page.config.values.port, 9000, 'the edit itself is kept');
});

test('settings are found by what is shown in Chinese, in the page and for Find anything', () => {
  const zh = { 通知: 1 };
  const names = { Notifications: '通知', Port: '端口', Models: '模型', 'Model groups and fallbacks': '模型组与备用' };
  const page = settings({}, { extra: { window: { fuseboxLanguage: { current: 'zh' }, FUSEBOX_I18N: { tr: (t) => names[t] || t } } } });
  const find = (q) => { page.config.q = q; return page.run('settingsListHTML()'); };
  assert.ok(Object.keys(zh).every((q) => find(q).includes('data-setting="notifications.renewals"')));
  assert.ok(find('端口').includes('data-setting="port"'));
  assert.ok(find('模型组').includes('href="#/models"'));
  assert.ok(find('session affinity').includes('data-setting="session-affinity"'), 'old and English names still count');
  const index = page.json('settingsIndex()');
  assert.ok(index.filter((x) => x.words.includes('通知')).length > 5);
  assert.ok(index.some((x) => x.hash === '#/models' && x.words.includes('模型组与备用')));
});

test('a provider key’s own link works before the settings are there, for keys that look the same too', async () => {
  const keys = { 'gemini-api-key': [{ 'api-key': 'AIzaSyAAAAAAAAAAAAQk3w' }, { 'api-key': 'AIzaSyBBBBBBBBBBBBQk3w' }], 'openai-compatibility': [{ name: 'openrouter', 'api-keys': ['k'] }] };
  const account = (id, provider, label, group) => ({ id, kind: 'api-key', provider, label, group });
  const accounts = [{ id: 'x', kind: 'oauth' }, account('g1', 'gemini', 'AIzaSy…Qk3w'), account('g2', 'gemini', 'AIzaSy…Qk3w'), account('o1', 'openai-compat', 'k', 'openrouter')];
  const moved = [];
  for (const [i, own] of [[1, 'gemini-api-key.0'], [2, 'gemini-api-key.1'], [3, 'openai-compatibility.0']]) {
    const page = settings({}, { values: keys, extra: { history: { replaceState: (_, __, hash) => moved.push(hash) } } });
    const { values } = page.config;
    page.S.accounts = accounts;
    page.config.values = null;
    const early = page.run(`providerKeyHash(S.accounts[${i}])`);
    assert.equal(early, `#/settings/key-${i}`, 'not the generic list, and no id in it');
    page.run(`settingsGo('key-${i}')`);
    page.config.values = values;
    page.run('configHTML()');
    assert.equal(moved.at(-1), `#/settings/${own}`);
    assert.equal(page.config.opens[own.replace('.', ':')], true);
    assert.equal(page.run(`providerKeyHash(S.accounts[${i}])`), `#/settings/${own}`);
  }
  // The same goes for a row that only exists with the settings.
  const page = settings({ tls: { enable: true, cert: '', key: '' } });
  const { values } = page.config;
  page.config.values = null;
  page.run("settingsGo('tls.cert')");
  page.config.values = values;
  page.run('configHTML()');
  assert.equal(page.config.hit, 'tls.cert');
});

test('names of keys, chats and folders hide with the rest, and nothing can be shown while they do', () => {
  const page = settings({ 'gemini-api-key': [{ 'api-key': 'AIzaSyAAAAAAAAAAAAQk3w', label: 'Maya at maya@box.test', 'base-url': 'http://10.1.2.3/v1' }], 'openai-compatibility': [{ name: 'maya-ollama', 'base-url': 'http://10.1.2.4', 'api-keys': ['k'] }], notifications: events({ webhooks: ['https://chat.maya.test/hook'] }) });
  page.S.private = true;
  page.config.opens['adv:keys'] = page.config.opens['gemini-api-key:0'] = page.config.opens['openai-compatibility:0'] = true;
  page.config.webhooks.results['https://chat.maya.test/hook'] = { ok: false, text: 'No answer from https://chat.maya.test/hook' };
  for (const provider of ['gemini', 'compat']) {
    page.config.provider = provider;
    const html = page.run('settingsListHTML()');
    const seen = html.replace(/<input[^>]*type="password"[^>]*>/g, '');
    for (const hidden of ['maya', 'Maya', '10.1.2.3', '10.1.2.4', 'AIzaSyA']) assert.ok(!seen.includes(hidden), `${hidden} (${provider})`);
    assert.ok(!html.includes('data-config-act="reveal"'));
  }
  page.config.reveal = true;
  page.S.private = false;
  page.run('configHTML()');
  assert.equal(page.config.reveal, false, 'the file that was shown on purpose hides again the next time');
});

// ---- slow answers

// A server that answers when it is told to.
function slow(change = {}, saved = {}) {
  const waiting = [];
  const page = live(change, { values: saved, extra: { api: (at, opts = {}) => new Promise((done, fail) => waiting.push({ at, body: opts.body ? JSON.parse(opts.body) : null, done, fail })) } });
  page.waiting = waiting;
  page.answer = async (values, revision = 'r1') => { const w = waiting.shift(); w.done(w.at === '/config' ? values : { values: { ...clone(SAVED), ...saved, ...values }, defaults: {}, revision }); await new Promise(setImmediate); return w; };
  return page;
}

test('nothing can be typed or saved while the file is read again on request', async () => {
  const page = slow();
  page.run('bindConfig()');
  const form = page.run("$('#config-form')");
  assert.equal(form.inert, false);
  const read = page.run('loadConfig()');
  assert.equal(form.inert, true, 'the fields are locked');
  page.config.values.routing = 'round-robin';
  await page.run('saveConfig()');
  assert.equal(page.waiting.length, 1, 'and nothing is saved over what is being read');
  await page.answer({ routing: 'fill-first' });
  await read;
  page.run('configMarks()');
  assert.equal(form.inert, false);
  // A read nobody asked for keeps what was typed since, and a reload by hand comes after it.
  const quiet = page.run('loadConfig(true)');
  page.config.values.debug = true;
  const asked = page.run('loadConfig()');
  await page.answer({ routing: 'least-used' }, 'r2');
  await quiet;
  assert.equal(page.config.values.debug, true);
  await page.answer({ routing: 'least-used' }, 'r3');
  await asked;
  assert.equal(page.config.values.debug, false);
});

test('“Read the file again” after a refused save asks before it drops an edit', () => {
  for (const raw of [true, false]) {
    const page = live(raw ? {} : { routing: 'round-robin' });
    const asked = [];
    page.S.config.raw = raw ? { text: 'port: 1', saved: 'port: 2', revision: 'r0' } : { text: null, saved: null };
    page.run("configFailed(Object.assign(new Error('The config changed since you opened it.'), { status: 409 }))");
    const button = /data-config-act="(\w[\w-]*)"[^>]*>Read the file again/.exec(page.run('configFootHTML()'))[1];
    page.run('globalThis.__read = loadConfig; loadConfig = () => { __reads.push(1); }; globalThis.__reads = []');
    const press = (act) => page.fire('document', 'click', { target: { closest: (sel) => (sel === '[data-config-act]' ? { dataset: { configAct: act } } : null) } });
    press(button);
    assert.equal(page.run('__reads.length'), 0, 'not yet');
    assert.match(page.text('configFootHTML()'), /drops your unsaved changes\. +Keep editing +Read it and drop them/);
    press('cancel-reload');
    assert.equal(raw ? page.config.raw.text : page.config.values.routing, raw ? 'port: 1' : 'round-robin');
    press(button);
    press('confirm-reload');
    assert.equal(page.run('__reads.length'), 1);
    assert.deepEqual(asked, []);
  }
});

test('what is typed while a save is on its way stays as an unsaved change, for every control', async () => {
  const type = {
    'background-model': [(p) => p.run("configSet(['background-model'], 'second')"), 'first', 'second', (v) => v['background-model']],
    'oauth-model-alias': [(p) => p.run("configSet(['oauth-model-alias', 'claude'], [{ name: 'a', alias: 'b2' }])"), { claude: [{ name: 'a', alias: 'b1' }] }, { claude: [{ name: 'a', alias: 'b2' }] }, (v) => v['oauth-model-alias']],
    notifications: [(p) => p.run("configSet(['notifications', 'renewals'], true); configSet(['notifications', 'account-errors'], true)"), events({ renewals: false }), events({ renewals: true, 'account-errors': true }), (v) => v.notifications],
    'proxy-url': [(p) => p.run("configSet(['proxy-url'], '')"), 'http://p:1', '', (v) => v['proxy-url']], // back to what it was before the save
  };
  for (const [key, [edit, first, second, read]] of Object.entries(type)) {
    const page = slow({ [key]: clone(first) });
    page.S.route = key.includes('model') ? 'models' : 'config';
    const saving = page.run('saveConfig()');
    edit(page);
    const sent = await page.answer({ [key]: clone(first) });
    await saving;
    assert.deepEqual(sent.body.changes, { [key]: first }, key);
    assert.deepEqual(clone(read(page.config.saved)), first, `${key}: the first is saved`);
    assert.deepEqual(clone(read(page.config.values)), second, `${key}: the second is still here`);
    assert.match(page.text('configFootHTML()'), /not saved/);
  }
  // A new row the server numbered as it saved it isn't an edit.
  const page = slow({ 'gemini-api-key': [{ 'api-key': 'k' }] });
  const saving = page.run('saveConfig()');
  await page.answer({ 'gemini-api-key': [{ 'api-key': 'k', _id: ['gemini-api-key', 0] }] });
  await saving;
  assert.equal(page.run('configDirty()'), false);
});

test('what is typed while the changes are looked up is in the sheet, not slipped in after it', async () => {
  const page = live({ port: 9000 }, { extra: { api: (at, opts) => { const b = JSON.parse(opts.body); page.asked.push(b.changes); return new Promise((done) => { page.done = () => done({ before: 'a', after: JSON.stringify(b.changes) }); }); } } });
  page.asked = [];
  const asked = page.run('saveConfig()');
  page.run("configSet(['routing'], 'round-robin')");
  page.done();
  await new Promise(setImmediate);
  assert.equal(page.config.review, null);
  page.done();
  await asked;
  assert.deepEqual(clone(page.asked), [{ port: 9000 }, { port: 9000, routing: 'round-robin' }]);
  assert.match(page.text('configReviewHTML()'), /round-robin/);
});

// ---- a setting the file doesn't have

test('a switch turned on and off again is no change, and an unused setting is never written', async () => {
  const flip = (page, path, on) => page.fire('document', 'click', { target: { closest: (sel) => (sel === '[data-config-act]' ? { dataset: { configAct: 'switch', path: JSON.stringify(path) }, getAttribute: () => String(on) } : null) } });
  const early = ['notifications', 'runs-out-early'];
  const page = live({}, { extra: {} });
  page.config.defaults = clone(SAVED); // as the server gives them: it leaves this one out while it is off
  flip(page, early, false);
  assert.equal(page.config.values.notifications['runs-out-early'], true);
  assert.equal(page.run('changedSettings().length'), 1);
  flip(page, early, true);
  assert.equal(page.run('changedSettings().length'), 0);
  assert.ok(!('runs-out-early' in page.config.values.notifications));
  // However it got there, "off" goes along with no other change.
  page.config.values.notifications = events({ 'runs-out-early': false, renewals: false });
  assert.deepEqual(page.json('changedSettings().map((x) => x.row.key)'), ['notifications.renewals']);
  await page.run('saveConfig()');
  assert.deepEqual(page.sent.at(-1).changes, { notifications: events({ renewals: false }) });
  // Switched off after it was on, the line goes rather than saying false.
  const on = live({}, { values: { notifications: events({ 'runs-out-early': true }) } });
  on.config.defaults = clone(SAVED);
  flip(on, early, true);
  await on.run('saveConfig()');
  assert.deepEqual(on.sent.at(-1).changes, { notifications: SAVED.notifications });
  // Three answers stay three: "not set" isn't "no" for who may open the dashboard.
  const access = live();
  access.config.defaults = clone(SAVED);
  flip(access, ['management-allow-remote'], true);
  assert.deepEqual(access.json('configChanges()'), { 'management-allow-remote': false });
  flip(access, ['management-allow-remote'], false);
  assert.deepEqual(access.json('configChanges()'), {});
  assert.equal(access.config.values['management-allow-remote'], null);
});

test('hiding names clears what was searched for', () => {
  const page = settings();
  Object.assign(page.config, { q: 'maya@box.test', reveal: true });
  page.run('settingsPrivacy()');
  assert.equal(page.config.q, 'maya@box.test', 'showing them again clears nothing');
  page.S.private = true;
  page.run('settingsPrivacy()');
  assert.equal(page.config.q, '');
  assert.equal(page.config.reveal, false);
  assert.ok(!page.run('configHTML()').includes('maya'));
});
