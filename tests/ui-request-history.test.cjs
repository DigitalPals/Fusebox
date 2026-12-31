const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

const account = { id: 'ops', label: 'private@example.test', provider: 'claude', kind: 'oauth', cooldowns: {} };
const request = { id: -10, client: 'claude', ts: '2026-12-30T12:23:00Z', client_app: 'Claude Code', client_version: '2.1.321',
  status: 429, latency_ms: 99, account_id: account.id, model: 'claude-opus-5-5', failure_kind: 'rate_limit_or_quota',
  provider: 'claude', transport: 'http', session_id: 'a'.repeat(64), usage_completeness: 'missing',
  routing_attempts: [{ account_id: account.id, elapsed_ms: 32, status: 429, transport: 'sse' }],
  unavailable: { counts: { five_hour: 2, seven_day: 1, busy: 1 }, earliest_retry: '2026-12-30T12:32:00Z' } };
const page = { items: [request], total: 55, next: 10, dropped: 2,
  accounts: [{ account_id: account.id, requests: 9, latency_ms: 100, ttft_ms: 40, cache_percent: 67.5, cache_samples: 8 }],
  failures: [{ program: 'Claude Code 2.1.321', status: 429, failure: 'rate_limit_or_quota', provider: 'claude', model: '<script>', count: 8 }] };
function prepare(api = () => page) {
  const d = dashboard({ api: { '/api/usage/requests': api } });
  d.set({ route: 'requests', accounts: [account], overview: { totals: {}, series: [] }, requests: [{ ...request, id: 10, model: 'live' }], requestsFull: true });
  d.raw('render = () => {}');
  return d;
}

test('saved requests keep live ids separate and show historical failures, cache and selection details', async () => {
  const d = prepare();
  await d.raw('showHistory()');
  const html = d.run('requestsHTML()');
  assert.match(html, /data-req="-10"/);
  assert.match(html, /History records lost/);
  assert.match(html, /67.5%/);
  assert.match(html, /Claude Code 2.1.321/);
  assert.match(html, /&lt;script&gt;/);
  assert.match(html, /data-history="older"/);
  assert.equal(d.run('requestOf(10).model'), 'live');
  const details = text(d.run('requestBodyHTML(-10)'));
  assert.match(details, /5-hour quota exhausted 2 Weekly quota exhausted 1 At capacity 1 Earliest timed retry/);
  assert.match(details, /32\s*ms/);
  assert.match(d.run('requestBodyHTML(-10)'), /data-history="session"/);
  d.raw('S.private = true');
  assert.doesNotMatch(d.run('requestsHTML() + requestBodyHTML(-10)'), /private@example/);
  d.raw('openRequests({ model: "live" })');
  assert.equal(d.run('savedRequests'), null);
});

test('search filters stay out of URLs and an older reply cannot overwrite the latest result', async () => {
  let resolve;
  const old = new Promise((done) => { resolve = done; });
  const d = prepare((url, opts) => JSON.parse(opts.body).q === 'old' ? old : page);
  const first = d.raw('showHistory("old")');
  await d.raw('savedRequests.q = "new"; savedRequests.cursors.push(60); loadHistory()');
  resolve({ ...page, total: 1 });
  await first;
  assert.equal(d.run('savedRequests.page.total'), 55);
  const [method, url, body] = d.calls.at(-1);
  assert.equal(method, 'POST');
  assert.equal(url, '/api/usage/requests');
  assert.equal(JSON.parse(body).before, 60);
  assert.equal(JSON.parse(body).q, 'new');
});

test('older saved requests show the date and keep shutdowns and removed accounts distinct', () => {
  const d = prepare();
  assert.match(d.run('reqTime({ id: -1, ts: "2020-06-15T12:00:00Z" })'), /Jun 1[56] 2020/);
  const attempt = { account_id: 'ops', status: 499, failure: 'server_shutdown', previous_account: 'gone', previous_account_label: 'Removed · 1a2b3c4d' };
  const rendered = text(d.run(`requestAttemptHTML(${JSON.stringify(attempt)}, false)`));
  assert.match(rendered, /Removed · 1a2b3c4d →/);
  assert.match(rendered, /Shutdown/);
  assert.doesNotMatch(rendered, /Cancelled/);
});

test('the live cancellation filter and count exclude server shutdowns', () => {
  const d = prepare();
  d.set({ requests: [{ id: 1, status: 499, failure_kind: 'server_shutdown' }, { id: 2, status: 499 }], reqChip: 'cancelled' });
  assert.equal(d.run('chipCounts(S.requests).cancelled'), 1);
  assert.deepEqual(d.run('shownRequests(S.requests).map(r => r.id)'), [2]);
});
