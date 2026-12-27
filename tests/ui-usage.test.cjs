const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const { execFileSync } = require('node:child_process');
const helpers = require('../ui/usage.js');
const source = fs.readFileSync(path.join(__dirname, '../ui/usage.js'), 'utf8');

function dashboard(extra = {}) {
  const context = {
    Intl, Date, URLSearchParams, AbortController, setTimeout() {},
    S: { private: false, key: 'management-test-secret', route: 'none', accounts: [] },
    metered: () => false, quotaControlsHTML: () => '', statusHTML: () => '', planName: () => '', authName: () => 'OAuth',
    acctLogo: () => '', metersHTML: () => '', provName: (a) => ({ claude: 'Claude', codex: 'Codex' })[a.provider] || a.provider,
    logo: () => '', accountById: () => null, acctLabel: (a) => a.label,
    ...extra,
  };
  vm.createContext(context);
  vm.runInContext(source, context);
  return {
    run(code) { return vm.runInContext(code, context); }, context,
    seed(data) { context.seed = data; vm.runInContext('Object.assign(Usage, seed)', context); },
  };
}

function pendingApi(ignoreAbort = false) {
  const calls = [];
  return { calls, api: (endpoint, { signal }) => new Promise((resolve, reject) => {
    calls.push({ endpoint, signal, resolve, reject });
    if (!ignoreAbort) signal.addEventListener('abort', () => reject(Object.assign(new Error('Read cancelled'), { name: 'AbortError' })), { once: true });
  }) };
}

test('presets use local calendar dates and inclusive today across a year boundary', () => {
  const r = helpers.range(7, new Date(2027, 0, 2, 12));
  assert.deepEqual(r, { start: '2026-12-27', end: '2027-01-03', through: '2027-01-02' });
  assert.deepEqual(helpers.range(1, new Date(2026, 9, 7, 23, 59)), { start: '2026-10-07', end: '2026-10-08', through: '2026-10-07' });
});

test('multiple roots, collector progress and labels stay clear and private in the usage history', () => {
  const d = dashboard();
  d.seed({ loaded: true, summary: { combined: { totals: {}, trend: [], breakdowns: { client: [{ id: 'collector:private-id', observations: 1 }] } }, facets: { clients: [{ id: 'collector:private-id', label: 'Private <laptop>' }] } }, status: { health: { historical_gap: { dropped: 0 } }, imports: [{ source: 'codex', root: '/private/root1', enabled: true }, { source: 'codex', root: '/private/root2', enabled: false }], collectors: [{ id: 'private-id', label: 'Private <laptop>', progress: [{ source: 'codex', state: 'attention', imported: 2, failed: 1 }] }] } });
  let html = d.run('usageCollectionHTML()');
  assert.ok(html.includes('/private/root1') && html.includes('/private/root2'));
  assert.ok(html.includes('Private &lt;laptop&gt;') && !html.includes('Private <laptop>'));
  assert.ok(html.includes('total historical coverage unknown'));
  assert.ok(html.includes('keeps the time it happened, not the time it was imported'));
  assert.ok(!html.includes('Past recording issues'));
  d.run('Usage.dim = "client"');
  assert.ok(d.run('usageHTML()').includes('Private &lt;laptop&gt;'));
  d.run('S.private = true'); html = d.run('usageHTML() + usageCollectionHTML()');
  for (const secret of ['private-id', 'Private &lt;laptop&gt;', '/private/root1', '/private/root2']) assert.ok(!html.includes(secret), secret);
  assert.equal(d.run('usageTime(0)'), 'Not reported');
});

test('DST calendar shifts work in Amsterdam and Los Angeles', () => {
  const script = `const h=require(${JSON.stringify(path.join(__dirname, '../ui/usage.js'))});process.stdout.write(JSON.stringify([h.range(7,new Date(2026,2,29,12)),h.shift('2026-10-25',1)]))`;
  for (const timezone of ['Europe/Amsterdam', 'America/Los_Angeles']) {
    const result = JSON.parse(execFileSync(process.execPath, ['-e', script], { env: { ...process.env, TZ: timezone }, encoding: 'utf8' }));
    assert.deepEqual(result, [{ start: '2026-03-23', end: '2026-03-30', through: '2026-03-29' }, '2026-10-26']);
  }
});

test('custom dates reject invalid days and reversed boundaries', () => {
  assert.equal(helpers.shift('2028-02-29', 1), '2028-03-01');
  assert.throws(() => helpers.shift('2026-02-29', 0), /valid date/);
  assert.throws(() => helpers.shift('2026-04-31', 0), /valid date/);
  assert.throws(() => helpers.query({ start: '2026-10-08', end: '2026-10-08' }, {}, 'UTC'), /end date/);
});

test('filters are allowlisted, encoded, and use exclusive date endpoints', () => {
  const result = new URLSearchParams(helpers.query({ start: '2026-10-01', end: '2026-10-08' }, { provider: 'anthropic', model: 'model/a & b', account: 'account-1', client: 'collector-2', source: 'codex', key: 'should-not-be-sent' }, 'Europe/Amsterdam'));
  assert.equal(result.get('end'), '2026-10-08');
  assert.equal(result.get('timezone'), 'Europe/Amsterdam');
  assert.equal(result.get('model'), 'model/a & b');
  assert.equal(result.get('client'), 'collector-2');
  assert.equal(result.has('key'), false);
  assert.equal(result.has('source'), false);
});

test('unknown pricing remains unpriced and small backend estimates retain precision', () => {
  assert.equal(helpers.dollars(null), 'Unpriced');
  assert.equal(helpers.dollars(undefined), 'Unpriced');
  assert.equal(helpers.dollars(0), '$0.00');
  assert.equal(helpers.dollars(12345000), '$0.0123');
});

test('coverage distinguishes unavailable usage from missing rates without inventing free calls', () => {
  const d = dashboard();
  assert.equal(d.run('usageCoverage({ observations: 100, unpriced: 8, unpriced_reasons: { missing_usage: 8 } })[0]'), '8 missing usage');
  assert.equal(d.run('usageCoverage({ observations: 5, unpriced: 5, unpriced_reasons: { unknown_model: 5 } })[0]'), '5 no model rate');
  assert.equal(d.run('usageCoverage({ observations: 10, unpriced: 3, unpriced_reasons: { missing_usage: 2, unknown_model: 1 } })[0]'), '3 unpriced');
  d.seed({ summary: { combined: { totals: { observations: 100, unpriced: 8, unpriced_reasons: { missing_usage: 7, unknown_model: 1 } } } } });
  const line = d.run('usageCoverageLine(Usage.summary.combined.totals)');
  assert.match(line, /92\.0% of calls priced/);
  assert.match(line, /7 missing usage · 1 without a model rate/);
  assert.doesNotMatch(line, /8 unpriced/);
  // A short warning beside the figure, and the reasons under it.
  assert.match(d.run('usageCostHTML()'), /u-gap warn"><span>8 of 100 calls have no known price and aren’t counted\./);
  const facts = d.run('usageFactsHTML()');
  assert.match(facts, /7 calls have no complete token count/);
  assert.match(facts, /Their cost is unknown and left out/);
  assert.match(facts, /A model price can’t change that/);
  assert.match(facts, /1 call used a model without a known price/);
  d.seed({ summary: { combined: { totals: { observations: 3, unpriced: 0, missing_usage: 3, unpriced_reasons: {} } } } });
  assert.doesNotMatch(d.run('usageFactsHTML()'), /Their cost is unknown/);
  assert.doesNotMatch(d.run('usageCostHTML()'), /no known price/);
});

test('usage formatting reuses formatters while retaining unknown, zero and currency precision', () => {
  let constructed = 0;
  const d = dashboard({ Intl: { DateTimeFormat: Intl.DateTimeFormat, NumberFormat: class extends Intl.NumberFormat {
    constructor(...args) { super(...args); constructed++; }
  } } });
  const initial = constructed;
  for (let i = 0; i < 100; i++) {
    assert.equal(d.run('usageCount(1234.5)'), '1,234.5');
    assert.equal(d.run('UsageTools.dollars(12345000)'), '$0.0123');
    assert.equal(d.run('UsageTools.dollars(1200000000)'), '$1.20');
  }
  assert.equal(constructed, initial, 'live renders do not allocate more number formatters');
  assert.equal(d.run('usageCount(null)'), 'Unknown');
  assert.equal(d.run('usageCount(0)'), '0');
  assert.equal(d.run('UsageTools.dollars(null)'), 'Unpriced');
  assert.equal(d.run('UsageTools.dollars(0)'), '$0.00');
});

test('usage dates retain native locale, timezone, DST and invalid-date behavior', () => {
  const script = `
    const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
    const context = { Intl, Date, URLSearchParams, S: {} };
    vm.createContext(context);
    vm.runInContext(fs.readFileSync(${JSON.stringify(path.join(__dirname, '../ui/usage.js'))}, 'utf8'), context);
    const run = (source) => vm.runInContext(source, context);
    for (const zone of ['UTC', 'Europe/Amsterdam', 'America/Los_Angeles', 'Asia/Kathmandu']) {
      run('Usage.timezone = ' + JSON.stringify(zone));
      for (const value of ['2026-03-29T00:30:00Z', '2026-03-29T01:30:00Z', '2026-10-25T00:30:00Z', '2026-10-25T01:30:00Z', '2026-10-29T23:59:59Z', -1, 1]) {
        const at = new Date(value), literal = JSON.stringify(value);
        assert.equal(run('usageTime(' + literal + ')'), at.toLocaleString(undefined, { timeZone: zone, hourCycle: 'h23' }));
        assert.equal(run('usageClock(' + literal + ')'), at.toLocaleTimeString('en-GB', { timeZone: zone, hour12: false }));
        assert.equal(run('UsageTools.localDate(' + literal + ', Usage.timezone)'), new Intl.DateTimeFormat('en-CA', { timeZone: zone, year: 'numeric', month: '2-digit', day: '2-digit' }).format(at));
        assert.equal(run('UsageTools.timeText(' + literal + ', Usage.timezone, "weekday")'), at.toLocaleString('en-GB', { timeZone: zone, weekday: 'short', hour: '2-digit', minute: '2-digit', hour12: false }));
      }
    }
    for (const literal of ['null', 'undefined', '0']) {
      assert.equal(run('usageTime(' + literal + ')'), 'Not reported');
      assert.equal(run('usageClock(' + literal + ')'), 'Not reported');
    }
    for (const literal of ['"bad date"', 'NaN', 'Infinity', '8640000000000001']) {
      assert.equal(run('usageTime(' + literal + ')'), 'Not reported');
      assert.equal(run('usageClock(' + literal + ')'), 'Invalid Date');
    }
    run('Usage.timezone = "not/a-timezone"');
    assert.equal(run('usageTime("bad date")'), 'Not reported');
    assert.throws(() => run('usageTime(1)'), /time zone/i);
  `;
  for (const locale of ['en_US.UTF-8', 'en_GB.UTF-8', 'nl_NL.UTF-8', 'zh_CN.UTF-8']) {
    execFileSync(process.execPath, ['-e', script], { env: { ...process.env, LANG: locale, LC_ALL: locale, TZ: 'UTC' }, encoding: 'utf8' });
  }
});

test('usage timestamps and chart history labels reuse formatters and update after a timezone change', () => {
  let constructed = 0;
  const d = dashboard({ Intl: { NumberFormat: Intl.NumberFormat, DateTimeFormat: function (...args) {
    constructed++;
    return new Intl.DateTimeFormat(...args);
  } } });
  const exercise = () => d.run(`[
    usageTime(1793314800000), usageClock(1793314800000),
    UsageTools.localDate(1793314800000, Usage.timezone),
    UsageTools.beforeProxy('2026-10-28', 1793314800000, Usage.timezone),
    UsageTools.timeText(1793314800000, Usage.timezone, 'weekday')
  ]`);
  d.seed({ timezone: 'UTC' });
  const utc = exercise(), warm = constructed;
  for (let i = 0; i < 100; i++) exercise();
  assert.equal(constructed, warm, 'no new formatters during warm renders');
  d.seed({ timezone: 'Asia/Tokyo' });
  const tokyo = exercise();
  assert.notEqual(tokyo[2], utc[2], 'the calendar date moves with the timezone');
  assert.equal(constructed, warm + 4, 'each style replaces its cached timezone');
  d.seed({ timezone: 'UTC' });
  assert.deepEqual(exercise(), utc);
  assert.equal(constructed, warm + 8, 'the cache retains only one timezone per style');
});

test('privacy hides all labels, IDs, paths, credentials and draft values in rendered markup', () => {
  const d = dashboard();
  d.context.S.private = true;
  d.seed({
    loaded: true, dim: 'account', folds: new Set(['tokens', 'clients', 'facts']), collectorDraft: 'private draft laptop', roots: { codex: '/private/draft/root' }, credential: 'fbxc_one-time-private-secret', credentialFor: 'private-collector-label',
    summary: { combined: { totals: {}, trend: [], breakdowns: { account: [{ id: 'private-account-id', observations: 1 }], client: [{ id: 'private-client-id', observations: 1, tokens: {}, models: [{ id: 'model-a', observations: 1 }] }, { id: 'collector:private-collector-id', observations: 1, tokens: {}, models: [] }] } }, facets: { accounts: [{ id: 'private-account-id', label: 'private-account-label' }], clients: [{ id: 'private-client-id', label: 'private-client-label' }, { id: 'collector:private-collector-id', label: 'private-collector-label' }] } },
    filters: { provider: '', model: '', account: 'private-account-id', client: 'private-client-id' },
    status: { health: { message: '/private/health/error' }, imports: [{ source: 'codex', root: '/private/saved/root', last_error: '/private/import/error' }], collectors: [{ id: 'private-collector-id', label: 'private-collector-label' }] },
  });
  const html = d.run('usageHTML() + usageCollectionHTML()');
  for (const sensitive of ['private-account', 'private-client', 'private-collector', '/private/', 'private draft laptop', 'fbxc_one-time-private-secret']) assert.equal(html.includes(sensitive), false, sensitive);
  assert.match(html, /••••••/);
  assert.match(html, /data-usage-act="filter-row" data-index="0"/);
  d.context.S.private = false;
  const visible = d.run('usageHTML() + usageCollectionHTML()');
  assert.match(visible, /Clients and the models they used[\s\S]*private-client-label/);
  assert.match(visible, /private-collector-label/);
  assert.match(visible, /fbxc_one-time-private-secret/);
});

test('top clients name each client with its share, cost, tokens and models, escaped', () => {
  const d = dashboard();
  const models = ['<script>alert("x")</script>', 'gpt-6.1-sol', 'claude-opus-5-5', 'claude-haiku-5-5'].map((id, i) => ({ id, observations: 4 - i, estimated_cost_nanos: (4 - i) * 3e9 }));
  const client = (id, cost, extra = {}) => ({ id, observations: 10, estimated_cost_nanos: cost, tokens: { input: 1000, output: 200, cache_read: 9000, cache_write: 300, reasoning: 50 }, models: [], ...extra });
  d.seed({ summary: {
    combined: { totals: { estimated_cost_nanos: 40e9 }, breakdowns: { client: [client('laptop', 30e9, { models }), client('agent', 10e9), client(null, null)] } },
    facets: { clients: [{ id: 'laptop', label: '<img src=x onerror=evil()>' }, { id: 'agent', label: 'The agent' }] },
  } });
  const html = d.run('usageClientsHTML()');
  assert.equal(html.includes('<script>'), false);
  assert.equal(html.includes('<img src=x'), false);
  assert.match(html, /&lt;img src=x onerror=evil\(\)&gt;/);
  assert.match(html, /Client<\/span><span>Share of cost<\/span><span class="r">Cost<\/span><span class="r">Tokens<\/span><span>Models/);
  // 75% of the cost, $30.00, and 10.5k tokens: reasoning is part of output.
  assert.match(html, /The agent[\s\S]*25%/);
  assert.match(html, /75%<\/span><\/span><span class="r u-bd-cost">\$30\.00<\/span><span class="r mono fg2" title="1,000 input, 200 output, 9,000 read from the cache, 300 written to the cache">10\.5k</);
  assert.match(html, /title="\$12\.00 · 4 calls · 40% of this client">&lt;script&gt;/);
  assert.match(html, /claude-opus-5-5<\/span><span class="idchip static" title="claude-haiku-5-5">\+1</);
  assert.match(html, /No client reported[\s\S]*u-bd-cost dim">Unpriced/);
  assert.match(html, /No model reported/);
  for (const gone of ['account', 'window', 'Renew']) assert.equal(html.includes(gone), false, gone);
});

test('top clients show eight at first and can expand', () => {
  const d = dashboard();
  const rows = Array.from({ length: 9 }, (_, i) => ({ id: `client-${i}`, observations: 1, estimated_cost_nanos: 1e9, tokens: {}, models: [] }));
  d.seed({ summary: { combined: { totals: { estimated_cost_nanos: 9e9 }, breakdowns: { client: rows } } } });
  let html = d.run('usageClientsHTML()');
  assert.match(html, /Show all 9/);
  assert.equal(html.includes('client-8'), false);
  d.run('Usage.clientsAll = true');
  html = d.run('usageClientsHTML()');
  assert.match(html, /Show top 8/);
  assert.match(html, /client-8/);
  d.seed({ summary: { combined: { totals: {}, breakdowns: { client: [] } } } });
  assert.match(d.run('usageClientsHTML()'), /No records match these filters\./);
});

test('the combined total is the figure; the numbers behind it and their coverage leave out zero parts', () => {
  const d = dashboard();
  d.seed({ preset: '7', range: { start: '2026-10-01', end: '2026-10-08', through: '2026-10-07' }, summary: { pricing: { version: 'cat-1' }, combined: { totals: { observations: 1000, estimated_cost_nanos: 7000000000, unpriced: 8, matched: 870, weak_identity: 12, history_only: 300, partial: 0, tokens: { input: 1500, output: 8, cache_read: null, cache_write: null }, missing_token_counts: {} }, trend: [] } } });
  assert.match(d.run('usageCostHTML()'), /u-big">\$7\.00</);
  assert.match(d.run('usageHeadHTML()'), /data-value="7" aria-pressed="true">7 days/);
  const tokens = d.run('usageTokensHTML()');
  assert.match(tokens, /\$1\.00<\/dd><dt>A day, on average/);
  assert.match(tokens, /300<\/dd><dt>From history only/);
  assert.match(tokens, /Unknown<\/dd><dt>Cache write</);
  const facts = d.run('usageFactsHTML()');
  assert.match(facts, /99\.2% of calls priced · 870 matched across sources, counted once · 12 history records without a stable ID · 8 unpriced/);
  assert.equal(facts.includes('partial ·'), false);
  assert.match(facts, /cat-1/);
  assert.equal(facts.includes('cross-source'), false);
});

test('chart keeps the top five groups and merges the rest into Other', () => {
  const days = ['2026-10-06', '2026-10-07'];
  const trend = ['a', 'b', 'c', 'd', 'e', 'f', 'g'].flatMap((g, i) => days.map((date) => ({ date, group: g, observations: 10 - i, estimated_cost_nanos: (10 - i) * 1e9 })));
  const c = helpers.chart(trend, days, 'cost');
  assert.deepEqual(c.keys.slice(0, 5), ['a', 'b', 'c', 'd', 'e']);
  assert.equal(c.keys[5], helpers.OTHER);
  assert.equal(c.colors[0], 'oklch(0.74 0.09 30)');
  assert.equal(c.colors[5], '#57534b');
  assert.equal(c.series[0].parts[5], 9); // f (5) + g (4)
  const six = helpers.chart(trend.filter((r) => r.group !== 'g'), days, 'calls');
  assert.deepEqual(six.keys, ['a', 'b', 'c', 'd', 'e', 'f']);
  assert.equal(six.colors[5], 'oklch(0.74 0.09 330)');
});

test('readout shows the hovered day with each group, and history-only days before the proxy', () => {
  const d = dashboard();
  const trend = [{ date: '2026-10-05', group: 'anthropic', observations: 4, estimated_cost_nanos: 3e9, unpriced: 1 }, { date: '2026-10-06', group: 'openai', observations: 9, estimated_cost_nanos: 9e9 }];
  d.seed({ range: { start: '2026-10-05', end: '2026-10-07', through: '2026-10-06' }, timezone: 'Europe/Amsterdam', summary: { combined: { trend, proxy_first_event_at_ms: Date.UTC(2026, 9, 5, 23, 30), totals: {} } } });
  let html = d.run('usageChartHTML()');
  assert.match(html, /Peak day · Tue Oct 6/);
  assert.equal(html.includes('Before the proxy was set up'), false);
  d.run('Usage.hoverDay = "2026-10-05"');
  html = d.run('usageChartHTML()');
  assert.match(html, /Mon Oct 5/);
  assert.match(html, /4 calls/);
  assert.match(html, /Claude<\/span> <span class="mono">\$3\.00/);
  assert.match(html, /3 priced · 1 unpriced/);
  assert.match(html, /1 unpriced/);
  assert.match(html, /Before the proxy was set up · history only/);
  assert.equal(helpers.beforeProxy('2026-10-06', Date.UTC(2026, 9, 5, 23, 30), 'Europe/Amsterdam'), false);
  assert.equal(helpers.beforeProxy('2026-10-05', null, 'UTC'), false);
});

test('chart aggregation is reused on hover and invalidates for data, range, metric, stack and theme', () => {
  const d = dashboard();
  const trend = [{ date: '2026-10-05', group: 'anthropic', observations: 4, estimated_cost_nanos: 3e9 }];
  d.seed({ range: { start: '2026-10-05', end: '2026-10-07', through: '2026-10-06' }, summary: { combined: { trend } } });
  d.run('let aggregations = 0; const originalChart = UsageTools.chart; UsageTools.chart = (...args) => { aggregations++; return originalChart(...args); }; usageChartHTML()');
  d.run('Usage.hoverDay = "2026-10-05"; usageChartHTML(); usageChartHTML()');
  assert.equal(d.run('aggregations'), 1);
  d.run('Usage.metric = "calls"');
  assert.match(d.run('usageChartHTML()'), /4 calls/);
  assert.equal(d.run('usageChartData().max'), 4);
  d.run('Usage.range.end = "2026-10-06"; usageChartHTML()');
  assert.equal(d.run('usageChartData().series.length'), 1);
  d.run('Usage.summary.combined.trend = [{date: "2026-10-05", group: "anthropic", observations: 9}]; usageChartHTML()');
  assert.equal(d.run('usageChartData().max'), 9);
  d.run('Usage.summary.combined.trends = {model: [{date: "2026-10-05", group: "model-a", observations: 2}]}; Usage.stack = "model"; usageSelectStack(Usage.summary); usageChartHTML()');
  assert.equal(d.run('usageChartData().keys[0]'), 'model-a');
  // Introduce only the document properties chart generation needs, after setup.
  d.context.document = { documentElement: { dataset: { shade: 'light' } } };
  d.run('usageChartHTML()');
  assert.equal(d.run('usageChartData().colors[0]'), 'oklch(0.6 0.09 30)');
  assert.equal(d.run('aggregations'), 6);
});

test('empty charts reuse their aggregate and labels remain fresh without re-aggregation', () => {
  const d = dashboard();
  d.seed({ range: { start: '2026-10-05', end: '2026-10-07', through: '2026-10-06' }, summary: { combined: {} } });
  d.run('let aggregations = 0; const originalChart = UsageTools.chart; UsageTools.chart = (...args) => { aggregations++; return originalChart(...args); }; usageChartHTML(); usageChartHTML()');
  assert.equal(d.run('aggregations'), 1);
  assert.equal(d.run('usageChartData().max'), 0);
  assert.equal(d.run('usageChartData().series.length'), 2);
  d.run('Usage.summary.combined.trend = [{date: "2026-10-05", group: "anthropic", observations: 1}]');
  assert.match(d.run('usageChartHTML()'), /Claude/);
  d.context.provName = () => 'Updated provider';
  assert.match(d.run('usageChartHTML()'), /Updated provider/);
  assert.equal(d.run('aggregations'), 2, 'labels are generated afresh without changing cached numeric data');
});

test('hover retains chart controls and focused bars, changing only selected classes and readout', () => {
  const writes = [], classWrites = [];
  const bars = ['2026-10-05', '2026-10-06', '2026-10-07'].map((date) => {
    let cls = 'u-bar';
    return { dataset: { usageDay: date }, get className() { return cls; }, set className(value) { cls = value; classWrites.push(date); } };
  });
  let readoutHTML = '';
  const readout = { get innerHTML() { return readoutHTML; }, set innerHTML(value) { readoutHTML = value; writes.push('readout'); } };
  const chart = { querySelector: () => readout, querySelectorAll: () => bars, set innerHTML(_) { assert.fail('hover must preserve the chart DOM'); } };
  const part = {};
  const document = { documentElement: { dataset: {} }, activeElement: bars[1], addEventListener() {}, getElementById: (id) => ({ 'usage-chart': chart, 'usage-part-days': part })[id] || null };
  const d = dashboard({ document, addEventListener() {}, setInterval() {} });
  d.seed({ range: { start: '2026-10-05', end: '2026-10-08', through: '2026-10-07' }, summary: { combined: { trend: [{ date: '2026-10-05', group: 'anthropic', observations: 4, estimated_cost_nanos: 3e9 }] } } });
  d.context.part = part;
  d.run('S.route = "usage"; usagePainted.set(part, "initial"); usageHover("2026-10-05")');
  assert.deepEqual(bars.map((b) => b.className), ['u-bar on', 'u-bar dim', 'u-bar dim']);
  assert.match(readout.innerHTML, /Day · Mon Oct 5/);
  assert.match(readout.innerHTML, /4 calls/);
  assert.equal(d.run('usagePainted.has(part)'), false);
  d.run('usageHover("2026-10-06")');
  assert.deepEqual(bars.map((b) => b.className), ['u-bar dim', 'u-bar on', 'u-bar dim']);
  assert.match(readout.innerHTML, /Day · Tue Oct 6/);
  assert.equal(classWrites.length, 5, 'moving between bars changes only the previous and next selection');
  d.run('usageHover("2026-10-06")');
  assert.equal(writes.length, 2, 'repeated events on one day do no work');
  d.run('usageHover(null)');
  assert.deepEqual(bars.map((b) => b.className), ['u-bar', 'u-bar', 'u-bar']);
  assert.match(readout.innerHTML, /Peak day · Mon Oct 5/);
  assert.equal(document.activeElement, bars[1], 'the focused bar is the same element throughout');
  d.run('S.route = "overview"; usageHover("2026-10-05")');
  assert.equal(writes.length, 3, 'events outside the page are ignored');
});

test('daily priced subset is distinct from the range breakdown and Fable is visible initially', () => {
  const d = dashboard();
  const trend = [
    { date: '2026-10-01', group: 'anthropic', observations: 2446, estimated_cost_nanos: 280000, unpriced: 2444 },
    { date: '2026-10-01', group: 'openai', observations: 13323, estimated_cost_nanos: 2111131084260, unpriced: 5 },
  ];
  const models = Array.from({ length: 15 }, (_, i) => ({ id: i === 10 ? 'claude-fable-5-1' : `model-${i}`, provider: 'anthropic', observations: 10, estimated_cost_nanos: 1e9 }));
  models[10] = { ...models[10], observations: 1896, estimated_cost_nanos: 6900000, unpriced: 1895, partial: 1880, missing_usage: 16 };
  d.seed({ preset: 'custom', range: { start: '2026-09-08', end: '2026-10-08', through: '2026-10-07' }, summary: { combined: { trend, totals: { estimated_cost_nanos: 14568080000000 }, breakdowns: { model: models } } } });
  const chart = d.run('usageChartHTML()');
  assert.match(chart, /Peak day · Thu Oct 1/);
  assert.match(chart, /Priced calls only/);
  assert.match(chart, /Claude<\/span> <span class="mono">\$0\.0003<\/span><span class="dim">\(2 priced · 2,444 unpriced\)/);
  const where = d.run('usageWhereHTML()');
  assert.match(where, /claude-fable-5-1/);
  assert.match(where, /<\$0\.01/, 'a cost under a cent is not shown as nothing');
  assert.equal(d.run('Usage.rows.length'), 15);
  assert.equal(d.run('Usage.rows[10]'), 'claude-fable-5-1');
  assert.equal(where.includes('Show all 15'), false);
  const table = d.run('usageTokensHTML()');
  assert.match(table, /1,895 unpriced/);
  assert.match(table, /title="[^"]*1,880 partial · 16 missing usage/);
  d.run('Usage.hoverDay = "2026-10-01"');
  assert.match(d.run('usageChartHTML()'), /Day · Thu Oct 1/);
  assert.equal(d.run('usageWhereHTML()'), where, 'pointing at a day leaves the split alone');
});

test('cost charts preserve wholly unpriced groups, known zero and empty days', () => {
  const d = dashboard();
  const trend = [
    { date: '2026-10-05', group: 'anthropic', observations: 4, estimated_cost_nanos: null, unpriced: 4 },
    { date: '2026-10-06', group: 'openai', observations: 1, estimated_cost_nanos: 0, unpriced: 0 },
  ];
  const chart = helpers.chart(trend, ['2026-10-05', '2026-10-06', '2026-10-07'], 'cost');
  assert.deepEqual(chart.keys, ['anthropic', 'openai']);
  assert.equal(chart.max, 0);
  assert.equal(chart.peak, 0);
  assert.equal(chart.series[0].groups[0].priced, false);
  assert.equal(chart.series[1].groups[1].priced, true);
  d.seed({ range: { start: '2026-10-05', end: '2026-10-08', through: '2026-10-07' }, hoverDay: '2026-10-05', summary: { combined: { trend } } });
  let html = d.run('usageChartHTML()');
  assert.match(html, /Claude<\/span> <span class="mono">Unpriced/);
  assert.match(html, /0 priced · 4 unpriced/);
  assert.match(html, /aria-label="Mon Oct 5: Unpriced · 0 priced calls · 4 unpriced"/);
  assert.match(html, /aria-label="Tue Oct 6: \$0\.00 · 1 priced calls"/);
  assert.match(html, /aria-label="Wed Oct 7: \$0\.00 · 0 priced calls"/);
  d.run('Usage.hoverDay = null');
  html = d.run('usageChartHTML()');
  assert.match(html, /Busiest day · Mon Oct 5/);
  assert.match(html, /Claude<\/span> <span class="mono">Unpriced/);
  d.run('Usage.metric = "calls"');
  html = d.run('usageChartHTML()');
  assert.match(html, /Claude<\/span> <span class="mono">4 calls/);
  assert.match(html, /\(4 unpriced\)/);
});

test('a range with only unknown costs has an unpriced headline while an empty range is zero', () => {
  const d = dashboard();
  d.seed({ summary: { combined: { totals: { observations: 4, estimated_cost_nanos: null, unpriced: 4 } } } });
  assert.match(d.run('usageCostHTML()'), /u-big">No known price/);
  d.seed({ summary: { combined: { totals: { observations: 0, estimated_cost_nanos: null, unpriced: 0 } } } });
  assert.match(d.run('usageCostHTML()'), /u-big">\$0\.00/);
});

test('Other retains the priced and unpriced coverage of every merged group', () => {
  const trend = Array.from({ length: 8 }, (_, i) => ({ date: '2026-10-05', group: `model-${i}`, observations: 10, estimated_cost_nanos: i < 6 ? (8 - i) * 1e9 : null, unpriced: i < 6 ? 1 : 10 }));
  const c = helpers.chart(trend, ['2026-10-05'], 'cost');
  assert.equal(c.keys[5], helpers.OTHER);
  assert.deepEqual(c.series[0].groups[5], { calls: 30, cost: 3e9, priced: true, unpriced: 21 });
  assert.equal(c.series[0].calls, 80);
  assert.equal(c.series[0].unpriced, 26);
  assert.equal(c.series[0].cost, 33e9);
});

test('model rows beyond the initial twenty can expand and coverage explains unknown costs', () => {
  const d = dashboard();
  const rows = Array.from({ length: 21 }, (_, i) => ({ id: `model-${i}`, observations: 2, estimated_cost_nanos: i ? 1e9 : null, unpriced: i ? 0 : 2 }));
  d.seed({ summary: { combined: { totals: { estimated_cost_nanos: 20e9 }, breakdowns: { model: rows } } } });
  let html = d.run('usageWhereHTML()');
  assert.equal(d.run('Usage.rows.length'), 20);
  assert.match(html, /Show all 21/);
  assert.match(html, /u-c dim">No price/);
  assert.equal(html.includes('model-20'), false);
  d.run('Usage.showAll = true');
  html = d.run('usageWhereHTML()');
  assert.equal(d.run('Usage.rows.length'), 21);
  assert.match(html, /Show top 20/);
  assert.match(html, /model-20/);
});

test('late responses from a superseded filter do not replace current results', async () => {
  let resolveFirst;
  let call = 0;
  const first = new Promise((resolve) => { resolveFirst = resolve; });
  const d = dashboard({ api: () => { call++; return call <= 2 ? first : Promise.resolve({ marker: 'new-result' }); } });
  const oldLoad = d.run('usageLoad()');
  const newLoad = d.run('usageLoad()');
  await newLoad;
  resolveFirst({ marker: 'old-result' });
  await oldLoad;
  assert.equal(d.run('Usage.summary.marker'), 'new-result');
  assert.equal(d.run('Usage.loading'), false);
});

test('full refresh and filter changes abort superseded reads without exposing cancellation errors', async () => {
  const pending = pendingApi();
  const d = dashboard({ api: pending.api });
  const first = d.run('usageLoad()');
  assert.deepEqual(pending.calls.map((call) => call.endpoint.split('?')[0]), ['/usage/dashboard', '/usage/entrypoints', '/usage/speed', '/usage/status'], 'no records are read');
  const refresh = d.run('usageLoad()');
  assert.ok(pending.calls.slice(0, 4).every((call) => call.signal.aborted));
  assert.ok(pending.calls.slice(4).every((call) => !call.signal.aborted));
  await first;
  assert.equal(d.run('Usage.loading'), true);
  assert.equal(d.run('Usage.error'), '');
  d.run('Usage.filters.model = "new-model"');
  const filtered = d.run('usageReload()');
  assert.ok(pending.calls.slice(0, 8).every((call) => call.signal.aborted));
  await refresh;
  assert.equal(d.run('Usage.loading'), true);
  assert.equal(d.run('Usage.error'), '');
  const active = pending.calls.slice(8);
  assert.equal(active.length, 6);
  assert.match(active[0].endpoint, /model=new-model/);
  assert.match(active[1].endpoint, /^\/usage\/entrypoints\?.*model=new-model/, 'entrypoints use the same filters');
  assert.match(active[2].endpoint, /^\/usage\/speed\?.*model=new-model/, 'speed uses the same filters');
  assert.ok(active.slice(4).every((call) => !call.endpoint.includes('model=')), 'and the whole it is a part of uses none');
  active.forEach((call) => call.resolve({ marker: 'filtered' }));
  await filtered;
  for (const field of ['summary', 'entrypoints', 'speed', 'status', 'base', 'baseSpeed']) assert.equal(d.run(`Usage.${field}.marker`), 'filtered');
  assert.equal(d.run('Usage.loading'), false);
  assert.equal(d.run('Usage.error'), '');
  assert.equal(d.run('usageReads.size'), 0);
});

test('same-section replacement ignores late transport completion even within one load sequence', async () => {
  const pending = pendingApi(true);
  const d = dashboard({ api: pending.api });
  const first = d.run('usageRead("summary", "/usage/dashboard?old", Usage.sequence)');
  const next = d.run('usageRead("summary", "/usage/dashboard?new", Usage.sequence)');
  assert.equal(pending.calls[0].signal.aborted, true);
  assert.equal(pending.calls[1].signal.aborted, false);
  pending.calls[0].resolve({ marker: 'stale' });
  await first;
  assert.equal(d.run('Usage.summary'), null);
  assert.equal(d.run('usageReads.size'), 1);
  pending.calls[1].resolve({ marker: 'latest' });
  await next;
  assert.equal(d.run('Usage.summary.marker'), 'latest');
  assert.equal(d.run('usageReads.size'), 0);
});

test('route exit and pagehide cancel reads, and re-entry and restored pages resume cleanly', async () => {
  const pending = pendingApi(true), listeners = new Map();
  const d = dashboard({ api: pending.api,
    document: { addEventListener() {}, body: { style: {} } }, setInterval() {},
    addEventListener: (name, listener) => listeners.set(name, listener), location: { hash: '#/usage' },
  });
  d.run('usageRender = () => {}; S.route = "usage"');
  const first = d.run('usageLoad()');
  listeners.get('hashchange')();
  assert.ok(pending.calls.every((call) => !call.signal.aborted));
  d.context.location.hash = '#/accounts';
  listeners.get('hashchange')();
  assert.ok(pending.calls.every((call) => call.signal.aborted));
  assert.equal(d.run('Usage.loading'), false);
  assert.equal(d.run('Usage.loaded'), false);
  d.context.location.hash = '#/usage';
  d.run('bindUsage()');
  assert.equal(pending.calls.length, 8);
  pending.calls.slice(0, 4).forEach((call) => call.resolve({ marker: 'stale-route' }));
  await first;
  assert.equal(d.run('Usage.summary'), null);
  assert.equal(d.run('Usage.loading'), true);
  listeners.get('pagehide')();
  assert.ok(pending.calls.every((call) => call.signal.aborted));
  listeners.get('pageshow')({ persisted: true });
  assert.equal(pending.calls.length, 12);
  pending.calls.slice(4, 8).forEach((call) => call.reject(new Error('late failure')));
  await new Promise(setImmediate);
  assert.equal(d.run('Usage.error'), '');
  assert.equal(d.run('Usage.loading'), true);
  pending.calls.slice(8).forEach((call) => call.resolve({ marker: 'restored' }));
  await new Promise(setImmediate);
  assert.equal(d.run('Usage.summary.marker'), 'restored');
  assert.equal(d.run('Usage.status.marker'), 'restored');
  assert.equal(d.run('Usage.loading'), false);
  assert.equal(d.run('Usage.error'), '');
  assert.equal(d.run('usageReads.size'), 0);
});

test('a status failure preserves a successful summary read with visible error', async () => {
  const d = dashboard({ api: (endpoint) => endpoint === '/usage/status' ? Promise.reject(new Error('database unavailable')) : Promise.resolve({ marker: 'loaded' }) });
  await d.run('usageLoad()');
  assert.equal(d.run('Usage.summary.marker'), 'loaded');
  assert.match(d.run('Usage.error'), /database unavailable/);
  assert.equal(d.run('Usage.loading'), false);
});

test('counts render immediately while status is still pending', async () => {
  let finishStatus;
  const status = new Promise((resolve) => { finishStatus = resolve; });
  let renders = 0;
  const d = dashboard({ api: (endpoint) => endpoint === '/usage/status' ? status : Promise.resolve({ marker: 'counts-ready' }) });
  d.context.markRender = () => { renders++; };
  d.run('usageRender = markRender');
  const loading = d.run('usageLoad()');
  await new Promise(setImmediate);
  assert.equal(d.run('Usage.summary.marker'), 'counts-ready');
  assert.equal(d.run('Usage.loading'), true);
  assert.ok(renders >= 2);
  finishStatus({ health: {} });
  await loading;
  assert.equal(d.run('Usage.loading'), false);
});

test('chart stacking uses the loaded snapshot without another request, including during initial load', async () => {
  let finishSummary;
  let calls = 0;
  const response = { combined: { stack: 'provider', trend: [{ marker: 'provider' }], trends: { provider: [{ marker: 'provider' }], model: [{ marker: 'model' }] } } };
  const d = dashboard({ api: (endpoint) => {
    calls++;
    return endpoint.includes('/dashboard?') ? new Promise((resolve) => { finishSummary = resolve; }) : Promise.resolve({});
  } });
  const loading = d.run('usageLoad()');
  d.run('Usage.stack = "model"; usageLoadStack()');
  finishSummary(response);
  await loading;
  assert.equal(d.run('Usage.summary.combined.trend[0].marker'), 'model');
  assert.equal(d.run('Usage.summary.combined.stack'), 'model');
  d.run('Usage.stack = "provider"; usageLoadStack()');
  assert.equal(d.run('Usage.summary.combined.trend[0].marker'), 'provider');
  assert.equal(calls, 4, 'dashboard, entrypoints, speed and status, once each');
});

test('the page is drawn once; a read or an account change repaints only the sections that changed', () => {
  const writes = [];
  const elements = new Map();
  const element = (id) => {
    let html = '';
    const el = { id, contains: () => false, setAttribute() {}, get innerHTML() { return html; }, set innerHTML(value) { html = value; writes.push(id); } };
    elements.set(id, el);
    return el;
  };
  const body = { closest: () => null };
  const document = { body, documentElement: { dataset: {} }, activeElement: body, getElementById: (id) => elements.get(id) || null, querySelector: () => null, querySelectorAll: () => [], contains: () => true, addEventListener() {} };
  const d = dashboard({ document, addEventListener() {}, setInterval() {}, render: () => writes.push('render'), accountById: (id) => d.context.S.accounts.find((a) => a.id === id) });
  const clients = Array.from({ length: 9 }, (_, i) => ({ id: `client-${i}`, observations: 1, tokens: {}, models: [] }));
  d.seed({ loaded: true, dim: 'account', folds: new Set(['clients']), summary: { combined: { totals: { observations: 1 }, trend: [], breakdowns: { account: [{ id: 'a', observations: 1 }], client: clients } } }, status: { health: {} } });
  d.seed({ speed: {}, entrypoints: { trend: [{ date: '2026-10-28', group: 'cli', observations: 1 }] } });
  d.run('S.route = "usage"; usageHTML()');
  element('usage-results');
  for (const name of ['head', 'notices', 'cost', 'where', 'tokens', 'costDetails', 'speed', 'days', 'clients', 'entrypoints', 'facts']) element(`usage-part-${name}`);
  d.run('bindUsage()');
  d.run('usageRender()');
  assert.deepEqual(writes, [], 'nothing changed, nothing is written');
  d.run('Usage.clientsAll = true; usageRender(undefined, ["clients"])');
  assert.deepEqual(writes, ['usage-part-clients']);
  assert.match(elements.get('usage-part-clients').innerHTML, /client-8/);
  writes.length = 0;
  d.run('S.accounts = [{ id: "a", label: "work@example.com", provider: "claude", kind: "oauth" }]; usageAccountsChanged()');
  assert.deepEqual(writes, ['usage-part-where'], 'an account name reaches the table');
  assert.match(elements.get('usage-part-where').innerHTML, /work@example\.com/);
  writes.length = 0;
  d.run('Usage.dim = "provider"; usageRender()');
  assert.deepEqual(writes, ['usage-part-where'], 'another split repaints the table only');
  writes.length = 0;
  d.run('usageFoldOpen("tokens", true)');
  assert.deepEqual(writes, ['usage-part-tokens'], 'a fold is worked out once it opens');
  assert.match(elements.get('usage-part-tokens').innerHTML, /Tokens in/);
  writes.length = 0;
  // A filter change clears the summary. Speed and entrypoints can arrive first.
  d.run('Usage.summary = null; Usage.loading = true; usageRender(undefined, ["costDetails", "speed", "entrypoints"])');
  assert.deepEqual(writes, [], 'the folds keep their place while the new summary loads');
  d.run('Usage.loading = false; usageRender(undefined, ["costDetails", "speed", "entrypoints"])');
  assert.deepEqual(writes, ['usage-part-costDetails', 'usage-part-speed', 'usage-part-entrypoints'], 'a failed summary clears old results');
  elements.delete('usage-results');
  writes.length = 0;
  d.run('usageRender()');
  assert.deepEqual(writes, ['render'], 'without the page, it is drawn whole');
});


test('cache write lifetimes are independent subsets and unknown history stays explicit', () => {
  const d = dashboard();
  assert.equal(d.run('usageCacheLifetimes({ cache_write: 350, write_30m: 100, write_12h: 200 })'), 'Cache write lifetimes: 100 (30 min), 200 (12 hr), 50 (lifetime unknown)');
  assert.equal(d.run('usageCacheLifetimes({ cache_write: 300 })'), 'Cache write lifetimes: 300 (lifetime unknown)');
  assert.equal(d.run('usageCacheLifetimes({ write_12h: 200 })'), 'Cache write lifetimes: 200 (12 hr), total unknown');
  assert.equal(d.run('usageTokenTotal({ input: 10, cache_read: 20, cache_write: 300, write_30m: 100, write_12h: 200, output: 40 })'), 370);
  d.seed({ summary: { combined: { totals: { tokens: { cache_write: 300, write_30m: 100, write_12h: 200 } } } } });
  const html = d.run('usageTokensHTML()');
  assert.match(html, /Cache write lifetimes: 100 \(30 min\), 200 \(12 hr\)/);
  assert.doesNotMatch(html, /5 min|1 hr/);
});

test('Claude Code entrypoints: SDK share by day, an Entrypoint tab once one is named, and a filter', () => {
  const d = dashboard();
  const trend = [
    { date: '2026-10-28', group: 'sdk-ts', observations: 60 }, { date: '2026-10-28', group: 'cli', observations: 40 },
    { date: '2026-10-30', group: 't3-code', observations: 95 }, { date: '2026-10-30', group: 'sdk-cli', observations: 5 },
  ];
  const breakdown = [
    { id: 'sdk-ts', observations: 60, estimated_cost_nanos: 6e9, tokens: { input: 100, output: 10 } },
    { id: 't3-code', observations: 95, estimated_cost_nanos: 5e9, tokens: { input: 200, output: 20 } },
  ];
  d.seed({ loaded: true, preset: 'custom', range: { start: '2026-10-28', end: '2026-10-31', through: '2026-10-30' },
    summary: { combined: { totals: { observations: 167, estimated_cost_nanos: 12e9, tokens: { input: 1000, output: 50 } }, trend: [], breakdowns: { model: [] } } },
    entrypoints: { breakdown, trend } });
  let html = d.run('usageEntrypointsHTML()');
  assert.match(d.run('USAGE_PARTS.entrypoints()'), /How Claude Code was started/);
  assert.match(html, /<b>33%<\/b><span>of 200 calls had an SDK label/, '65 of 200 calls');
  assert.match(html, /<b>5%<\/b><span>on Fri Oct 30/, 'the latest day with calls');
  assert.equal((html.match(/class="u-bar u-ep-bar"/g) || []).length, 3, 'one bar a day, empty days included');
  assert.match(html, /Wed Oct 28: 60 with an SDK label, 40 with another, 60% SDK/);
  assert.match(html, /SDK share 5%/);
  html = d.run('Usage.dim = "entrypoint"; usageWhereHTML()');
  assert.match(html, /data-value="entrypoint" aria-pressed="true">Entrypoint/);
  assert.equal(d.run('Usage.rows.length'), 3);
  assert.match(html, /sdk-ts<\/span><span class="sub">Agent SDK · TypeScript<\/span><\/span><span class="u-ep-tag"/);
  assert.match(html, /Agent SDK · TypeScript/);
  assert.match(html, /T3 Code/);
  assert.match(html, /No entrypoint/);
  assert.equal((html.match(/u-ep-tag/g) || []).length, 1, 'only SDK labels carry the tag');
  const rest = d.run('usageEntrypointRows()').find((r) => r.id === null);
  assert.deepEqual([rest.observations, rest.estimated_cost_nanos, rest.tokens.input, rest.tokens.output], [12, 1e9, 700, 20], 'the rest of the summary');
  const q = new URLSearchParams(helpers.query({ start: '2026-10-28', end: '2026-10-31' }, { entrypoint: 'sdk-ts' }, 'UTC'));
  assert.equal(q.get('entrypoint'), 'sdk-ts');
  d.run('Usage.filters.entrypoint = "sdk-ts"');
  assert.match(d.run('usageHeadHTML()'), /<span>Only<\/span> <span class="mono">sdk-ts/);
  // Nothing named an entrypoint: no fold, no split of its own, and the table falls back to models.
  d.seed({ filters: { provider: '', model: '', account: '', client: '', entrypoint: '' }, dim: 'entrypoint',
    summary: { combined: { totals: { observations: 4 }, trend: [], breakdowns: { model: [] } } }, entrypoints: { breakdown: [], trend: [] } });
  assert.equal(d.run('USAGE_PARTS.entrypoints()'), '');
  html = d.run('usageWhereHTML()');
  assert.doesNotMatch(html, />Entrypoint</);
  assert.equal(d.run('Usage.dim'), 'model');
});

test('a failed entrypoints read only leaves out their card and tab', async () => {
  const d = dashboard({ api: (endpoint) => (endpoint.startsWith('/usage/entrypoints')
    ? Promise.reject(new Error('Usage analytics is busy; retry shortly'))
    : Promise.resolve(endpoint.startsWith('/usage/dashboard') ? { combined: { totals: { observations: 3 }, trend: [], breakdowns: { model: [] } } } : { health: {} })) });
  d.run('usageRender = () => {}');
  await d.run('usageLoad()');
  assert.equal(d.run('Usage.error'), '');
  assert.equal(d.run('Usage.entrypoints'), null);
  assert.equal(d.run('Usage.summary.combined.totals.observations'), 3);
  assert.equal(d.run('USAGE_PARTS.entrypoints()'), '');
  assert.doesNotMatch(d.run('usageWhereHTML()'), />Entrypoint</);
});

test('long ranges chart by month, with a day toggle, and kept totals read like any other day', () => {
  assert.deepEqual(helpers.months(['2026-09-29', '2026-09-30', '2026-10-01', '2027-01-02']), ['2026-09', '2026-10', '2027-01']);
  assert.deepEqual(helpers.byMonth([{ date: '2026-10-05', group: 'a', observations: 1 }]), [{ date: '2026-10', group: 'a', observations: 1 }]);
  assert.equal(helpers.monthLabel('2027-01'), 'Jan 2027');
  const d = dashboard();
  const trend = [
    { date: '2026-09-12', group: 'anthropic', observations: 4, estimated_cost_nanos: 3e9 },
    { date: '2026-10-05', group: 'anthropic', observations: 9, estimated_cost_nanos: 9e9 },
    { date: '2026-10-20', group: 'openai', observations: 1, estimated_cost_nanos: 2e9 },
    { date: '2027-01-02', group: 'anthropic', observations: 2, estimated_cost_nanos: 1e9 },
  ];
  // Records exist from Oct 4 on; earlier days are kept totals. The proxy began Sep 12.
  d.seed({ preset: 'custom', range: { start: '2026-08-01', end: '2027-01-03', through: '2027-01-02' }, timezone: 'UTC',
    summary: { combined: { trend, totals: { observations: 16, estimated_cost_nanos: 15e9 }, proxy_first_event_at_ms: Date.UTC(2026, 8, 12, 7), summarized_before_ms: Date.UTC(2026, 9, 4, 7, 7) } } });
  let html = d.run('usageChartHTML()');
  assert.match(html, /By month/);
  assert.match(html, /Peak month · Oct 2026/);
  assert.equal(d.run('usageChartData().series.length'), 6);
  assert.equal(d.run('JSON.stringify(usageChartData().series.map((m) => m.cost))'), JSON.stringify([0, 3e9, 11e9, 0, 0, 1e9]));
  assert.match(html, />Aug &#39;26</); assert.match(html, />Sep</); assert.match(html, />Jan &#39;27</);
  assert.match(html, /aria-label="Sep 2026: \$3\.00/);
  // August is wholly before the proxy; September is not, though it began mid-month.
  d.run('Usage.hoverDay = "2026-08"');
  assert.match(d.run('usageChartHTML()'), /Before the proxy was set up · history only/);
  d.run('Usage.hoverDay = "2026-09"');
  assert.doesNotMatch(d.run('usageChartHTML()'), /Before the proxy was set up/);
  assert.match(d.run('usageFactsHTML()'), /Before Sun Oct 4, calls are kept as totals/);
  // Bars per day on request; the choice only shows when a range spans more than a month.
  d.run('Usage.period = "day"; Usage.hoverDay = null');
  html = d.run('usageChartHTML()');
  assert.match(html, /By day/);
  assert.equal(d.run('usageChartData().series.length'), 155);
  assert.match(html, /data-usage-act="period" data-value="day" aria-pressed="true"/);
  d.seed({ range: { start: '2026-10-05', end: '2026-10-21', through: '2026-10-20' } });
  html = d.run('usageChartHTML()');
  assert.match(html, /By day/);
  assert.doesNotMatch(html, /data-usage-act="period"/);
  assert.doesNotMatch(d.run('usageFactsHTML()'), /kept as totals/, 'a range of stored records has no note');
});

test('the twelve-month preset and custom dates reach back past a year', () => {
  const d = dashboard();
  // Twelve calendar months, this one included.
  assert.deepEqual(helpers.monthRange(11, new Date(2026, 11, 27, 12)), { start: '2026-01-01', end: '2026-12-28', through: '2026-12-27' });
  assert.deepEqual(helpers.monthRange(0, new Date(2027, 0, 1, 0, 5)), { start: '2027-01-01', end: '2027-01-02', through: '2027-01-01' });
  d.seed({ preset: '365', range: helpers.monthRange(11) });
  assert.equal(d.run('usageBars().length'), 12);
  assert.equal(d.run('usagePeriod()'), 'month');
  assert.match(d.run('usageHeadHTML()'), /data-value="365" aria-pressed="true">12 months/);
  d.seed({ preset: 'custom' });
  const today = d.run('usageToday()');
  const min = d.run('usageHeadHTML()').match(/name="start" value="[^"]*" min="([^"]+)"/)[1];
  assert.equal(min, helpers.shift(today, -3650));
});

// Output speed by model: two days of three models, Codex at both speeds.
function speedData() {
  const row = (provider, model, speed, calls, timed, output, stream_ms, ttft_ms, extra = {}) => ({ provider, model, speed, calls, timed, output, stream_ms, ttft_ms, ...extra });
  const models = [
    row('anthropic', 'claude-opus-5-5', 'standard', 6, 5, 3000, 50000, 11500),
    row('openai', 'gpt-6.1-sol', 'fast', 4, 4, 1240, 10000, 2000),
    row('openai', 'gpt-6.1-sol', 'standard', 4, 4, 720, 10000, 4000),
    row('anthropic', 'claude-<b>haiku</b>', 'standard', 2, 0, 0, 0, 0),
  ];
  const trend = models.filter((r) => r.timed).flatMap((r) => ['2026-10-19', '2026-10-20'].map((date) => ({ ...r, date, calls: r.calls / 2, timed: r.timed / 2, output: r.output / 2, stream_ms: r.stream_ms / 2, ttft_ms: r.ttft_ms / 2 })));
  const previous = [row('anthropic', 'claude-opus-5-5', 'standard', 3, 3, 1000, 20000, 6000), row('openai', 'gpt-6.1-sol', 'fast', 1, 1, 300, 3000, 500)];
  return { models, trend, previous, backfilling: false };
}
function speedPage(extra = {}) {
  const d = dashboard({ CSS: { escape: (v) => v }, ...extra });
  d.seed({ loaded: true, range: { start: '2026-10-14', end: '2026-10-21', through: '2026-10-20' }, timezone: 'UTC', summary: { combined: { totals: {}, trend: [], breakdowns: { model: [] } } }, speed: speedData() });
  return d;
}

test('output speed lists models first, splits Codex into Fast and Standard, and escapes names', () => {
  const d = speedPage();
  const html = d.run('usageSpeedHTML()');
  assert.ok(html.includes('>Output speed'));
  const rows = JSON.parse(d.run('JSON.stringify(usageSpeedData().list.map((m) => [m.model, m.rate == null ? null : Math.round(m.rate), m.calls, m.fast]))'));
  assert.deepEqual(rows, [['claude-opus-5-5', 60, 6, 0], ['gpt-6.1-sol', 98, 8, 4], ['claude-<b>haiku</b>', null, 2, 0]]);
  // Both tiers of a model are child rows under it; one tier needs none.
  assert.equal((html.match(/↳ Fast/g) || []).length, 1);
  assert.equal((html.match(/↳ Standard/g) || []).length, 1);
  assert.ok(html.includes('Codex · Fast and Standard'));
  assert.ok(html.includes('>124</b>') && html.includes('>72</b>') && html.includes('>98</b>'));
  // The figures: calls on Fast for the provider that has it, and Fast against Standard.
  assert.ok(html.includes('Codex calls on Fast') && html.includes('>50%<'));
  assert.ok(html.includes('×1.7') && html.includes('Fast vs Standard · gpt-6.1-sol'));
  assert.ok(html.includes('<dd>13</dd><dt>Timed calls</dt>') && html.includes('<dd>3</dd><dt>Not timed</dt>'), '16 calls, 3 not timed');
  // Fastest first; a model with no timed call last, its figures unknown.
  const order = [...html.matchAll(/data-usage-act="speed-pick" data-value="[^"]*"/g)].map((m) => m[0]);
  assert.equal(order.length, 3);
  assert.ok(html.indexOf('gpt-6.1-sol') < html.indexOf('claude-opus-5-5'));
  assert.ok(html.includes('claude-&lt;b&gt;haiku&lt;/b&gt;') && !html.includes('<b>haiku</b>'));
  // Against the previous period: opus 50 → 60 tok/s.
  assert.ok(html.includes('+20%'));
  assert.ok(html.includes('title="Output speed against the previous 7 days">Change'));
  d.run('Usage.speedSort = "first"');
  const first = d.run('usageSpeedHTML()');
  assert.ok(first.indexOf('gpt-6.1-sol') < first.indexOf('claude-opus-5-5'), '0.8 s before 2.3 s');
  d.run('Usage.speedSort = "calls"');
  const calls = d.run('usageSpeedHTML()');
  assert.ok(calls.indexOf('gpt-6.1-sol') < calls.indexOf('claude-opus-5-5'), '8 calls before 6');
  d.run('Usage.speedProvider = "anthropic"');
  const claude = d.run('usageSpeedHTML()');
  assert.ok(!claude.includes('speed-pick" data-value="openai') && claude.includes('speed-pick" data-value="anthropic'), 'the provider chip narrows the table');
});

test('output speed charts the busiest models by day, Fast dashed, and starts empty with a hint', () => {
  const d = speedPage();
  const picked = JSON.parse(d.run('JSON.stringify(Object.keys(usageSpeedData().picked).map((k) => k.split("\\u0000")[1]))'));
  assert.deepEqual(picked, ['gpt-6.1-sol', 'claude-opus-5-5'], 'timed models only, busiest first');
  const plot = d.run('usageSpeedPlotHTML(usageSpeedData())');
  assert.equal((plot.match(/<polyline/g) || []).length, 3, 'opus, sol and sol Fast');
  assert.equal((plot.match(/stroke-dasharray="6 4"/g) || []).length, 1);
  assert.match(plot, /role="img" aria-label="Output tokens a second by day for the charted models\. /);
  d.run('Usage.speedMetric = "first"');
  assert.ok(d.run('usageSpeedPlotHTML(usageSpeedData())').includes('Seconds to first token by day'));
  d.run('Usage.speedPicked = {}; Usage.speed.trend = Usage.speed.trend.filter((r) => r.model === "nothing")');
  assert.ok(d.run('usageSpeedPlotHTML(usageSpeedData())').includes('Click a model above to chart it.'));
  d.run('Usage.range = { start: "2026-10-20", end: "2026-10-21", through: "2026-10-20" }');
  assert.ok(d.run('usageSpeedPlotHTML(usageSpeedData())').includes('Pick a longer range'));
});

test('output speed says when nothing was timed or history is still being filled in', () => {
  const d = speedPage();
  d.run('Usage.speed = { models: [], trend: [], previous: [], backfilling: true }');
  assert.ok(d.run('usageSpeedHTML()').includes('Adding timings to earlier calls'));
  d.run('Usage.speed.backfilling = false');
  assert.ok(d.run('usageSpeedHTML()').includes('No timed calls in this range'));
  d.run('Usage.speed = null');
  assert.equal(d.run('USAGE_PARTS.speed()'), '');
});

test('a failed speed read only leaves out its card', async () => {
  const d = dashboard({ api: (endpoint) => (endpoint.startsWith('/usage/speed')
    ? Promise.reject(new Error('speed unavailable')) : Promise.resolve({ combined: { totals: {}, trend: [], breakdowns: {} } })) });
  await d.run('usageLoad()');
  assert.equal(d.run('Usage.speed'), null);
  assert.equal(d.run('Usage.error'), '');
  assert.equal(d.run('USAGE_PARTS.speed()'), '');
});

test('output speed keeps untimed models last, by speed and by first token', () => {
  const d = speedPage();
  // Untimed models first in the data, as a busy one would be after a calls sort.
  d.run('Usage.speed.models.unshift({ provider: "openai", model: "untimed-a", speed: "standard", calls: 9, timed: 0, output: 0, stream_ms: 0, ttft_ms: 0 }, { provider: "meta", model: "untimed-b", speed: "standard", calls: 1, timed: 0, output: 0, stream_ms: 0, ttft_ms: 0 })');
  const order = () => [...d.run('usageSpeedHTML()').matchAll(/data-usage-act="speed-pick" data-value="[^"]*"/g)].map((m) => m[0].split('data-value="')[1].slice(0, -1));
  d.run('Usage.speedAll = true');
  for (const sort of ['rate', 'first']) {
    d.run(`Usage.speedSort = "${sort}"`);
    const got = order();
    const timed = got.findIndex((k) => /untimed|haiku/.test(k));
    assert.ok(got.slice(0, timed).every((k) => /sol|opus/.test(k)) && got.slice(timed).every((k) => /untimed|haiku/.test(k)), `${sort}: ${got.join(', ')}`);
    assert.ok(got.indexOf(got.find((k) => /untimed-a/.test(k))) < got.indexOf(got.find((k) => /untimed-b/.test(k))), 'untimed by calls');
  }
});

test('the usage history includes Antigravity history import and collector source labels', () => {
  const d = dashboard();
  d.seed({
    loaded: true,
    summary: { combined: { totals: {}, trend: [], breakdowns: {} }, facets: {} },
    status: {
      health: { state: 'healthy' },
      imports: [{ source: 'antigravity', root: '/private/antigravity/brain', enabled: true, state: 'ready', imported: 9, duplicate: 0, skipped: 3, unsupported: 0, failed: 0 }],
      collectors: [{ id: 'dragon-id', label: 'The Dragon', state: 'synced', covered_sources: ['antigravity'], progress: [{ source: 'antigravity', state: 'ready', imported: 9, duplicate: 0, skipped: 3, unsupported: 0, failed: 0 }] }],
    },
  });
  let html = d.run('usageCollectionHTML()');
  assert.ok(html.includes('Antigravity history'));
  assert.ok(html.includes('/private/antigravity/brain'));
  assert.ok(d.run('usageFactsHTML()').includes('Claude Code, Codex and Antigravity history'));
  d.run('Usage.status.imports = []');
  html = d.run('usageCollectionHTML()');
  assert.ok(html.includes('data-usage-import="antigravity"'));
  assert.ok(html.includes('/path/to/antigravity/brain'));
  d.run('S.private = true');
  html = d.run('usageCollectionHTML()');
  assert.ok(!html.includes('/path/to/antigravity/brain'));
});

test('the usage history displays T3 Code live status and t3_code source label', () => {
  const d = dashboard();
  d.seed({
    loaded: true,
    summary: { combined: { totals: {}, trend: [], breakdowns: {} }, facets: {} },
    status: {
      health: { state: 'healthy' },
      imports: [],
      collectors: [{
        id: 'dragon-id',
        label: 'The Dragon',
        state: 'synced',
        covered_sources: ['t3_code'],
        progress: [],
        live: [{ source: 't3_code', active: 2, turns: 14, reported_at_ms: Date.now() - 5000 }],
      }],
    },
  });
  const html = d.run('usageCollectionHTML()');
  assert.ok(html.includes('T3 Code live · 2 active · 14 turns'));
  assert.ok(html.includes('>T3 Code<'));
});

test('usageOpenClient lands on this month with that client selected, in memory, and masks its name in privacy mode', () => {
  const d = dashboard();
  d.run(`S.config = { values: { 'named-clients': [{ id: 'laptop-secret', label: 'Secret Laptop', key: 'fbx_secret' }] } }`);
  d.seed({
    loaded: true, preset: '365', period: 'month', dim: 'account',
    filters: { provider: 'anthropic', model: 'claude-opus-5-5', account: 'a1', client: '', entrypoint: 'cli' },
    summary: { combined: { totals: {}, trend: [], breakdowns: {} }, facets: {} },
  });

  // This month so far, with every other selection gone and the split on models.
  d.run(`usageOpenClient('laptop-secret', 'month', new Date(2026, 11, 19, 12, 0, 0))`);
  assert.deepEqual(JSON.parse(d.run('JSON.stringify(Usage.filters)')), { provider: '', model: '', account: '', client: 'laptop-secret', entrypoint: '' });
  assert.equal(d.run('Usage.preset'), 'month');
  assert.deepEqual(JSON.parse(d.run('JSON.stringify(Usage.range)')), { start: '2026-12-01', through: '2026-12-19', end: '2026-12-20' });
  assert.equal(d.run('Usage.dim'), 'model');
  assert.equal(d.run('Usage.period'), '');
  assert.equal(d.run('Usage.loaded'), false);
  assert.equal(d.run('Usage.summary'), null);
  assert.ok(d.run('usageHeadHTML()').includes('Secret Laptop'), 'resolves named client label while summary loads');

  // Privacy mode hides client label and ID in the chip.
  d.run('S.private = true');
  const hiddenHead = d.run('usageHeadHTML()');
  assert.ok(!hiddenHead.includes('Secret Laptop') && !hiddenHead.includes('laptop-secret'));
  assert.ok(hiddenHead.includes('••••••'));

  // The first of the month is still this month; a daily scope is today.
  d.run(`usageOpenClient('laptop-secret', 'month', new Date(2026, 11, 1, 9, 0, 0))`);
  assert.equal(d.run('Usage.preset'), 'month');
  assert.deepEqual(JSON.parse(d.run('JSON.stringify(Usage.range)')), { start: '2026-12-01', through: '2026-12-01', end: '2026-12-02' });
  d.run(`usageOpenClient('laptop-secret', 'day', new Date(2026, 11, 19, 12, 0, 0))`);
  assert.equal(d.run('Usage.preset'), '1');
  assert.deepEqual(JSON.parse(d.run('JSON.stringify(Usage.range)')), { start: '2026-12-19', through: '2026-12-19', end: '2026-12-20' });
});

test('"See spending" goes to Activity by itself, and only when its caller did not', async () => {
  const location = { hash: '#/clients/laptop' };
  const d = dashboard({ location, queueMicrotask, addEventListener() {}, setInterval() {}, document: { addEventListener() {} } });
  d.run(`S.route = 'clients'; usageOpenClient('laptop')`);
  await null;
  assert.equal(location.hash, '#/activity');
  location.hash = '#/clients';
  d.run(`usageOpenClient('laptop'); location.hash = '#/usage'`);
  await null;
  assert.equal(location.hash, '#/usage');
});

// A day in December, in the machine's own timezone, with a forecast for it.
const NOW = new Date(2026, 11, 27, 16, 20).getTime();
class Clock extends Date {
  constructor(...args) { if (args.length) super(...args); else super(NOW); }
  static now() { return NOW; }
}
function forecast() {
  const start = new Date(2026, 11, 27).getTime();
  const hours = Array.from({ length: 24 }, (_, hour) => ({ hour, at_ms: start + hour * 3600e3, used: hour < 16 ? 1e9 : hour === 16 ? 0.5e9 : 0, usual: 1e9, ahead: hour > 16 ? 1e9 : hour === 16 ? 0.5e9 : 0 }));
  return { ready: true, reason: null, day: { date: '2026-12-27', kind: 'weekend', so_far: 16.5e9, likely: 24e9, low: 20e9, high: 28e9, usual: 24e9, hours },
    month: { month: '2026-12', so_far: 800e9, likely: 874.4e9, low: 850e9, high: 900e9, days: [{ date: '2026-12-27', ahead: 7.5e9 }, { date: '2026-12-28', ahead: 16e9 }, { date: '2026-12-31', ahead: 18e9 }] },
    clients: { ci: { so_far: 400e9, likely: 430e9 } } };
}
function forecastPage(preset) {
  const d = dashboard({ Date: Clock });
  const trend = [{ date: '2026-12-26', group: 'anthropic', observations: 3, estimated_cost_nanos: 9e9 }, { date: '2026-12-27', group: 'anthropic', observations: 8, estimated_cost_nanos: 16.5e9 }];
  d.context.S.forecast = forecast();
  d.seed({ loaded: true, preset, summary: { combined: { totals: { observations: 11, estimated_cost_nanos: 25.5e9 }, trend } } });
  d.run('if (Usage.preset !== "custom") Usage.range = usagePresetRange(Usage.preset)');
  return d;
}
const plain = (html) => html.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();

test('one sentence says where the period is heading', () => {
  assert.equal(plain(forecastPage('1').run('usageSentenceHTML(1)')), 'Likely about $24 by midnight, between $20 and $28.');
  assert.equal(plain(forecastPage('7').run('usageSentenceHTML(1)')), 'Today is likely to end at about $24.');
  assert.equal(plain(forecastPage('month').run('usageSentenceHTML(1)')), 'December is likely to end at about $874.');
  assert.equal(plain(forecastPage('365').run('usageSentenceHTML(1)')), 'December is likely to end at about $874.');
  // Without a forecast: how long to wait for one, or nothing.
  const d = forecastPage('month');
  d.run('S.forecast = { ready: false, reason: "history" }');
  assert.equal(plain(d.run('usageSentenceHTML(1)')), 'Forecasts start after three full days of use.');
  assert.match(d.run('usageCostHTML()'), /How the forecast works/);
  for (const none of ['{ ready: false, reason: "disabled" }', '{ ready: false, reason: "unavailable" }', 'null']) {
    d.run(`S.forecast = ${none}`);
    assert.equal(d.run('usageSentenceHTML(1)'), '');
    assert.doesNotMatch(d.run('usageCostHTML()'), /How the forecast works|forecast<\/div>/);
  }
  // A period that ended has no forecast.
  const past = forecastPage('custom');
  past.run('Usage.range = { start: "2026-12-01", end: "2026-12-11", through: "2026-12-10" }');
  assert.equal(past.run('usageSentenceHTML(1)'), '');
});

test('the bars show what is known, and the forecast on top of or after it', () => {
  const bars = (preset) => JSON.parse(forecastPage(preset).run('JSON.stringify(usageBars())'));
  const today = bars('1');
  assert.equal(today.length, 24);
  assert.deepEqual([today[3].cost, today[3].ahead], [1e9, 0]);
  assert.deepEqual([today[16].cost, today[16].ahead, today[16].now], [0.5e9, 0.5e9, true], 'this hour has both');
  assert.deepEqual([today[20].cost, today[20].ahead, today[20].later], [0, 1e9, true]);
  const week = bars('7');
  assert.equal(week.length, 7);
  assert.deepEqual([week[6].name, week[6].cost, week[6].ahead], ['Today', 16.5e9, 7.5e9]);
  assert.equal(week[5].name, 'Sat 26 Dec');
  const month = bars('month');
  assert.equal(month.length, 31, 'the days to come are there too');
  assert.deepEqual([month[26].ahead, month[27].ahead, month[30].ahead], [7.5e9, 16e9, 18e9]);
  const year = bars('365');
  assert.equal(year.length, 12);
  assert.deepEqual([year[11].name, year[11].cost, year[11].ahead], ['December 2026', 25.5e9, 874.4e9 - 800e9]);
  assert.equal(year[0].name, 'January 2026');
});

test('a bar reads out what it knows, whole or in part', () => {
  const d = forecastPage('7');
  const say = (bar) => plain(d.run(`usageBarHTML(${JSON.stringify(bar)})`));
  assert.equal(say({ name: 'Sat 26 Dec', cost: 9e9, ahead: 0, calls: 3, unpriced: 0 }), 'Sat 26 Dec $9.00 3 calls');
  assert.equal(say({ name: 'Sat 26 Dec', cost: 9e9, ahead: 0, calls: 3, unpriced: 1 }), 'Sat 26 Dec $9.00 3 calls 1 without a price');
  assert.equal(say({ name: 'Sat 26 Dec', cost: 0, ahead: 0, calls: 1, unpriced: 1 }), 'Sat 26 Dec No known price 1 call');
  assert.equal(say({ name: 'Today', cost: 16.5e9, ahead: 7.5e9, now: true, calls: 8 }), 'Today $16.50 likely $24 in the end 8 calls');
  assert.equal(say({ name: '19:00', cost: 0, ahead: 0.71e9, later: true }), '19:00 likely $0.71');
  assert.equal(say({ name: '19:00', cost: 0, ahead: 0, later: true }), '19:00 Still to come');
  assert.equal(say({ name: 'Today', cost: 16e9, part: 4e9, ahead: 0, calls: 2 }), 'Today $4.00 of $16.00 2 calls');
  const html = d.run('usageColumnsHTML()');
  assert.match(html, /tabindex="0" role="img" aria-label="Cost by day\. Highest: Today, \$16\.50\. The arrow keys read out each bar\."/);
  assert.match(html, /used<i class="k2"><\/i>forecast/);
});

test('a selection stays through every split, beside the whole it is a part of', async () => {
  const row = (id, cost, observations = 10) => ({ id, provider: 'anthropic', observations, estimated_cost_nanos: cost });
  const page = (total, breakdowns, trend) => ({ combined: { totals: { observations: 20, estimated_cost_nanos: total }, trend, breakdowns }, facets: { clients: [{ id: 'ci', label: 'CI runner' }] } });
  const day = (cost) => [{ date: '2026-12-26', group: 'anthropic', observations: 4, estimated_cost_nanos: cost }];
  const whole = page(800e9, { client: [row('ci', 400e9), row('mac', 400e9)], model: [row('opus', 800e9)] }, day(8e9));
  const part = page(400e9, { client: [row('ci', 400e9)], model: [row('opus', 400e9)] }, day(2e9));
  const asked = [];
  const d = dashboard({ Date: Clock, api: async (endpoint) => { asked.push(endpoint); return endpoint.startsWith('/usage/dashboard') ? (endpoint.includes('client=ci') ? part : whole) : {}; } });
  d.context.S.forecast = forecast();
  d.seed({ loaded: true, preset: 'month', dim: 'client', summary: whole });
  d.run('Usage.range = usagePresetRange("month"); usageRender = () => {}');
  const loading = d.run('usageSetFilters({ client: "ci" })');
  assert.equal(d.run('Usage.base === null'), false, 'the whole is kept, not asked for first');
  await loading;
  assert.ok(asked.some((e) => e.startsWith('/usage/dashboard') && !e.includes('client=')), 'and refreshed with it');
  assert.equal(plain(d.run('usageSentenceHTML(400e9)')), '50% of $800.00. Likely about $430 by the end of December.');
  let html = d.run('usageWhereHTML()');
  assert.match(html, /mac/, 'the other clients stay to choose from');
  assert.match(html, /u-row on" data-usage-act="filter-row" data-index="0" aria-pressed="true"/);
  html = d.run('Usage.dim = "model"; usageWhereHTML()');
  assert.match(html, /\$400\.00/, 'another split shows what the selection was made of');
  assert.match(d.run('usageHeadHTML()'), /<span>Only<\/span> <span data-no-i18n>CI runner<\/span>/);
  const bar = JSON.parse(d.run('JSON.stringify(usageBars()[25])'));
  assert.deepEqual([bar.cost, bar.part, bar.ahead], [8e9, 2e9, 0]);
  // Letting go shows the whole again at once.
  asked.length = 0;
  const back = d.run('usageSetFilters({ client: "" })');
  assert.equal(d.run('Usage.summary.combined.totals.estimated_cost_nanos'), 800e9);
  assert.equal(d.run('Usage.base'), null);
  await back;
  assert.ok(asked.every((e) => !e.includes('client=')));
});

test('a day’s hours are read one at a time, once each, only where the forecast does not say', async () => {
  const hours = [];
  let open = 0, most = 0;
  const api = async (endpoint) => {
    if (/start=\d{4}-\d\d-\d\dT/.test(endpoint)) hours.push(new URLSearchParams(endpoint.split('?')[1]));
    most = Math.max(most, ++open); await null; open--;
    return { combined: { totals: { observations: 2, estimated_cost_nanos: 0.25e9 }, trend: [] } };
  };
  const d = dashboard({ Date: Clock, api });
  d.context.S.forecast = forecast();
  d.seed({ loaded: true, preset: '1', summary: { combined: { totals: {}, trend: [] } } });
  d.run('Usage.range = usagePresetRange("1"); usageRender = () => {}');
  await d.run('usageReadHours(Usage.sequence)');
  assert.equal(hours.length, 0, 'the forecast has today’s hours');
  // Something selected: the forecast knows only the whole.
  d.run('Usage.filters.model = "opus"');
  await d.run('usageReadHours(Usage.sequence)');
  assert.equal(hours.length, 17, 'midnight up to now');
  assert.equal(most, 1, 'never two at a time');
  assert.equal(hours[0].get('model'), 'opus');
  assert.equal(Date.parse(hours[0].get('end')) - Date.parse(hours[0].get('start')), 3600e3);
  const bar = JSON.parse(d.run('JSON.stringify(usageBars()[3])'));
  assert.deepEqual([bar.cost, bar.part, bar.calls], [1e9, 0.25e9, 2]);
  hours.length = 0;
  await d.run('usageReadHours(Usage.sequence)');
  assert.ok(hours.length <= 4, 'only the last few hours can still change');
  // No forecast yet (the first days): today by the hour all the same.
  d.run('Usage.filters.model = ""; S.forecast = { ready: false, reason: "history" }; Usage.hours = null');
  assert.equal(d.run('usageBars()'), null);
  hours.length = 0;
  await d.run('usageReadHours(Usage.sequence)');
  assert.equal(hours.length, 17);
  assert.equal(d.run('usageBars()[3].cost'), 0.25e9);
});

test('what stops the counting is said on the page, with the way to it', () => {
  const d = dashboard();
  d.seed({ status: { health: { state: 'error' } } });
  assert.match(d.run('usageNoticesHTML()'), /Usage isn’t being recorded\. Requests still work\.[\s\S]*data-usage-act="open-collection"/);
  d.seed({ status: { health: { state: 'degraded', dropped: 3 } } });
  assert.match(d.run('usageNoticesHTML()'), /not everything could be recorded/);
  // An unclean stop in the past is no news every day: it is told with what the numbers count.
  d.seed({ status: { health: { state: 'degraded', dropped: 0, recovery_warning: 'Previous unclosed writer sessions' } } });
  assert.equal(d.run('usageNoticesHTML()').trim(), '');
  assert.match(d.run('usageFactsHTML()'), /once stopped without warning/);
  d.seed({ status: { health: { state: 'healthy' }, collectors: [{ id: 'x', label: 'Laptop', state: 'offline', covered_sources: ['codex'] }] } });
  assert.match(d.run('usageNoticesHTML()'), /Laptop has not synced yet, so its recent Codex history may be missing/);
  d.seed({ status: { health: { state: 'disabled' } }, error: 'Usage analytics is disabled' });
  const off = d.run('usageNoticesHTML()');
  assert.match(off, /Usage history is switched off/);
  assert.doesNotMatch(off, /role="alert"/);
  d.seed({ status: { health: { state: 'healthy' } }, error: '' });
  assert.equal(d.run('usageNoticesHTML()').trim(), '');
});

test('past recording issues keep their own counts and date beside live recording health', () => {
  const d = dashboard();
  const started = Date.parse('2026-11-13T23:15:00Z');
  const health = {
    state: 'healthy', dropped: 0, rejected: 0, writer_errors: 0,
    historical_gap: { dropped: 4, rejected: 0, writer_errors: 1 }, last_gap_session_started_at_ms: started,
  };
  d.seed({ timezone: 'Europe/Amsterdam', status: { health } });
  let html = d.run('usageCollectionHTML()');
  assert.match(html, /dot ok.*Healthy/);
  assert.match(html, /Past recording issues[\s\S]*4 records dropped[\s\S]*1 write error</);
  assert.ok(html.includes('Last affected session started ' + helpers.timeText(started, 'Europe/Amsterdam', 'timestamp')));
  assert.doesNotMatch(html, /notice warn|Everything is recorded|0 records rejected/);
  assert.equal(d.run('usageNoticesHTML()').trim(), '');
  for (const key of ['dropped', 'rejected', 'writer_errors']) {
    d.seed({ status: { health: { ...health, state: 'degraded', [key]: 1 } } });
    assert.match(d.run('usageNoticesHTML()'), /Some usage may be missing/);
    assert.match(d.run('usageCollectionHTML()'), /dot warn[\s\S]*Past recording issues/);
  }
  // An older server may only send counters. Keep recovery warnings separate.
  d.seed({ status: { health: { state: 'degraded', recovery_warning: 'unclosed', historical_gap: { rejected: 1 } } } });
  html = d.run('usageCollectionHTML()');
  assert.match(html, /notice warn[\s\S]*concurrent writer[\s\S]*1 record rejected/);
  assert.doesNotMatch(html, /Last affected session|Invalid Date/);
});

test('the usage history repaints itself wherever it is, but not under someone typing', () => {
  const input = { matches: (s) => s === 'input', closest: () => null, dataset: {} };
  const box = { html: '', writes: 0, contains: (el) => el === input, querySelector: () => null, get innerHTML() { return this.html; }, set innerHTML(v) { this.html = v; this.writes++; } };
  const document = { activeElement: null, addEventListener() {}, querySelectorAll: (s) => (s === '[data-usage-collection]' ? [box] : []), querySelector: () => null };
  const d = dashboard({ document, addEventListener() {}, setInterval() {} });
  d.seed({ status: { health: { state: 'healthy' }, collectors: [], imports: [] } });
  d.run('usagePaintCollection()');
  assert.equal(box.writes, 1);
  d.run('usagePaintCollection()');
  assert.equal(box.writes, 1, 'nothing changed');
  document.activeElement = input;
  d.run('Usage.status = { health: { state: "degraded" } }; usagePaintCollection()');
  assert.equal(box.writes, 1, 'a reading that arrives waits');
  d.run('usagePaintCollection(true)');
  assert.equal(box.writes, 2, 'what they asked for does not');
  assert.match(box.html, /Not everything could be recorded/);
});

test('Codex active and archived folders have independent opt-ins, drafts and private fields', () => {
  const d = dashboard();
  d.seed({ status: { imports: [], import_candidates: ['sessions', 'archived_sessions'].map(kind => ({ source: 'codex', kind, root: '/home/me/.codex/' + kind })) } });
  const html = () => d.run('usageImportHTML("codex")');
  assert.equal((html().match(/data-usage-import="codex"/g) || []).length, 2);
  assert.match(html(), /value="\/home\/me\/.codex\/sessions"/);
  assert.match(html(), /value="\/home\/me\/.codex\/archived_sessions"/);
  d.run('Usage.status.imports.push({source:"codex",root:"/other/sessions",enabled:true})');
  assert.equal((html().match(/data-usage-import="codex"/g) || []).length, 1);
  assert.match(html(), /value="\/other\/archived_sessions"/);
  d.seed({ status: { imports: [{ source: 'codex', root: 'C:\\Users\\maya\\.codex\\sessions', enabled: true }] } });
  assert.ok(html().includes('value="C:\\Users\\maya\\.codex\\archived_sessions"'));
  d.run('Usage.roots.archived_sessions = "/draft/archive"');
  assert.match(html(), /value="\/draft\/archive"/);
  d.run('S.private = true');
  assert.doesNotMatch(html(), /\/draft|\/other|\/home|maya/);
  d.run('Usage.status.imports.push({source:"codex",root:"/other/archived_sessions",enabled:false})');
  assert.match(html(), /Codex archive/);
  assert.match(html(), /entire archive/);
  assert.match(html(), /Use another folder/);
  assert.match(html(), /data-root-key="archived_sessions"/);
  assert.doesNotMatch(html(), /data-root-key="sessions"|maya|draft/);
  d.run('Usage.status.imports[1].enabled = true');
  assert.doesNotMatch(html(), /data-usage-import=/);
  d.run('Usage.status.imports[0].enabled = false');
  assert.match(html(), /data-root-key="sessions"/);
  assert.doesNotMatch(html(), /data-root-key="archived_sessions"/);
});

test('a configured Codex home already covers the archive, including custom homes', () => {
  const d = dashboard();
  for (const root of ['/home/me/.codex/', '/custom/codex']) {
    d.seed({ status: { imports: [{source: 'codex', root, enabled: true}], import_candidates: [{source: 'codex', kind: 'sessions', root: '/custom/codex/sessions'}] } });
    const html = d.run('usageImportHTML("codex")');
    assert.match(html, /also includes archived sessions/);
    assert.doesNotMatch(html, /data-usage-import=/);
    d.run('Usage.status.imports[0].enabled = false');
    assert.equal((d.run('usageImportHTML("codex")').match(/data-usage-import=/g) || []).length, 2);
  }
});

test('cost comparisons show priced zero, partial coverage and unavailable estimates separately', () => {
  const d = dashboard();
  d.seed({ summary: { combined: {} }, costDetails: { calls: 5, cache_savings_nanos: 8_500_000_000, cache_calls: 3, speed_premium_nanos: 0, speed_calls: 5 } });
  assert.doesNotMatch(d.run('USAGE_PARTS.costDetails()'), /\$8\.50/);
  d.run('Usage.folds.add("costDetails")');
  let html = d.run('USAGE_PARTS.costDetails()');
  assert.match(html, /Cache savings<.*\$8\.50.*3 of 5 calls/);
  assert.match(html, /Speed premium<.*\$0\.00.*Fast and Ultrafast/);
  assert.match(html, /kept only as totals/);
  d.seed({ costDetails: { calls: 5, cache_savings_nanos: null, cache_calls: 0, speed_premium_nanos: null, speed_calls: 0 } });
  html = d.run('USAGE_PARTS.costDetails()');
  assert.equal((html.match(/Unavailable/g) || []).length, 2);
  assert.doesNotMatch(html, /\$0\.00/);
  d.seed({ costDetails: { calls: 0 } });
  assert.match(d.run('USAGE_PARTS.costDetails()'), /No records match these filters/);
});

test('saved prices load on demand, follow filters and ignore a late answer after closing', async () => {
  const pending = pendingApi(true);
  const d = dashboard({ api: pending.api });
  d.seed({ summary: { combined: {} } });
  d.run('usageFoldOpen("costDetails", true)');
  assert.equal(pending.calls.length, 1);
  assert.match(pending.calls[0].endpoint, /^\/usage\/cost-details\?start=/);
  assert.match(d.run('usageCostDetailsHTML()'), /Comparing saved prices/);
  const update = d.run('usageSetFilters({model: "gpt-6.1-sol"})');
  assert.ok(pending.calls[0].signal.aborted);
  for (const call of pending.calls.slice(1)) call.resolve({ combined: {} });
  await update;
  const filtered = pending.calls.at(-1);
  assert.match(filtered.endpoint, /^\/usage\/cost-details\?.*model=gpt-6.1-sol/);
  filtered.resolve({ calls: 1, cache_savings_nanos: 2_000_000_000, cache_calls: 1, speed_premium_nanos: 0, speed_calls: 1 });
  await new Promise(setImmediate);
  pending.calls[0].resolve({ calls: 99 });
  await new Promise(setImmediate);
  assert.match(d.run('usageCostDetailsHTML()'), /\$2\.00/);
  d.run('usageFoldOpen("costDetails", false); usageFoldOpen("costDetails", true); usageFoldOpen("costDetails", false)');
  const closed = pending.calls.at(-1);
  assert.ok(closed.signal.aborted);
  closed.resolve({ calls: 4 });
  await new Promise(setImmediate);
  assert.equal(d.run('Usage.costDetails'), null);
  d.run('usageFoldOpen("costDetails", true)');
  pending.calls.at(-1).reject(new Error('private database details'));
  await new Promise(setImmediate);
  const error = d.run('usageCostDetailsHTML()');
  assert.match(error, /Couldn’t load cost details/);
  assert.match(error, /data-usage-act="refresh-costs"/);
  assert.doesNotMatch(error, /private database details|\$2\.00/);
});

test('automatic refresh keeps cost figures in place and an open section scans at most every five minutes', async () => {
  let scans = 0;
  const d = dashboard({ api: async (url) => {
    if (!url.startsWith('/usage/cost-details')) return { combined: {} };
    scans++;
    return { calls: 1, cache_savings_nanos: scans * 1e9, cache_calls: 1, speed_premium_nanos: 0, speed_calls: 1 };
  } });
  d.run('Usage.folds.add("costDetails")');
  await d.run('usageLoad()');
  assert.equal(scans, 1);
  const automatic = d.run('usageLoad(true)');
  assert.match(d.run('usageCostDetailsHTML()'), /\$1\.00/);
  await automatic;
  assert.equal(scans, 1);
  d.run('Usage.costUpdated -= 301000');
  const due = d.run('usageLoad(true)');
  assert.match(d.run('usageCostDetailsHTML()'), /\$1\.00/);
  await due;
  assert.equal(scans, 2);
  assert.match(d.run('usageCostDetailsHTML()'), /\$2\.00/);
  await d.run('usageLoad()');
  assert.equal(scans, 3);
  const changed = d.run('Usage.range = UsageTools.range(7); usageLoad(true)');
  assert.equal(d.run('Usage.costDetails'), null);
  await changed;
  assert.equal(scans, 4);
});

test('automatic refresh restarts an unfinished comparison even when the previous result was recent', async () => {
  const pending = pendingApi(true);
  const d = dashboard({ api: (url, opts) => url.startsWith('/usage/cost-details')
    ? pending.api(url, opts) : Promise.resolve({ combined: {} }) });
  d.run('Usage.folds.add("costDetails")');
  await d.run('usageLoad()');
  const data = { calls: 1, cache_savings_nanos: 1e9, cache_calls: 1, speed_premium_nanos: 0, speed_calls: 1 };
  pending.calls[0].resolve(data);
  await new Promise(setImmediate);
  assert.match(d.run('usageCostDetailsHTML()'), /\$1\.00/);
  await d.run('usageSetFilters({model: "gpt-6.1-sol"})');
  const filtered = pending.calls[1];
  assert.match(filtered.endpoint, /model=gpt-6.1-sol/);
  await d.run('usageLoad(true)');
  assert.ok(filtered.signal.aborted);
  assert.match(d.run('usageCostDetailsHTML()'), /Comparing saved prices/);
  assert.equal(pending.calls[2].endpoint, filtered.endpoint);
  pending.calls[2].resolve({ ...data, cache_savings_nanos: 2e9 });
  filtered.resolve(data);
  await new Promise(setImmediate);
  assert.match(d.run('usageCostDetailsHTML()'), /\$2\.00/);
});

test('clearing the last filter does not announce a comparison failure before loading', async () => {
  const d = dashboard({ api: async url => url.startsWith('/usage/cost-details') ? { calls: 0 } : { combined: {} } });
  d.run('Usage.folds.add("costDetails"); Usage.filters.model = "gpt-6.1-sol"; Usage.base = { combined: {} }');
  d.run('const announcements = []; usageRender = () => announcements.push(USAGE_PARTS.costDetails())');
  await d.run('usageSetFilters({model: ""})');
  const rendered = d.run('announcements.join(" ")');
  assert.match(rendered, /Comparing saved prices/);
  assert.doesNotMatch(rendered, /Couldn’t load cost details/);
});

test('returning to Activity with the cost section open starts without a false failure', async () => {
  const d = dashboard({ api: async url => url.startsWith('/usage/cost-details') ? { calls: 0 } : { combined: {} } });
  d.run('Usage.folds.add("costDetails")');
  await d.run('usageLoad()');
  assert.match(d.run('usageHTML()'), /No records match/);
  d.run('usageSuspendReads()');
  // The page builds its initial markup before bindUsage starts the next read.
  const returning = d.run('usageHTML()');
  assert.doesNotMatch(returning, /Couldn’t load cost details/);
  assert.match(returning, /Comparing saved prices/);
  d.run('bindUsage()');
  await new Promise(setImmediate);
  assert.match(d.run('usageHTML()'), /No records match/);
});

test('after a failed comparison the timer announces loading only when a retry is due', async () => {
  let scans = 0;
  const d = dashboard({ api: async url => {
    if (!url.startsWith('/usage/cost-details')) return { combined: {} };
    if (++scans === 1) throw new Error('timeout');
    return { calls: 0 };
  } });
  d.run('Usage.folds.add("costDetails")');
  await d.run('usageLoad()');
  const failed = d.run('usageCostDetailsHTML()');
  assert.match(failed, /Couldn’t load cost details/);
  const tick = d.run('usageLoad(true)');
  assert.equal(d.run('usageCostDetailsHTML()'), failed, 'the timer leaves the live region alone');
  await tick;
  assert.equal(scans, 1);
  d.run('Usage.costUpdated -= 301000');
  const retry = d.run('usageLoad(true)');
  assert.match(d.run('usageCostDetailsHTML()'), /Comparing saved prices/);
  await retry;
  assert.equal(scans, 2);
  assert.match(d.run('usageCostDetailsHTML()'), /No records match/);
});

test('a summary outage does not lose an interrupted comparison', async () => {
  let offline = false;
  const pending = pendingApi();
  const d = dashboard({ api: (url, opts) => {
    if (url.startsWith('/usage/cost-details')) return pending.api(url, opts);
    if (offline && url.startsWith('/usage/dashboard')) return Promise.reject(new Error('offline'));
    return Promise.resolve({ combined: {} });
  } });
  d.run('Usage.folds.add("costDetails")');
  await d.run('usageLoad()');
  pending.calls[0].resolve({ calls: 0 });
  await new Promise(setImmediate);
  await d.run('usageSetFilters({model: "gpt-6.1-sol"})');
  offline = true;
  await d.run('usageLoad(true)');
  assert.ok(pending.calls[1].signal.aborted);
  assert.equal(pending.calls.length, 2);
  offline = false;
  await d.run('usageLoad(true)');
  assert.equal(pending.calls.length, 3);
  assert.equal(pending.calls[2].endpoint, pending.calls[1].endpoint);
  pending.calls[2].resolve({ calls: 0 });
});
