const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const read = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const source = read('app.js');
const section = (start, end) => { const at = source.indexOf(start), to = source.indexOf(end, at); assert.ok(at >= 0 && to > at, `app.js no longer has ${start} .. ${end}`); return source.slice(at, to); };
const code = [
  section('function onRequest(log) {', '// ---------------------------------------------------------------- render'),
  section('// ---------------------------------------------------------------- the last hour, by minute', '// Named clients see only models'),
  section('function detLoadHTML() {', '\n// '),
  section('function detSessionsHTML() {', '// connect, sign-in and API key panels'),
  read('requests.js'),
].join('\n');

test('cache details show requested and effective policy safely', () => {
  const d = dashboard();
  d.record(200, 'complete', 10);
  d.S.requests[0].cache_policy = { requested: 'explicit', applied: 'automatic', key_scope: 'workspace', downgrade_reason: '<script>bad()</script>' };
  {
    const html = d.panel();
    assert.match(html, /Requested.*Explicit boundaries.*Applied.*Automatic.*Workspace/);
    assert.match(html, /&lt;script&gt;bad\(\)&lt;\/script&gt;/);
    assert.doesNotMatch(html, /<script>/);
  }
  delete d.S.requests[0].cache_policy;
  assert.doesNotMatch(d.panel(), /Prompt cache/);
});

test('dropped controls, such as fast mode sent at standard speed, show in the panel', () => {
  const d = dashboard();
  d.record(200, 'complete', 10);
  d.S.requests[0].control_downgrades = ['speed_fast_subscription', '<b>unknown</b>'];
  {
    const html = d.panel();
    assert.match(html, /Left out.*Fast mode: sent at standard speed \(subscription without fast mode\) · &lt;b&gt;unknown&lt;\/b&gt;/);
    assert.doesNotMatch(html, /<b>/);
  }
  delete d.S.requests[0].control_downgrades;
  assert.doesNotMatch(d.panel(), /Left out/);
});

function dashboard() {
  const S = {
    requests: [], requestsFull: true, fresh: new Map(), activity: {}, route: 'none', config: {}, reqChip: 'all', filter: '',
    overview: { active: 0, totals: { requests: 0, ok: 0, failed: 0 }, series: [] },
  };
  const context = {
    ROUTING_LABEL: { 'least-used': 'Most left first', 'smart-quota': 'Resets soonest first' }, // models.js
    S, HIDDEN: '••••••', PHONE: { matches: false }, setTimeout() {}, renderFaults() {}, SIDES: {}, URLSearchParams,
    fmt: (n) => String(n ?? 0),
    esc: (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    plural: (n, label) => `${n} ${label}${n === 1 ? '' : 's'}`,
    accountOf: () => null, accountById: () => context.account, acctLabel: (a) => a.label, serviceName: (a) => a.service, provName: () => 'Codex',
    hideEmails: (s) => s, who: (s) => s || '', keyText: (s) => s, sourceText: (s) => s.ip, clock: () => '12:00:07', hm: () => '12:00', weekday: () => 'Mon', dayDate: () => 'Mon 21 Dec',
    fullResetTime: () => 'then', ago: () => 'now', ms: (n) => n == null ? '—' : `${n}ms`,
    foldHTML: (id, title, body) => `<details><summary>${title}</summary>${body}</details>`,
    onlyChipHTML: (attrs, what) => `<button ${attrs}>Only ${what}</button>`, activityHeadHTML: () => '', skeletonHTML: () => 'loading',
    logo: () => '', ICON: { chev: '' }, CLIENT: { responses: 'Responses' }, ENDPOINT: { responses: '/v1/responses' },
  };
  vm.createContext(context);
  vm.runInContext(code, context);
  return {
    S, context,
    run(expression) { return vm.runInContext(expression, context); },
    // Everything the side panel says about a request (the newest, unless named).
    panel(id = S.requests[0].id) { return vm.runInContext(`requestBodyHTML(${id})`, context); },
    record(status, usage_completeness, input_tokens = 0, output_tokens = 0, cache_tokens = 0) {
      const r = { id: S.requests.length + 1, ts: new Date().toISOString(), status, usage_completeness, input_tokens, output_tokens, cache_tokens, client: 'responses', model: 'test', attempts: 1 };
      context.onRequest(r);
      return r;
    },
  };
}

test('live counters and charts distinguish cancellations, failures and incomplete usage', () => {
  const d = dashboard();
  for (const row of [[200, 'complete', 100, 20, 30], [200, 'missing'], [499, 'missing'], [499, 'partial', 10, 2, 3], [499, 'complete'], [502, 'missing'], [502, 'partial', 5, 1, 2]]) d.record(...row);
  const totals = d.S.overview.totals;
  assert.deepEqual([totals.requests, totals.ok, totals.failed, totals.cancelled, totals.usage_missing, totals.usage_partial], [7, 2, 2, 3, 3, 2]);
  assert.deepEqual([totals.input_tokens, totals.output_tokens, totals.cache_tokens], [115, 23, 35]);
  const [bucket] = d.S.overview.series;
  assert.deepEqual([bucket.requests, bucket.failed, bucket.cancelled, bucket.usage_missing, bucket.usage_partial, bucket.tokens], [7, 2, 3, 3, 2, 173]);
  // The account panel's last hour, as every request was on it.
  d.context.account = { id: 'a' }; d.S.drawer = 'a'; d.S.activity.a = { series: d.S.overview.series, sessions: [] };
  const figures = d.run('detLoadHTML()');
  assert.match(figures, /<dt>Cancelled<\/dt><dd>3/);
  assert.match(figures, /<dt>Usage missing<\/dt><dd>3/);
  assert.match(figures, /<dt>Usage partial<\/dt><dd>2/);
  assert.match(figures, /≥115/);
  assert.match(d.run('barsHTML()'), /2 failed, 3 cancelled.*≥173 tokens.*3 missing · 2 partial/);
});

test('cancellation-only traffic has no failure bar and no invented zero usage', () => {
  const d = dashboard();
  d.record(499, 'missing');
  assert.equal(d.S.overview.totals.failed, 0);
  assert.equal(d.S.overview.totals.ok, 0);
  const bars = d.run('barsHTML()');
  assert.match(bars, /1 cancelled.*Unknown tokens/);
  assert.doesNotMatch(bars, /class="[^"]*fail/);
});

test('the panel of a request shows missing usage for 499, 502 and 200', () => {
  const d = dashboard();
  for (const status of [499, 502, 200]) {
    d.context.request = { ...d.record(status, 'missing'), id: 1 };
    assert.match(d.run("tokensText(request, 'input_tokens')"), />Unknown</);
    assert.match(d.panel(), /Unknown · provider usage not reported/);
    assert.doesNotMatch(d.panel(), />0<\/span>/);
  }
});

test('reported zeros stay zero; partial usage stays visible without asserting a final count', () => {
  const d = dashboard();
  d.context.request = d.record(499, 'complete');
  assert.match(d.run("tokensText(request, 'input_tokens')"), />0</);
  assert.doesNotMatch(d.run('requestTokensHTML(request)'), /Unknown|partial|≥/);
  d.context.request = d.record(499, 'partial', 12, 3, 40);
  assert.match(d.run('requestTokensHTML(request)'), /≥12.*≥3.*≥40.*partial usage/);
  assert.match(d.run("tokensText(request, 'output_tokens')"), /total consumption is unknown/);
});

test('499 timeout and connection errors describe the observed cause without implying user intent', () => {
  const d = dashboard();
  d.context.request = Object.assign(d.record(499, 'missing'), { failure_kind: 'downstream_write_timeout', routing_reason: 'session_reused' });
  for (const call of ['statusCell(request)', 'errLineText(request)', 'whySentence(request)', 'reqRowHTML(request)', 'requestBodyHTML(request.id)']) {
    const text = d.run(call);
    assert.match(text, /Timed out sending the response to the client\./);
    assert.doesNotMatch(text, /Cancelled by client|[Cc]lient closed the connection/);
  }
  for (const [kind, expected] of [
    ['downstream_disconnect', 'Connection closed before completion.'],
    ['downstream_write_error', 'Connection error while sending the response to the client.'],
    ['downstream_read_error', 'Connection error while reading from the client.'],
    ['downstream_queue_limit', 'Connection ended because the pending request limit was reached.'],
    ['server_shutdown', 'Fusebox stopped or restarted before the answer was complete.'],
    [null, 'Connection ended before completion.'],
  ]) {
    d.context.request.failure_kind = kind;
    assert.equal(d.run('errLineText(request)'), expected);
  }
});

test('the account panel’s last hour uses cancellation counts and reports incomplete token sums', () => {
  const d = dashboard();
  d.record(499, 'missing');
  d.context.account = { id: 'test-account', counters: { ...d.S.overview.totals, failures: 0 } };
  d.S.drawer = 'test-account';
  d.S.sub = 'test-account';
  d.S.activity['test-account'] = { series: d.S.overview.series, sessions: [] };
  const load = d.run('detLoadHTML()');
  assert.match(load, /<dt>Failed<\/dt><dd>0/);
  assert.match(load, /<dt>Cancelled<\/dt><dd>1/);
  assert.match(load, /Unknown/);
  assert.match(load, /Usage missing/);
});

test('pinned session cards show unknown usage and partial cached totals', () => {
  const d = dashboard();
  d.context.account = { id: 'test-account' };
  d.S.sub = 'test-account';
  d.S.activity['test-account'] = { sessions: [
    { requests: 1, cache_tokens: 0, usage_missing: 1, usage_partial: 0 },
    { requests: 2, cache_tokens: 40, usage_missing: 1, usage_partial: 1 },
    { requests: 1, cache_tokens: 0, usage_missing: 0, usage_partial: 0 },
    { requests: 0, cache_tokens: 0, usage_missing: 0, usage_partial: 0 },
  ] };
  const html = d.run('detSessionsHTML()');
  assert.match(html, />Unknown<\/span> cached · usage: 1 missing/);
  assert.match(html, />≥40<\/span> cached · usage: 1 missing · 1 partial/);
  assert.match(html, />0<\/span> cached<\/span>/);
  assert.match(html, /2 recent req/);
  assert.match(html, /No requests in the last 300/);
  // Only the explicitly reported complete zero renders as zero cached tokens.
  assert.equal((html.match(/>0<\/span> cached/g) || []).length, 1);
});

test('provider cache misses show a reason and counts separately from Fusebox controls', () => {
  const d = dashboard();
  const r = d.record(200, 'complete', 10);
  r.cache_policy = { requested: 'automatic', applied: 'automatic', key_scope: 'session' };
  r.cache_diagnostics = { type: 'cache_miss', reason: 'input_changed', comparison_reusable_tokens: 1024, cache_missed_tokens: 0 };
  {
    const html = d.panel();
    assert.match(html, /Provider-reported result.*Cache miss.*Input changed/);
    assert.match(html, /Comparison reusable tokens<\/span>: 1024.*Cache missed tokens<\/span>: 0/);
    assert.match(html, /Fusebox policy.*Requested.*Automatic.*Applied.*Automatic/);
    assert.doesNotMatch(html, /Cache hit/);
  }
});

test('missing diagnostics never present policy controls as confirmed cache reuse', () => {
  const d = dashboard();
  const r = d.record(200, 'complete', 10);
  r.cache_policy = { requested: 'automatic', applied: 'automatic', key_scope: 'session' };
  {
    const html = d.panel();
    assert.match(html, /No provider cache diagnostics reported; cache reuse is unconfirmed\./);
    assert.doesNotMatch(html, /Cache hit|Cache miss/);
  }
});

test('provider-reported hit and unavailable outcomes render without requiring policy metadata', () => {
  for (const [type, label] of [['cache_hit', 'Cache hit'], ['comparison_response_not_found', 'Comparison response not found'], ['unavailable', 'Unavailable']]) {
    const d = dashboard();
    d.record(200, 'complete', 10).cache_diagnostics = { type };
    {
      const html = d.panel();
      assert.ok(html.includes(label));
      assert.match(html, /Provider-reported result/);
      assert.doesNotMatch(html, /Fusebox policy|Requested.*Applied/);
    }
  }
});

test('request cache details reject unexpected provider strings and malformed token counts', () => {
  const d = dashboard();
  const r = d.record(200, 'complete', 10);
  r.cache_diagnostics = { type: 'cache_miss', reason: '<script>private-prompt</script>', comparison_reusable_tokens: -1, cache_missed_tokens: 'secret-count', comparison_response_id: 'resp-private' };
  let html = d.panel();
  assert.match(html, /Unknown cache miss reason/);
  assert.doesNotMatch(html, /script|private-prompt|secret-count|resp-private|Comparison reusable tokens|Cache missed tokens/);
  r.cache_diagnostics = { type: '<script>private-outcome</script>', cache_missed_tokens: 12 };
  html = d.panel();
  assert.match(html, /Unavailable/);
  assert.doesNotMatch(html, /script|private-outcome|Cache missed tokens/);
  for (const type of ['__proto__', 'constructor', 'toString']) {
    r.cache_diagnostics = { type };
    assert.match(d.panel(), /Unavailable/);
  }
  for (const invalid of [1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
    r.cache_diagnostics = { type: 'cache_miss', comparison_reusable_tokens: invalid, cache_missed_tokens: invalid };
    assert.doesNotMatch(d.panel(), /Comparison reusable tokens|Cache missed tokens/);
  }
});

test('a row says who asked whom and how it ended; a failure and a move say why on a second line', () => {
  const d = dashboard();
  const maya = { id: 'a1', label: 'maya@example.com', service: 'Claude Ultra' };
  d.context.accountOf = (r) => (r.account_id === 'a1' ? maya : null);
  const row = (extra) => d.run('reqRowHTML(S.requests[0])', Object.assign(d.record(200, 'complete', 1), { key_label: 'Studio <Mac>', account_id: 'a1', latency_ms: 900 }, extra)).replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();
  assert.equal(row({}), '12:00:07 test 12:00 Studio &lt;Mac&gt; → maya@example.com 900ms Done');
  assert.equal(row({ status: 503, error: 'no endpoints' }), '12:00:07 test 12:00 Studio &lt;Mac&gt; → maya@example.com 900ms Failed 503 no endpoints');
  assert.equal(row({ routing_reason: 'quota_exhausted' }), '12:00:07 test 12:00 Studio &lt;Mac&gt; → maya@example.com 900ms Done Moved: limit used up');
  // Refused before it reached an account, by a program with a key of no name.
  assert.equal(row({ status: 429, account_id: null, key_label: null, client_app: 'Codex', error: 'budget used' }), '12:00:07 test 12:00 Codex → no account 900ms Failed 429 budget used');
});

test('the panel gives common things first, the account with its service, and what can be opened from it', () => {
  const d = dashboard();
  d.context.account = { id: 'a1', label: 'maya@example.com', service: 'Claude Ultra' };
  d.context.accountOf = () => d.context.account;
  d.S.config.values = { 'named-clients': [{ id: 'ci', label: 'CI runner' }] };
  const r = Object.assign(d.record(200, 'complete', 10, 2, 3), { account: 'maya@example.com', account_id: 'a1', key: 'ci', key_label: 'CI runner', ttft_ms: 400, latency_ms: 900, client_app: 'Claude Code',
    session_id: 'abcdef1234567890', session_source: 'prompt_cache_key', routing_reason: 'new_session', routing_strategy: 'least-used', source: { ip: '10.0.0.7' }, transport: 'ws', attempts: 2, chunks: 3,
    routing_attempts: [{ account_id: 'a1', account: 'maya@example.com', reason: 'new_session' }, { account_id: 'a1', account: 'maya@example.com', reason: 'retry_same' }], routing_warning: 'connection_only' });
  const html = d.panel();
  assert.match(html, /Answered by<\/span> <span data-no-i18n>maya@example\.com/);
  assert.match(html, /A new conversation\. It went to the account with the most left\. It stays there from now on\. It took two tries\. It was split into 3 parts\./);
  assert.match(html, /Claude Ultra/);
  for (const act of ['open-acc" data-id="a1"', 'open-client" data-id="ci"', 'filter-session" data-id="abcdef1234567890"']) assert.ok(html.includes(`data-act="${act}`), act);
  const [open, folded] = [html.slice(0, html.indexOf('<details>')), html.slice(html.indexOf('<details>'))];
  for (const first of ['CI runner', '900ms', '400ms', '10</span> in', '200']) assert.ok(open.includes(first), first);
  for (const later of ['/v1/responses (websocket)', '10.0.0.7', '>abcdef12<', 'the prompt cache key', 'Most left first', 'Claude Code', 'Accounts it tried', 'Tried again on the same account', 'Connection only']) assert.ok(folded.includes(later) && !open.includes(later), later);
  // A client over its budget: straight to where it can be raised.
  Object.assign(r, { status: 429, account: null, account_id: null, error: 'CI runner has used its monthly budget' });
  d.context.accountOf = () => null;
  assert.match(d.panel(), /No account could take this request\./);
  assert.match(d.panel(), />Change the budget</);
});

test('a request that is being read stays, also after the log has moved past it', () => {
  const d = dashboard();
  d.record(200, 'complete', 10);
  assert.equal(d.run('SIDES.request.gone("1")'), false);
  d.run('SIDES.request.open("1")');
  d.S.requests.length = 0;
  assert.equal(d.run('SIDES.request.gone("1")'), false);
  assert.match(d.run('SIDES.request.title("1")'), /test/);
  d.run('SIDES.request.close("1")');
  assert.equal(d.run('SIDES.request.gone("1")'), true);
});

test('the filters are in the address and come back from it; what is typed is not', () => {
  const d = dashboard();
  d.context.location = { hash: '' };
  d.run('openRequests({ show: "errors", acc: "file:maya@example.com", text: "opus" })');
  assert.equal(d.context.location.hash, '#/requests?acc=file%3Amaya%40example.com&show=failed');
  assert.equal(d.S.filter, 'opus');
  d.context.query = new URLSearchParams(d.context.location.hash.split('?')[1]);
  Object.assign(d.S, { reqAcc: null, reqChip: 'all' });
  d.run('readRequestsHash(query)');
  assert.deepEqual([d.S.reqAcc, d.S.reqSess, d.S.reqChip], ['file:maya@example.com', null, 'errors']);
  d.context.query = new URLSearchParams('sess=abc&show=nonsense');
  d.run('readRequestsHash(query)');
  assert.deepEqual([d.S.reqAcc, d.S.reqSess, d.S.reqChip], [null, 'abc', 'all']);
  // Two accounts can share an email, so the chip says whose it is.
  d.context.account = { id: 'a1', label: 'maya@example.com', service: 'ChatGPT Pro' };
  Object.assign(d.S, { reqAcc: 'a1', reqSess: 'abcdef123456' });
  const tools = d.run('reqToolsHTML([])').replace(/<[^>]*>/g, '');
  assert.match(tools, /Only maya@example\.com \(ChatGPT Pro\)/);
  assert.match(tools, /Only conversation abcdef12/);
});

test('retry details use the transport and result of each attempt and hide destinations in private mode', () => {
  const d = dashboard();
  Object.assign(d.record(200, 'complete', 12), { account: 'Work', attempts: 1, routing_attempts: [
    { account: 'Personal', model: 'gpt-gone', destination: 'chatgpt.com', transport: 'ws', status: 429 },
    { account: 'Work', model: 'gpt-up', destination: 'api.openai.com', transport: 'sse', status: 200 },
  ] });
  const html = d.panel();
  assert.match(html, /gpt-gone.*WebSocket.*chatgpt\.com.*Failed.*429/);
  assert.match(html, /gpt-up.*HTTP stream.*api\.openai\.com.*Done.*200/);
  assert.match(html, /It took two tries/);
  d.S.private = true;
  assert.doesNotMatch(d.panel(), /gpt-gone|gpt-up|chatgpt\.com|api\.openai\.com/);
  assert.match(d.panel(), /WebSocket.*429/);
  d.S.private = false;
  Object.assign(d.S.requests[0].routing_attempts[0], { destination: 'custom', status: 502, failure: 'upstream_connect' });
  assert.match(d.panel(), /Custom upstream.*Connection failed.*502/);
});
