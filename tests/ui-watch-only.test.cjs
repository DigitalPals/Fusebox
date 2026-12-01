const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Watch-only Antigravity accounts (src/watch.rs): a collector reads their quota with Google's
// agy CLI when someone presses Refresh, never on a timer. They show their meters, never count
// as ready and say what their reading needs.
const ui = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const app = ui('app.js');
function piece(start) {
  const at = app.indexOf(start);
  assert.ok(at >= 0, `app.js no longer has ${start}`);
  const end = start.startsWith('function') ? app.indexOf('\n}\n', at) + 2 : app.indexOf(';\n', at) + 1;
  assert.ok(end > at, `app.js no longer ends ${start}`);
  return app.slice(at, end);
}

function load(accounts) {
  const context = {
    S: { accounts, load: false }, fmt: String, inFlight: () => 0, routingSentence: () => 'smart routing', esc: String,
    provName: (a) => (a.provider === 'antigravity' ? 'Antigravity' : 'Claude'), span: () => '5h', liveLeft: () => '',
  };
  vm.createContext(context);
  vm.runInContext([
    piece("const DEVICE_CODE ="), piece('function ago(iso)'), piece('const SIGNIN_ERR ='), piece('const WATCH_REQUEST_LAPSES_MS ='),
    piece('const watchWhere ='), piece('const watchAsked ='), piece('function watchReadText(a)'), piece('function watchAlert(a, st)'),
    piece('function watchState(a)'), piece('function acctState(a)'), piece('function authName(a)'), piece('function acctSub(a)'),
    piece('const metered ='), piece('const ovAccounts ='), piece('function subsMeta(short'), piece('function routeStepText(step, a)'),
    piece('const watchRefreshOff ='), piece('function refreshTitle(a)'), piece('function refreshButtonHTML(a)'),
  ].join('\n'), context);
  return (code) => vm.runInContext(code, context);
}

const minutesAgo = (n) => new Date(Date.now() - n * 60e3).toISOString();
const watcher = (watch) => ({
  id: 'file:antigravity-watch-e7b2a50e.json', provider: 'antigravity', kind: 'oauth', disabled: false,
  quota: { limits: [{ id: 'antigravity:gemini:weekly', used: 20 }] },
  watch: { collector_id: 'e7b2a50e-2f11-4cc7-a8d2-85f9b0879133', collector_label: 'The Dragon', revoked: false,
    state: 'ok', read_at: minutesAgo(3), received_at: minutesAgo(3), numbers_read_at: minutesAgo(3),
    can_read: true, requested_at: null, ...watch },
});

test('each reading state reads plainly', () => {
  const state = (watch) => {
    const run = load([watcher(watch)]);
    return run('acctState(S.accounts[0])');
  };
  assert.deepEqual({ ...state({}) }, { cls: 'watch', dot: 'ok', word: 'Watching' });
  assert.equal(state({ read_at: minutesAgo(600) }).word, 'Watching', 'reads come on request, so an old one is not a fault');
  assert.equal(state({ requested_at: minutesAgo(1) }).word, 'Reading…');
  assert.equal(state({ requested_at: minutesAgo(6) }).word, 'Watching', 'an unanswered request lapses after 5 minutes');
  assert.equal(state({ state: 'unavailable' }).word, 'No reading');
  assert.equal(state({ state: 'signed_out' }).cls, 'error');
  assert.equal(state({ revoked: true, requested_at: minutesAgo(1) }).word, 'Collector revoked', 'a revoked collector wins over its last state');
  assert.equal(state({ state: null, read_at: null, numbers_read_at: null }).word, 'Not read yet');
});

test('the account line names the collector and when it read', () => {
  const run = load([watcher({}), watcher({ state: null, read_at: null, collector_label: null }), watcher({ requested_at: minutesAgo(0) })]);
  assert.equal(run('acctSub(S.accounts[0])'), 'Antigravity · Watch only · read by The Dragon 3m ago');
  assert.equal(run('acctSub(S.accounts[1])'), 'Antigravity · Watch only · not read yet');
  assert.equal(run('acctSub(S.accounts[2])'), 'Antigravity · Watch only · asking The Dragon to read');
  assert.equal(run('routeStepText({ state: "disabled" }, S.accounts[0]).txt'), 'Watch only · skipped');
});

test('Refresh asks the collector for a read, and is off while it reads or cannot', () => {
  const run = load([watcher({}), watcher({ requested_at: minutesAgo(0) }), watcher({ can_read: false }), watcher({ revoked: true })]);
  const button = (i) => run(`refreshButtonHTML(S.accounts[${i}])`);
  assert.match(button(0), /title="Ask The Dragon to read the quota with agy" >Refresh</);
  assert.match(button(1), /title="Asked The Dragon to read the quota" disabled>Reading…</);
  assert.match(button(2), /title="The Dragon can't read the quota now" disabled>Refresh</);
  assert.match(button(3), /disabled>Refresh</);
  const plain = { id: 'c', provider: 'claude', kind: 'oauth', disabled: false };
  assert.equal(load([plain])('refreshButtonHTML(S.accounts[0])'), '<button class="btn" type="button" data-act="refresh" data-id="c" title="Refresh" >Refresh</button>');
});

test('a watch-only account never counts as ready', () => {
  const claude = { id: 'c', provider: 'claude', kind: 'oauth', disabled: false, counters: { requests: 1 } };
  assert.equal(load([claude, watcher({})])('subsMeta()'), '1 of 1 ready · smart routing');
});

test('the alert says what to do at the collector', () => {
  const run = load([watcher({ state: 'signed_out', numbers_read_at: minutesAgo(90) })]);
  const alert = run('watchAlert(S.accounts[0], acctState(S.accounts[0]))');
  assert.equal(alert.title, 'agy signed out');
  assert.equal(alert.detail, 'agy on The Dragon has no Google sign-in. Run agy there once and sign in. The numbers shown were read 1h ago.');
  const revoked = load([watcher({ revoked: true })]);
  assert.match(revoked('watchAlert(S.accounts[0], acctState(S.accounts[0])).detail'), /^Its collector was revoked\. Choose another collector/);
});

test('the new text has Chinese', () => {
  const context = {
    navigator: { languages: ['zh-CN'] }, localStorage: { getItem: () => null, setItem() {} }, location: { reload() {} },
    document: {
      readyState: 'loading', addEventListener() {}, createElement: () => ({}),
      head: { append(script) { vm.runInContext(ui(script.src.replace('/ui/', '')), context); script.onload(); } },
    },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(ui('i18n.js'), context);
  const { tr } = context.FUSEBOX_I18N;
  assert.equal(tr('Antigravity · Watch only · read by The Dragon 3m ago'), 'Antigravity · 仅查看 · 由 The Dragon 读取 · 3 分钟前');
  assert.equal(tr('agy on The Dragon has no Google sign-in. Run agy there once and sign in.'), 'The Dragon 上的 agy 没有 Google 登录。在那里运行一次 agy 并登录。');
  assert.equal(tr('Watch only · skipped'), '仅查看 · 跳过');
  assert.equal(tr('Antigravity · Watch only · asking The Dragon to read'), 'Antigravity · 仅查看 · 正在请 The Dragon 读取');
  assert.equal(tr('Asked The Dragon to read the quota. It usually arrives within a minute.'), '已请 The Dragon 读取额度。通常一分钟内就会送达。');
  assert.equal(tr("The Dragon can't read the quota now: its collector is offline, or runs without --antigravity-quota"), 'The Dragon 现在无法读取额度：它的采集器已离线，或运行时没有加上 --antigravity-quota');
  assert.equal(tr('Reading…'), '读取中…');
  assert.equal(tr('Antigravity quota · agy needs a sign-in · not shown on any account'), 'Antigravity 额度 · agy 需要登录 · 未显示在任何账号上');
});
