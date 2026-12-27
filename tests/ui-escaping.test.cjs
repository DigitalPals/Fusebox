const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard } = require('./ui-load.cjs');

// Names, errors, model ids and addresses come from people, providers and other machines, and
// are written into the page as HTML. Here every string is hostile: none may become markup.
const BAD = `"'><img src=x onerror=boom()>`;
const NOW = '2026-12-27T15:14:00Z';
const later = '2026-12-29T23:50:00Z';

const account = (id, extra = {}) => ({ id, label: BAD, provider: 'claude', kind: 'oauth', group: BAD, disabled: false, cooldowns: { [BAD]: later }, cooldown_kinds: { [BAD]: 'rate_limit' }, counters: { requests: 3, failures: 1, cancelled: 0 },
  models: [BAD], file: BAD, last_error: BAD, last_error_id: BAD, last_used: NOW, expires_at: later,
  quota: { plan: BAD, plan_name: BAD, windows: [{ name: '5h', used: 40, resets_at: later }, { name: 'week', used: 50, resets_at: later }, { name: `week ${BAD}`, used: 90, resets_at: later, model: BAD }], limits: [{ id: BAD, name: BAD, unit: BAD, used: 1, limit: 2, scope: { kind: 'model', value: BAD } }] },
  quota_attribution: { current: [{ key: 'week', name: 'week', used: 50, clients: [{ id: BAD, label: BAD, points: 20 }], outside: 5, before: 5, by_tokens: 1 }], previous: [{ key: 'week', name: 'week', used: 50, resets_at: NOW, clients: [{ id: BAD, label: BAD, points: 20 }], outside: 0, before: 0, by_tokens: 0 }] },
  ...extra });
const request = (id, extra = {}) => ({ id, ts: NOW, status: 502, model: BAD, account: BAD, account_id: 'a', provider: BAD, client: BAD, client_app: BAD, key_label: BAD, client_id: BAD, session_id: BAD, session_source: BAD, routing_reason: BAD, routing_strategy: BAD, routing_warning: BAD,
  error: BAD, attempts: 2, routing_attempts: [{ account: BAD, previous_account: BAD, reason: BAD }], control_downgrades: [BAD], cache_policy: { requested: BAD, applied: BAD, key_scope: BAD, downgrade_reason: BAD }, cache_diagnostics: { type: BAD, reason: BAD },
  source: { ip: BAD, login: BAD, via: BAD }, transport: BAD, speed: BAD, endpoint: BAD, latency_ms: 10, ttft_ms: 5, input_tokens: 1, output_tokens: 1, cache_tokens: 1, usage_completeness: 'complete', ...extra });

function hostile() {
  const d = dashboard({ now: NOW });
  d.set({
    route: 'overview', live: 'live', served: true, faultList: null, dismissedFaults: 1, requestsFull: true,
    accounts: [account('a'), account(BAD), account('k', { kind: 'api-key', provider: 'openai-compat', quota: null }), account('g', { provider: 'antigravity', google_hold: { kind: 'suspended', link: `https://google.com/${BAD}`, link_text: BAD }, watch: null }),
      account('w', { provider: 'antigravity', watch: { collector_id: BAD, collector_label: BAD, account_key: BAD, state: 'signed_out', read_at: NOW, numbers_read_at: NOW } })],
    requests: [request(1), request(2, { status: 200, error: null }), request(3, { status: 499, failure_kind: BAD })],
    models: [{ id: BAD, prefix: BAD, owned_by: BAD, capabilities: {} }, { id: 'claude-opus-5-6', capabilities: {} }],
    routes: { routing: BAD, session_affinity: true, groups: { [BAD]: { models: [BAD], balance: false } }, background_model: BAD, removed_models: [{ model: BAD, at: NOW }], models: { [BAD]: [{ account: 'a', account_id: 'a', id: 'a', state: BAD, model: BAD, upstream: BAD }] } },
    overview: { totals: { requests: 3 }, series: [], active: 1, client_keys: [BAD], named_clients: 1, models: 2, auth_dir: BAD, routing: 'least-used', session_affinity: true },
    forecast: { ready: true, limits: {}, clients: { [BAD]: { so_far: 1e9, likely: 2e9, out_at: later, blocked: false } } }, forecastAt: Date.parse(NOW),
  });
  d.context.__c = {
    values: { 'named-clients': [{ id: BAD, label: BAD, key: BAD, 'usd-per-month': 1, models: [BAD], 'user-agents': [BAD], addresses: [BAD], 'model-map': { [BAD]: BAD } }], 'api-keys': [BAD], 'model-groups': { [BAD]: [BAD] }, 'background-model': BAD, 'auth-dir': BAD, 'proxy-url': BAD, host: BAD,
      'claude-api-key': [{ 'api-key': BAD, label: BAD, 'base-url': BAD, 'proxy-url': BAD, prefix: BAD, models: [{ name: BAD, alias: BAD }], headers: { [BAD]: BAD }, 'excluded-models': [BAD] }],
      'openai-compatibility': [{ name: BAD, 'base-url': BAD, 'api-keys': [BAD], models: [{ name: BAD, alias: BAD }], headers: {}, 'excluded-models': [] }],
      'oauth-excluded-models': { claude: [BAD] }, 'extra-models': { claude: [BAD] }, 'model-capabilities': { [BAD]: { context_window: 1 } }, notifications: { webhooks: [`https://example.com/${BAD}`] }, routing: BAD },
    path: BAD, ignored: [BAD], restart_fields: [BAD], msg: { kind: 'err', text: BAD },
    clientUsage: { clients: { [BAD]: { usd_month: 5, accounting: 'ready' } }, last_used: { [BAD]: NOW }, addresses: { [BAD]: [{ ip: BAD, via: BAD, login: BAD, first: NOW, last: NOW, requests: 1 }] }, connected: [{ key: BAD, label: BAD, ip: BAD, via: BAD, login: BAD, app: BAD, user_agent: BAD, in_flight: 1, last: NOW }], shared_last_used: [NOW] },
    identities: { [BAD]: BAD },
  };
  d.raw('Object.assign(S.config, __c, { saved: configClone(__c.values), defaults: {} })');
  return d;
}

test('no name, error, id or address becomes markup, on any page or panel', () => {
  const d = hostile();
  const drawn = [];
  let escaped = 0;
  const check = (what, html) => {
    drawn.push(what);
    assert.equal(typeof html, 'string', what);
    assert.ok(html.length > 0, `${what} is empty`);
    const at = html.indexOf('<img');
    assert.ok(at < 0, `${what}: …${html.slice(Math.max(0, at - 160), at + 40)}…`);
    // Nor may a quote end an attribute early.
    assert.ok(!html.includes(BAD.slice(0, 3)), what);
    escaped += html.split('&lt;img').length - 1;
  };
  for (const [route, fn] of [['overview', 'homeHTML'], ['clients', 'clientsHTML'], ['models', 'modelsHTML'], ['requests', 'requestsHTML'], ['usage', 'usageHTML'], ['config', 'configHTML']]) {
    d.set({ route });
    check(route, d.run(`${fn}()`));
  }
  d.raw('S.homeModels = true');
  check('home, all limits', d.run('homeSubsHTML()'));
  for (const [kind, id] of [['account', 'a'], ['account', BAD], ['account', 'k'], ['account', 'g'], ['account', 'w'], ['client', BAD], ['model', BAD], ['request', '1'], ['request', '2'], ['request', '3'], ['new-client', '']]) {
    d.context.__id = kind === 'request' ? Number(id) : id;
    d.raw(`S.side = { kind: '${kind}', id: __id }; S.drawer = '${kind}' === 'account' ? __id : null`);
    if (d.run(`!!SIDES['${kind}'].gone?.(__id)`)) assert.fail(`${kind} ${id} can’t be opened here`);
    check(`${kind} heading`, d.run('sideHeadHTML()'));
    check(`${kind} ${id === BAD ? 'with a hostile id' : id}`, d.run(`SIDES['${kind}'].body(__id)`));
  }
  for (const q of ['', 'img', BAD]) { d.context.__q = q; d.raw('S.palette = { q: __q, i: 0 }'); check(`search for ${q ? 'text' : 'nothing'}`, d.run('paletteListHTML()')); }
  assert.ok(drawn.length > 25);
  assert.ok(escaped > 150, `the names do reach the pages (${escaped})`);
});
