process.env.TZ = 'Europe/Amsterdam';
const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// Home, run whole: what needs you, both limits of every subscription and where they are
// heading, in what order, and today's forecast.
const NOW = '2026-12-27T15:14:00Z'; // Sunday 16:14
const WED = '2026-12-29T23:50:00Z', FRI = '2027-01-01T01:40:00Z', FIVE = '2026-12-27T18:09:00Z';
const count = { requests: 0, failures: 0, cancelled: 0 };
const sub = (id, windows, extra = {}) => ({ id, label: `${id}@quietloop.dev`, provider: 'claude', kind: 'oauth', disabled: false, cooldowns: {}, cooldown_kinds: {}, counters: count, quota: { plan: 'pro', windows }, ...extra });
const week = (used, resets_at = WED, model) => ({ name: 'week', used, resets_at, ...(model ? { name: `week ${model}`, model } : {}) });
const five = (used, resets_at = FIVE) => ({ name: '5h', used, resets_at });
const overview = (extra = {}) => ({ totals: { requests: 5 }, series: [], active: 0, client_keys: [], named_clients: 0, models: 3, ...extra });
const limit = (name, resets_at, left, extra = {}) => ({ name, model: null, resets_at, used: 0, left_at_reset: left, low: Math.max(0, left - 8), high: Math.min(100, left + 8), out_at: null, ahead: [], readings: [], ...extra });

function home(accounts, state = {}, options = {}) {
  const d = dashboard({ now: NOW, ...options });
  d.set({ accounts, overview: overview(), faultList: [], live: 'live', served: true, forecast: { ready: false, reason: 'history', limits: {}, clients: {} }, forecastAt: Date.parse(NOW), route: 'overview', ...state });
  return d;
}
const order = (html) => [...html.matchAll(/data-act="open-acc" data-id="([^"]+)"/g)].map((m) => m[1]);

test('every subscription shows both limits, what is left and when each resets', () => {
  const d = home([sub('ops', [five(44), week(82, FRI)])]);
  const row = d.run('subRowHTML(S.accounts[0])');
  assert.match(text(row), /5-hour 56% left resets 19:09/);
  assert.match(text(row), /Weekly 18% left resets Fri 02:40/);
  assert.match(row, /aria-label="5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="56"/);
  assert.doesNotMatch(row, /Likely|Runs out/, 'nothing is guessed without a forecast');
  assert.match(row, /title="Weekly resets Friday, 1 January 2027/);
});

test('a forecast says what is likely left, or when a limit runs out', () => {
  const d = home([sub('ops', [five(44), week(82, FRI)])]);
  d.set({ forecast: { ready: true, clients: {}, limits: { ops: [limit('5h', FIVE, 31), limit('week', '2027-01-01T01:41:30Z', 0, { out_at: '2026-12-28T13:00:00Z' })] } } });
  const row = d.run('subRowHTML(S.accounts[0])');
  assert.match(text(row), /56% left resets 19:09 Likely 31% left by then/);
  assert.match(text(row), /18% left resets Fri 02:40 Runs out about Mon 14:00/);
  assert.match(row, /<span class="lbar "[^>]*aria-valuetext="56% left, likely 31% when it resets"[^>]*><i style="width:31.0%"><\/i><i class="go" style="width:25.0%">/);
  assert.match(row, /<span class="lbar warn"[^>]*><i style="width:0.0%"><\/i><i class="go" style="width:18.0%">/);
  assert.match(row, /Between 23% and 39% left is possible/);
});

test('a forecast about another window, a watched or a switched-off account is not used', () => {
  const other = limit('week', '2027-01-08T01:40:00Z', 5);
  for (const extra of [{}, { disabled: true }, { watch: { state: 'ok', read_at: NOW } }]) {
    const d = home([sub('a', [week(50, FRI)], extra)]);
    d.set({ forecast: { ready: true, clients: {}, limits: { a: [Object.keys(extra).length ? limit('week', FRI, 5) : other] } } });
    assert.equal(d.run('forecastOf(S.accounts[0], S.accounts[0].quota.windows[0])'), null);
  }
});

test('a used-up limit says when it is full again, also when a sliver still shows', () => {
  const d = home([sub('theo', [five(99), week(38)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } })]);
  const row = text(d.run('subRowHTML(S.accounts[0])'));
  assert.match(row, /Paused until 19:09/);
  assert.match(row, /5-hour Used up resets 19:09 Full again then/);
  assert.match(row, /Weekly 62% left/);
});

test('an account without a 5-hour limit says so; missing data says it was not reported', () => {
  const ultra = sub('u', [week(55)]); ultra.quota.no_five_hour_limit = true;
  const d = home([ultra, sub('new', [])]);
  assert.match(text(d.run('subRowHTML(S.accounts[0])')), /No 5-hour limit Weekly 45% left/);
  const fresh = text(d.run('subRowHTML(S.accounts[1])'));
  assert.equal((fresh.match(/Not reported yet/g) || []).length, 2);
  // A window that has reset waits for the next reading instead of showing the old one.
  assert.equal(d.run(`limitState(S.accounts[0], { name: 'week', used: 90, resets_at: '2026-12-27T10:00:00Z' })`), null);
});

test('limits for one model show when asked for, and by themselves when they run low', () => {
  const ultra = sub('u', [week(20), week(40, WED, 'fable')]);
  const d = home([ultra]);
  assert.doesNotMatch(d.run('homeSubsHTML()'), /Fable/);
  assert.match(d.run('homeSubsHTML()'), /Show limits for one model/);
  d.set({ homeModels: true });
  assert.match(text(d.run('homeSubsHTML()')), /Fable 60% left/);
  d.set({ homeModels: false, accounts: [sub('u', [week(20), week(80, WED, 'fable')])] });
  assert.match(text(d.run('homeSubsHTML()')), /Fable 20% left/, 'low: it shows by itself');
  d.set({ accounts: [sub('u', [week(20), week(80, WED, '<b>')])] });
  assert.doesNotMatch(d.run('homeSubsHTML()'), /<b><\/span>|<b>'/, 'names are escaped');
});

test('Antigravity’s model groups are the account’s limits and a model limit', () => {
  const g = (group, window, used, resets_at) => ({ id: `${group}${window}`, name: `${group} · ${window}`, scope: { kind: 'model_families', value: [`${group}-`] }, used_percent: used, resets_at });
  const d = home([]);
  const a = d.call('groupWindows', sub('g', [], { provider: 'antigravity', quota: { windows: [], limits: [g('Gemini Models', '5h', 38, FIVE), g('Gemini Models', 'weekly', 21, WED), g('Claude and GPT models', '5h', 64, FIVE), g('Claude and GPT models', 'weekly', 81, WED), { id: 'x', name: 'Agent credits', scope: { kind: 'feature', value: 'x' }, used_percent: 5 }] } }));
  assert.deepEqual(a.quota.windows.map((w) => [w.name, w.model || null, w.used]), [['5h', null, 38], ['week', null, 21], ['5h', 'Claude & GPT', 64], ['week', 'Claude & GPT', 81]]);
  assert.deepEqual(a.quota.limits.map((l) => l.id), ['x'], 'anything else stays a limit');
  d.set({ accounts: [a], homeModels: true });
  const row = text(d.run('subRowHTML(S.accounts[0])'));
  assert.match(row, /Gemini 5-hour 62% left.*Claude & GPT 36% left.*Gemini weekly 79% left.*Claude & GPT 19% left/);
});

test('the order: what runs out first, what resets first, or your own', () => {
  const list = [
    sub('calm', [week(10, WED)]), sub('paused', [five(100), week(20, FRI)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } }), sub('off', [week(0, WED)], { disabled: true }),
    sub('signedout', [week(99, WED)], { last_error: 'invalid_grant' }), sub('dry', [week(60, FRI)]), sub('low', [week(70, FRI)]),
  ];
  const d = home(list, { forecast: { ready: true, clients: {}, limits: { dry: [limit('week', FRI, 0, { out_at: '2026-12-30T10:00:00Z' })], calm: [limit('week', WED, 80)] } } });
  assert.deepEqual(order(d.run('homeSubsHTML()')), ['paused', 'dry', 'low', 'calm', 'signedout', 'off']);
  d.set({ homeSort: 'reset' });
  assert.deepEqual(order(d.run('homeSubsHTML()')), ['calm', 'signedout', 'paused', 'dry', 'low', 'off']);
  d.set({ homeSort: 'order' });
  assert.deepEqual(order(d.run('homeSubsHTML()')), ['calm', 'paused', 'signedout', 'dry', 'low', 'off'], 'switched-off accounts stay last');
});

test('only what waits for you is listed; pauses that end by themselves are not', () => {
  const accounts = [sub('ci', [week(9)], { provider: 'codex', last_error: 'invalid_grant' }), sub('b', [week(50)])];
  const fault = (kind, level, account_id, title) => ({ key: `${kind}:${account_id}`, kind, level, account_id, title, provider_name: 'Claude', label: `${account_id}@quietloop.dev` });
  const d = home(accounts);
  d.context.__f = [fault('signin', 'err', 'ci', 'Sign-in expired'), fault('quota', 'warn', 'b', 'Weekly limit used up'), fault('rate_limit', 'warn', 'b', 'Rate limited'), fault('pace', 'warn', 'b', 'Weekly limit runs out early at this pace'), fault('failures', 'err', 'b', '4 failed requests')];
  d.raw('S.faultList = faultItems(__f)');
  assert.deepEqual(d.run('needsList().map((x) => [x.title, x.act])'), [
    ['ci@quietloop.dev was signed out of ChatGPT', 'signin-again'], ['4 failed requests · Claude · b@quietloop.dev', 'show-failed'],
  ]);
  assert.equal(d.run('homeTitle()'), 'Running, but two things need you');
  assert.match(d.run('needsHTML()'), /data-act="fault-dismiss" data-id="signin:ci"/);
  d.raw('S.faultList = []; S.dismissedFaults = 1');
  assert.equal(d.run('homeTitle()'), 'Everything is running');
  assert.match(text(d.run('needsHTML()')), /^1 message hidden until solved\. Show again$/);
  d.set({ live: 'offline' });
  assert.equal(d.run('homeTitle()'), 'Fusebox isn’t answering');
});

test('before the server’s list arrives, the page works out the same from what it knows', () => {
  const d = home([sub('a', [five(100)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } }), sub('b', [], { last_error: 'boom' })], { faultList: null });
  assert.deepEqual(d.run('needsList().map((x) => x.title)'), ['Account error · Claude · b@quietloop.dev']);
  assert.doesNotMatch(d.run('needsHTML()'), /fault-dismiss/, 'only the server’s can be hidden');
});

test('a client whose budget is spent needs you, with its spending one click away', () => {
  const d = home([sub('a', [week(5)])], { forecast: { ready: true, limits: {}, clients: { ci: { blocked: true, so_far: 400e9, likely: 400e9 }, ok: { blocked: false } } } });
  d.raw(`S.config.values = { 'named-clients': [{ id: 'ci', label: 'CI runner', key: 'k', 'usd-per-month': 400 }, { id: 'ok', label: 'Fine', key: 'k2' }] }`);
  const html = d.run('needsHTML()');
  assert.match(text(html), /CI runner has used its budget for this month .* See spending Change budget/);
  assert.match(html, /data-act="client-spending" data-id="ci"/);
  d.raw('S.forecast.clients.ci.so_far = 1e9');
  assert.match(text(d.run('needsHTML()')), /CI runner is refused: its budget can’t be counted It used a model without a known price/);
  d.set({ private: true });
  assert.doesNotMatch(d.run('needsHTML()'), /CI runner/);
});

test('the head counts what can take work and names the first to run out', () => {
  const d = home([sub('ops', [week(82, FRI)]), sub('p', [five(100)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } }), sub('off', [], { disabled: true })],
    { forecast: { ready: true, clients: {}, limits: { ops: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z' })] }, day: { so_far: 15.63e9, likely: 22.7e9 } } });
  const head = text(d.run('homeHeadHTML()'));
  assert.match(head, /1 of 2 subscriptions can take work\. ops@quietloop\.dev will likely be the first to run out, about Mon 14:00\./);
  assert.match(head, /\$15\.63 today, likely \$23 by midnight/);
  d.set({ private: true });
  assert.doesNotMatch(d.run('homeHeadHTML()'), /ops@/, 'hidden emails stay hidden');
});

test('the first to run out counts the 5-hour limit too, as the list does', () => {
  const d = home([sub('week', [week(60, FRI)]), sub('hours', [five(70), week(10, FRI)])], { forecast: { ready: true, clients: {}, limits: {
    week: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z' })], hours: [limit('5h', FIVE, 0, { out_at: '2026-12-27T17:00:00Z' })] } } });
  assert.match(text(d.run('homeHeadHTML()')), /hours@quietloop\.dev will likely be the first to run out, about 18:00/);
  assert.deepEqual(order(d.run('homeSubsHTML()')), ['hours', 'week']);
});

test('today says how it compares with a usual day, or that it needs more history', () => {
  const hours = Array.from({ length: 24 }, (_, hour) => ({ hour, at_ms: Date.parse('2026-12-26T23:00:00Z') + hour * 3600e3, used: hour < 16 ? 1e9 : 0, usual: 7e8, ahead: hour > 15 ? 9e8 : 0 }));
  const d = home([sub('a', [week(5)])], { forecast: { ready: true, limits: {}, clients: {}, day: { date: '2026-12-27', kind: 'weekend', so_far: 16e9, likely: 23.2e9, low: 20e9, high: 27e9, usual: 16.8e9, hours } } });
  const html = d.run('homeTodayHTML()');
  assert.match(text(html), /\$16\.00 Likely about \$23 by midnight\. A usual weekend day is \$17, so today is busier\. Counted at API prices\./);
  assert.match(html, /class="tahead"/);
  assert.equal(d.run(`CHARTS.day.tip(${Date.parse('2026-12-27T08:00:00Z')})`), '09:00 · $9.00 · usually $6.30');
  assert.match(d.run(`CHARTS.day.tip(${Date.parse('2026-12-27T23:00:00Z')})`), /^00:00 · likely \$23 · usually \$17$/);
  d.set({ forecast: { ready: false, reason: 'history' } });
  assert.match(text(d.run('homeTodayHTML()')), /Forecasts start after three full days of use/);
  d.set({ forecast: { ready: false, reason: 'disabled' } });
  assert.equal(d.run('homeTodayHTML()'), '');
});

test('the first day leads with two steps, and makes way when a request arrives', () => {
  const d = home([], { served: false, overview: overview({ totals: { requests: 0 } }) });
  assert.match(text(d.run('homeHTML()')), /Two steps and you’re running/);
  assert.match(d.run('homeHTML()'), /class="btn primary" type="button" data-act="open-panel" data-panel="connect"/);
  d.set({ accounts: [sub('a', [])] });
  assert.match(text(d.run('homeHTML()')), /One more step and you’re running/);
  d.raw('S.overview.totals.requests = 1');
  const html = d.run('homeHTML()');
  assert.doesNotMatch(html, /first-steps/);
  assert.doesNotMatch(html, /btn primary/, 'no big button on Home');
  assert.match(html, /class="linkbtn" type="button" data-act="open-panel" data-panel="connect">Connect an account/);
});

test('API keys and accounts without limits have a list of their own', () => {
  const key = { id: 'k', label: 'AIza…Qk3w', provider: 'gemini', kind: 'api-key', disabled: false, cooldowns: {}, counters: { requests: 10, failures: 2 }, last_used: '2026-12-27T15:13:00Z' };
  const d = home([sub('a', [week(5)]), key]);
  assert.match(text(d.run('homeOtherHTML()')), /API keys No usage limits .*10 requests since Fusebox started · used 1m ago · 2 failed/);
  assert.doesNotMatch(d.run('homeSubsHTML()'), /AIza/);
});

test('the account’s panel: every limit, the way it is heading, and everything the account page had', () => {
  const a = sub('ops', [five(44), week(82, FRI)], { takes_billing: true, expires_at: '2026-12-28T00:00:00Z', models: ['claude-opus-5-6'], file: 'claude-ops.json',
    quota_attribution: { current: [{ key: 'week', name: 'week', used: 82, clients: [{ id: 'ci', label: 'CI runner', points: 61 }], outside: 21, before: 0, by_tokens: 0 }], previous: [] } });
  const ahead = [[Date.parse(NOW), 82], [Date.parse('2026-12-28T13:00:00Z'), 100]];
  const d = home([a], { drawer: 'ops', overview: overview({ auth_dir: '/home/x/.fusebox', session_affinity: true }), forecast: { ready: true, clients: {}, limits: { ops: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z', used: 82, ahead, readings: [[Date.parse('2026-12-26T12:00:00Z'), 40]] })] } } });
  const html = d.run('detailBodyHTML()');
  const words = text(html);
  for (const part of ['In use', 'What’s left', 'This week, and where it’s heading', 'runs out about Mon 14:00, before it resets Fri 02:40', 'Who used it this week', 'CI runner', 'Outside Fusebox', 'When a new conversation starts', 'Fix a problem', 'Test it', 'Last hour', 'Conversations on this account', 'Sign-in and details', 'Set billing date', 'claude-ops.json', 'See its requests', 'Remove account']) assert.ok(words.includes(part), part);
  assert.match(html, /class="tahead bad"/);
  assert.equal(d.run(`CHARTS['limit-ops'].tip(${Date.parse('2026-12-28T13:00:00Z')})`), 'Mon 14:00 · likely 0% left');
  d.set({ confirm: 'ops' });
  assert.match(d.run('detailBodyHTML()'), /data-act="delete" data-id="ops"/);
});

test('old and new addresses open the right page and panel', () => {
  const d = home([]);
  const at = (hash) => { d.context.location.hash = hash; const { route, sub: s, side } = d.run('(({ route, sub, side }) => ({ route, sub, side }))(parseHash())'); return [route, s, side && `${side.kind}:${side.id}`]; };
  assert.deepEqual(at(''), ['overview', null, null]);
  assert.deepEqual(at('#/home'), ['overview', null, null]);
  assert.deepEqual(at('#/overview'), ['overview', null, null]);
  assert.deepEqual(at('#/accounts'), ['overview', null, null]);
  assert.deepEqual(at('#/accounts/file%3Aa%40b.json'), ['overview', null, 'account:file:a@b.json']);
  assert.deepEqual(at('#/config/clients'), ['clients', null, null]);
  assert.deepEqual(at('#/clients/ci'), ['clients', null, 'client:ci']);
  assert.deepEqual(at('#/models/deepseek/v4'), ['models', null, 'model:deepseek/v4']);
  assert.deepEqual(at('#/usage'), ['usage', null, null]);
  assert.deepEqual(at('#/activity'), ['usage', null, null]);
  assert.deepEqual(at('#/requests?acc=x'), ['requests', null, null]);
  assert.deepEqual(at('#/config/routing'), ['config', 'routing', null]);
  assert.deepEqual(at('#/settings/routing'), ['config', 'routing', null]);
  assert.deepEqual(at('#/accounts/%E0%A4%A'), ['overview', null, null], 'a broken address opens Home');
});

test('search finds pages by their old names, whatever the punctuation, and names first', () => {
  const d = home([sub('ops', [week(5)])]);
  d.set({ models: [{ id: 'claude-opus-5-6' }, { id: 'gpt-6.3-astra' }], routes: { groups: { 'best-coder': { models: [] } } } });
  const find = (q) => d.run(`paletteItems(${JSON.stringify(q)}).map((x) => x.label)`);
  assert.ok(find('requests').includes('Activity: requests'));
  assert.ok(find('cost').some((x) => x.startsWith('Activity')));
  assert.ok(find('faults').includes('Home'));
  assert.ok(find('best coder').includes('best-coder'));
  assert.ok(find('opus 5').includes('claude-opus-5-6'));
  assert.equal(find('ops')[0], 'ops@quietloop.dev');
  assert.ok(find('设置').includes('Settings'));
  assert.deepEqual(find('zzzz'), []);
  d.set({ private: true });
  assert.doesNotMatch(d.run('JSON.stringify(paletteItems("ops"))'), /ops@quietloop/);
});

test('Antigravity families with quotas of their own keep their models, and disabled buckets stay limits', () => {
  const d = home([]);
  const l = (group, window, used, value, extra = {}) => ({ id: `antigravity:g:${group}${window}`, name: `${group} · ${window}`, scope: { kind: 'model_families', value }, used_percent: used, resets_at: FIVE, ...extra });
  const g = d.call('groupWindows', { id: 'g', provider: 'antigravity', kind: 'oauth', cooldowns: {}, cooldown_kinds: {}, quota: { windows: [], limits: [
    l('Gemini Carbon', 'weekly', 100, ['gemini-*carbon*']), l('Gemini Models', 'weekly', 40, ['gemini-', '!gemini-*carbon*']), l('Claude and GPT models', '5h', 0, ['claude-', 'gpt-'], { enabled: false }),
  ] } });
  assert.deepEqual(g.quota.windows.map((w) => [w.name, w.model || null, w.group]), [['week', null, 'Gemini'], ['week', 'Gemini Carbon', 'Gemini Carbon']]);
  assert.deepEqual(g.quota.limits.map((x) => x.name), ['Claude and GPT models · 5h']);
  const covers = (i, model) => d.call('covers', g.quota.windows[i], model);
  assert.equal(covers(0, 'gemini-4-neon-high'), true);
  assert.equal(covers(0, 'gemini-4-carbon-high'), false, 'Carbon has its own quota');
  assert.equal(covers(1, 'gemini-4-carbon-high'), true);
  assert.equal(covers(1, 'claude-opus-5-5-high'), false);
});

test('Meta sign-ins are subscriptions with limits; a lapsed one says so; its API keys are not', () => {
  const d = home([]);
  const meta = (quota, kind = 'oauth') => sub('m', [], { provider: 'meta', kind, quota });
  assert.equal(d.call('metered', meta({ windows: [] })), true, 'before the first reading, like Claude and ChatGPT');
  assert.equal(d.call('metered', meta({ windows: [] }, 'api-key')), false);
  d.set({ accounts: [meta({ plan_name: 'Max Usage', subscription_inactive: true, windows: [five(3), week(1)] })] });
  assert.match(text(d.run('subRowHTML(S.accounts[0])')), /Meta Max Usage · subscription inactive .*97% left.*99% left/);
});

test('no two scripts of the dashboard declare the same name', () => {
  // They share one global scope: a second `const` stops its whole file from running.
  const fs = require('node:fs'), path = require('node:path');
  const seen = {};
  for (const file of fs.readdirSync(path.join(__dirname, '../ui')).filter((f) => f.endsWith('.js') && !/^(sw|i18n)/.test(f))) {
    for (const [, name] of fs.readFileSync(path.join(__dirname, '../ui', file), 'utf8').matchAll(/^(?:async )?(?:function|const|let|class) ([\w$]+)/gm)) {
      assert.equal(seen[name], undefined, `${name} is in ${seen[name]} and ${file}`);
      seen[name] = file;
    }
  }
});
