const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// playground.js on its own, with the few app.js helpers it calls stubbed.
function load() {
  const listeners = {};
  const elements = {};
  const patched = [];
  const context = {
    S: { play: null, models: [{ id: 'claude-sonnet-5-5', provider: 'claude' }, { id: 'gemini-3.8-flash', provider: 'gemini' }], accounts: [], requests: [], config: { values: null }, key: '', private: false },
    PROVIDER: { claude: 'Claude', codex: 'Codex' }, HIDDEN: '••', DROPPED_CONTROL: { verbosity_unsupported: 'Verbosity' },
    esc: (s) => String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;'),
    isErr: (r) => r.status >= 400, who: (s) => s, hideEmails: (s) => s, privateText: (s) => String(s ?? ''), acctLabel: (a) => a.label,
    fmt: (n) => String(n), tokRate: (n, t) => Math.round(n * 1000 / t),
    ms: (n) => `${n} ms`,
    foldHTML: (id, title, body) => `<details><summary>${title}</summary>${body}</details>`,
    patchChanged: (id) => patched.push(id),
    accountById: (id) => context.S.accounts.find((a) => a.id === id),
    modelInfo: (id) => context.S.models.find((m) => m.id === id) || {},
    modelListed: (id) => context.S.models.some((m) => m.id === id),
    modelNow: () => ({ next: {} }),
    openSide: (kind, id) => { context.opened = [kind, id]; context.newPlay(id); },
    modelOptions: () => '', namedName: (c) => c.label,
    openPanel: (panel) => { context.opened = [panel]; },
    $: (sel) => elements[sel] || null,
    $$: () => [],
    document: { addEventListener: (type, fn) => { (listeners[type] ||= []).push(fn); } },
  };
  vm.createContext(context);
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/playground.js'), 'utf8'), context);
  return { context, listeners, elements, patched };
}

test('trying a model offers both ways at once, with a request of its own maker to check', () => {
  const { context, listeners } = load();
  context.openPlay();
  assert.deepEqual(context.opened, ['model', 'claude-sonnet-5-5']);
  let html = context.playHTML();
  assert.match(html, /id="play-form"/);
  assert.match(html, /Check without sending/);
  assert.match(html, /id="inspect-form"/);
  assert.match(html, /max_tokens/, 'a Claude request is filled in');
  for (const fn of listeners.input) fn({ target: { dataset: { play: 'prompt' }, value: 'typed here' } });
  assert.match(context.playHTML(), />typed here<\/textarea>/, 'what is typed survives a repaint');
  context.newPlay('gemini-3.8-flash');
  assert.match(context.S.play.request, /contents/);
});

test('without a model the search’s “Try a model” leads to connecting an account; else to the one used last', () => {
  const { context } = load();
  context.S.requests = [{ model: 'gone', status: 200 }, { model: 'claude-sonnet-5-5', status: 503 }, { model: 'gemini-3.8-flash', status: 200 }];
  context.openPlay();
  assert.deepEqual(context.opened, ['model', 'gemini-3.8-flash']);
  context.S.models = [];
  context.openPlay();
  assert.deepEqual(context.opened, ['connect']);
});

test('header lines become a map; lines without a name are ignored', () => {
  const { context } = load();
  assert.deepEqual(
    JSON.parse(JSON.stringify(context.parseHeaderLines('user-agent: claude-cli/2.1.318 (external, cli)\n\nnot a header\nx-app:cli'))),
    { 'user-agent': 'claude-cli/2.1.318 (external, cli)', 'x-app': 'cli' },
  );
});

test('an inspection shows the model, account, path, route and redacted request', () => {
  const { context } = load();
  context.S.accounts = [{ id: 'file:b.json', label: 'Second' }];
  const html = context.inspectedHTML({
    requested_model: 'big', model: 'claude-sonnet-5-5', mapped: { client: 'agent', from: 'big', to: 'claude-sonnet-5-5' },
    account: { id: 'file:a.json', label: 'Work', provider: 'claude', subscription: true, upstream_model: 'claude-sonnet-5-5' },
    shape: { path: 'translated', wire: 'messages', upstream_stream: true },
    dropped_controls: ['verbosity_unsupported'],
    route: [{ account: 'file:a.json', state: 'ready', next: true }, { account: 'file:b.json', state: 'cooling' }],
    request: { url: 'https://api.anthropic.com/v1/messages', headers: [['authorization', '<redacted>']], body: { model: 'claude-sonnet-5-5' }, bytes: 27 },
    notes: ['Nothing was sent.'],
  });
  assert.match(html, /big<\/span> → /);
  assert.match(html, /Renamed by client <b>agent<\/b>/);
  assert.match(html, /data-id="file:a.json">Work<\/button> <span class="meta"><span>Claude subscription<\/span> · <span class="mono">claude-sonnet-5-5/);
  assert.match(html, /Translated<\/span> <span class="meta">messages · streamed/);
  assert.match(html, /Left out.*Verbosity/);
  assert.match(html, /After that.*Second<\/span> <span class="meta">paused/, 'the next account in line, by its name');
  assert.match(html, /authorization: &lt;redacted&gt;/);
  assert.match(html, /Nothing was sent\./);
});

test('a refusal is shown first, and nothing else is required', () => {
  const { context } = load();
  const html = context.inspectedHTML({ requested_model: 'nope', refusal: { status: 404, message: 'no available account serves model `nope`' } });
  assert.match(html, /^\s*<div class="inspect-out"[^>]*>\s*<p class="play-out err"><span>Refused with 404<\/span>: no available account serves model `nope`<\/p>/);
});

test('a body that is not JSON is explained without calling the server', async () => {
  const { context } = load();
  let called = false;
  context.fetch = async () => { called = true; };
  context.openPlay();
  context.S.play.request = '{ not json';
  await context.runInspect(true);
  assert.equal(called, false);
  assert.match(context.playResultHTML(), /The request isn’t JSON: .*Expected property/);
  context.S.private = true;
  assert.doesNotMatch(context.playResultHTML(), /Expected/, 'the reason quotes the request, so it goes with privacy');
});

test('checking without sending asks about exactly what Send would send', async () => {
  const { context } = load();
  const asked = [];
  context.fetch = async (url, opts) => { asked.push([url, JSON.parse(opts.body)]); return { ok: true, json: async () => ({ model: 'm' }) }; };
  context.newPlay('claude-sonnet-5-5');
  Object.assign(context.S.play, { prompt: 'Hello', model: 'claude-sonnet-5-5(high)' });
  await context.runInspect();
  assert.deepEqual(asked, [['/api/inspect', { format: 'chat', body: { model: 'claude-sonnet-5-5(high)', stream: true, stream_options: { include_usage: true }, messages: [{ role: 'user', content: 'Hello' }] } }]]);
  assert.equal(context.S.play.inspected.model, 'm');
  // A request of one's own goes as it is, with its headers and client.
  Object.assign(context.S.play, { request: '{"contents":[]}', headers: 'x-app: cli', client: 'ci' });
  await context.runInspect(true);
  assert.deepEqual(asked[1][1], { body: { contents: [] }, headers: { 'x-app': 'cli' }, client: 'ci', model: 'claude-sonnet-5-5(high)' });
});
