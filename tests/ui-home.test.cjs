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
const limit = (name, resets_at, left, extra = {}) => ({ name, model: null, resets_at, used: null, left_at_reset: left, low: Math.max(0, left - 8), high: Math.min(100, left + 8), out_at: null, ahead: [], readings: [], ...extra });

function home(accounts, state = {}, options = {}) {
  const d = dashboard({ now: NOW, ...options });
  // A forecast is about the use it was made from: the tests' take it from the account.
  const set = d.set;
  let current = accounts;
  d.set = (values) => {
    current = values.accounts || current;
    for (const [id, list] of Object.entries(values.forecast?.limits || {})) for (const l of list) l.used ??= current.find((a) => a.id === id)?.quota?.windows.find((w) => w.name === l.name)?.used ?? 0;
    set({ forecastTried: Date.parse(NOW), ...values });
  };
  d.set({ accounts, overview: overview(), faultList: [], live: 'live', served: true, forecast: { ready: false, reason: 'history', limits: {}, clients: {} }, forecastAt: Date.parse(NOW), route: 'overview', ...state });
  return d;
}
const order = (html) => [...html.matchAll(/data-act="open-acc" data-id="([^"]+)"/g)].map((m) => m[1]);

test('every subscription shows both limits, what is left and when each resets', () => {
  const d = home([sub('ops', [five(44), week(82, FRI)])]);
  const row = d.run('subRowHTML(S.accounts[0])');
  assert.match(text(row), /5-hour 56% left resets 19:09/);
  assert.match(text(row), /Weekly 18% left resets Fri/, 'further away only the day');
  assert.match(row, /aria-label="5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="56"/);
  assert.doesNotMatch(row, /ikely|uns out/, 'nothing is guessed without a forecast');
  assert.match(row, /title="Weekly resets Friday, 1 January 2027/);
});

test('a forecast says what is likely left, or when a limit runs out', () => {
  const d = home([sub('ops', [five(44), week(82, FRI)])]);
  d.set({ forecast: { ready: true, clients: {}, limits: { ops: [limit('5h', FIVE, 31), limit('week', '2027-01-01T01:41:30Z', 0, { out_at: '2026-12-28T13:00:00Z' })] } } });
  const row = d.run('subRowHTML(S.accounts[0])');
  assert.match(text(row), /56% left resets 19:09/);
  assert.match(text(row), /18% left runs out Mon/, 'in the place of the reset, with the exact time on hover');
  assert.match(row, /title="Weekly resets Friday[^"]*It likely runs out about Mon 14:00\."/);
  const panel = d.call('limitHTML', d.run('S.accounts[0]'), week(82, FRI));
  assert.match(text(panel), /18% left resets Fri 02:40 Runs out about Mon 14:00/, 'its panel says it in full');
  assert.match(row, /<span class="lbar "[^>]*aria-valuetext="56% left"[^>]*>(<i class="on"><\/i>){11}(<i><\/i>){9}<\/span>/, 'twenty blocks: in the list all that is left is bright');
  const short = d.call('limitHTML', d.run('S.accounts[0]'), five(44));
  assert.match(short, /<span class="lbar "[^>]*aria-valuetext="56% left, likely 31% when it resets"[^>]*>(<i class="on"><\/i>){6}(<i class="go"><\/i>){5}(<i><\/i>){9}<\/span>/, 'in its panel 31% stays, up to 56% likely goes');
  assert.match(row, /<span class="lbar "[^>]*>(<i class="on"><\/i>){4}(<i><\/i>){16}<\/span>/, 'one that runs out stays solid and neutral at 15% or more');
  assert.match(short, /Between 23% and 39% left is possible/);
  assert.doesNotMatch(row, /class="go"|likely 31%|is possible/, 'the list leaves that to the panel');
  assert.doesNotMatch(d.run('homeSubsHTML()'), /likely left at the reset/);
  d.set({ drawer: 'ops' });
  assert.match(text(d.run('detailBodyHTML()')), /likely left at the reset ?likely used before then/, 'which says what faded means');
});

test('a limit bar turns orange only when under 15% is left', () => {
  const d = home([sub('at15', [week(85, FRI)]), sub('under15', [week(86, FRI)]), sub('plenty', [week(21, FRI)])]);
  d.set({
    forecast: {
      ready: true,
      clients: {},
      limits: {
        at15: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z' })],
        under15: [limit('week', FRI, 10)],
        plenty: [limit('week', FRI, 0, { out_at: '2026-12-31T12:00:00Z' })],
      },
    },
  });
  assert.match(d.run('subRowHTML(S.accounts[0])'), /<span class="lbar "[^>]*aria-valuenow="15"/, '15% left is not orange even when running out');
  assert.match(d.run('subRowHTML(S.accounts[1])'), /<span class="lbar warn"[^>]*aria-valuenow="14"/, '14% left is orange even when forecast lasts');
  assert.match(d.run('subRowHTML(S.accounts[2])'), /<span class="lbar "[^>]*aria-valuenow="79"/, '79% left is not orange even when running out');
  // Without a forecast, the same under-15% rule holds.
  const plain = home([sub('at15', [week(85, FRI)]), sub('under15', [week(86, FRI)])]);
  assert.match(plain.run('subRowHTML(S.accounts[0])'), /<span class="lbar "[^>]*aria-valuenow="15"/);
  assert.match(plain.run('subRowHTML(S.accounts[1])'), /<span class="lbar warn"[^>]*aria-valuenow="14"/);
});

test('a bar of twenty blocks shows at least one for anything above nothing', () => {
  const d = home([]);
  const count = (lit, fading) => { const html = d.call('blocksHTML', lit, fading); return ['on', 'go'].map((c) => html.split(`class="${c}"`).length - 1).concat(html.split('<i').length - 1); };
  assert.deepEqual(count(0), [0, 0, 20]);
  assert.deepEqual(count(0.4), [1, 0, 20]);
  assert.deepEqual(count(100), [20, 0, 20]);
  assert.deepEqual(count(130), [20, 0, 20]);
  assert.deepEqual(count(50, 49), [1, 9, 20], 'a little that stays is still seen');
  assert.deepEqual(count(50, 50), [0, 10, 20]);
});

test('on a phone what needs you is one line until it is opened, and the order is under the list', () => {
  const fault = (key, title) => ({ key, kind: 'auth', id: 'a', title, detail: 'Sign in again.' });
  const accounts = [sub('a', [week(5)]), sub('b', [week(5)])];
  const phone = home(accounts, { faultList: [fault('one', 'Signed out')] }, { phone: true });
  assert.match(text(phone.run('needsHTML()')), /^Signed out · /);
  assert.doesNotMatch(phone.run('needsHTML()'), /class="need"/);
  phone.set({ faultList: [fault('one', 'Signed out'), fault('two', 'No credit')] });
  assert.equal(text(phone.run('needsHTML()')), '2 things need you');
  phone.raw('S.needsOpen = true');
  assert.equal(phone.run('needsHTML()').split('class="need"').length, 3);
  assert.match(phone.run('needsHTML()'), /aria-expanded="true"/);
  const at = (d) => { const html = d.run('homeSubsHTML()'); return html.indexOf('aria-label="Order"') > html.indexOf('aria-label="Subscriptions"'); };
  assert.equal(at(phone), true);
  const wide = home(accounts, { faultList: [fault('one', 'Signed out')] });
  assert.equal(at(wide), false);
  assert.match(wide.run('needsHTML()'), /class="need"/);
});

test('going to another page while the dashboard loads leaves the panel of the first address closed', async () => {
  const d = home([sub('maya', [week(5)])]);
  d.raw("render = () => {}; connectLive = () => {}; loadPush = () => {}; loadForecast = () => {}; loadHomeClients = () => {}; opened = []; openSide = (kind, id) => opened.push(id); loadAll = () => new Promise((done) => { loaded = done; }); openedAt = null");
  d.context.location.hash = '#/accounts/maya';
  const first = d.raw('boot()');
  d.context.location.hash = '#/models';
  d.raw('openedAt = null; loaded()'); // as the hashchange listener does
  await first;
  assert.deepEqual(d.run('opened'), []);
  d.context.location.hash = '#/accounts/maya';
  const again = d.raw('boot()');
  d.raw('loaded()');
  await again;
  assert.deepEqual(d.run('opened'), ['maya']);
});

test('a time within half a day is a time, a later one a day', () => {
  const d = home([]);
  assert.equal(d.call('shortTime', '2026-12-27T22:30:00Z'), '23:30');
  assert.equal(d.call('shortTime', '2026-12-28T02:00:00Z'), '03:00', 'tonight, after midnight');
  assert.equal(d.call('shortTime', '2026-12-28T13:00:00Z'), 'Mon');
  assert.match(d.call('shortTime', '2027-01-03T13:00:00Z'), /3 Jan/, 'a day of next week isn’t mistaken for this one');
});

test('a plan without a 5-hour limit takes no line for it on a phone', () => {
  const ultra = sub('u', [week(55)]); ultra.quota.no_five_hour_limit = true;
  assert.match(home([ultra]).run('subRowHTML(S.accounts[0])'), /class="c-five bare"/);
  assert.match(home([sub('o', [five(5), week(55)])]).run('subRowHTML(S.accounts[0])'), /class="c-five"/);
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
  assert.match(row, /5-hour Used up back 19:09/);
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
  assert.match(text(d.run('homeSubsHTML()')), /Fable weekly 60% left/);
  d.set({ homeModels: false, accounts: [sub('u', [week(20), week(80, WED, 'fable')])] });
  assert.match(text(d.run('homeSubsHTML()')), /Fable weekly 20% left/, 'low: it shows by itself');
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
  assert.match(row, /Gemini 5-hour 62% left.*Claude & GPT 5-hour 36% left.*Gemini weekly 79% left.*Claude & GPT weekly 19% left/);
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
  assert.equal(d.run('homeTitle()'), '1 of 2 subscriptions can take work');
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
  const d = home([sub('a', [week(5)])]); // no forecast needed
  d.raw(`S.config.values = { 'named-clients': [{ id: 'ci', label: 'CI runner', key: 'k', 'usd-per-month': 400 }, { id: 'ok', label: 'Fine', key: 'k2' }] }`);
  const totals = (ci) => { d.context.__u = { clients: { ci, ok: { usd_month: 1, accounting: 'ready' } } }; d.raw('S.config.clientUsage = __u'); };
  totals({ usd_month: 400, accounting: 'ready' });
  const html = d.run('needsHTML()');
  assert.match(text(html), /CI runner has used its budget for this month .* See spending Change budget/);
  assert.match(html, /data-act="client-spending" data-id="ci" data-scope="month"/);
  totals({ usd_month: 399, unpriced_month: 2, accounting: 'ready' });
  assert.match(text(d.run('needsHTML()')), /CI runner is refused: its budget can’t be counted 2 requests this month have no known price/, 'the reason Clients gives');
  // It can be hidden here, and shown again.
  const key = d.run('needsList()[0].key');
  d.raw(`hideNeed(${JSON.stringify(key)})`);
  assert.equal(d.run('needsList().length'), 0);
  assert.match(text(d.run('needsHTML()')), /^1 message hidden until solved/);
  d.raw('showNeeds()');
  assert.equal(d.run('needsList().length'), 1);
  d.set({ private: true });
  assert.doesNotMatch(d.run('needsHTML()'), /CI runner/);
});

test('the head counts what can take work and names the first to run out', () => {
  const d = home([sub('ops', [week(82, FRI)]), sub('p', [five(100)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } }), sub('off', [], { disabled: true })],
    { forecast: { ready: true, clients: {}, limits: { ops: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z' })] }, day: { date: '2026-12-27', so_far: 15.63e9, likely: 22.7e9 } } });
  const head = text(d.run('homeHeadHTML()'));
  assert.match(head, /^1 of 2 subscriptions can take work ops@quietloop\.dev will likely be the first to run out, about Mon 14:00\./);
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

test('the first day leads with two steps; with accounts Home shows, with the step that is left', () => {
  const d = home([], { served: false, faultList: null, overview: overview({ totals: { requests: 0 } }), forecast: null });
  assert.match(text(d.run('homeHTML()')), /Two steps and you’re running/);
  assert.match(d.run('homeHTML()'), /class="btn primary" type="button" data-act="open-panel" data-panel="connect"/);
  d.set({ accounts: [sub('a', [], { last_error: 'invalid_grant' })] });
  const first = d.run('homeHTML()');
  assert.match(text(first), /a@quietloop\.dev was signed out of Claude/, 'accounts and what they need are never hidden');
  assert.match(text(first), /Point a tool at Fusebox/);
  assert.doesNotMatch(first, /btn primary/, 'no big button once there is an account');
  assert.match(first, /class="linkbtn" type="button" data-act="open-panel" data-panel="connect">Connect an account/);
  d.raw('S.overview.totals.requests = 1');
  assert.doesNotMatch(d.run('homeHTML()'), /first-steps/);
});

test('a new browser on a Fusebox that was used before doesn’t start over', () => {
  for (const state of [{ forecast: { ready: false, reason: 'history', history_days: 2, limits: {}, clients: {} } }, { accounts: [sub('a', [], { last_used: '2026-12-20T10:00:00Z' })] }]) {
    const d = home([sub('a', [])], { served: false, overview: overview({ totals: { requests: 0 } }), forecast: null, ...state });
    assert.doesNotMatch(d.run('homeHTML()'), /first-steps/);
  }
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
  assert.match(text(d.run('subRowHTML(S.accounts[0])')), /Meta Max Usage subscription inactive .*97% left.*99% left/);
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

test('hiding names reaches the open panel, what is being typed there, and the address', () => {
  const d = home([sub('maya', [week(5)])]);
  d.context.location.hash = '#/accounts/maya%40quietloop.dev';
  d.raw(`S.accounts[0].id = 'maya@quietloop.dev'; openSide('account', 'maya@quietloop.dev', { route: true }); S.billing = { id: 'maya@quietloop.dev', date: '' }`);
  d.raw(`S.config.named.shown = { x: true }; togglePrivacy()`);
  assert.equal(d.context.location.hash, '#/home', 'the address no longer names the account');
  assert.deepEqual(d.run('S.config.named.shown'), {}, 'a key that was shown is hidden again');
  assert.doesNotMatch(d.run('sideHeadHTML()'), /quietloop/);
  assert.equal(d.run('SIDES.account.keep(S.side.id)'), true, 'the form is still being filled in');
  d.context.location.hash = '#/home';
  d.raw(`closeSide(); openSide('account', 'maya@quietloop.dev')`);
  assert.equal(d.context.location.hash, '#/home', 'opening one leaves the address alone');
  d.set({ overview: overview({ auth_dir: '/srv/secret/auths' }) });
  // Ids stay in the markup, where nobody reads them; text, tooltips and labels don't have them.
  const html = d.run('detailBodyHTML()');
  assert.doesNotMatch(text(html), /secret|quietloop/);
  assert.doesNotMatch([...html.matchAll(/(?:title|aria-label|placeholder)="([^"]*)"/g)].map((m) => m[1]).join(' '), /secret|quietloop/);
});

test('losing the connection shows on Home at once', () => {
  const d = home([sub('a', [week(5)])]);
  const head = d.element('home-head');
  d.raw(`setLive('offline')`);
  assert.match(text(head.innerHTML), /isn’t answering.*Not connected/);
  d.raw(`setLive('live')`);
  assert.match(text(head.innerHTML), /Everything is running.*Connected/);
});

test('an old forecast goes away: at midnight, and when use moved on', () => {
  const d = home([sub('a', [week(40, FRI)])], { forecast: { ready: true, clients: {}, limits: { a: [limit('week', FRI, 20)] }, day: { date: '2026-12-27', so_far: 1e9, likely: 2e9 } } });
  assert.equal(d.run('forecastOf(S.accounts[0], S.accounts[0].quota.windows[0]).left_at_reset'), 20);
  assert.equal(d.run('forecastOf(S.accounts[0], { ...S.accounts[0].quota.windows[0], used: 60 })'), null, 'much more was used since');
  d.at('2026-12-28T00:05:00+01:00');
  assert.equal(d.run('dayForecast()'), null, 'yesterday’s');
});

test('the chart says when there was no reading, never more than was left', () => {
  const ahead = [[Date.parse(NOW), 82], [Date.parse('2026-12-28T13:00:00Z'), 100]];
  const d = home([sub('ops', [week(82, FRI)])], { drawer: 'ops', forecast: { ready: true, clients: {}, limits: { ops: [limit('week', FRI, 0, { out_at: '2026-12-28T13:00:00Z', ahead, readings: [[Date.parse('2026-12-27T10:00:00Z'), 80]] })] } } });
  d.run('windowChartHTML(S.accounts[0], S.accounts[0].quota.windows[0])');
  assert.equal(d.run(`CHARTS['limit-ops'].tip(${Date.parse('2026-12-26T10:00:00Z')})`), 'Sat 11:00 · no reading');
  assert.equal(d.run(`CHARTS['limit-ops'].tip(${Date.parse('2026-12-27T10:00:00Z')})`), 'Sun 11:00 · 20% left');
  // Used up since the forecast was made: nothing is drawn as if it came back.
  assert.equal(d.run(`windowChartHTML(S.accounts[0], { ...S.accounts[0].quota.windows[0], used: 100 })`), '');
});

test('the plain weekly limit stands for the account; other limits are named', () => {
  const a = sub('u', [week(35), { name: 'week oauth apps', used: 90, resets_at: WED }]);
  const d = home([a]);
  const row = text(d.run('subRowHTML(S.accounts[0])'));
  assert.match(row, /Weekly 65% left/);
  assert.match(row, /Weekly, oauth apps 10% left/, 'low, so it shows by its own name');
  // One model running out leaves the account working: the headline doesn't say it runs out.
  const fable = home([sub('u', [week(35), week(80, WED, 'fable')])], { forecast: { ready: true, clients: {}, limits: { u: [{ ...limit('week fable', WED, 0, { out_at: '2026-12-28T10:00:00Z' }), model: 'fable' }] } } });
  assert.doesNotMatch(fable.run('homeHeadHTML()'), /first to run out/);
});

test('half-hour clock changes still add up to the whole day', () => {
  const start = Date.parse('2026-12-26T23:00:00Z');
  const hours = Array.from({ length: 24 }, (_, i) => ({ hour: i, at_ms: start + i * 3600e3 - (i > 2 ? 1800e3 : 0), used: 1e9, usual: 1e9, ahead: 0 }));
  const d = home([sub('a', [week(5)])]);
  d.at('2026-12-27T22:59:00Z');
  d.call('dayChartHTML', { date: '2026-12-27', so_far: 24e9, likely: 24e9, low: 24e9, high: 24e9, usual: 24e9, hours });
  assert.equal(d.run('CHARTS.day.usual.at(-1)[1]'), 24);
  assert.equal(d.run('CHARTS.day.to'), Date.parse('2026-12-27T23:00:00Z'));
});

test('failed reads keep a forecast for ten minutes, not for good', async () => {
  const d = home([sub('a', [week(5)])], { forecast: { ready: true, limits: {}, clients: {} } }, { api: { '/api/usage/forecast': () => { throw new Error('away'); } } });
  d.at(Date.parse(NOW) + 5 * 60e3); await d.raw('loadForecast(true)');
  assert.equal(d.run('S.forecast.ready'), true);
  d.at(Date.parse(NOW) + 11 * 60e3); await d.raw('loadForecast(true)');
  assert.equal(d.run('S.forecast.ready'), false);
});

test('everything paused is not “everything is running”', () => {
  const d = home([sub('a', [five(100)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } }), sub('b', [week(100)], { cooldowns: { '*': FRI }, cooldown_kinds: { '*': 'quota' } })]);
  assert.match(text(d.run('homeHeadHTML()')), /^Nothing can take work right now 0 of 2 subscriptions can take work\. The first is back about 19:09\./);
  // An API key that works still takes requests.
  d.set({ accounts: [...d.run('S.accounts'), { id: 'k', label: 'key', provider: 'gemini', kind: 'api-key', disabled: false, cooldowns: {}, counters: count }] });
  assert.equal(d.run('homeTitle()'), '0 of 2 subscriptions can take work');
});

test('an address from before names were hidden is cleaned when it is opened again', () => {
  const d = home([sub('maya', [week(5)])], { private: true });
  d.context.location.hash = '#/accounts/maya';
  d.raw('onRoute()');
  assert.equal(d.context.location.hash, '#/home');
  assert.equal(d.run('S.side.id'), 'maya', 'its panel opens all the same');
  d.context.location.hash = '#/requests?acc=maya';
  d.raw('onRoute()');
  assert.equal(d.context.location.hash, '#/requests');
  assert.equal(d.run('S.reqAcc'), 'maya');
});

test('hiding names clears what was typed to find something, and veils pasted secrets', () => {
  const d = home([sub('maya', [week(5)])]);
  d.raw(`S.palette = { q: 'maya@quietloop.dev', i: 2 }; togglePrivacy()`);
  assert.equal(d.run('S.palette.q'), '');
  assert.equal(d.context.document.documentElement.dataset.private, '');
  assert.match(d.run('vertexPanelHTML()'), /<textarea class="veil"/);
  d.raw('togglePrivacy()');
  assert.equal(d.context.document.documentElement.dataset.private, undefined);
});

test('an old forecast goes even while a new read hangs', () => {
  const d = home([sub('a', [week(5)])], { forecast: { ready: true, limits: {}, clients: {} } });
  d.raw('S.forecastTried = 0; loadForecast()'); // never answers
  d.at(Date.parse(NOW) + 11 * 60e3);
  d.raw('expireForecast()');
  assert.equal(d.run('S.forecast.ready'), false);
});

test('a pause of the whole account counts before a longer one of a single model', () => {
  const d = dashboard({ now: '2026-12-27T15:14:00Z' });
  const st = d.call('acctState', { id: 'a', provider: 'claude', kind: 'oauth', cooldowns: { 'claude-opus-5-6': '2026-12-27T17:14:00Z', '*': '2026-12-27T16:14:00Z' } });
  assert.equal(st.model, '*');
  assert.equal(st.until, '2026-12-27T16:14:00Z');
});

test('the first subscription back is a subscription, not an API key', () => {
  const d = dashboard({ now: '2026-12-27T15:14:00Z' });
  const sub = { id: 'a', provider: 'claude', kind: 'oauth', cooldowns: { '*': '2026-12-27T17:05:00Z' } };
  d.set({ accounts: [sub, { id: 'k', provider: 'gemini', kind: 'api-key', cooldowns: { '*': '2026-12-27T15:17:00Z' } }] });
  assert.equal(d.run('nextBack(S.accounts.filter((a) => a.kind === "oauth"))'), '2026-12-27T17:05:00Z');
});

test('the last client’s removal is read once, so what it needed goes away', async () => {
  let reads = 0;
  const gone = { values: { 'named-clients': [] }, defaults: {}, revision: 'r2', path: '' };
  const d = dashboard({ now: '2026-12-27T15:14:00Z', api: { '/api/config/settings': () => { reads++; return gone; }, '/api/clients/usage': { clients: {}, last_used: {} } } });
  d.set({ route: 'overview', overview: { named_clients: 0, series: [], totals: {} }, accounts: [], faultList: [] });
  d.raw("acceptConfig({ values: { 'named-clients': [{ id: 'ci', label: 'CI', key: 'k', 'usd-per-month': 5 }] }, defaults: {}, revision: 'r1', path: '' }); S.config.clientUsage = { clients: { ci: { usd_month: 9, accounting: 'ready' } } }; S.config.clientUsageAt = Date.now()");
  assert.equal(d.run('clientNeeds().length'), 1);
  await d.raw('loadHomeClients(); homeClients');
  assert.equal(d.run('clientNeeds().length'), 0);
  d.raw('loadHomeClients()');
  assert.equal(reads, 1, 'and not again after that');
});

test('while names are hidden an old link’s address goes, also when its panel is already open or nothing answers', async () => {
  const d = dashboard({ now: '2026-12-27T15:14:00Z' });
  d.set({ private: true, route: 'overview', sub: null, overview: { series: [] }, side: { kind: 'account', id: 'claude-maya@quietloop.dev.json' } });
  d.raw("routedQuery = ''");
  d.context.location.hash = '#/accounts/claude-maya%40quietloop.dev.json';
  d.raw('onRoute()');
  assert.equal(d.context.location.hash, '#/home');
  d.context.location.hash = '#/accounts/claude-maya%40quietloop.dev.json';
  d.raw("render = () => {}; loadAll = async () => { throw new Error('no answer'); }; openedAt = null; boot()");
  assert.equal(d.context.location.hash, '#/home');
  assert.equal(d.run('openedAt.side.id'), 'claude-maya@quietloop.dev.json', 'and it still opens once there is an answer');
});

test('what is pasted while names are hidden shows as dots', () => {
  const d = dashboard({ now: '2026-12-27T15:14:00Z' });
  d.set({ private: true, models: [{ id: 'claude-opus-5-6', provider: 'claude' }] });
  d.raw("newPlay('claude-opus-5-6')");
  const cls = (id) => new RegExp(`id="${id}"[^>]*class="([^"]*)"`).exec(d.run('playHTML()'))[1];
  assert.equal(cls('play-headers'), 'mono veil');
  assert.equal(cls('play-request'), 'mono', 'the example may be read');
  d.raw("S.play.request = '{}'");
  assert.equal(cls('play-request'), 'mono veil');
  d.raw("S.keyProvider = 'compat'");
  assert.equal((d.run('keyPanelHTML()').match(/class="veil"/g) || []).length, 2, 'its name and address');
});

test('an error that isn’t about its sign-in or a hold doesn’t count an account out', () => {
  const works = (extra) => home([sub('a', [week(5)], extra)]).run('running(S.accounts[0])');
  assert.equal(works({ last_error: '500: upstream overloaded' }), true, 'Fusebox still sends it requests');
  assert.equal(works({ last_error: 'invalid_grant' }), false);
  assert.equal(works({ account_on_hold: { since: NOW } }), false);
  assert.equal(works({ last_error: '500: x', cooldowns: { '*': FIVE } }), false);
  assert.equal(works({ watch: { state: 'ok', read_at: NOW, numbers_read_at: NOW } }), false, 'a watched one never gets any');
});

test('“everything is running” is only said when every subscription can work', () => {
  const pausedSub = (id) => sub(id, [five(100)], { cooldowns: { '*': FIVE }, cooldown_kinds: { '*': 'quota' } });
  const d = home([sub('a', [week(5)]), pausedSub('b'), pausedSub('c')]);
  assert.equal(d.run('homeTitle()'), '1 of 3 subscriptions can take work');
  assert.doesNotMatch(d.run('homeHeadHTML()'), /class="lead wide"/, 'and what follows shows on a phone too');
  const all = home([sub('a', [week(5)]), sub('b', [week(5)])]);
  assert.equal(all.run('homeTitle()'), 'Everything is running');
  assert.match(all.run('homeHeadHTML()'), /class="lead wide"/);
});

test('the clock of the page ticks before there are accounts', () => {
  const d = dashboard({ now: NOW });
  d.raw('S.accounts = null; syncLocalTime = () => {}; tickTimers()');
});

test('a time a week away has its date', () => {
  const d = home([]);
  assert.equal(d.call('dayTime', '2027-01-03T15:14:00Z'), 'Sun 3 Jan 16:14');
  assert.equal(d.call('dayTime', '2026-12-29T15:14:00Z'), 'Tue 16:14');
});
