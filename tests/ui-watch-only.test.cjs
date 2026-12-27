const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Watch-only Antigravity accounts (src/watch.rs): a collector reads their quota
// automatically with Google's agy CLI. They show their meters, never count as ready,
// have no Refresh button and say what their reading needs.
const ui = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const main = ui('app.js');
function piece(start, app = main) {
  const at = app.indexOf(start);
  assert.ok(at >= 0, `app.js no longer has ${start}`);
  const end = start.startsWith('function') ? app.indexOf('\n}\n', at) + 2 : app.indexOf(';\n', at) + 1;
  assert.ok(end > at, `app.js no longer ends ${start}`);
  return app.slice(at, end);
}

function load(accounts) {
  const context = {
    S: { accounts, load: false, confirm: null, acctTest: null }, fmt: String, inFlight: () => 0, routingSentence: () => 'smart routing', esc: String,
    provName: (a) => (a.provider === 'antigravity' ? 'Antigravity' : 'Claude'), span: () => '5h', liveLeft: () => '',
    acctLabel: (a) => a.label || a.id, ICON: { refresh: '<svg/>', trash: '<svg/>' }, ms: String,
  };
  vm.createContext(context);
  vm.runInContext([
    piece("const DEVICE_CODE ="), piece('function ago(iso)'), piece('const SIGNIN_ERR ='), piece('const WATCH_STALE_MS ='),
    piece('const watchWhere ='), piece('function watchReadText(a)'), piece('function watchAlert(a, st)'),
    piece('function watchState(a)'), piece('function acctState(a)'), piece('function authName(a)'), piece('function acctSub(a)'),
    piece('const metered ='), piece('const ovAccounts ='), piece('function subsMeta(short'), piece('function routeStepText(step, a)', ui('models.js')),
    piece('function drawerActionsHTML(a)'), piece('function breakerHTML(a)'),
  ].join('\n'), context);
  return (code) => vm.runInContext(code, context);
}

const minutesAgo = (n) => new Date(Date.now() - n * 60e3).toISOString();
const watcher = (watch) => ({
  id: 'file:antigravity-watch-e7b2a50e.json', provider: 'antigravity', kind: 'oauth', disabled: false,
  quota: { limits: [{ id: 'antigravity:gemini:weekly', used: 20 }] },
  watch: { collector_id: 'e7b2a50e-2f11-4cc7-a8d2-85f9b0879133', collector_label: 'The Dragon', revoked: false,
    state: 'ok', read_at: minutesAgo(3), received_at: minutesAgo(3), numbers_read_at: minutesAgo(3), ...watch },
});

test('each reading state reads plainly', () => {
  const state = (watch) => {
    const run = load([watcher(watch)]);
    return run('acctState(S.accounts[0])');
  };
  assert.deepEqual({ ...state({}) }, { cls: 'watch', dot: 'ok', word: 'Ready' });
  assert.equal(state({ read_at: minutesAgo(30) }).word, 'Stale', 'no reading for 20 minutes');
  assert.equal(state({ state: 'unavailable' }).word, 'No reading');
  assert.equal(state({ state: 'signed_out' }).cls, 'error');
  assert.equal(state({ revoked: true }).word, 'Collector revoked', 'a revoked collector wins over its last state');
  assert.equal(state({ state: null, read_at: null, numbers_read_at: null }).word, 'Waiting');
});

test('the account line names the collector and when it read', () => {
  const run = load([watcher({}), watcher({ state: null, read_at: null, collector_label: null })]);
  assert.equal(run('acctSub(S.accounts[0])'), 'Antigravity · OAuth · read by The Dragon 3m ago');
  assert.equal(run('acctSub(S.accounts[1])'), 'Antigravity · OAuth · waiting for its collector');
  assert.equal(run('routeStepText({ state: "disabled" }, S.accounts[0]).text'), 'Only watched');
});

test('watch-only accounts have no Refresh button while OAuth accounts keep it', () => {
  const plain = { id: 'c', provider: 'claude', kind: 'oauth', disabled: false };
  const run = load([watcher({}), plain]);
  assert.doesNotMatch(run('breakerHTML(S.accounts[0])'), /data-act="refresh"/);
  assert.doesNotMatch(run('drawerActionsHTML(S.accounts[0])'), /data-act="refresh"/);
  assert.match(run('breakerHTML(S.accounts[1])'), /data-act="refresh"/);
  assert.match(run('drawerActionsHTML(S.accounts[1])'), /data-act="refresh"/);
});

test('healthy watch accounts count alongside subscriptions in Overview header', () => {
  const claude = { id: 'c', provider: 'claude', kind: 'oauth', disabled: false, counters: { requests: 1 } };
  assert.equal(load([claude, watcher({})])('subsMeta()'), '2 of 2 ready · smart routing');
  assert.equal(load([claude, watcher({ state: 'signed_out' })])('subsMeta()'), '1 of 2 ready · smart routing');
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
  assert.equal(tr('Antigravity · OAuth · read by The Dragon 3m ago'), 'Antigravity · OAuth · 由 The Dragon 读取 · 3 分钟前');
  assert.equal(tr('Antigravity · OAuth · waiting for The Dragon'), 'Antigravity · OAuth · 等待 The Dragon');
  assert.equal(tr('agy on The Dragon has no Google sign-in. Run agy there once and sign in.'), 'The Dragon 上的 agy 没有 Google 登录。在那里运行一次 agy 并登录。');
  assert.equal(tr('agy on The Dragon gave no quota on its last try. The collector tries again every few minutes.'), 'The Dragon 上的 agy 上次没有给出额度。采集器每隔几分钟会重试。');
  assert.equal(tr('Watch only · skipped'), '仅查看 · 跳过');
  assert.equal(tr('Antigravity quota · agy needs a sign-in · not shown on any account'), 'Antigravity 额度 · agy 需要登录 · 未显示在任何账号上');
  assert.equal(tr('Serving 2'), '服务中 2');
  assert.equal(tr('Direct'), '直连');
  assert.equal(tr('Instance'), '实例');
  assert.equal(tr('Ran directly in T3 Code and was reported by a collector. Fusebox did not route this request.'), '直接在 T3 Code 中运行并由采集器上报。Fusebox 未路由此请求。');
  assert.equal(tr('T3 Code live · 2 active · 14 turns'), 'T3 Code 实时统计 · 2 个进行中 · 14 轮对话');
});

test('a watch-only account lights its lamp while T3 Code runs are active', () => {
  const swStart = app.indexOf('const statusWord =');
  const swEnd = app.indexOf('\n};\n', swStart) + 3;
  const context = {
    S: { accounts: [watcher({})], load: { 'file:antigravity-watch-e7b2a50e.json': { in_flight: 2, sessions: 1 } } },
    fmt: String, esc: String, plural: (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`,
    provName: () => 'Antigravity', left: () => '',
  };
  vm.createContext(context);
  vm.runInContext([
    piece('const WATCH_STALE_MS ='), piece('const watchWhere ='), piece('function watchState(a)'),
    piece('function acctState(a)'), piece('const inFlight ='), piece('function statusHTML(a'),
    app.slice(swStart, swEnd),
  ].join('\n'), context);
  const html = vm.runInContext('statusHTML(S.accounts[0])', context);
  assert.match(html, /class="dot ok lamp"/);
  assert.match(html, /Serving 2/);
  assert.equal(vm.runInContext('statusWord(S.accounts[0])', context), 'Serving 2');
  context.S.load = {};
  assert.equal(vm.runInContext('statusWord(S.accounts[0])', context), 'Ready');
});

test('multi-account Antigravity quota lines match each watch account by account_key', () => {
  const usage = ui('usage.js');
  const start = usage.indexOf('const USAGE_QUOTA_STATE =');
  const end = usage.indexOf('\n}\n', usage.indexOf('function usageQuotaHTML', start)) + 2;
  const context = {
    S: {
      accounts: [
        {
          id: 'file:ag-1.json',
          label: 'alice@gmail.com',
          watch: { collector_id: 'c1', account_key: 'antigravity' },
        },
      ],
    },
    acctLabel: (a) => a.label,
    usageSensitive: (s) => s,
    ux: String,
    usageTime: () => '1m ago',
    usageButton: (act, label, attrs) => `<button data-usage-act="${act}" ${attrs}>${label}</button>`,
  };
  vm.createContext(context);
  vm.runInContext(usage.slice(start, end), context);
  const collector = {
    id: 'c1',
    revoked: false,
    quota: [
      { source: 'antigravity', account_key: 'antigravity', account_label: 'alice@gmail.com', state: 'ok', read_at_ms: 1 },
      { source: 'antigravity', account_key: 'antigravity_work', account_label: 'bob@company.com', state: 'ok', read_at_ms: 1 },
    ],
  };
  const html = vm.runInContext(`usageQuotaHTML(${JSON.stringify(collector)}, 0)`, context);
  assert.match(html, /shown on alice@gmail\.com/);
  assert.match(html, /bob@company\.com/);
  assert.match(html, /data-account-key="antigravity_work"/);
});

test('quota picker encodes non-default single instance and masks labels in privacy mode', () => {
  const context = {
    S: {
      private: false,
      watchConfirm: null,
      watchCollectors: [
        {
          id: 'c1',
          label: 'The Dragon',
          quota: [
            { source: 'antigravity', account_key: 'antigravity_work', account_label: 'bob@company.com', state: 'ok' },
          ],
        },
      ],
    },
    mob: () => false,
    esc: String,
    HIDDEN: '••••••',
    when: String,
    ago: () => '1m ago',
    loadWatchCollectors() {},
    authName: () => 'OAuth',
    planName: () => '',
    provName: () => 'Antigravity',
    billingRowHTML: () => '',
    manageRowHTML: () => '',
    storedIn: () => '~/.fusebox/ag.json',
    canSignIn: () => false,
  };
  vm.createContext(context);
  vm.runInContext([
    piece('const watchWhere ='),
    piece('function detWatchHTML(a)'),
    piece('function detSigninHTML(a)'),
  ].join('\n'), context);

  const plainAg = { id: 'file:ag.json', provider: 'antigravity', kind: 'oauth', watch: null, models: [] };
  const openHtml = vm.runInContext(`detWatchHTML(${JSON.stringify(plainAg)})`, context);
  assert.match(openHtml, /value="c1\|antigravity_work"/, 'single non-default instance encodes account_key');
  assert.match(openHtml, /The Dragon · bob@company\.com/);

  context.S.private = true;
  const privateHtml = vm.runInContext(`detWatchHTML(${JSON.stringify(plainAg)})`, context);
  assert.match(privateHtml, /value="c1\|antigravity_work"/, 'selection value stays usable in privacy mode');
  assert.doesNotMatch(privateHtml, /bob@company\.com/, 'email masked in privacy mode');
  assert.doesNotMatch(privateHtml, /The Dragon/, 'collector label masked in privacy mode');

  const watchedAg = { ...plainAg, watch: { collector_id: 'c1', collector_label: 'The Dragon', state: 'ok' } };
  const signinHtml = vm.runInContext(`detSigninHTML(${JSON.stringify(watchedAg)})`, context);
  assert.match(signinHtml, /Watch only \(agy\)/, 'Sign-in detail card describes watch-only method');
});
