const assert = require('node:assert/strict');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// Activity with the whole dashboard's code: exact filters, privacy, the request history's
// end, the days the clocks change and the periods other pages link to.
const NOW = '2026-12-27T15:00:00Z';
const ACCOUNTS = [
  { id: 'file:claude-maya@example.com.json', label: 'maya@example.com', provider: 'claude', kind: 'oauth', quota: { plan: 'pro' }, cooldowns: {} },
  { id: 'file:codex-maya@example.com.json', label: 'maya@example.com', provider: 'codex', kind: 'oauth', cooldowns: {} },
];
const CLIENTS = [{ id: 'studio', label: 'Studio', key: 'fbx_1' }, { id: 'studio-mac', label: 'Studio Mac', key: 'fbx_2' }];
let nextId = 0;
const request = (extra = {}) => ({ id: ++nextId, ts: NOW, client: 'claude', client_app: 'Claude Code', key: 'studio', key_label: 'Studio', provider: 'claude', model: 'claude-opus-5-6', account: 'maya@example.com', account_id: ACCOUNTS[0].id,
  session_id: 'abcdef0123456789', session_source: 'x-session', routing_strategy: 'least-used', routing_reason: 'session_reused', routing_attempts: [], status: 200, latency_ms: 900, ttft_ms: 100,
  input_tokens: 10, output_tokens: 5, cache_tokens: 0, usage_completeness: 'complete', attempts: 1, chunks: 0, transport: 'http', error: null, ...extra });
function page(requests, extra = {}) {
  const d = dashboard({ now: NOW });
  d.set({ route: 'requests', overview: { active: 0, totals: {}, series: [] }, accounts: ACCOUNTS, requests, requestsFull: true, ...extra });
  d.raw(`S.config.values = { 'named-clients': ${JSON.stringify(CLIENTS)} }`);
  // Views are drawn on demand here, not by the router.
  d.raw('render = () => {}');
  return d;
}
const shown = (d) => d.run('shownRequests().map((r) => r.id)');

test('finding 12: a link to requests clears every filter it does not name', () => {
  const list = [request({ status: 500, error: 'boom' }), request(), request({ model: 'gpt-6.1-sol', status: 500 })];
  const d = page(list);
  Object.assign(d.raw('S'), { filter: 'nothing like this', reqChip: 'cancelled', reqSess: 'other', reqClient: 'x', reqModel: 'y' });
  d.call('openRequests', { acc: ACCOUNTS[0].id });
  assert.deepEqual(shown(d), list.map((r) => r.id), 'an earlier search no longer hides them');
  assert.deepEqual(d.run('[S.filter, S.reqChip, S.reqSess, S.reqClient, S.reqModel]'), ['', 'all', null, null, null]);
  // A model's failures: only that model, and only what failed, also after the address was read.
  d.raw("S.route = 'models'");
  d.call('openRequests', { show: 'errors', model: 'claude-opus-5-6' });
  d.raw("S.route = 'requests'; readRequestsHash(parseHash().query)");
  assert.deepEqual(shown(d), [list[0].id]);
  assert.equal(d.context.location.hash, '#/requests?model=claude-opus-5-6&show=failed');
  // And from the address alone, as after a reload.
  Object.assign(d.raw('S'), { reqModel: null, reqChip: 'all', filter: 'left over' });
  d.raw('readRequestsHash(parseHash().query)');
  assert.deepEqual(shown(d), [list[0].id]);
});

test('finding 12: clients and models are matched by their exact ids, whatever they are called', () => {
  const list = [request({ key: 'studio', key_label: 'Old name' }), request({ key: 'studio-mac', key_label: 'Studio Mac' }), request({ key: 'a72b', key_label: 'Shared key a72b…' }),
    request({ key: 'studio-mac', key_label: 'Studio Mac', model: 'claude-opus-5-6-fast' })];
  const d = page(list);
  d.call('openRequests', { client: 'studio' });
  assert.deepEqual(shown(d), [list[0].id], 'the renamed one, and not Studio Mac');
  assert.match(text(d.run('reqToolsHTML()')), /Only Studio ×/);
  d.call('openRequests', { client: 'a72b' });
  assert.deepEqual(shown(d), [list[2].id], 'a key without a name by the key’s own id');
  assert.match(text(d.run('reqToolsHTML()')), /Only Shared key a72b… ×/);
  d.call('openRequests', { client: 'studio-mac', model: 'claude-opus-5-6' });
  assert.deepEqual(shown(d), [list[1].id]);
  const tools = d.run('reqToolsHTML()');
  assert.match(text(tools), /Only Studio Mac × Only claude-opus-5-6 ×/);
  assert.match(tools, /data-req-clear="reqClient"[\s\S]*data-req-clear="reqModel"/);
  // The search stays its own filter.
  d.call('openRequests', { client: 'studio-mac', text: 'fast' });
  assert.deepEqual(shown(d), [list[3].id]);
});

test('finding 12: a removed account’s id does not fall back to another account with the same label', () => {
  const list = [request({ account_id: 'file:gone.json' }), request(), request({ account_id: null })];
  const d = page(list);
  d.call('openRequests', { acc: ACCOUNTS[0].id });
  assert.deepEqual(shown(d), [list[1].id, list[2].id], 'its own, and the old entry that has no id');
  d.call('openRequests', { acc: 'file:gone.json' });
  assert.deepEqual(shown(d), [list[0].id]);
  assert.match(text(d.run('reqToolsHTML()')), /Only maya@example\.com \(removed\)/);
});

// A list on the page: rows that can be read, removed and added to.
function listOf(d) {
  const row = (id) => ({ dataset: { req: String(id) }, previousElementSibling: null, remove() { body.rows.splice(body.rows.indexOf(this), 1); }, getBoundingClientRect: () => ({ top: 10, bottom: 50 }) });
  const body = {
    rows: d.run('shownRequests().map((r) => r.id)').map(row), empty: '',
    get firstElementChild() { return this.rows[0] || null; },
    querySelectorAll() { return [...this.rows]; },
    querySelector(sel) { const id = /data-req="(\d+)"/.exec(sel)?.[1]; return id ? this.rows.find((r) => r.dataset.req === id) || null : this.rows[0] || null; },
    insertAdjacentHTML(_, html) { this.rows.unshift(...[...html.matchAll(/data-req="(\d+)"/g)].map((m) => row(m[1]))); },
    contains: () => false,
    get innerHTML() { return this.empty; }, set innerHTML(html) { this.empty = html; this.rows = []; },
  };
  const tools = d.element('req-tools');
  d.context.document.querySelector = (sel) => (sel === '#req-body' ? body : null);
  d.context.document.activeElement = null;
  return { ids: () => body.rows.map((r) => Number(r.dataset.req)), body, tools };
}

test('finding 13: a request that leaves the history leaves the page, with the count and the empty state', () => {
  const list = Array.from({ length: 300 }, (_, i) => request(i === 299 ? { status: 500, error: 'the last failure' } : {}));
  const d = page(list, { reqChip: 'errors' });
  const l = listOf(d);
  assert.deepEqual(l.ids(), [list[299].id]);
  const arrive = (r) => { d.context.__r = r; d.raw('S.requests.unshift(__r); S.requests.length = 300; insertRequests([__r])'); };
  arrive(request());
  assert.deepEqual(l.ids(), [], 'the failure is gone, though what arrived isn’t shown');
  assert.match(l.body.empty, /No requests match\./);
  assert.match(text(l.tools.innerHTML), /All 300 Failed 0/);
  const failed = request({ status: 502, error: 'again' });
  arrive(failed);
  assert.deepEqual(l.ids(), [failed.id]);
});

test('finding 13: a paused list stays whole and can still be opened, however much comes after it', () => {
  const list = Array.from({ length: 300 }, () => request());
  const d = page(list);
  listOf(d);
  d.raw('S.paused = true; S.pending = 0; refreshRequests()');
  d.raw(`for (let i = 0; i < 40; i++) { S.requests.unshift({ ...S.requests[0], id: 1e6 + i }); S.requests.length = 300; S.pending++; }`);
  assert.deepEqual(shown(d), list.map((r) => r.id));
  assert.equal(d.run(`SIDES.request.gone(${list[299].id})`), false);
  d.raw('S.paused = false; S.pending = 0; refreshRequests()');
  assert.equal(shown(d)[0], 1e6 + 39);
  assert.equal(d.run(`SIDES.request.gone(${list[299].id})`), true);
});

const SECRETS = ['maya', 'example.com', 'Studio', 'studio', 'fbx_', '10.0.0.7', '/home/john', 'plainname', 'gone.json'];
const leaks = (html) => {
  // What people can see: text, tooltips, labels and what is in a field. Not the ids buttons carry.
  const seen = `${text(html)} ${[...html.matchAll(/(?:title|aria-label|aria-valuetext|placeholder|value|href)="([^"]*)"/g)].map((m) => m[1]).join(' ')}`;
  return SECRETS.filter((s) => seen.includes(s));
};

test('finding 2: with privacy on, Requests shows and links to no name, email, id, address or path', () => {
  const list = [
    request({ status: 429, error: 'Studio has used its budget; see /home/john/.fusebox/config.yaml and fbx_abc…wxyz for maya@example.com', source: { ip: '10.0.0.7', via: 'direct' },
      routing_attempts: [{ account_id: 'file:gone.json', account: 'plainname', reason: 'new_session' }, { account_id: ACCOUNTS[0].id, account: 'maya@example.com', reason: 'retry_same' }] }),
    request({ account_id: 'file:gone.json', account: 'plainname' }),
  ];
  const d = page(list);
  d.call('openRequests', { acc: ACCOUNTS[0].id, client: 'studio', text: 'Studio' });
  assert.match(d.context.location.hash, /acc=.*client=studio/);
  assert.notDeepEqual(leaks(d.run('requestsHTML()')), [], 'they are there without privacy');
  // The switch draws the page again.
  d.raw('S.private = true');
  const html = d.run('requestsHTML()');
  assert.deepEqual(leaks(html), []);
  assert.equal(d.context.location.hash, '#/requests', 'the address in the bar is cleaned as well');
  assert.equal(d.run('S.filter'), '', 'what was searched for may be a name');
  assert.deepEqual(d.run('[S.reqAcc, S.reqClient]'), [ACCOUNTS[0].id, 'studio'], 'what is shown stays the same');
  assert.equal((html.match(/data-req-clear/g) || []).length, 2);
  for (const id of list.map((r) => r.id)) {
    assert.deepEqual(leaks(d.run(`requestBodyHTML(${id}) + SIDES.request.title(${id}) + SIDES.request.sub(${id})`)), []);
  }
  d.call('openRequests', { acc: 'file:gone.json' });
  assert.deepEqual(leaks(d.run('requestsHTML()')), [], 'a removed account by its label neither');
  // From another page the filter travels in memory, not in the address.
  d.raw("S.route = 'overview'");
  d.call('openRequests', { client: 'studio', show: 'errors' });
  assert.equal(d.context.location.hash, '#/requests?show=failed');
  d.raw("S.route = 'requests'; readRequestsHash(parseHash().query)");
  assert.deepEqual(shown(d), [list[0].id]);
  assert.equal(d.run('S.reqClient'), 'studio');
  // Typing while it is on stays; an address someone opens is cleaned too.
  d.raw("S.filter = 'opus'; requestsHTML()");
  assert.equal(d.run('S.filter'), 'opus');
  d.raw("location.hash = '#/requests?acc=file%3Aclaude-maya%40example.com.json'; readRequestsHash(parseHash().query); requestsHTML()");
  assert.equal(d.context.location.hash, '#/requests');
  // Off again, the address says what is shown.
  d.raw('S.private = false; requestsHTML()');
  assert.match(d.context.location.hash, /acc=/);
});

test('finding 2: with privacy on, the cost page and the usage history show no name, id or path', () => {
  const d = page([], { route: 'usage' });
  d.raw(`Object.assign(Usage, { loaded: true, preset: '7', range: UsageTools.range(7), dim: 'client', filters: { provider: '', model: '', account: ${JSON.stringify(ACCOUNTS[0].id)}, client: 'studio', entrypoint: '' }, folds: new Set(['tokens', 'speed', 'days', 'clients', 'facts']),
    error: 'cannot open /home/john/usage.db', roots: { codex: '/home/john/.codex' }, collectorDraft: 'Studio', credential: 'fbx_secret', credentialFor: 'Studio',
    summary: { combined: { totals: { observations: 2, estimated_cost_nanos: 2e9, tokens: {} }, trend: [], breakdowns: { client: [{ id: 'studio', observations: 2, estimated_cost_nanos: 2e9, tokens: {}, models: [] }], account: [{ id: ${JSON.stringify(ACCOUNTS[0].id)}, observations: 1 }, { id: 'file:gone.json', observations: 1 }] } }, facets: { clients: [{ id: 'studio', label: 'Studio' }] } },
    status: { health: { state: 'error', message: '/home/john/usage.db is locked' }, imports: [{ source: 'codex', root: '/home/john/.codex', enabled: true, last_error: '/home/john' }], collectors: [{ id: 'studio', label: 'Studio', state: 'offline', covered_sources: ['codex'] }] } })`);
  const all = () => ['client', 'account'].map((dim) => { d.raw(`Usage.dim = '${dim}'`); return d.run('usageHTML() + usageCollectionHTML()'); }).join('');
  assert.notDeepEqual(leaks(all()), []);
  d.raw('S.private = true');
  assert.deepEqual(leaks(all()), []);
});

test('finding 9: Home’s link shows all of today, whatever was selected; a client’s shows the day or the month', () => {
  const d = page([], { route: 'overview' });
  const state = () => d.run('[Usage.preset, Usage.range.start, Usage.range.through, Usage.filters.client, Usage.filters.model, Usage.loaded]');
  d.call('usageOpenClient', 'ci', 'month');
  assert.deepEqual(state(), ['month', '2026-12-01', '2026-12-27', 'ci', '', false]);
  d.raw("Usage.filters.model = 'opus'; Usage.loaded = true");
  d.raw('usageOpenToday()');
  assert.deepEqual(state(), ['1', '2026-12-27', '2026-12-27', '', '', false]);
  d.call('usageOpenClient', 'ci', 'day');
  assert.deepEqual(state(), ['1', '2026-12-27', '2026-12-27', 'ci', '', false]);
});

test('finding 23: This month on the first shows the month’s days, not that day’s hours', () => {
  const d = dashboard({ now: new Date(2027, 0, 1, 10).getTime() });
  d.set({ route: 'usage', forecast: { ready: true, day: { date: '2027-01-01', so_far: 1e9, likely: 3e9, low: 2e9, high: 4e9, hours: [] }, month: { month: '2027-01', so_far: 1e9, likely: 93e9, days: [{ date: '2027-01-01', ahead: 2e9 }, { date: '2027-01-02', ahead: 3e9 }] }, clients: {} } });
  d.raw(`Object.assign(Usage, { preset: 'month', range: usagePresetRange('month'), summary: { combined: { totals: {}, trend: [{ date: '2027-01-01', group: 'anthropic', observations: 1, estimated_cost_nanos: 1e9 }] } } })`);
  const bars = d.run('usageBars()');
  assert.equal(bars.length, 31);
  assert.deepEqual([bars[0].name, bars[0].cost, bars[0].ahead, bars[1].ahead, bars[30].key], ['Today', 1e9, 2e9, 3e9, '2027-01-31']);
  assert.match(d.run('usageColumnsHTML()'), /Cost by day\./);
  d.raw(`Usage.preset = '1'`);
  assert.match(d.run('usageColumnsHTML()'), /u-cols-box|Cost by hour/);
});

test('"Last 30 days" is one press away inside Choose dates', () => {
  const d = page([], { route: 'usage' });
  d.raw("Usage.preset = 'custom'");
  assert.match(d.run('usageHeadHTML()'), /<form id="usage-range"[\s\S]*data-usage-act="last-30"[\s\S]*Last 30 days/);
  assert.deepEqual(d.run('UsageTools.range(30)'), { start: '2026-11-28', end: '2026-12-28', through: '2026-12-27' });
});

test('the last hour of everything: requests, success, tokens and output speed per model', () => {
  const minute = Math.floor(Date.parse(NOW) / 60000);
  const series = [
    { minute: minute - 70, requests: 50, failed: 50, tokens: 0 },
    { minute: minute - 5, requests: 6, failed: 1, cancelled: 1, tokens: 100, input_tokens: 60, output_tokens: 30, cache_tokens: 10, timed_output: 1000, stream_ms: 10000, speeds: [{ model: 'opus', speed: 'standard', output: 400, stream_ms: 8000 }, { model: 'sol', speed: 'fast', output: 600, stream_ms: 2000 }] },
    { minute, requests: 3, failed: 0, cancelled: 0, tokens: 10, input_tokens: 5, output_tokens: 5, cache_tokens: 0, timed_output: 1000, stream_ms: 10000, speeds: [{ model: 'opus', speed: 'standard', output: 1000, stream_ms: 10000 }] },
  ];
  const d = page([request()], { overview: { active: 2, totals: {}, series } });
  d.raw("S.reqClient = 'nobody'");
  const html = d.run('hourHTML()'), seen = text(html);
  for (const part of ['Requests 9', 'Succeeded 87.5%', 'Failed 1', 'Cancelled 1', 'Tokens in 65', 'Tokens out 35', 'Cached 10', 'Output speed 100 tok/s', 'Under way now 2']) assert.ok(seen.includes(part), `${part} in ${seen}`);
  assert.equal((html.match(/<i[ >]/g) || []).length, 60, 'a bar for every minute, also the quiet ones');
  assert.match(html, /1 failed, 1 cancelled/);
  assert.match(seen, /Output speed by model opus 78 tok\/s sol Fast 300 tok\/s/, 'busiest first, over the whole hour');
  // Folded, it costs nothing; open, it is on the page.
  assert.doesNotMatch(d.run('requestsHTML()'), /Under way now/);
  d.raw("lastOpen.add('requests|hour')");
  assert.match(d.run('requestsHTML()'), /<summary>Last hour<\/summary>[\s\S]*Under way now/);
  // Nothing at all is no failure.
  d.raw('S.overview.series = []');
  assert.match(text(d.run('hourHTML()')), /Requests 0 Succeeded —[\s\S]*Output speed —/);
});

// The server's hours of a day (src/forecast/shape.rs: 15-minute steps, a new hour when the
// clock shows another one or has just changed), worked out here from the time zone alone.
const DST = `
  const { dashboard } = require(${JSON.stringify(path.join(__dirname, 'ui-load.cjs'))});
  const [day, zone] = process.argv.slice(1);
  const parts = new Intl.DateTimeFormat('en-CA', { timeZone: zone, hourCycle: 'h23', year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', timeZoneName: 'longOffset' });
  const at = (ms) => Object.fromEntries(parts.formatToParts(ms).map((p) => [p.type, p.value]));
  const hours = [];
  let last = '', end = 0;
  for (let ms = Date.parse(day + 'T00:00:00Z') - 86400e3; ms < Date.parse(day + 'T00:00:00Z') + 2 * 86400e3; ms += 900e3) {
    const p = at(ms);
    if (p.year + '-' + p.month + '-' + p.day !== day) continue;
    const shown = p.hour + p.timeZoneName;
    if (shown !== last) hours.push({ hour: Number(p.hour), at_ms: ms, used: 1e9, usual: 1e9, ahead: 0 });
    last = shown; end = ms + 900e3;
  }
  const d = dashboard({ now: end - 60e3 });
  d.set({ route: 'usage', forecast: { ready: true, day: { date: day, so_far: hours.length * 1e9, likely: hours.length * 1e9, low: 0, high: 0, hours }, clients: {} } });
  d.raw("Object.assign(Usage, { preset: '1', range: UsageTools.range(1), summary: { combined: { totals: {}, trend: [] } } })");
  const bars = d.run('usageBars()');
  // Read an hour at a time, as when something is selected or for a day in the past.
  d.raw("Usage.filters.model = 'm'; asked = []; usageRender = () => {}; api = async (url) => { asked.push(new URLSearchParams(url.split('?')[1])); return { combined: { totals: { observations: 1, estimated_cost_nanos: 1e9 } } }; }");
  d.raw('usageReadHours(Usage.sequence)').then(() => {
    const asked = d.run("asked.map((q) => [Date.parse(q.get('start')), Date.parse(q.get('end'))])");
    process.stdout.write(JSON.stringify({ server: hours.map((h) => h.at_ms), own: d.run('UsageTools.hours(Usage.range.start).map((h) => h.at)'), end, sum: bars.reduce((n, b) => n + b.cost, 0) / 1e9, names: bars.map((b) => b.name), now: bars.findIndex((b) => b.now), asked, part: d.run('usageBars()').reduce((n, b) => n + b.part, 0) / 1e9 }));
  });`;
test('finding 22: on days the clocks change the hours are the server’s, and add up to the day', () => {
  for (const [zone, day, count, names] of [
    ['Australia/Lord_Howe', '2026-10-04', 24, ['01:00', '02:30', '03:00']],
    ['Australia/Lord_Howe', '2026-04-05', 25, ['01:00', '01:30', '02:00']],
    ['Europe/Amsterdam', '2026-03-29', 23, ['01:00', '03:00', '04:00']],
    ['Europe/Amsterdam', '2026-10-25', 25, ['01:00', '02:00', '02:00', '03:00']],
    ['Europe/Amsterdam', '2026-12-27', 24, ['01:00', '02:00', '03:00']],
  ]) {
    const r = JSON.parse(execFileSync(process.execPath, ['-e', DST, day, zone], { env: { ...process.env, TZ: zone }, encoding: 'utf8' }));
    assert.equal(r.server.length, count, `${zone} ${day}`);
    assert.deepEqual(r.own, r.server, `${zone} ${day}: the page cuts the day as the server does`);
    assert.equal(r.sum, count, `${zone} ${day}: every hour’s dollar is there`);
    assert.deepEqual(r.names.slice(1, 1 + names.length), names);
    assert.equal(r.now, count - 1);
    // What is read is the day, once, without a gap or an overlap.
    assert.equal(r.asked.length, count);
    assert.ok(r.asked.every(([, to], i) => to === (r.asked[i + 1]?.[0] ?? r.end)), `${zone} ${day}`);
    assert.equal(r.part, count);
  }
});
