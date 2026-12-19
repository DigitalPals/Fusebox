const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// Config, Clients: the clients and shared keys lists, run from the dashboard's own sources.
const source = fs.readFileSync(path.join(__dirname, '../ui/config.js'), 'utf8');
const app = fs.readFileSync(path.join(__dirname, '../ui/app.js'), 'utf8');
const line = (start) => { const at = app.indexOf(start); assert.ok(at >= 0, `app.js no longer has ${start}`); const to = app.indexOf('\n', at); assert.ok(to > at, `app.js no longer ends ${start}`); return app.slice(at, to); };
// A whole top-level function from app.js, up to its closing brace.
const fn = (name) => { const at = app.indexOf(`function ${name}(`); assert.ok(at >= 0, `app.js no longer has function ${name}`); const to = app.indexOf('\n}\n', at); assert.ok(to > at, `app.js no longer ends function ${name}`); return app.slice(at, to + 2); };
const helpers = [line("const esc = (v) =>"), line("const HIDDEN = '"), line('const secret = (key) =>'), line('const copyBtn = (text, label, note) =>'),
  fn('ago'), line('const liveAgo = (iso) =>'), line('const plural = (n, word')].join('\n');

function clients(values, { private: hidden = false, usage = null, extra = {} } = {}) {
  const saves = [];
  const dryRuns = [];
  const location = { hash: '#/config/clients' };
  const context = {
    S: {
      private: hidden, route: 'config',
      overview: { client_keys: values['api-keys'] || [], named_clients: (values['named-clients'] || []).length },
      config: { values, saved: JSON.parse(JSON.stringify(values)), busy: false, errors: {}, section: 'clients', clientUsage: usage, review: null },
    },
    location,
    ICON: { copy: '' }, document: { addEventListener() {}, activeElement: null }, crypto: globalThis.crypto, CSS: { escape: (v) => v },
    fmt: String, render() {}, patch() {}, refreshAccounts() {}, $: () => null, $$: () => [],
    endpointItemHTML: () => '',
    setupHTML: (key, uid) => `<div class="stub-setup" data-key="${key}" data-uid="${uid}">setup</div>`,
    // The settings API: dry_run previews the YAML diff; normal PATCH applies and answers with the new values.
    api: async (url, opts = {}) => {
      if (opts.method !== 'PATCH') return { clients: {}, last_used: {}, shared_last_used: [] };
      const { changes, dry_run } = JSON.parse(opts.body);
      if (dry_run) {
        dryRuns.push(changes);
        const before = JSON.stringify(context.S.config.values['named-clients'] || [], null, 2);
        const after = JSON.stringify(changes['named-clients'] || [], null, 2);
        return { before, after, rewritten: false };
      }
      saves.push(changes);
      return { values: { ...context.S.config.values, ...JSON.parse(JSON.stringify(changes)) }, defaults: {}, revision: `r${saves.length}` };
    },
    ...extra,
  };
  vm.createContext(context);
  vm.runInContext(`${helpers}\n${source}`, context);
  vm.runInContext('S.config.named = namedIdle()', context);
  const html = () => vm.runInContext('`${sharedKeysHTML()}${namedClientsHTML()}`', context);
  return {
    named: context.S.config.named,
    config: context.S.config,
    saves,
    dryRuns,
    location,
    values: () => context.S.config.values,
    html,
    // What a person sees, and what a screen reader reads out.
    visible: () => {
      const labels = [...html().matchAll(/aria-label="([^"]*)"/g)].map((m) => m[1]);
      return `${html().replace(/<[^>]*>/g, ' ')} ${labels.join(' ')}`.replace(/\s+/g, ' ');
    },
    run: (code) => vm.runInContext(code, context),
  };
}

const whombat = { id: 'whombat-cybex', label: 'Whombat · Cybex BV', key: 'wbgw_0123456789abcdefghij' };
const laptop = { id: 'laptop', label: 'Laptop', key: 'fbx_abcdefghijklmnopqrstuvwx' };

test('ids come from the label: lowercase, a-z0-9 and dashes, unique, at most 40', () => {
  const { run } = clients({});
  const id = (label, taken = []) => run(`namedClientId(${JSON.stringify(label)}, ${JSON.stringify(taken)})`);
  assert.equal(id('Whombat · Cybex BV'), 'whombat-cybex-bv');
  assert.equal(id('  Café Büro  '), 'cafe-buro');
  assert.equal(id('!!!'), 'client');
  assert.equal(id('Laptop', ['laptop']), 'laptop-2');
  assert.equal(id('Laptop', ['laptop', 'laptop-2']), 'laptop-3');
  const long = 'A very long name for a tool that goes on and on and on';
  for (const taken of [[], [id(long)]]) {
    const value = id(long, taken);
    assert.ok(value.length <= 40, value);
    assert.match(value, /^[a-z0-9]+(-[a-z0-9]+)*$/);
    assert.ok(!taken.includes(value));
  }
});

test('new keys are fbx_ client keys, never collector keys', () => {
  const { run } = clients({});
  for (let i = 0; i < 20; i++) assert.match(run('generateClientKey()'), /^fbx_[a-z0-9]{24}$/);
});

test('keys are masked until shown, and copy buttons carry the real key', () => {
  const page = clients({ 'api-keys': ['fbx_shared'], 'named-clients': [whombat, laptop] });
  page.named.open = 'whombat-cybex';
  assert.ok(page.visible().includes('Whombat · Cybex BV'));
  assert.ok(page.visible().includes('whombat-cybex'));
  assert.ok(page.visible().includes('wbgw_01…ghij'));
  assert.ok(!page.visible().includes(whombat.key));
  assert.ok(page.html().includes(`data-text="${whombat.key}"`));
  assert.ok(page.html().includes('Show key'));
  page.named.shown['whombat-cybex'] = true;
  assert.ok(page.visible().includes(whombat.key));
  assert.ok(page.html().includes('Hide key'));
  assert.ok(!page.visible().includes(laptop.key));
  assert.ok(!page.visible().includes('fbx_shared'), 'a shared key is masked too');
});

test('privacy hides labels, ids and keys, even a shown key', () => {
  const page = clients({ 'api-keys': ['fbx_sharedsharedshared'], 'named-clients': [whombat, laptop] }, { private: true });
  page.named.shown['whombat-cybex'] = true;
  page.named.open = 'whombat-cybex';
  const html = page.visible();
  for (const text of [whombat.label, whombat.id, whombat.key, laptop.key, 'wbgw_01', 'fbx_sha']) assert.ok(!html.includes(text), text);
  assert.ok(html.includes('fbx_••••••••'));
  assert.ok(!page.html().includes('named-reveal'));
  assert.ok(page.html().includes(`data-text="${laptop.key}"`));
});

test('removing the last named client without a shared key warns that keys turn off', () => {
  const alone = clients({ 'api-keys': [], 'named-clients': [whombat] });
  alone.named.confirm = 'whombat-cybex';
  assert.ok(alone.visible().includes('Fusebox will accept requests without a key again.'));
  const shared = clients({ 'api-keys': ['fbx_shared'], 'named-clients': [whombat] });
  shared.named.confirm = 'whombat-cybex';
  assert.ok(shared.visible().includes('Remove Whombat · Cybex BV?'));
  assert.ok(!shared.visible().includes('without a key again'));
  const two = clients({ 'api-keys': [], 'named-clients': [whombat, laptop] });
  two.named.confirm = 'laptop';
  assert.ok(!two.visible().includes('without a key again'));
});

test('adding the first key-giving client says Fusebox will ask for keys', () => {
  const open = clients({ 'api-keys': [], 'named-clients': [] });
  open.named.adding = true;
  open.named.label = 'Whombat · Cybex BV';
  assert.ok(open.visible().includes('After this, Fusebox only accepts requests with a key.'));
  assert.ok(open.visible().includes('Id: whombat-cybex-bv'));
  assert.equal(open.run(`namedLabelProblem('${laptop.label}', [${JSON.stringify(laptop)}])`), 'Another client already has this name.');
  assert.equal(open.run("namedLabelProblem('', [])"), 'Enter a name.');
  const keyed = clients({ 'api-keys': ['fbx_shared'], 'named-clients': [] });
  keyed.named.adding = true;
  assert.ok(!keyed.visible().includes('only accepts requests with a key'));
});

const shared = 'fbx_sharedkeysharedkey01';
const other = 'fbx_sharedkeysharedkey02';

test('shared keys are listed, masked, with when each was last used, until each is named', () => {
  const page = clients({ 'api-keys': [shared, other], 'named-clients': [laptop] },
    { usage: { last_used: { laptop: new Date(Date.now() - 120000).toISOString() }, shared_last_used: [null, new Date().toISOString()] } });
  const text = page.visible();
  assert.ok(text.includes('Shared keys'));
  assert.ok(text.includes('fbx_sha…ey01') && text.includes('fbx_sha…ey02'));
  assert.ok(!text.includes(shared) && !text.includes(other));
  assert.ok(text.includes('Name shared key 1') && text.includes('Remove shared key 2'));
  assert.ok(text.includes('Last used just now'), 'the second key was used');
  assert.ok(text.includes('Last used 2m ago'), 'and so was the laptop');
  assert.equal(clients({ 'api-keys': [], 'named-clients': [laptop] }).run('sharedKeysHTML()').includes('Name it'), false);
});

test('naming a shared key makes it a client with the same key, in one save', async () => {
  const page = clients({ 'api-keys': [shared, other], 'named-clients': [laptop] });
  page.run('sharedAction("shared-name", 1)');
  assert.equal(page.named.shared.naming, other);
  assert.ok(page.visible().includes('Save name'));
  page.named.shared.label = 'MacBook Pro';
  await page.run('nameSharedKey()');
  assert.equal(page.saves.length, 1, 'the key never stops working');
  assert.deepEqual(page.saves[0]['api-keys'], [shared]);
  assert.deepEqual(page.saves[0]['named-clients'], [laptop, { id: 'macbook-pro', label: 'MacBook Pro', key: other }]);
  assert.equal(page.named.shared.naming, null);
  assert.ok(!page.run('sharedKeysHTML()').includes('ey02'));
  assert.ok(page.visible().includes('MacBook Pro'));
});

test('a shared key needs a name no other client has', async () => {
  const page = clients({ 'api-keys': [shared], 'named-clients': [laptop] });
  page.run('sharedAction("shared-name", 0)');
  page.named.shared.label = ' laptop ';
  await page.run('nameSharedKey()');
  assert.equal(page.saves.length, 0);
  assert.ok(page.visible().includes('Another client already has this name.'));
});

test('removing the last shared key without clients warns that keys turn off', () => {
  const alone = clients({ 'api-keys': [shared], 'named-clients': [] });
  alone.run('sharedAction("shared-remove", 0)');
  assert.ok(alone.visible().includes('Fusebox will accept requests without a key again.'));
  const keyed = clients({ 'api-keys': [shared], 'named-clients': [laptop] });
  keyed.run('sharedAction("shared-remove", 0)');
  assert.ok(keyed.visible().includes('Tools using it stop working.'));
  assert.ok(!keyed.visible().includes('without a key again'));
});

test('a new client shows its key with the setup for it', async () => {
  const page = clients({ 'api-keys': [], 'named-clients': [laptop] });
  page.run('namedAction("named-add")');
  page.named.label = 'Build server';
  await page.run('addNamedClient()');
  const [added] = page.saves[0]['named-clients'].slice(-1);
  assert.equal(added.id, 'build-server');
  assert.match(added.key, /^fbx_[a-z0-9]{24}$/);
  const text = page.visible();
  assert.ok(text.includes('Build server is ready'));
  assert.ok(page.html().includes(`data-key="${added.key}" data-uid="-new"`), 'the setup carries the new key');
});

test('Set up shows the setup with that client’s key; one row panel at a time', () => {
  const page = clients({ 'named-clients': [whombat, laptop] });
  page.run('namedAction("named-more", "laptop")');
  assert.ok(page.visible().includes('Replace the key for Laptop'));
  page.run('namedAction("named-setup", "laptop")');
  assert.equal(page.named.open, null, 'opening the setup closes the other actions');
  assert.ok(page.html().includes(`data-key="${laptop.key}" data-uid="-row"`));
  assert.ok(!page.html().includes(`data-key="${whombat.key}"`));
  page.run('namedAction("named-setup", "laptop")');
  assert.ok(!page.html().includes('stub-setup'));
});

test('replacing a key keeps the client’s id, name and limits', async () => {
  const limited = { ...laptop, 'requests-per-minute': 60 };
  const page = clients({ 'named-clients': [whombat, limited] });
  page.run('namedAction("named-replace", "laptop")');
  assert.ok(page.visible().includes('Tools using the current key stop working until you give them the new one.'));
  await page.run('namedAction("named-replace-confirm", "laptop")');
  const [, saved] = page.saves[0]['named-clients'];
  assert.deepEqual({ ...saved, key: 'new' }, { ...limited, key: 'new' });
  assert.notEqual(saved.key, laptop.key);
  assert.deepEqual(page.saves[0]['named-clients'][0], whombat);
  assert.ok(page.visible().includes('New key for Laptop'));
  assert.ok(page.visible().includes('The old key no longer works.'));
});

test('renaming changes the label only', async () => {
  const page = clients({ 'named-clients': [whombat, laptop] });
  page.run('namedAction("named-rename", "laptop")');
  assert.equal(page.named.renameLabel, 'Laptop');
  page.named.renameLabel = 'Whombat · Cybex BV';
  await page.run('renameNamedClient({ dataset: { id: "laptop" } })');
  assert.equal(page.saves.length, 0, 'not a name another client has');
  page.named.renameLabel = 'Old laptop';
  await page.run('renameNamedClient({ dataset: { id: "laptop" } })');
  assert.deepEqual(page.saves[0]['named-clients'][1], { ...laptop, label: 'Old laptop' });
  assert.equal(page.named.rename, null);
});

// The setup snippets, from app.js: a client's key, or a placeholder while keys are on.
function snippets(overview) {
  const context = { S: { private: false, overview, models: [] }, location: { origin: 'https://fusebox.test' }, URL };
  vm.createContext(context);
  vm.runInContext(`${helpers}\n${fn('setupModelsFor')}\n${fn('setupModel')}\n${fn('codexUsageOriginSafe')}\n${fn('snippet')}`, context);
  return (kind, key) => vm.runInContext(`snippet(${JSON.stringify(kind)}, ${JSON.stringify(key ?? null)})`, context);
}

test('setup snippets carry the client’s key, never a shared one', () => {
  const keyed = snippets({ client_keys: [shared], named_clients: 1 });
  assert.ok(keyed('claude', laptop.key).text.includes(`ANTHROPIC_AUTH_TOKEN=${laptop.key}`));
  assert.ok(keyed('claude').text.includes('ANTHROPIC_AUTH_TOKEN=your-client-key'));
  assert.ok(!keyed('curl').text.includes(shared));
  assert.ok(keyed('codex', laptop.key).text.includes('env_key = "FUSEBOX_KEY"'));
  const open = snippets({ client_keys: [], named_clients: 0 });
  assert.ok(open('claude').text.includes('ANTHROPIC_AUTH_TOKEN=fbx_local'));
  assert.ok(open('sdk').note.includes('No key is required'));
  assert.ok(!open('codex').text.includes('env_key'));
});

test('identity learning requires an explicit named-client opt-in and can be revoked', async () => {
  const page = clients({ 'api-keys': [], 'named-clients': [laptop] });
  page.named.open = laptop.id;
  assert.ok(page.html().includes('Allow identity learning'));
  await page.run(`namedAction('named-trust-identity', '${laptop.id}')`);
  assert.equal(page.values()['named-clients'][0]['trust-client-identity'], true);
  assert.ok(page.html().includes('Stop identity learning'));
  await page.run(`namedAction('named-trust-identity', '${laptop.id}')`);
  assert.equal(page.values()['named-clients'][0]['trust-client-identity'], false);
  assert.equal(page.values()['named-clients'][0].key, laptop.key);
});

test('saving limits keeps fields the form does not know and writes the model map', async () => {
  const withMap = { ...laptop, 'model-map': { 'claude-*': 'claude-sonnet-5-5' }, 'trust-client-identity': true, 'future-field': 'keep-me' };
  const page = clients({ 'named-clients': [withMap] });
  const form = (overrides) => `(() => { const elements = {}; for (const [k] of LIMITS) elements[k] = { value: '' };
    for (const [k, v] of Object.entries(${JSON.stringify(overrides)})) elements[k].value = v;
    return { dataset: { id: 'laptop' }, elements, ownerDocument: { getElementById: () => null } }; })()`;
  // The form opens showing the map it would resave.
  page.run('S.config.named.limits = "laptop"');
  assert.ok(page.html().includes('value="claude-* = claude-sonnet-5-5"'), page.html());
  await page.run(`saveLimits(${form({ 'model-map': 'claude-opus-* = claude-sonnet-5-5, gpt-6-astra=gpt-6-astra-mini(low)', 'requests-per-minute': '30' })})`);
  assert.equal(page.saves.length, 1);
  const saved = page.saves[0]['named-clients'][0];
  assert.deepEqual(saved['model-map'], { 'claude-opus-*': 'claude-sonnet-5-5', 'gpt-6-astra': 'gpt-6-astra-mini(low)' });
  assert.equal(saved['requests-per-minute'], 30);
  assert.equal(saved['future-field'], 'keep-me', 'an unknown field survives a limits save');
  assert.equal(saved['trust-client-identity'], true);
  assert.equal(saved.key, laptop.key);
  // A mapping without `=` is refused in the form, not saved half-parsed.
  await page.run(`saveLimits(${form({ 'model-map': 'claude-opus-5-5' })})`);
  assert.equal(page.saves.length, 1, 'no second save');
  assert.ok(page.named.limitsError.includes('pattern = model'), page.named.limitsError);
  // The limits line names the mapping.
  assert.ok(page.visible().includes('claude-opus-* → claude-sonnet-5-5'));
});

test('learned identity inspection escapes values and respects privacy mode', () => {
  const page = clients({});
  page.run(`S.config.identities = { source: '<script>private-client</script>' }`);
  const html = page.run('clientIdentitiesHTML()');
  assert.ok(html.includes('&lt;script&gt;'));
  assert.ok(!html.includes('<script>'));
  page.run('S.private = true');
  assert.ok(!page.run('clientIdentitiesHTML()').includes('private-client'));
});

test('blocked budgets explain unpriced monthly requests, unknown daily tokens, accounting states and caps', () => {
  const monthly = { ...laptop, 'usd-per-month': 100 };
  const daily = { ...whombat, 'tokens-per-day': 5000000 };
  const both = { id: 'ci-bot', label: 'CI Bot', key: 'fbx_cibot0123456789abcdef', 'tokens-per-day': 100000, 'usd-per-month': 50 };
  const rpmOnly = { id: 'rate-only', label: 'Rate Only', key: 'fbx_rateonly0123456789abcd', 'requests-per-minute': 30 };

  // Unpriced monthly request with $0 priced spend: must not show misleading "$0.00 of $100 this month".
  let page = clients({ 'named-clients': [monthly] }, {
    usage: { clients: { laptop: { tokens_today: 14, usd_month: 0, unpriced_month: 1, unknown_tokens_today: 0, accounting: 'ready' } } },
  });
  assert.ok(!page.visible().includes('$0.00 of $100'), page.visible());
  assert.ok(page.visible().includes('Limit $100 this month'));
  assert.ok(page.visible().includes('Budget blocked · 1 unpriced request this month'));
  assert.ok(page.html().includes('data-config-act="named-usage" data-id="laptop" data-scope="month"'));
  assert.ok(page.visible().includes('Inspect in Usage'));

  // Non-zero priced spend plus unpriced requests marks the known total as a lower bound.
  page = clients({ 'named-clients': [monthly] }, {
    usage: { clients: { laptop: { tokens_today: 5000, usd_month: 12.5, unpriced_month: 2, unknown_tokens_today: 0, accounting: 'ready' } } },
  });
  assert.ok(page.visible().includes('≥$12.50 of $100 this month'));
  assert.ok(page.visible().includes('Budget blocked · 2 unpriced requests this month'));

  // Daily-only unknown tokens vs monthly-only unpriced are strictly scoped to their configured cap.
  page = clients({ 'named-clients': [monthly, daily, rpmOnly] }, {
    usage: {
      clients: {
        laptop: { tokens_today: 0, usd_month: 4, unpriced_month: 0, unknown_tokens_today: 3, accounting: 'ready' },
        'whombat-cybex': { tokens_today: 200, usd_month: 0, unpriced_month: 4, unknown_tokens_today: 0, accounting: 'ready' },
        'rate-only': { tokens_today: 0, usd_month: 0, unpriced_month: 5, unknown_tokens_today: 5, accounting: 'disabled' },
      },
    },
  });
  assert.ok(!page.visible().includes('Budget blocked'), 'unrelated missing counts and non-budget clients stay unblocked');
  assert.ok(page.visible().includes('$4.00 of $100 this month'));
  assert.ok(page.visible().includes('200 of 5000000 tokens today'));

  // Unknown tokens on a daily token limit block daily only and point to Usage for today.
  page = clients({ 'named-clients': [daily] }, {
    usage: { clients: { 'whombat-cybex': { tokens_today: 0, usd_month: 0, unpriced_month: 0, unknown_tokens_today: 2, accounting: 'ready' } } },
  });
  assert.ok(!page.visible().includes('0 of 5000000'), page.visible());
  assert.ok(page.visible().includes('Limit 5000000 tokens today'));
  assert.ok(page.visible().includes('Budget blocked · 2 requests with unknown tokens today'));
  assert.ok(page.html().includes('data-config-act="named-usage" data-id="whombat-cybex" data-scope="day"'));

  // Both caps with both missing counts show both reasons and inspect the month.
  page = clients({ 'named-clients': [both] }, {
    usage: { clients: { 'ci-bot': { tokens_today: 500, usd_month: 1, unpriced_month: 1, unknown_tokens_today: 1, accounting: 'ready' } } },
  });
  assert.ok(page.visible().includes('Budget blocked · 1 request with unknown tokens today · 1 unpriced request this month'));
  assert.ok(page.html().includes('data-scope="month"'));

  // Accounting states: disabled, unavailable, stale, refreshing (warn).
  for (const [state, phrase, cls, hasCollection] of [
    ['disabled', 'Usage accounting is disabled', 'err', false],
    ['unavailable', 'Usage database is unavailable', 'err', true],
    ['stale', 'Usage totals are stale', 'err', true],
    ['refreshing', 'Refreshing usage totals', 'warn', false],
  ]) {
    page = clients({ 'named-clients': [monthly] }, {
      usage: { clients: { laptop: { tokens_today: 0, usd_month: 0, unpriced_month: 0, unknown_tokens_today: 0, accounting: state } } },
    });
    assert.ok(!page.visible().includes('$0.00 of $100'), `${state}: must not show $0.00`);
    assert.ok(page.visible().includes(`Budget blocked · ${phrase}`), state);
    assert.ok(page.html().includes(`class="named-budget ${cls}"`), state);
    assert.equal(page.html().includes('data-config-act="named-collection"'), hasCollection, state);
  }

  // Reached caps show the real total and why the key is blocked.
  page = clients({ 'named-clients': [monthly, daily] }, {
    usage: {
      clients: {
        laptop: { tokens_today: 100, usd_month: 100, unpriced_month: 0, unknown_tokens_today: 0, accounting: 'ready' },
        'whombat-cybex': { tokens_today: 5000000, usd_month: 0, unpriced_month: 0, unknown_tokens_today: 0, accounting: 'ready' },
      },
    },
  });
  assert.ok(page.visible().includes('$100.00 of $100 this month'));
  assert.ok(page.visible().includes('Budget blocked · Monthly budget reached'));
  assert.ok(page.visible().includes('5000000 of 5000000 tokens today'));
  assert.ok(page.visible().includes('Budget blocked · Daily token limit reached'));
  assert.ok(page.visible().includes('View in Usage'));
});

test('jumping to Usage from a blocked budget keeps client identity out of the URL and respects privacy mode', () => {
  const calls = [];
  const monthly = { ...whombat, 'usd-per-month': 100 };
  const page = clients({ 'named-clients': [monthly] }, {
    private: true,
    usage: { clients: { 'whombat-cybex': { tokens_today: 0, usd_month: 0, unpriced_month: 1, unknown_tokens_today: 0, accounting: 'ready' } } },
    extra: {
      usageOpenClient: (id, scope) => calls.push({ fn: 'client', id, scope }),
      usageOpenCollection: () => calls.push({ fn: 'collection' }),
    },
  });
  // Privacy mode hides client label and id from visible text and aria-label.
  const text = page.visible();
  assert.ok(text.includes('Budget blocked · 1 unpriced request this month'));
  assert.ok(text.includes('Inspect in Usage for ••••••'));
  assert.ok(!text.includes(whombat.label) && !text.includes(whombat.id));
  // Navigation passes client id in memory and keeps URL clean (#/usage only).
  page.run(`namedAction('named-usage', 'whombat-cybex', { dataset: { scope: 'month' } })`);
  assert.equal(page.location.hash, '#/usage');
  assert.ok(!page.location.hash.includes(whombat.id) && !page.location.hash.includes('Whombat'));
  assert.deepEqual(calls, [{ fn: 'client', id: 'whombat-cybex', scope: 'month' }]);

  page.run(`namedAction('named-collection', '')`);
  assert.equal(page.location.hash, '#/usage');
  assert.deepEqual(calls[1], { fn: 'collection' });
});

test('codex-usage opt-in uses the reviewed config editor, omits false and preserves all other fields', async () => {
  const rich = {
    ...laptop,
    'usd-per-month': 100,
    'requests-per-minute': 60,
    'model-map': { 'claude-*': 'claude-sonnet-5-5' },
    'trust-client-identity': true,
    'future-field': 'keep-me',
  };
  const noCap = { ...whombat };
  const page = clients({ 'named-clients': [noCap, rich] });

  // Disabled by default; a client without a monthly dollar limit cannot opt in.
  assert.equal(Object.hasOwn(page.values()['named-clients'][1], 'codex-usage'), false);
  await page.run(`namedAction('named-codex-usage', '${noCap.id}')`);
  assert.equal(page.dryRuns.length, 0);
  assert.equal(page.saves.length, 0);
  assert.equal(page.config.review, null);

  // Enabling via the switch opens the normal review sheet first (dry_run), without saving yet.
  await page.run(`namedAction('named-codex-usage', '${rich.id}')`);
  assert.equal(page.dryRuns.length, 1);
  assert.equal(page.saves.length, 0, 'nothing saved until review is confirmed');
  assert.ok(page.config.review, 'review sheet opened');
  const reviewHTML = page.run('configReviewHTML()');
  assert.ok(reviewHTML.includes('Save these changes to config.yaml?'));
  assert.ok(reviewHTML.includes('codex-usage'));

  // Cancelling the review leaves the config unchanged.
  page.run('closeReview()');
  assert.equal(page.config.review, null);
  assert.equal(page.saves.length, 0);
  assert.equal(Object.hasOwn(page.values()['named-clients'][1], 'codex-usage'), false);

  // Confirming the review writes 'codex-usage': true and preserves every other field and client.
  await page.run(`namedAction('named-codex-usage', '${rich.id}')`);
  await page.run('confirmReview()');
  assert.equal(page.saves.length, 1);
  assert.deepEqual(page.saves[0]['named-clients'][0], noCap);
  const enabled = page.saves[0]['named-clients'][1];
  assert.equal(enabled['codex-usage'], true);
  assert.equal(enabled['future-field'], 'keep-me');
  assert.equal(enabled['trust-client-identity'], true);
  assert.deepEqual(enabled['model-map'], { 'claude-*': 'claude-sonnet-5-5' });
  assert.equal(enabled['usd-per-month'], 100);
  assert.equal(enabled.key, rich.key);
  assert.ok(page.visible().includes('Monthly budget in Codex on'));

  // Turning it off also goes through review and omits 'codex-usage' (never writes false).
  await page.run(`namedAction('named-codex-usage', '${rich.id}')`);
  assert.ok(page.config.review);
  await page.run('confirmReview()');
  assert.equal(page.saves.length, 2);
  const disabled = page.saves[1]['named-clients'][1];
  assert.equal(Object.hasOwn(disabled, 'codex-usage'), false, 'disabled omits codex-usage instead of writing false');
  assert.equal(disabled['future-field'], 'keep-me');
  assert.equal(disabled['usd-per-month'], 100);
});

test('Limits form offers codex-usage only with a monthly dollar limit and reviews changes', async () => {
  const withCap = { ...laptop, 'usd-per-month': 100, 'future-field': 'keep-me' };
  const withoutCap = { ...whombat };
  const page = clients({ 'named-clients': [withoutCap, withCap] });

  // Without monthly cap, the toggle row stays hidden and disabled.
  page.named.limits = withoutCap.id;
  assert.match(page.html(), /id="limit-codex-usage-row" hidden/);
  assert.match(page.html(), /id="limit-codex-usage"[^>]*disabled/);

  // With monthly cap, the toggle row is visible and unchecked by default.
  page.named.limits = withCap.id;
  assert.doesNotMatch(page.html(), /id="limit-codex-usage-row" hidden/);
  assert.match(page.html(), /id="limit-codex-usage"[^>]*role="switch" aria-checked="false"/);

  const form = (overrides, codexChecked) => `(() => { const elements = {}; for (const [k] of LIMITS) elements[k] = { value: '' };
    for (const [k, v] of Object.entries(${JSON.stringify(overrides)})) elements[k].value = v;
    return { dataset: { id: 'laptop' }, elements, querySelector: (sel) => sel === '#limit-codex-usage' ? { getAttribute: () => ${JSON.stringify(String(codexChecked))} } : null, ownerDocument: { getElementById: () => null } }; })()`;

  // Keep the latest edits even if an earlier field fails after toggling the switch.
  page.named.limitsDraft = { id: 'laptop', fields: { 'usd-per-month': '100' }, codexUsage: true };
  await page.run(`saveLimits(${form({ 'model-map': 'invalid', 'usd-per-month': '125' }, true)})`);
  assert.match(page.html(), /value="125"/);
  assert.match(page.html(), /value="invalid"/);
  assert.match(page.html(), /id="limit-codex-usage"[^>]*aria-checked="true"/);

  // Enabling codex-usage in Limits opens the reviewed config editor and preserves unknown fields.
  await page.run(`saveLimits(${form({ 'usd-per-month': '100', 'requests-per-minute': '45' }, true)})`);
  assert.equal(page.dryRuns.length, 1);
  assert.equal(page.saves.length, 0);
  assert.ok(page.config.review);
  await page.run('confirmReview()');
  assert.equal(page.saves.length, 1);
  const saved = page.saves[0]['named-clients'][1];
  assert.equal(saved['codex-usage'], true);
  assert.equal(saved['usd-per-month'], 100);
  assert.equal(saved['requests-per-minute'], 45);
  assert.equal(saved['future-field'], 'keep-me');

  // Clearing Dollars a month removes codex-usage cleanly (never writes false) via review.
  page.named.limits = withCap.id;
  await page.run(`saveLimits(${form({ 'usd-per-month': '' }, true)})`);
  assert.equal(page.dryRuns.length, 2);
  assert.ok(page.config.review);
  await page.run('confirmReview()');
  assert.equal(page.saves.length, 2);
  const cleared = page.saves[1]['named-clients'][1];
  assert.equal(Object.hasOwn(cleared, 'usd-per-month'), false);
  assert.equal(Object.hasOwn(cleared, 'codex-usage'), false);
  assert.equal(cleared['future-field'], 'keep-me');
});

test('review sheet hides diff content in privacy mode when opting into codex-usage', async () => {
  const withCap = { ...whombat, 'usd-per-month': 100 };
  const page = clients({ 'named-clients': [withCap] }, { private: true });
  await page.run(`namedAction('named-codex-usage', '${withCap.id}')`);
  const html = page.run('configReviewHTML()');
  assert.ok(html.includes('Hidden while emails and keys are hidden.'));
  assert.ok(!html.includes(whombat.key) && !html.includes(whombat.label));
});
