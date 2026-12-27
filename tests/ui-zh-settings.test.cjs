const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Every text Clients and Settings show has its Chinese. The pages are drawn in all their
// states; what the dictionary leaves alone must be data (names, keys, addresses).
const read = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
const app = read('app.js');
const piece = (start) => { const at = app.indexOf(start); assert.ok(at >= 0, `app.js no longer has ${start}`); return app.slice(at, start.startsWith('function') ? app.indexOf('\n}\n', at) + 2 : app.indexOf('\n', at)); };

function dictionary() {
  const c = { navigator: { languages: ['zh-CN'] }, localStorage: { getItem: () => null }, location: {} };
  c.document = { readyState: 'loading', addEventListener() {}, createElement: () => ({}), head: { append(s) { vm.runInContext(read('i18n-zh.js'), c); s.onload(); } } };
  c.window = c;
  vm.createContext(c);
  vm.runInContext(read('i18n.js'), c);
  return c.FUSEBOX_I18N.tr;
}

// The texts of some markup as the translation layer meets them: text nodes and read-out
// attributes, without what it skips (data in .mono, code and text areas).
function texts(html) {
  const out = [];
  const stack = [];
  const un = (s) => s.replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');
  for (const [, tag, text] of html.matchAll(/(<[^>]+>)|([^<]+)/g)) {
    if (text) { if (!stack.some((x) => x.skip) && text.trim()) out.push(un(text.trim())); continue; }
    if (tag.startsWith('</')) { while (stack.length && stack.pop().name !== tag.slice(2, -1)); continue; }
    const name = /^<(\w+)/.exec(tag)[1];
    const skip = /^(code|pre|textarea|kbd)$/.test(name) || /class="[^"]*\b(mono|code)\b/.test(tag);
    for (const [, value] of tag.matchAll(/ (?:aria-label|title|placeholder|data-toast)="([^"]*)"/g)) if (value) out.push(un(value));
    if (!/^(input|br|i)$/.test(name) || tag.includes('</')) stack.push({ name, skip }); else if (name === 'i') stack.push({ name, skip });
  }
  return out;
}

function load() {
  const at = new Date(Date.now() - 90e3).toISOString();
  const soon = new Date(Date.now() + 3 * 864e5).toISOString();
  const clients = [{ id: 'aa', label: '甲', key: 'fbx_abcdefghijklmnop', 'usd-per-month': 100, 'tokens-per-day': 5000, models: ['x'] }, { id: 'bb', label: '乙', key: 'fbx_bbbbbbbbbbbbbbbb', expires: '2001-01-31' }, { id: 'cc', label: '丙', key: 'fbx_cccccccccccccccc', addresses: ['10.0.0.1'] }, { id: 'dd', label: '丁', key: 'fbx_dddddddddddddddd', 'usd-per-month': 5 }];
  const u = (more) => ({ tokens_today: 10, usd_month: 3, unpriced_month: 0, unknown_tokens_today: 0, accounting: 'ready', ...more });
  const context = { AbortController, setTimeout: () => 0, clearTimeout() {},
    S: { private: false, route: 'config', theme: 'system', side: { kind: 'client', id: 'aa' }, accounts: [{ id: 'a', label: '戊', window_starter_supported: true, disabled: true }], models: [], push: { loaded: true, status: { subscriptions: [] } },
      forecast: { ready: true, clients: { aa: { so_far: 3e9, likely: 9e9, out_at: soon }, cc: { so_far: 3e9, likely: 9e9 } } }, forecastAt: Date.now(),
      config: { values: { host: '127.0.0.1', port: 8317, tls: { enable: true }, routing: 'smart-quota', 'session-affinity': true, 'banked-resets': true, 'banked-reset-policy': { 'auto-redeem': false, 'expiry-priority-hours': 168 }, 'management-key': 'k',
        'window-starter': { mode: 'working-hours', accounts: ['gone'], weekdays: [1] }, notifications: { webhooks: ['https://chat.test/x'] }, 'api-keys': ['fbx_sharedsharedshared'], 'named-clients': clients, 'claude-api-key': [{ 'api-key': 'sk-ant-abcdefghij', models: [{ name: 'm', alias: 'n' }], 'excluded-models': ['x'], headers: { 'X-A': '1' } }], 'openai-compatibility': [{ name: '己', 'api-keys': ['k'], disabled: true }] },
        saved: {}, path: '/x/config.yaml', ignored: ['a.b'], restart_fields: ['port', 'debug logging', 'bind address', 'usage storage'], msg: null, q: '', provider: 'claude', errors: {}, opens: {}, secrets: {}, raw: { text: 'a: 1', saved: 'a: 1' }, review: null, webhooks: { draft: '', error: '', results: {} },
        clientUsage: { clients: { aa: u(), bb: u({ usd_month: 0 }), cc: u({ unpriced_month: 2 }), dd: u({ usd_month: 5 }) }, last_used: { aa: at }, shared_last_used: [null], addresses: { aa: [{ ip: '10.0.0.1', via: 'direct', first: at, last: at, requests: 2 }] }, connected: [{ label: '甲', ip: '10.0.0.1', via: 'direct', in_flight: 2, sockets: 1, last: at }, { label: '乙', ip: '10.0.0.2', via: 'forwarded', last: at }] }, clientUsageAt: Date.now() } },
    location: { origin: 'http://127.0.0.1:8317', host: '127.0.0.1:8317', hostname: '127.0.0.1', port: '8317', protocol: 'http:' }, URL, Intl, lastOpen: new Set(), hm: () => '17:00',
    window: { fuseboxLanguage: { current: 'en' } }, ICON: { chev: '', search: '', copy: '' }, MOD: 'Ctrl ', document: { addEventListener() {}, activeElement: null, querySelectorAll: () => [], querySelector: () => null, getElementById: () => null }, CSS: { escape: (s) => s }, crypto: globalThis.crypto,
    acctLabel: (a) => a.label, noShortLimit: () => true, logo: () => '', PROVIDER: {}, setupHTML: () => '', skeletonHTML: () => '', render() {}, patch() {}, patchChanged() {}, $: () => null, $$: () => [], toast() {}, api: async () => ({}),
    STANDALONE: false, IOS: false, Notification: { permission: 'default' }, pushReady: () => true, pushMine: () => null, loadPush() {},
  };
  vm.createContext(context);
  const helpers = ['const esc = (v) =>', "const HIDDEN = '", 'const plural = (n, word', 'function fmt(n) {', 'const plain = (s) =>', 'const home = (path)', 'const secret = (key) =>', 'const addrText =', 'const keyText =', 'const EMAIL =', 'const hideEmails =', 'function viaText(s) {', 'function ago(iso) {', 'const liveAgo = (iso) =>', 'function pushDeviceHTML() {', 'function pushDeviceInner() {'].map(piece).join('\n');
  vm.runInContext(`${helpers}\nconst privateText = (s) => String(s ?? '');\nconst ownAddress = () => location.host;\n${read('home.js')}\n${read('clients.js')}\n${read('config.js')}`, context);
  vm.runInContext('S.config.named = namedIdle(); window.isSecureContext = true; for (const g of SETTING_GROUPS) S.config.opens[`adv:${g.id}`] = true', context);
  return { S: context.S, run: (code) => vm.runInContext(code, context) };
}

test('every text of Clients and Settings is in the Chinese dictionary', () => {
  const tr = dictionary();
  const { S, run } = load();
  const seen = new Set();
  const see = (code) => { for (const t of texts(run(code))) seen.add(t.replace(/\s+/g, ' ')); };
  const n = S.config.named;
  const v = S.config.values;
  // Settings, in the shapes its choices give it.
  see('configHTML()');
  S.config.provider = 'compat'; v.routing = 'fill-first'; v['session-affinity'] = false; v['banked-resets'] = false; v['management-key'] = ''; S.config.reloadConfirm = true;
  see('configHTML()');
  S.config.q = 'fallback'; see('configHTML()'); S.config.q = 'client'; see('configHTML()'); S.config.q = 'zzz'; see('configHTML()'); S.config.q = '';
  S.config.provider = 'gemini'; S.private = true; S.config.ignored = []; see('configHTML()'); S.private = false;
  for (const change of ["{ port: 1, tls: {} }", "{ 'management-key': 'x', 'management-allow-remote': true, 'auth-dir': 'y' }"]) for (const note of JSON.parse(run(`JSON.stringify(configConsequences(${change}))`))) seen.add(note);
  run("S.config.values['management-allow-remote'] = false; S.config.saved = JSON.parse(JSON.stringify(S.config.values))");
  for (const note of JSON.parse(run("location.hostname = 'box.test'; const lost = JSON.stringify(configConsequences({ 'management-key': '', 'management-allow-remote': false })); location.hostname = '127.0.0.1'; lost"))) seen.add(note);
  run("openReview('a\\nb', 'a\\nc\\nd', () => {}, { notes: [] })"); see('configReviewHTML()'); S.config.review.title = 'Save the settings file?'; see('configReviewHTML()'); S.config.review = null;
  // The bar.
  v['request-retry'] = 1.5; v.port = 0; v.host = 'x'; v['auth-dir'] = ''; v['stream-limits'] = { 'event-bytes': -1 }; run('S.config.opens = {}');
  see('configFootHTML()');
  run('configShowError = () => {}; configValidate()');
  for (const id of Object.keys(S.config.errors)) { S.config.errors = { [id]: S.config.errors[id], ...S.config.errors }; const all = S.config.errors; S.config.errors = { [id]: all[id] }; see('configFootHTML()'); S.config.errors = all; }
  S.config.errors = {}; v.debug = true; delete v.host; see('configFootHTML()');
  S.config.values = JSON.parse(JSON.stringify(S.config.saved));
  S.config.raw.text = 'b'; see('configFootHTML()'); S.config.raw.text = 'a: 1';
  run("configSaved({ restart_required: true, rewritten: true })"); see('configFootHTML()'); S.config.msg = null;
  for (const s of JSON.parse(run('JSON.stringify(settingsIndex())'))) { seen.add(s.label); seen.add(s.hint); }
  // Clients.
  S.route = 'clients';
  const values = S.config.values;
  see('clientsHTML()');
  for (const usage of [{ accounting: 'disabled' }, { accounting: 'refreshing' }, { accounting: 'stale' }, { accounting: 'unavailable' }, { monthly_history_incomplete: true }, { monthly_history_incomplete: true, unknown_tokens_today: 1 }, { unknown_tokens_today: 1 }, { unknown_tokens_today: 3, unpriced_month: 1 }, { unpriced_month: 2 }, { unpriced_month: 1, unpriced_summarized_month: 1 }, { tokens_today: 6000 }, { usd_month: 100 }, { tokens_today: 6000, usd_month: 100 }]) {
    S.config.clientUsage.clients.aa = { tokens_today: 10, usd_month: 3, unpriced_month: 0, unknown_tokens_today: 0, accounting: 'ready', ...usage };
    see('clientsListHTML()'); see("clientBodyHTML('aa')");
  }
  for (const id of ['bb', 'cc', 'dd', '~0']) { S.side.id = id; see(`clientBodyHTML('${id}') + '<br>' + SIDES.client.title('${id}') + '<br>' + SIDES.client.sub('${id}')`); }
  n.confirm = 'remove'; see("clientBodyHTML('aa')"); see("clientBodyHTML('~0')"); n.confirm = 'replace'; see("clientBodyHTML('aa')"); n.confirm = null; n.replaced = 'aa'; n.shown.aa = true;
  for (const state of ['waiting', 'works', 'failed']) { n.fresh = { id: 'aa', state, error: '' }; see("clientBodyHTML('aa')"); }
  n.create.far = true; n.far.aa = true;
  for (const host of ['127.0.0.1', '0.0.0.0', '192.168.1.2']) { values.host = host; see("newClientHTML() + clientBodyHTML('aa')"); }
  see("SIDES['new-client'].title() + '<br>' + SIDES['new-client'].sub()");
  values['named-clients'] = [values['named-clients'][0]]; values['api-keys'] = []; n.confirm = 'remove'; see("clientBodyHTML('aa')");
  values['named-clients'] = []; S.config.clientUsage.connected = []; see("clientsHTML() + newClientHTML()");
  // Someone else saved in the meantime, and a server that is in another month.
  S.config.values = JSON.parse(JSON.stringify(values)); S.config.values['named-clients'] = [{ id: 'aa', label: '甲', key: 'fbx_abcdefghijklmnop', 'usd-per-month': 100 }]; S.config.clientUsage.period = { day: '2026-12-31', month_start_ms: +new Date('2026-12-01T13:00'), month_end_ms: +new Date('2027-01-01T13:00') };
  S.side.id = 'aa';
  run("setDraft('aa', 'usd-per-month', '20'); setDraft('aa', 'tokens-per-day', '7'); setDraft('aa', 'label', '新'); S.config.values['named-clients'][0]['usd-per-month'] = 50");
  see('clientsListHTML()');
  const clash = (code) => JSON.parse(run(`(() => { try { ${code} } catch (e) { return JSON.stringify(e.lines.map(clientLine)); } return '[]'; })()`));
  for (const line of clash("draftClash('aa', ['usd-per-month'])")) seen.add(line);
  run("delete S.config.values['named-clients'][0]['usd-per-month']; S.private = true; S.config.values['named-clients'][0].label = '辛'");
  for (const line of clash("draftClash('aa', ['usd-per-month', 'label'])")) seen.add(line);
  run("S.private = false; S.config.clash = [['port']]; S.config.saved = {}; S.config.values.port = 1");
  for (const line of clash("editsOf(['port'])()")) seen.add(line);
  for (const line of clash("namedEdit('gone', {}, 'x')")) seen.add(line);
  for (const line of clash("namedEdit('aa', {}, 'x')")) seen.add(line);
  for (const line of clash("S.config.named.asked = { id: 'aa', key: 'old', label: '旧' }; sameAsAsked('aa')")) seen.add(line);
  run("lostDrafts = [{ id: 'aa', name: '甲', gone: true }, { id: 'aa', name: '乙', gone: false }, { id: 'key:x', name: '', gone: true }]");
  see('clientsNoteHTML()');
  for (const key of ['The settings are being changed somewhere else as well. Try again.', 'Something you typed for a client was not saved. See Clients.', 'Its monthly budget was taken off somewhere else.', 'This key changed in the file. Close this panel and try again.']) seen.add(key);
  for (const key of ['Enter a name.', 'Another client already has this name.', 'Saved', 'Removed', 'Key replaced', 'Saved. The key keeps working.', 'Unsaved changes', 'Not saved', 'Used just now', 'just now']) seen.add(key);

  // Names of products and of things in the file, examples of values, and numbers.
  const data = /^(Fusebox|Codex|Claude|Gemini|Kimi|Meta|Vertex AI|Grok \/ xAI|OpenAI \/ Codex|JSON|English|HTTPS|MB|OK|Webhook|Ctrl S|config\.yaml|team|sonnet|prefix\/model|sk-ant\S+|https?:\/\/\S+|socks5:\S+|\/etc\/\S+|claude-\S.*|X-A value|10\.10\.\S+ \S+)$/;
  const left = [...seen].filter((t) => /[A-Za-z]{2}/.test(t) && !data.test(t) && (tr(t) === t || /just now|ago\b/.test(tr(t))));
  assert.deepEqual(left, []);
  assert.ok(seen.size > 300, `only ${seen.size} texts were drawn`);
});
