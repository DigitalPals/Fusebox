process.env.TZ = 'Europe/Amsterdam';
const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// With names hidden, every page and panel is drawn with data in which each private thing has a
// value of its own, and none of them may be readable: as text, as a tip, or for a screen reader.
const NOW = '2026-12-27T15:14:00Z', LATER = '2026-12-29T23:50:00Z';
const SECRETS = {
  'an email': 'maya@quietloop.dev', 'a client’s name': 'Zebulon Desk', 'a client’s id': 'zebulon-desk', 'a client’s key': 'fbx_secret1234567890abcdef', 'a provider’s key': 'sk-ant-api03-secretsecretsecret',
  'an address': '10.99.88.77', 'an IPv6 address': 'fd00:1:2:3:4:5:6:7', 'a short IPv6 address': 'fe80::1ff:fe23', 'a folder': '/home/maya/.fusebox', 'a gateway': 'gateway.zebra.example', 'its own address': 'fusebox.zebra.example', 'this computer’s address': '::1', 'a mapped address': '::ffff:10.0.0.9', 'a host with a port': 'gate.zebra.example:8443', 'an API key’s own name': 'Acme Prod Key', 'an added provider': 'OpenRouter Corp', 'a watched account': 'maya-instance',
};
const ERROR = `401: Zebulon Desk (zebulon-desk) at 10.99.88.77, fd00:1:2:3:4:5:6:7 and fe80::1ff:fe23 sent fbx_secret1234567890abcdef, Bearer abc.def.ghi and sk-ant-api03-secretsecretsecret for maya@quietloop.dev to https://gateway.zebra.example/v1?x=1; see /home/maya/.fusebox/log; dial tcp [::1]:8317 and ::1 refused, peer ::ffff:10.0.0.9 at gate.zebra.example:8443 on fusebox.zebra.example, bearer jkl.mno.pqr`;

const account = (id, extra = {}) => ({ id, label: 'maya@quietloop.dev', provider: 'claude', kind: 'oauth', disabled: false, cooldowns: {}, cooldown_kinds: {}, counters: { requests: 3, failures: 1, cancelled: 0 }, file: 'claude-maya@quietloop.dev.json', models: ['claude-opus-5-6'],
  quota: { plan: 'max', windows: [{ name: '5h', used: 40, resets_at: LATER }, { name: 'week', used: 50, resets_at: LATER }] }, ...extra });
const request = (id, extra = {}) => ({ id, ts: NOW, status: 502, model: 'claude-opus-5-6', account: 'maya@quietloop.dev', account_id: 'a', provider: 'claude', client: 'claude', key: 'zebulon-desk', key_label: 'Zebulon Desk', error: ERROR, attempts: 1, latency_ms: 10,
  source: { ip: '10.99.88.77', via: 'direct', login: 'maya@quietloop.dev' }, input_tokens: 1, output_tokens: 1, cache_tokens: 1, ...extra });

function world() {
  const d = dashboard({ now: NOW });
  Object.assign(d.context.location, { host: 'fusebox.zebra.example', hostname: 'fusebox.zebra.example', origin: 'https://fusebox.zebra.example' });
  d.set({
    private: true, live: 'live', served: true, requestsFull: true, faultList: null,
    accounts: [account('a', { last_error: ERROR, last_error_id: 'x' }), account('b'), account('k', { kind: 'api-key', provider: 'openai-compat', label: 'OpenRouter Corp', group: 'OpenRouter Corp', quota: null, last_error: ERROR }), account('p', { kind: 'api-key', label: 'Acme Prod Key', quota: null }),
      account('w', { provider: 'antigravity', watch: { collector_id: 'c', collector_label: 'maya-instance', account_key: 'maya-instance', state: 'ok', read_at: NOW, numbers_read_at: NOW } })],
    requests: [request(1), request(2), request(3)], models: [{ id: 'claude-opus-5-6', provider: 'claude', capabilities: {} }],
    routes: { groups: {}, models: { 'claude-opus-5-6': [{ account: 'a', upstream: 'claude-opus-5-6', state: 'ready', next: true }] } },
    overview: { totals: { requests: 3 }, series: [], active: 1, client_keys: [], named_clients: 1, models: 1, auth_dir: '/home/maya/.fusebox' },
    forecast: { ready: true, limits: {}, clients: {} }, forecastAt: Date.parse(NOW), acctTest: { id: 'a', result: { ok: false, status: 502, error: ERROR } },
  });
  d.context.__c = {
    values: { host: '10.99.88.77', 'named-clients': [{ id: 'zebulon-desk', label: 'Zebulon Desk', key: 'fbx_secret1234567890abcdef', addresses: ['10.99.88.77'], 'usd-per-month': 5 }], 'api-keys': ['fbx_secret1234567890abcdef'], 'model-groups': {} }, path: '/home/maya/.fusebox/config.yaml',
    clientUsage: { clients: { 'zebulon-desk': { usd_month: 9, accounting: 'ready' } }, last_used: { 'zebulon-desk': NOW }, addresses: { 'zebulon-desk': [{ ip: '10.99.88.77', via: 'direct', login: 'maya@quietloop.dev', first: NOW, last: NOW, requests: 1 }] },
      connected: [{ key: 'zebulon-desk', label: 'Zebulon Desk', ip: '10.99.88.77', via: 'direct', in_flight: 1, last: NOW }] },
  };
  d.raw('Object.assign(S.config, __c, { saved: configClone(__c.values), defaults: {} })');
  d.context.__f = [{ key: 'failures:a', kind: 'failures', level: 'err', account_id: 'a', title: '3 failed requests', detail: ERROR, label: 'maya@quietloop.dev', provider_name: 'Claude' }];
  d.raw('S.faultList = faultItems(__f)');
  return d;
}
const readable = (html) => `${text(html.replace(/<(textarea|style)[\s\S]*?<\/\1>/g, ' '))} ${[...html.matchAll(/ (?:title|aria-label|placeholder|aria-valuetext)="([^"]*)"/g)].map((m) => m[1]).join(' ')} ${[...html.matchAll(/<input(?![^>]*(?:type="password"|class="[^"]*\bveil\b))[^>]* value="([^"]*)"/g)].map((m) => m[1]).join(' ')}`;

test('nothing private is readable on any page or panel while names are hidden', () => {
  const d = world();
  const check = (what, html) => { const seen = readable(String(html)); for (const [kind, value] of Object.entries(SECRETS)) assert.ok(!seen.includes(value), `${what} shows ${kind}: …${seen.slice(Math.max(0, seen.indexOf(value) - 60), seen.indexOf(value) + 60)}…`); assert.ok(!/abc\.def\.ghi|jkl\.mno\.pqr/.test(seen), `${what} shows a token`); };
  for (const [route, fn] of [['overview', 'homeHTML'], ['clients', 'clientsHTML'], ['models', 'modelsHTML'], ['requests', 'requestsHTML'], ['usage', 'usageHTML'], ['config', 'configHTML']]) { d.set({ route }); check(route, d.run(`${fn}()`)); }
  for (const [kind, id] of [['account', 'a'], ['account', 'k'], ['account', 'p'], ['account', 'w'], ['client', 'zebulon-desk'], ['client', '~0'], ['new-client', ''], ['model', 'claude-opus-5-6'], ['request', 1]]) {
    d.context.__id = id;
    d.raw(`S.side = { kind: '${kind}', id: __id }; S.drawer = '${kind}' === 'account' ? __id : null; SIDES['${kind}'].open?.(__id)`);
    check(`${kind} heading`, d.run('sideHeadHTML()'));
    check(`${kind} ${id}`, d.run(`SIDES['${kind}'].body(__id)`));
  }
  d.raw("S.config.named.far['zebulon-desk'] = true; S.side = { kind: 'client', id: 'zebulon-desk' }");
  for (const kind of ['codex', 'claude', 'opencode', 'gemini', 'cursor', 'sdk']) { d.context.__k = kind; check(`the lines for ${kind}`, d.run("snippet(__k, 'fbx_secret1234567890abcdef').html")); }
  assert.match(d.run("snippet('codex', 'fbx_secret1234567890abcdef').text"), /fusebox\.zebra\.example/, 'copying them still gives the real ones');
  for (const q of ['', 'zeb', 'address']) { d.context.__q = q; d.raw('S.palette = { q: __q, i: 0 }'); check(`search for ${q || 'nothing'}`, d.run('paletteListHTML()')); }
  d.raw("newPlay('claude-opus-5-6'); Object.assign(S.play, { error: __f[0].detail })");
  check('an answer that failed', d.run('playResultHTML()'));
  d.context.__r = { request: { url: 'https://gateway.zebra.example/v1/messages', bytes: 10, headers: [['x', 'fbx_secret1234567890abcdef']], body: {} }, model: 'claude-opus-5-6', notes: [ERROR], route: [] };
  check('a checked request', d.run('inspectedHTML(__r)'));
  d.context.__failed = ERROR;
  d.raw("S.config.named.failed = { part: 'budget', id: 'zebulon-desk', text: __failed }");
  check('a save that failed', d.run("SIDES.client.body('zebulon-desk')"));
});

test('hiding leaves times, versions and models in a message alone', () => {
  const d = world();
  const plain = '529: claude-opus-5-6 is overloaded at 12:00:07, retry after 30 s (std::io, ratio 3:2, port :8080, v2.1.330)';
  assert.equal(d.call('privateText', plain), plain);
  d.set({ private: false });
  assert.equal(d.call('privateText', ERROR), ERROR);
});

test('what is said in passing hides the same', () => {
  const d = world();
  const toast = d.element('toast');
  d.context.document.querySelector = (sel) => (sel === '#toast' ? toast : null);
  d.context.__t = ERROR;
  d.raw('toast(__t)');
  for (const [kind, value] of Object.entries(SECRETS)) assert.ok(!toast.textContent.includes(value), kind);
});

test('a provider that is gone, a proxy’s login and the rarer errors hide too', () => {
  const d = world();
  d.raw('S.accounts = S.accounts.filter((a) => a.id !== "k")');
  assert.equal(d.call('goneAccount', 'OpenRouter Corp sk-or-v…9999'), '••••••••');
  assert.equal(d.call('goneAccount', 'maya@quietloop.dev'), '••••••@••••••');
  d.raw("S.config.values['openai-compatibility'] = [{ name: 'OpenRouter Corp' }]");
  for (const t of ['OpenRouter Corp refused it', 'dial socks5://alice:secret@proxy.corp.example:1080 failed']) assert.doesNotMatch(d.call('privateText', t), /OpenRouter|alice|secret|corp\.example/);
  d.context.__t = ERROR;
  d.raw("S.config.identitiesError = __t; S.config.identities = null; S.config.raw = { text: null, failed: __t }");
  for (const fn of ['clientIdentitiesHTML()', 'configYamlHTML()']) assert.ok(!readable(d.run(fn)).includes('/home/maya'), fn);
});
