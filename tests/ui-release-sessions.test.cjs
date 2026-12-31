const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// Releasing conversations from an account's panel (POST /accounts/{id}/sessions/release),
// and the token rows in its sign-in details (`token_refresh`, src/oauth.rs).
const NOW = '2026-12-31T12:00:00Z';
const ID = 'file:claude-ops.json';
const at = (minutes) => new Date(Date.parse(NOW) + minutes * 60e3).toISOString();
const session = (n, over = {}) => ({ assignment: `a${n}`, session: `${n}`.repeat(12), client: 'claude', model: 'claude-opus-5-6', requests: 3, cache_tokens: 10, last_seen: at(-3), since: at(-30), active: false, quota: {}, ...over });
const account = (over = {}) => ({ id: ID, label: 'Ops', provider: 'claude', kind: 'oauth', disabled: false, cooldowns: {}, cooldown_kinds: {}, counters: {}, models: [], ...over });

function open(sessions, { acct = {}, api = {} } = {}) {
  const d = dashboard({ now: NOW, api: { [`/api/accounts/${encodeURIComponent(ID)}/activity`]: () => ({ series: [], sessions }), ...api } });
  d.set({ accounts: [account(acct)], overview: { totals: {}, series: [], client_keys: [], session_affinity: true }, drawer: ID, live: 'live', served: true, route: 'overview',
    activity: { [ID]: { series: [], sessions, at: 0, fetched: 0 } } });
  return d;
}
const settle = async () => { for (let i = 0; i < 20; i++) await null; };
const html = (d) => d.run('detSessionsHTML()');
const posts = (d) => d.calls.filter(([method]) => method === 'POST').map(([, url, body]) => [url, JSON.parse(body)]);
const RELEASE = `/api/accounts/${encodeURIComponent(ID)}/sessions/release`;

test('one conversation is released only after its cost is shown', async () => {
  const d = open([session(1, { active: true }), session(2)], { api: { [RELEASE]: { released: 1, active: 1, changed: 0 } } });
  assert.match(html(d), /aria-label="Release conversation 11111111"/);
  d.call('askRelease', ID, 'a1');
  const asked = html(d);
  assert.match(text(asked), /Release this conversation\? Its next request picks an account again, which can be this one\. If it moves, the provider’s cache for it is lost: that request reads the whole conversation again and uses more of your limits\. It has a request running, which finishes on this account first\. Keep Release/);
  assert.equal((asked.match(/sess-confirm/g) || []).length, 1, 'asked in one place');
  assert.deepEqual(posts(d), [], 'asking changes nothing');
  await d.raw('releaseSessions()');
  assert.deepEqual(posts(d), [[RELEASE, { assignments: ['a1'] }]]);
  assert.equal(d.run('S.release'), null);
});

test('all conversations go together, with how many and how many are busy', async () => {
  const d = open([session(1, { active: true }), session(2), session(3, { active: true })], { api: { [RELEASE]: { released: 2, active: 2, changed: 1 } } });
  assert.match(text(html(d)), /3 conversations Release all 3/);
  d.call('askRelease', ID, '');
  assert.match(text(html(d)), /Release 3 conversations\? The next request of each picks an account again.* loses the provider’s cache.* Of these, 2 have a request running, which finishes on this account first\. Keep Release 3/);
  const said = [];
  d.context.toast = (s) => said.push(s);
  await d.raw('releaseSessions()');
  assert.deepEqual(posts(d), [[RELEASE, { assignments: ['a1', 'a2', 'a3'] }]]);
  assert.deepEqual(said, ['2 conversations released · 1 had already left']);
});

test('the exact number is shown, and one conversation needs no button for all', () => {
  const many = open(Array.from({ length: 1234 }, (_, i) => session(i)));
  assert.match(text(many.run('releaseAllHTML(S.accounts[0], S.activity[S.drawer].sessions)')), /^1,234 conversations Release all 1,234$/);
  assert.doesNotMatch(html(open([session(1)])), /Release all/);
});

test('a newer list drops what left and never adds what came', async () => {
  const later = [session(2), session(4)];
  const d = open([session(1), session(2)]);
  d.call('askRelease', ID, '');
  d.set({ activity: { [ID]: { series: [], sessions: later, at: 0, fetched: 0 } } });
  d.call('keepRelease', ID);
  assert.deepEqual(d.run('S.release.list'), ['a2']);
  assert.match(text(html(d)), /Release 1 conversation\?/);
  d.set({ activity: { [ID]: { series: [], sessions: [session(2, { assignment: 'b2' })], at: 0, fetched: 0 } } });
  d.call('keepRelease', ID);
  assert.equal(d.run('S.release'), null, 'the same conversation, assigned anew, is not the one asked about');
});

test('a conflict reads the list again, and another failure can be tried again', async () => {
  const d = open([session(1), session(2)]);
  const said = [];
  d.context.toast = (s) => said.push(s);
  const answer = (status, error) => { d.context.api = async (path) => { if (path.endsWith('/release')) throw Object.assign(new Error(error), { status }); reads.push(path); return { series: [], sessions: [] }; }; };
  const reads = [];
  d.call('askRelease', ID, '');
  answer(500, 'network unavailable');
  await d.raw('releaseSessions()');
  assert.match(text(html(d)), /network unavailable Keep Release 2/);
  assert.equal(reads.length, 0);
  answer(409, 'Nothing was released: these conversations already left this account.');
  await d.raw('releaseSessions()');
  await settle();
  assert.deepEqual(said, ['Nothing was released: these conversations already left this account.']);
  assert.equal(reads.length, 1);
  assert.equal(d.run('S.release'), null);
});

test('a watch-only account and an older server offer no release', () => {
  const watch = { collector_id: 'c', state: 'ok' };
  assert.doesNotMatch(html(open([session(1), session(2)], { acct: { provider: 'antigravity', watch } })), /release/i);
  assert.doesNotMatch(html(open([session(1, { assignment: null }), session(2, { assignment: undefined })])), /release/i);
});

test('names from the server are escaped, and closing the panel forgets the question', () => {
  const d = open([session(1, { assignment: '"><img src=x>', session: '<img src=x>1' })]);
  assert.doesNotMatch(html(d), /<img/);
  d.call('askRelease', ID, '"><img src=x>');
  assert.doesNotMatch(html(d), /<img/);
  assert.equal(d.run('S.release.list.length'), 1);
  d.raw('SIDES.account.close()');
  assert.equal(d.run('S.release'), null);
});

test('the token rows say when it was renewed and when it will be', () => {
  const rows = (token_refresh, over = {}) => {
    const d = open([], { acct: { expires_at: at(70), token_refresh, ...over } });
    const shown = d.run('tokenRows(S.accounts[0])');
    for (const [, value] of shown) assert.ok(text(d.run('detSigninHTML(S.accounts[0])')).includes(value), value);
    return Object.fromEntries(shown);
  };
  const last = at(-50);
  const hm = (iso) => dashboard({ now: NOW }).call('hm', iso);
  assert.deepEqual(rows({ state: 'scheduled', last, next: at(60), reason: null }), {
    Token: 'valid 1h 10m', 'Token last renewed': `${hm(last)} · 50m ago`, 'Token renews next': `about ${hm(at(60))} · in 1h 00m`,
  });
  const next = (state, reason = null, at_ = null) => rows({ state, last, next: at_, reason })['Token renews next'];
  assert.equal(next('scheduled', 'backoff', at(20)), `about ${hm(at(20))} · waiting after a refused try`);
  assert.equal(next('due'), 'within a minute');
  assert.equal(next('on_hold', 'signin'), 'On hold · sign in again');
  assert.equal(next('on_hold', 'account_on_hold'), 'On hold · Claude restricted this account');
  assert.equal(next('on_hold', 'suspended'), 'On hold · Google suspended this account');
  assert.equal(next('off'), 'Not while the account is switched off');
  assert.equal(next('no_refresh_token'), 'Not possible · sign in again when it expires');
  const unknown = rows({ state: 'unknown', last: null, next: null, reason: null }, { expires_at: null });
  assert.deepEqual(unknown, { 'Token last renewed': 'Not known', 'Token renews next': 'Not known · the provider gave no end time' });
  assert.match(rows({ state: 'due', last: at(-3 * 24 * 60), next: null, reason: null })['Token last renewed'], /^Mon 28 Dec \d\d:\d\d · 3d ago$/);
  // No renewal is promised for a key, a watch-only account or an unknown state.
  assert.deepEqual(rows(null), { Token: 'valid 1h 10m' });
  assert.deepEqual(rows({ state: 'later', last, next: null, reason: null })['Token renews next'], undefined);
  assert.doesNotMatch(open([], { acct: { kind: 'api-key', expires_at: null, token_refresh: null } }).run('detSigninHTML(S.accounts[0])'), /Token/);
});

test('the new text has Chinese', () => {
  const fs = require('node:fs');
  const path = require('node:path');
  const vm = require('node:vm');
  const ui = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
  const context = {
    navigator: { languages: ['zh-CN'] }, localStorage: { getItem: () => null, setItem() {} }, location: { reload() {} },
    document: { readyState: 'loading', addEventListener() {}, createElement: () => ({}), head: { append(s) { vm.runInContext(ui(s.src.replace('/ui/', '')), context); s.onload(); } } },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(ui('i18n.js'), context);
  const { tr } = context.FUSEBOX_I18N;
  assert.equal(tr('Release'), '释放');
  assert.equal(tr('Release all 1,234'), '释放全部 1,234 个');
  assert.equal(tr('Release 12 conversations?'), '释放 12 个对话？');
  assert.equal(tr('Release conversation 3fa9c1d2'), '释放对话 3fa9c1d2');
  assert.equal(tr('2 conversations released · 1 had already left'), '已释放 2 个对话 · 1 个已经离开');
  assert.equal(tr('about 14:20 · in 1h 20m'), '约 14:20 · 1h 20m 后');
  assert.equal(tr('about Sat 2 Jan 14:20 · waiting after a refused try'), '约 1月2日 周六 14:20 · 上次尝试被拒绝，正在等待');
  assert.equal(tr('On hold · sign in again'), '已暂停 · 请重新登录');
  assert.equal(tr('Mon 28 Dec 09:12 · 3d ago'), '12月28日 周一 09:12 · 3 天前');
  // Every sentence of both questions, as the panel puts them together.
  const d = open([session(1, { active: true }), session(2, { active: true })]);
  for (const one of ['a1', '']) {
    d.call('askRelease', ID, one);
    const said = html(d).match(/<span class="meta">([^<]+)<\/span>/)[1];
    assert.doesNotMatch(tr(said), /[A-Za-z]/, tr(said));
    d.raw('S.release = null');
  }
});
