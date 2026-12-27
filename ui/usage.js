'use strict';

// Activity, cost and speed: one figure, one chart with where it is heading, and one table
// of where it went. The numbers behind them are folded under it. Also the usage history's
// own panel (imports, collectors, database), which Settings links to. The requests half of
// Activity is in requests.js.

// Small shared helpers are exported for date, privacy and chart tests.
const UsageTools = (() => {
  const escape = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const date = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
  const shift = (value, days) => {
    if (!/^\d{4}-\d{2}-\d{2}$/.test(value)) throw new Error('Choose a valid date.');
    const [y, m, d] = value.split('-').map(Number);
    const at = new Date(Date.UTC(y, m - 1, d));
    if (at.toISOString().slice(0, 10) !== value) throw new Error('Choose a valid date.');
    at.setUTCDate(at.getUTCDate() + days);
    return at.toISOString().slice(0, 10);
  };
  const range = (days, now = new Date()) => {
    const today = date(now);
    return { start: shift(today, 1 - days), end: shift(today, 1), through: today };
  };
  // From the first of the month, `back` months ago, up to today.
  const monthRange = (back = 0, now = new Date()) => {
    const today = date(now);
    return { start: date(new Date(now.getFullYear(), now.getMonth() - back, 1)), end: shift(today, 1), through: today };
  };
  // The hours of a local day as the clock shows them, each with when it starts and ends:
  // 23 or 25 when the clocks change, one of them half when they change by half an hour.
  // The server cuts a day the same way (src/forecast/shape.rs).
  const hours = (day) => {
    const [y, m, d] = day.split('-').map(Number), end = new Date(y, m - 1, d + 1).getTime(), out = [];
    let shown = null;
    for (let at = new Date(y, m - 1, d).getTime(); at < end; at += 900e3) {
      const clock = new Date(at), hour = `${clock.getHours()} ${clock.getTimezoneOffset()}`;
      if (hour === shown) out.at(-1).end = at + 900e3; else out.push({ at, end: at + 900e3 });
      shown = hour;
    }
    return out;
  };
  // Every local calendar date from start (inclusive) to end (exclusive).
  const dates = (r) => {
    const out = [];
    for (let d = r.start; d < r.end && out.length < 3660; d = shift(d, 1)) out.push(d);
    return out;
  };
  const query = (r, filters, timezone) => {
    shift(r.start, 0); shift(r.end, 0);
    if (r.start >= r.end) throw new Error('The end date must be on or after the start date.');
    const q = new URLSearchParams({ start: r.start, end: r.end, timezone });
    for (const k of ['provider', 'model', 'account', 'client', 'entrypoint']) if (filters[k]) q.set(k, filters[k]);
    return q.toString();
  };
  const privateLabel = (value, hidden) => hidden && value != null && value !== '' ? '••••••' : String(value ?? 'Unknown');
  // Totals: cents above a dollar, four places below so small estimates stay visible.
  const currency = [2, 4].map((digits) => new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD', minimumFractionDigits: digits, maximumFractionDigits: digits }));
  const numbers = new Intl.NumberFormat('en-US');
  const count = (value) => value == null ? 'Unknown' : numbers.format(value);
  const dollars = (nanos) => {
    if (nanos == null || !Number.isFinite(Number(nanos))) return 'Unpriced';
    const v = Number(nanos) / 1e9, small = v !== 0 && Math.abs(v) < 1;
    return currency[small ? 1 : 0].format(v);
  };
  const compact = (v) => v == null || !Number.isFinite(Number(v)) ? 'Unknown' : v >= 1e9 ? `${(v / 1e9).toFixed(2)}B` : v >= 1e6 ? `${(v / 1e6).toFixed(1)}M` : v >= 1e3 ? `${(v / 1e3).toFixed(1)}k` : String(Math.round(v));

  // BY DAY series: the top five groups keep their own colour, the rest merge into Other.
  const OTHER = '\u0000other';
  const HUES = [30, 90, 150, 210, 270, 330];
  const chart = (trend, days, metric) => {
    const value = (r) => metric === 'calls' ? Number(r.observations || 0) : Number(r.estimated_cost_nanos || 0) / 1e9;
    const totals = new Map(), volumes = new Map();
    for (const r of trend || []) {
      const k = r.group ?? '';
      totals.set(k, (totals.get(k) || 0) + value(r));
      volumes.set(k, (volumes.get(k) || 0) + Number(r.observations || 0));
    }
    const ranked = [...totals.keys()].filter((k) => totals.get(k) > 0 || volumes.get(k) > 0).sort((a, b) => totals.get(b) - totals.get(a) || volumes.get(b) - volumes.get(a) || a.localeCompare(b));
    const shown = ranked.length > 6 ? ranked.slice(0, 5) : ranked;
    const keys = shown.concat(ranked.length > shown.length ? [OTHER] : []);
    // A light page needs darker tones for the same contrast.
    const light = typeof document !== 'undefined' && document.documentElement.dataset.shade === 'light';
    const colors = keys.map((k, i) => (k === OTHER ? (light ? '#a8a397' : '#57534b') : `oklch(${light ? 0.6 : 0.74} 0.09 ${HUES[i]})`));
    const index = new Map(days.map((d, i) => [d, i]));
    const groupIndex = new Map(shown.map((g, i) => [g, i]));
    const otherIndex = keys.indexOf(OTHER);
    const series = days.map((date) => ({ date, parts: keys.map(() => 0), groups: keys.map(() => ({ calls: 0, cost: 0, priced: false, unpriced: 0 })), total: 0, calls: 0, cost: 0, priced: false, unpriced: 0 }));
    for (const r of trend || []) {
      const day = series[index.get(r.date)];
      if (!day) continue;
      const g = r.group ?? '';
      const v = value(r), k = groupIndex.get(g) ?? otherIndex;
      if (k >= 0) {
        day.parts[k] += v;
        const group = day.groups[k];
        group.calls += Number(r.observations || 0);
        group.unpriced += Number(r.unpriced || 0);
        if (r.estimated_cost_nanos != null) { group.cost += Number(r.estimated_cost_nanos); group.priced = true; }
      }
      day.total += v;
      day.calls += Number(r.observations || 0);
      if (r.estimated_cost_nanos != null) { day.cost += Number(r.estimated_cost_nanos); day.priced = true; }
      day.unpriced += Number(r.unpriced || 0);
    }
    let peak = series.length - 1, max = 0;
    series.forEach((d, i) => {
      if (d.total > max) max = d.total;
      if (d.total > series[peak].total || d.total === series[peak].total && d.calls > series[peak].calls) peak = i;
    });
    return { keys, colors, series, peak, max, OTHER };
  };
  // Reuse each format in the page's current timezone. Keeping only the latest
  // timezone per style bounds the cache even when a caller changes timezones.
  const timeStyles = {
    date: ['en-CA', { year: 'numeric', month: '2-digit', day: '2-digit' }],
    timestamp: [undefined, { year: 'numeric', month: 'numeric', day: 'numeric', hour: 'numeric', minute: 'numeric', second: 'numeric', hourCycle: 'h23' }],
    clock: ['en-GB', { hour: 'numeric', minute: 'numeric', second: 'numeric', hour12: false }],
    weekday: ['en-GB', { weekday: 'short', hour: '2-digit', minute: '2-digit', hour12: false }],
    hourMinute: ['en-GB', { hour: '2-digit', minute: '2-digit', hour12: false }],
    weekdayName: ['en-GB', { weekday: 'short' }],
    monthDay: ['en-US', { month: 'short', day: 'numeric' }],
    dayDate: ['en-GB', { weekday: 'short', day: 'numeric', month: 'short' }],
    reset: ['en-GB', { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false, timeZoneName: 'short' }],
  };
  const timeFormats = new Map();
  const timeFormat = (style, timezone) => {
    let cached = timeFormats.get(style);
    if (!cached || cached.timezone !== timezone) {
      const [locale, options] = timeStyles[style];
      cached = { timezone, formatter: new Intl.DateTimeFormat(locale, { ...options, timeZone: timezone }) };
      timeFormats.set(style, cached);
    }
    return cached.formatter;
  };
  const timeText = (value, timezone, style, invalid = 'Invalid Date') => {
    const at = new Date(value);
    return Number.isFinite(at.getTime()) ? timeFormat(style, timezone).format(at) : invalid;
  };
  // Read the browser's current zone at render/timer boundaries, rather than
  // constructing a default formatter for every request row or meter tooltip.
  let localTimezone = null;
  const refreshLocalTimezone = () => {
    const timezone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    const changed = timezone !== localTimezone;
    localTimezone = timezone;
    return changed;
  };
  const localTimeText = (value, style) => {
    if (localTimezone === null) refreshLocalTimezone();
    return timeText(value, localTimezone, style);
  };
  // Local calendar date of an instant in the page's timezone.
  const localDate = (ms, timezone) => timeFormat('date', timezone).format(new Date(ms));
  const beforeProxy = (day, firstProxyMs, timezone) => firstProxyMs != null && Number.isFinite(Number(firstProxyMs)) && day < localDate(Number(firstProxyMs), timezone);
  // Sizes in decimal units, as the server's messages: "512 B", "3.4 MB", "128 MB", "1.2 GB".
  const bytes = (v) => {
    const n = Math.max(0, Number(v) || 0);
    const [div, unit] = n >= 1e9 ? [1e9, 'GB'] : n >= 1e6 ? [1e6, 'MB'] : n >= 1e3 ? [1e3, 'KB'] : [1, 'B'];
    const x = n / div;
    return `${unit === 'B' ? Math.round(x) : x < 10 ? x.toFixed(1).replace(/\.0$/, '') : Math.round(x)} ${unit}`;
  };
  const W = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'], M = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const parts = (iso) => { const at = new Date(`${iso}T00:00:00Z`); return { w: W[at.getUTCDay()], m: M[at.getUTCMonth()], d: at.getUTCDate(), y: at.getUTCFullYear(), monday: at.getUTCDay() === 1 }; };
  const dayLabel = (iso) => { const p = parts(iso); return `${p.w} ${p.m} ${p.d}`; };
  const shortDate = (iso) => { const p = parts(iso); return `${p.m} ${p.d}`; };
  // BY MONTH: the calendar months a range touches ("2026-10"), and the trend summed into them.
  const months = (days) => [...new Set(days.map((d) => d.slice(0, 7)))];
  const byMonth = (trend) => (trend || []).map((r) => ({ ...r, date: String(r.date).slice(0, 7) }));
  const monthLabel = (key) => { const p = parts(`${key}-01`); return `${p.m} ${p.y}`; };
  return { OTHER, escape, date, shift, range, monthRange, hours, dates, query, privateLabel, count, dollars, compact, chart, localDate, beforeProxy, timeText, localTimeText, refreshLocalTimezone, parts, dayLabel, shortDate, months, byMonth, monthLabel, bytes };
})();
if (typeof module !== 'undefined' && module.exports) module.exports = UsageTools;

const Usage = {
  preset: '1', range: UsageTools.range(1), timezone: Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC',
  filters: { provider: '', model: '', account: '', client: '', entrypoint: '' },
  stack: 'provider', metric: 'cost', period: '', hoverDay: null, dim: 'model', showAll: false, clientsAll: false,
  customError: '', folds: new Set(), bars: [], barAt: null,
  summary: null, status: null, shown: null, entrypoints: null, speed: null,
  costDetails: null, costQuery: null, costUpdated: 0, costPending: false,
  // While something is selected: the same period without it (the rest of each bar, and
  // the other rows to choose from).
  base: null, baseEntrypoints: null, baseSpeed: null,
  hours: null, // one day's cost by the hour, where the forecast doesn't say: { key, at, done }
  // Output speed: the provider chip, the sorted column, the charted models (key → colour slot) and the chart's metric.
  speedProvider: '', speedSort: 'rate', speedPicked: null, speedMetric: 'rate', speedAll: false,
  loading: false, loaded: false, error: '', actionError: '', busy: false,
  sequence: 0, credential: null, confirm: null, roots: {}, collectorDraft: '', rows: [],
};
const ux = UsageTools.escape;
const usageCount = UsageTools.count;
const usageSensitive = (value) => ux(UsageTools.privateLabel(value, S.private));
const usageSource = (source) => ({ proxy: 'Proxy', claude_code: 'Claude Code history', codex: 'Codex history', antigravity: 'Antigravity history', t3_code: 'T3 Code' }[source] || source || 'Unknown source');
const usageTime = (value) => value == null || value === 0 ? 'Not reported' : UsageTools.timeText(value, Usage.timezone, 'timestamp', 'Not reported');
const usageClock = (value) => value == null || value === 0 ? 'Not reported' : UsageTools.timeText(value, Usage.timezone, 'clock');
const usageButton = (act, label, extra = '', disabled = false, cls = 'btn') => `<button class="${cls}" type="button" data-usage-act="${act}" ${extra}${disabled || Usage.busy ? ' disabled' : ''}>${label}</button>`;
const usagePhone = () => typeof mob === 'function' && mob();
const usageCombined = () => Usage.summary?.combined || {};
// Usage records name providers by API vendor; the dashboard names them by account kind.
const USAGE_PROVIDER = { anthropic: 'claude', openai: 'codex', google: 'gemini' };
const usageProvKey = (id) => USAGE_PROVIDER[id] || id;
const usageProvName = (id) => id == null || id === '' ? 'Unknown provider' : typeof provName === 'function' ? provName({ provider: usageProvKey(id) }) : String(id);
const usageLogo = (provider, size = 16) => typeof logo === 'function' ? logo(usageProvKey(provider), null, null, size) : '';
const usageAccount = (id) => id != null && typeof accountById === 'function' ? accountById(id) : null;
const usageAccountName = (id, label) => {
  const a = usageAccount(id);
  if (a && typeof acctLabel === 'function') return ux(acctLabel(a));
  return id == null && !label ? 'No account reported' : usageSensitive(label || id);
};
const usageClientLabel = (id) => (Usage.summary?.facets?.clients || []).find((c) => c.id === id)?.label
  || (typeof S !== 'undefined' && (S.config?.values?.['named-clients'] || []).find((c) => c.id === id)?.label)
  || id;
const usageStack = (k) => k === UsageTools.OTHER ? 'Other' : Usage.stack === 'model' ? k || 'Unknown model' : usageProvName(k);
const usageDollarsShort = (v) => v >= 10 ? `$${Math.round(v).toLocaleString('en-US')}` : v > 0 ? `$${v.toFixed(2)}` : '$0';
const usageToday = () => UsageTools.date(new Date());
const usageFilters = () => Object.keys(Usage.filters).filter((k) => Usage.filters[k]);
const usageOneDay = () => Usage.range.start === Usage.range.through;
// One day is drawn by the hour, unless it is the first of This month: that shows the month.
const usageByHour = () => usageOneDay() && Usage.preset !== 'month';
const USAGE_PRESETS = [['1', 'Today'], ['7', '7 days'], ['month', 'This month'], ['365', '12 months'], ['custom', 'Choose dates']];
const usagePresetRange = (preset, now = new Date()) => (preset === 'month' ? UsageTools.monthRange(0, now) : preset === '365' ? UsageTools.monthRange(11, now) : UsageTools.range(Number(preset), now));
// Bars by month once a range spans more than a month: chosen, or by month past three.
const usagePeriod = (days = UsageTools.dates(Usage.range).length) => days <= 31 ? 'day' : Usage.period || (days > 92 ? 'month' : 'day');
// How far back the custom range reaches: the server reads ranges of up to 3660 days.
const USAGE_HISTORY_DAYS = 3650;
const usageBarLabel = (key) => key.length === 7 ? UsageTools.monthLabel(key) : UsageTools.dayLabel(key);
// The first local day whose individual records are still stored, when retention
// has deleted older ones and kept their totals; null otherwise.
const usageRecordsFrom = () => {
  const ms = usageCombined().summarized_before_ms;
  return ms == null || !Number.isFinite(Number(ms)) ? null : UsageTools.localDate(Number(ms), Usage.timezone);
};
const usageDayCost = (day) => day.priced ? UsageTools.dollars(day.cost) : day.calls ? 'Unpriced' : '$0.00';

// What both halves of Activity open with, and the way from one to the other.
const activityHeadHTML = (page) => `<div class="page-head activity-head"><div><h1 class="h-page">Activity</h1><p class="lead">${page === 'usage'
  ? 'What your use would have cost at API prices. This is an estimate, not a bill.' : 'The latest requests. Open one to see which account answered, and why.'}</p></div>
  <nav class="seg" aria-label="View">${[['usage', '#/activity', 'Cost and speed'], ['requests', '#/requests', 'Requests']].map(([id, href, label]) => `<a href="${href}"${id === page ? ' aria-current="page"' : ''}>${label}</a>`).join('')}</nav></div>`;
// Something the page is narrowed down to; pressing it takes that away again.
const onlyChipHTML = (attrs, what) => `<button class="only-chip" type="button" ${attrs} title="Show everything again"><span>Only</span> ${what} <span aria-hidden="true">×</span></button>`;

// The page is drawn once; after that each section is its own patch target (a
// display:contents wrapper, so the layout is unchanged) and repaints only when its
// markup changes. A read repaints the sections it feeds.
const USAGE_PARTS = {
  head: () => usageHeadHTML(),
  notices: () => usageNoticesHTML(),
  cost: () => (Usage.summary ? usageCostHTML() : Usage.loading || !Usage.loaded ? '<div class="u-wait" aria-busy="true" aria-label="Loading"><div class="skel"></div><div class="skel"></div></div>' : ''),
  where: () => (Usage.summary ? usageWhereHTML() : ''),
  tokens: () => (Usage.summary ? usageFold('tokens', 'Tokens and calls', usageTokensHTML) : ''),
  costDetails: () => (Usage.summary ? usageFold('costDetails', 'Cache savings and speed premiums', usageCostDetailsHTML) : ''),
  speed: () => (Usage.summary && Usage.speed ? usageFold('speed', 'Speed and first token', usageSpeedHTML) : ''),
  days: () => (Usage.summary && !usageOneDay() ? usageFold('days', 'Compare providers or models over time', () => `<div id="usage-chart" class="u-chart">${usageChartHTML()}</div>`) : ''),
  clients: () => (Usage.summary ? usageFold('clients', 'Clients and the models they used', usageClientsHTML) : ''),
  entrypoints: () => (Usage.summary && usageEntrypointData() ? usageFold('entrypoints', 'How Claude Code was started', usageEntrypointsHTML) : ''),
  facts: () => (Usage.summary ? usageFold('facts', 'What these numbers count', usageFactsHTML) : ''),
};
// Keep each section in place while the summary loads. Speed and entrypoints
// also need their own reads, which may finish before or after the summary.
const USAGE_NEEDS = { cost: 'summary', where: 'summary', tokens: 'summary', costDetails: 'summary', days: 'summary', clients: 'summary', facts: 'summary', speed: 'speed', entrypoints: 'entrypoints' };
// The numbers behind the page, folded. What is folded isn't worked out until it opens.
function usageFold(id, title, body) {
  const open = Usage.folds.has(id);
  return `<details class="fold" data-usage-fold="${id}"${open ? ' open' : ''}><summary>${title}</summary><div class="fold-body">${open ? body() : ''}</div></details>`;
}
function usageFoldOpen(id, open) {
  if (Usage.folds.has(id) === open) return;
  if (open) Usage.folds.add(id); else Usage.folds.delete(id);
  if (id === 'costDetails') {
    usageCancelRead(id);
    Usage.costDetails = null; Usage.costQuery = null; Usage.costPending = open;
    if (open && !Usage.loading) usageReadCosts(Usage.sequence);
  }
  usageRender(undefined, [id]);
}
// What a full render drew in each section, handed to the patcher by bindUsage.
let usageShell = null;
const usagePart = (name) => {
  const html = USAGE_PARTS[name]();
  if (usageShell) usageShell[name] = html;
  return `<div id="usage-part-${name}" style="display:contents">${html}</div>`;
};
function usageHTML() {
  usageShell = {};
  if (typeof loadForecast === 'function') loadForecast();
  return `<div class="activity-page usage-page">${activityHeadHTML('usage')}
    ${usagePart('head')}
    ${usagePart('notices')}
    <div id="usage-results" class="usage-results" aria-busy="${Usage.loading}">${usagePart('cost')}${usagePart('where')}
      <div class="u-more-parts">${['tokens', 'costDetails', 'speed', 'days', 'clients', 'entrypoints', 'facts'].map(usagePart).join('')}</div></div>
  </div>`;
}
// What is wrong, and what makes the figures too low.
function usageNoticesHTML() {
  const u = Usage, state = u.status?.health?.state;
  if (state === 'disabled') return `<div class="notice usage-message"><span class="grow">Usage history is switched off, so there is nothing to show here.</span><a class="btn sm" href="#/settings/usage">Open settings</a></div>`;
  const history = usageButton('open-collection', 'Open usage history', '', false, 'btn sm');
  // Records lost now deserve a warning; an unclean stop in the past is told under the numbers.
  const h = u.status?.health || {}, losing = Number(h.dropped || 0) + Number(h.rejected || 0) + Number(h.writer_errors || 0) > 0;
  const trouble = { error: 'Usage isn’t being recorded. Requests still work.', stopped: 'Usage isn’t being recorded. Requests still work.', degraded: losing && 'Some usage may be missing: not everything could be recorded.' }[state];
  const stale = usageStaleLine();
  return `${u.error ? `<div class="notice usage-message err" role="alert"><span class="grow">${S.private ? 'Usage could not be loaded. Try refreshing.' : ux(u.error)}</span>${usageButton('refresh', 'Retry', '', false, 'btn sm')}</div>` : ''}
    ${trouble ? `<div class="notice usage-message warn"><span class="grow">${trouble}</span>${history}</div>` : ''}
    ${stale ? `<div class="notice usage-message warn"><span class="grow">${stale}</span>${history}</div>` : ''}`;
}

function usageHealthDot() {
  const state = Usage.status?.health?.state;
  return !state || state === 'disabled' ? 'idle' : ['error', 'stopped'].includes(state) ? 'err' : state === 'degraded' ? 'warn' : 'ok';
}
const usageBoundary = () => {
  const r = Usage.range;
  return `<span title="${ux(`${r.start} 00:00 inclusive → ${r.end} 00:00 exclusive`)}">${ux(usageOneDay() ? UsageTools.dayLabel(r.through) : `${UsageTools.dayLabel(r.start)} – ${UsageTools.dayLabel(r.through)}`)}</span>`;
};
// What a filter selects, by name. An account says its service too: two can share an email.
function usageFilterName(k, v) {
  if (k === 'account') {
    const a = usageAccount(v);
    return `<span data-no-i18n>${usageAccountName(v)}</span>${a && typeof serviceName === 'function' ? ` <span>(${ux(serviceName(a))})</span>` : ''}`;
  }
  if (k === 'client') return `<span data-no-i18n>${usageSensitive(usageClientLabel(v))}</span>`;
  if (k === 'provider') return `<span>${ux(usageProvName(v))}</span>`;
  return `<span class="mono">${ux(v)}</span>`;
}
function usageHeadHTML() {
  const u = Usage, on = usageFilters();
  const presets = `<div class="seg u-range" role="group" aria-label="Period">${USAGE_PRESETS.map(([v, label]) => `<button type="button" data-usage-act="range" data-value="${v}" aria-pressed="${u.preset === v}">${v === 'custom' && typeof PHONE !== 'undefined' && PHONE.matches ? 'Dates' : label}</button>`).join('')}</div>`;
  const chips = on.map((k) => onlyChipHTML(`data-usage-act="clear-filter" data-value="${k}"`, usageFilterName(k, u.filters[k]))).join('');
  const today = usageToday(), min = UsageTools.shift(today, -USAGE_HISTORY_DAYS);
  const custom = u.preset === 'custom' ? `<form id="usage-range" class="u-custom"><label class="u-field"><span>From</span><input type="date" name="start" value="${ux(u.range.start)}" min="${min}" max="${today}" required></label><label class="u-field"><span>Through</span><input type="date" name="through" value="${ux(u.range.through)}" min="${min}" max="${today}" required></label><button class="btn" type="submit">Show</button>${usageButton('last-30', 'Last 30 days', '', false, 'linkbtn')}${u.customError ? `<span class="u-custom-err" role="alert">${ux(u.customError)}</span>` : ''}</form>` : '';
  return `<div class="u-head"><div class="u-tools">${presets}${chips ? `<div class="only-chips">${chips}${on.length > 1 ? usageButton('clear-filters', 'Show everything', '', false, 'linkbtn') : ''}</div>` : ''}</div>${custom}</div>`;
}

function usageCoverageLine(t) {
  const n = Number(t.observations || 0), unpriced = Number(t.unpriced || 0);
  const parts = [n ? `${(Math.floor((1 - unpriced / n) * 1000) / 10).toFixed(1)}% of calls priced` : 'No matching calls'];
  if (t.matched) parts.push(`${usageCount(t.matched)} matched across sources, counted once`);
  if (t.weak_identity) parts.push(`${usageCount(t.weak_identity)} history record${t.weak_identity === 1 ? '' : 's'} without a stable ID`);
  if (t.unpriced_reasons) {
    const labels = { missing_usage: 'missing usage', incomplete_usage: 'incomplete usage', invalid_usage: 'invalid usage', unknown_model: 'without a model rate', unsupported_pricing: 'with unsupported pricing' };
    let classified = 0;
    for (const [key, label] of Object.entries(labels)) {
      const count = Number(t.unpriced_reasons[key] || 0);
      classified += count;
      if (count) parts.push(`${usageCount(count)} ${label}`);
    }
    if (unpriced > classified) parts.push(`${usageCount(unpriced - classified)} unpriced`);
  } else {
    if (t.unpriced) parts.push(`${usageCount(t.unpriced)} unpriced`);
  }
  if (t.partial) parts.push(`${usageCount(t.partial)} partial`);
  if (!t.unpriced_reasons && t.missing_usage) parts.push(`${usageCount(t.missing_usage)} missing usage`);
  if (t.pricing_partial) parts.push(`${usageCount(t.pricing_partial)} with assumptions`);
  if (t.aggregation_overflow) parts.push('a total exceeds the supported range, amount unknown');
  return parts.join(' · ');
}
function usageStaleLine() {
  if (Usage.range.through !== usageToday()) return '';
  const stale = (Usage.status?.collectors || []).filter((c) => !c.revoked && c.state === 'offline');
  return stale.map((c) => {
    const sources = (c.covered_sources || []).map((s) => usageSource(s).replace(' history', '')).join(' and ') || 'imported';
    const since = c.last_sync_at_ms ? UsageTools.timeText(c.last_sync_at_ms, Usage.timezone, 'weekday').replace(',', '') : null;
    return `${usageSensitive(c.label || c.id)} has not synced ${since ? `since ${ux(since)}` : 'yet'}, so its recent ${ux(sources)} history may be missing`;
  }).join('. ');
}
function usageCacheLifetimes(tokens = {}) {
  const fields = [['write_5m', '5 min'], ['write_1h', '1 hr'], ['write_30m', '30 min'], ['write_12h', '12 hr']];
  const parts = fields.filter(([key]) => Number(tokens[key]) > 0).map(([key, label]) => `${usageCount(tokens[key])} (${label})`);
  const known = fields.reduce((sum, [key]) => sum + Number(tokens[key] || 0), 0);
  if (tokens.cache_write != null && Number(tokens.cache_write) > known) parts.push(`${usageCount(Number(tokens.cache_write) - known)} (lifetime unknown)`);
  if (!parts.length) return '';
  if (tokens.cache_write == null) parts.push('total unknown');
  return `Cache write lifetimes: ${parts.join(', ')}`;
}
// Money as people read it: two decimals, and the difference between nothing and no price.
const usageMoney = (nanos) => {
  if (nanos == null || !Number.isFinite(Number(nanos))) return 'No price';
  const v = Number(nanos) / 1e9;
  return v > 0 && v < 0.01 ? '<$0.01' : `$${v.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
};
// A forecast isn't exact to the cent, so it isn't written as if it were.
const usageAbout = (nanos) => usageDollarsShort(Number(nanos || 0) / 1e9);
const USAGE_MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];

// Where usage is heading, while it is about today and about everything (a forecast isn't
// made for one model or account).
function usageForecast() {
  const f = typeof S !== 'undefined' ? S.forecast : null;
  return f?.ready && f.day?.date === usageToday() ? f : null;
}
// The line beside the figure: what it is part of, or where it is heading.
function usageSentenceHTML(cost) {
  const u = Usage, on = usageFilters(), f = usageForecast(), month = USAGE_MONTHS[Number(usageToday().slice(5, 7)) - 1];
  if (on.length) {
    const whole = u.base?.combined?.totals?.estimated_cost_nanos;
    const share = Number(whole) > 0 && cost != null ? `<span>${usageCostShare({ estimated_cost_nanos: Number(cost) || 0 }, Number(whole))[1].replace('—', '0%')} of ${usageMoney(whole)}.</span>` : '';
    const c = on.length === 1 && on[0] === 'client' && u.preset === 'month' && f?.clients?.[u.filters.client];
    return `${share}${c && c.likely > c.so_far ? ` <span>Likely about ${usageAbout(c.likely)} by the end of ${month}.</span>` : ''}`;
  }
  if (u.range.through !== usageToday()) return '';
  if (!f) return typeof S !== 'undefined' && S.forecast?.reason === 'history' ? '<span>Forecasts start after three full days of use.</span>' : '';
  if (u.preset === '1') return `<span>Likely about ${usageAbout(f.day.likely)} by midnight, between ${usageAbout(f.day.low)} and ${usageAbout(f.day.high)}.</span>`;
  if ((u.preset === 'month' || u.preset === '365') && f.month) return `<span>${month} is likely to end at about ${usageAbout(f.month.likely)}.</span>`;
  return `<span>Today is likely to end at about ${usageAbout(f.day.likely)}.</span>`;
}
function usageCostHTML() {
  const t = usageCombined().totals || {}, cost = t.estimated_cost_nanos;
  const calls = Number(t.observations || 0), unpriced = Number(t.unpriced || 0);
  const figure = t.aggregation_overflow && cost == null ? 'Out of range' : cost == null && calls ? 'No known price' : usageMoney(cost ?? 0);
  const gap = unpriced ? `<p class="note u-gap${unpriced / Math.max(1, calls) >= 0.05 ? ' warn' : ''}"><span>${usageCount(unpriced)} of ${usageCount(calls)} calls have no known price and aren’t counted.</span> ${usageButton('show-facts', 'See why', '', false, 'linkbtn')}</p>` : '';
  // The amount a client's budget counts can be about another day or month than this page's.
  const clock = Usage.filters.client && typeof otherClock === 'function' && otherClock() ? '<p class="note">Days and months here go by the clock of this computer. Budgets go by the clock of the one Fusebox runs on, so the amount on Clients can differ.</p>' : '';
  const how = typeof S !== 'undefined' && (S.forecast?.ready || S.forecast?.reason === 'history') ? usageFold('how', 'How the forecast works', usageHowHTML) : '';
  return `<section class="u-cost" aria-label="Cost">
    <div class="u-sum"><p class="u-big">${ux(figure)}</p><div class="u-says"><p>${usageSentenceHTML(cost)}</p>${gap}${clock}</div></div>
    ${usageColumnsHTML()}
    ${how ? `<div class="u-how">${how}</div>` : ''}
  </section>`;
}
const usageHowHTML = () => `<div class="u-prose"><p>It takes what you used so far today. Then it adds what you usually use in the hours that are left, from your last seven days of the same kind: work days or weekend days.</p>
  <p>The later it gets, the more today’s own pace counts, so the forecast gets better during the day.</p>
  <p>A month adds up its days the same way. A limit uses the pace of its own period so far, and the same daily rhythm, up to its reset.</p>
  <p>A forecast appears after three full days of use. Work outside Fusebox makes it less exact.</p></div>`;

// ---------------------------------------------------------------- the chart

// Cost, calls and calls without a price for each day (or month) of a summary.
function usageByDate(summary, months) {
  const out = new Map();
  for (const r of summary?.combined?.trends?.provider || summary?.combined?.trend || []) {
    const key = months ? String(r.date).slice(0, 7) : r.date;
    if (!out.has(key)) out.set(key, { cost: 0, calls: 0, unpriced: 0 });
    const d = out.get(key);
    d.cost += Number(r.estimated_cost_nanos || 0); d.calls += Number(r.observations || 0); d.unpriced += Number(r.unpriced || 0);
  }
  return out;
}
// The shown day's hours: the forecast's own where it has them, up to the next one or midnight.
function usageDayHours() {
  const f = usageForecast(), day = Usage.range.start;
  if (!f || day !== usageToday()) return UsageTools.hours(day);
  const starts = f.day.hours.map((h) => h.at_ms), midnight = UsageTools.hours(day).at(-1).end;
  return starts.map((at, i) => ({ at, end: starts[i + 1] ?? midnight }));
}
const usageHoursKey = () => JSON.stringify([Usage.range.start, Usage.filters]);
const usageHourText = (at) => { const d = new Date(at); return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`; };
// The bars, each with what is known (`cost`), the selected part of it (`part`, while
// something is selected) and what is likely still to come (`ahead`). Null while a day's
// hours aren't known.
function usageBars() {
  const u = Usage, today = usageToday(), f = usageForecast(), some = usageFilters().length > 0;
  if (usageByHour()) {
    const known = f && u.range.start === today ? new Map(f.day.hours.map((h) => [h.at_ms, h])) : null;
    const read = u.hours?.key === usageHoursKey() ? u.hours : null;
    if (!known && !read?.done || some && read?.failed) return null;
    return usageDayHours().map(({ at, end }) => {
      const h = known?.get(at), r = read?.at.get(at), now = Date.now() >= at && Date.now() < end;
      const base = { key: usageHourText(at), name: usageHourText(at), now, later: at > Date.now(), calls: r?.calls, unpriced: r?.unpriced };
      if (!some) return { ...base, cost: Number(h ? h.used : r?.cost || 0), ahead: Number(h?.ahead || 0) };
      // Without the forecast's hours only the selected part of the day is known.
      return known ? { ...base, cost: Math.max(Number(h?.used || 0), r?.cost || 0), part: r?.cost || 0, ahead: 0 } : { ...base, cost: r?.cost || 0, ahead: 0 };
    });
  }
  const days = UsageTools.dates(u.range), months = days.length > 92;
  // This month shows its whole length: the days to come are where it is heading.
  const end = u.preset === 'month' ? UsageTools.shift(`${UsageTools.shift(`${today.slice(0, 7)}-28`, 4).slice(0, 7)}-01`, 0) : u.range.end;
  const keys = months ? UsageTools.months(days) : UsageTools.dates({ start: u.range.start, end });
  const whole = usageByDate(some && u.base ? u.base : u.summary, months), part = some && u.base ? usageByDate(u.summary, months) : null;
  const ahead = new Map();
  if (f && !some) {
    if (months) { if (f.month) ahead.set(f.month.month, f.month.likely - f.month.so_far); } else {
      if (u.preset === 'month') for (const d of f.month?.days || []) ahead.set(d.date, d.ahead);
      ahead.set(today, f.day.likely - f.day.so_far);
    }
  }
  return keys.map((key) => {
    const p = UsageTools.parts(months ? `${key}-01` : key), d = whole.get(key), now = key === (months ? today.slice(0, 7) : today);
    return { key, now, later: key > today, name: months ? `${USAGE_MONTHS[Number(key.slice(5)) - 1]} ${p.y}` : now ? 'Today' : `${p.w} ${p.d} ${p.m}`,
      cost: d?.cost || 0, calls: (part ? part.get(key) : d)?.calls || 0, unpriced: (part ? part.get(key) : d)?.unpriced || 0,
      ...(part ? { part: part.get(key)?.cost || 0 } : {}), ahead: Math.max(0, Number(ahead.get(key) || 0)) };
  });
}
// Which bars carry a name under them: enough to find your way, never touching.
function usageTicks(bars, unit) {
  const n = bars.length, phone = usagePhone(), now = bars.findIndex((b) => b.now);
  const text = (b, i) => {
    if (unit === 'hour') return b.key;
    if (unit === 'month') return UsageTools.parts(`${b.key}-01`).m + (i > 0 && b.key.endsWith('-01') && n <= 12 && !phone ? ` ${b.key.slice(0, 4)}` : '');
    if (b.now) return 'Today';
    const p = UsageTools.parts(b.key);
    return n <= 7 ? `${p.w} ${p.d}` : `${p.d} ${p.m}`;
  };
  const step = unit === 'hour' ? (phone ? 6 : 4) : n <= (phone ? 7 : 12) || unit === 'month' && n <= 12 ? 1 : Math.max(7, Math.ceil(n / (phone ? 4 : 8)));
  const room = Math.ceil(n / (phone ? 7 : 14));
  // By the clock: after it changed, 08:00 isn't the ninth bar any more.
  const onHour = (b, i) => b.key.endsWith(':00') && Number(b.key.slice(0, 2)) % step === 0 && bars[i - 1]?.key !== b.key;
  return bars.map((b, i) => ({ b, i })).filter(({ b, i }) => (unit === 'hour' ? onHour(b, i) : step === 1 ? i % step === 0 : b.now || (i % step === 0 && (now < 0 || Math.abs(i - now) > room))))
    .map(({ b, i }) => ({ at: (i + 0.5) / n * 100, edge: step === 1 ? '' : i === 0 ? 'lft' : i === n - 1 ? 'rgt' : '', text: text(b, i) }));
}
function usageColumnsHTML() {
  const bars = Usage.bars = usageBars() || [];
  if (!bars.length) return usageByHour() && !Usage.hours?.failed ? '<div class="u-cols-box" aria-busy="true"><div class="u-cols"></div><div class="u-xs"></div></div>' : '';
  const unit = usageByHour() ? 'hour' : bars[0].key.length === 7 ? 'month' : 'day', some = bars.some((b) => b.part != null);
  const max = Math.max(...bars.map((b) => b.cost + b.ahead)) * 1.04 || 1;
  const h = (v) => (v > 0 ? Math.max(0.8, v / max * 100) : 0).toFixed(2);
  const cols = bars.map((b) => `<span class="u-col">${b.ahead > 0 ? `<i class="go" style="height:${h(b.ahead)}%"></i>` : ''}${b.part != null
    ? `${b.cost - b.part > 0 ? `<i class="rest" style="height:${h(b.cost - b.part)}%"></i>` : ''}${b.part > 0 ? `<i class="sel" style="height:${h(b.part)}%"></i>` : ''}` : b.cost > 0 ? `<i style="height:${h(b.cost)}%"></i>` : ''}</span>`).join('');
  const top = bars.reduce((a, b) => (b.cost > a.cost ? b : a));
  const label = `Cost by ${unit}. ${top.cost > 0 ? `Highest: ${top.name}, ${usageMoney(top.cost)}. ` : ''}The arrow keys read out each bar.`;
  const legend = bars.some((b) => b.ahead > 0) ? '<i class="k1"></i>used<i class="k2"></i>forecast' : some ? '<i class="k3"></i>selected<i class="k4"></i>everything else' : '';
  return `<div class="u-cols-box"><div class="u-cols" tabindex="0" role="img" aria-label="${ux(label)}" data-usage-cols>${cols}</div>
    <div class="u-xs" aria-hidden="true">${usageTicks(bars, unit).map((x) => `<span class="${x.edge}" style="left:${x.at.toFixed(2)}%">${ux(x.text)}</span>`).join('')}</div>
    <div class="u-col-tip" role="status" hidden></div>${legend ? `<div class="lg">${legend}</div>` : ''}</div>`;
}
// What one bar says, in the parts a translation needs.
function usageBarHTML(b) {
  const parts = [`<b>${ux(b.name)}</b>`];
  if (b.part != null) parts.push(`<span>${usageMoney(b.part)} of ${usageMoney(b.cost)}</span>`);
  else if (b.later) { if (!b.ahead) parts.push('<span>Still to come</span>'); } else parts.push(`<span>${b.calls && b.unpriced >= b.calls ? 'No known price' : usageMoney(b.cost)}</span>`);
  if (b.ahead > 0) parts.push(`<span>${b.later ? `likely ${usageAbout(b.ahead)}` : `likely ${usageAbout(b.cost + b.ahead)} in the end`}</span>`);
  if (b.calls) parts.push(`<span class="dim">${usageCount(b.calls)} ${b.calls === 1 ? 'call' : 'calls'}</span>`);
  if (b.calls && b.unpriced && b.unpriced < b.calls) parts.push(`<span class="dim">${usageCount(b.unpriced)} without a price</span>`);
  return parts.join(' ');
}
// Points at a bar, by the pointer or the arrow keys; null lets go.
function usageBarAt(i) {
  const box = document.querySelector('.u-cols-box'), tip = box?.querySelector('.u-col-tip');
  Usage.barAt = i;
  if (!tip) return;
  box.querySelector('.u-col.on')?.classList.remove('on');
  const b = i == null ? null : Usage.bars[i];
  if (!b) { tip.hidden = true; return; }
  const col = box.querySelectorAll('.u-col')[i];
  col.classList.add('on');
  tip.innerHTML = usageBarHTML(b);
  tip.hidden = false;
  const half = tip.offsetWidth / 2;
  tip.style.left = `${Math.max(half, Math.min(box.clientWidth - half, col.offsetLeft + col.offsetWidth / 2))}px`;
}

// ---------------------------------------------------------------- the numbers behind it

function usageCostDetailsHTML() {
  const d = Usage.costDetails;
  const refresh = usageButton('refresh-costs', 'Refresh', '', Usage.costPending, 'btn sm');
  // On return to Activity the first render precedes bindUsage's reload.
  if (!d) return !Usage.loaded || Usage.costPending
    ? '<p class="note" role="status">Comparing saved prices…</p>'
    : `<p class="note" role="status">Couldn’t load cost details. Try a shorter date range or refresh.</p><div class="u-actions">${refresh}</div>`;
  const total = d.calls;
  const updated = Usage.costUpdated ? `<div class="u-actions"><span class="meta">Updated ${ux(usageClock(Usage.costUpdated).slice(0, 5))}</span>${refresh}</div>` : '';
  if (!total) return `<p class="note">No records match these filters.</p>${updated}`;
  const figure = (title, amount, calls, explanation) => {
    const value = amount == null ? 'Unavailable' : amount > 0 && amount < 100000 ? '<$0.0001' : UsageTools.dollars(amount);
    const coverage = amount != null && calls > 0 && calls < total ? `<span class="meta">${usageCount(calls)} of ${usageCount(total)} calls</span>` : '';
    return `<div><dt>${title}</dt><dd><span>${ux(value)}</span>${coverage}</dd><dd class="meta">${explanation}</dd></div>`;
  };
  const partial = d.cache_calls < total || d.speed_calls < total;
  return `<dl class="u-comparisons">
    ${figure('Cache savings', d.cache_savings_nanos, d.cache_calls, 'Cache reads compared with fresh input. Excludes cache writes.')}
    ${figure('Speed premium', d.speed_premium_nanos, d.speed_calls, 'Extra cost for Fast and Ultrafast compared with standard speed.')}
  </dl>${partial ? '<p class="note">Estimates leave out calls without the required rates and calls kept only as totals.</p>' : ''}${updated}`;
}

function usageTokensHTML() {
  const t = usageCombined().totals || {}, tokens = t.tokens || {}, cost = t.estimated_cost_nanos, days = UsageTools.dates(Usage.range).length;
  const missingWrite = Number(t.missing_token_counts?.cache_write || 0);
  const stats = [[usageCount(t.observations ?? 0), 'Calls'], ...(t.history_only ? [[usageCount(t.history_only), 'From history only']] : []), [UsageTools.compact(tokens.input), 'Tokens in'], [UsageTools.compact(tokens.output), 'Tokens out'], [UsageTools.compact(tokens.cache_read), 'Cache read'],
    [tokens.cache_write == null ? 'Unknown' : UsageTools.compact(tokens.cache_write), tokens.cache_write != null && missingWrite > 0 ? 'Cache write, partial' : 'Cache write']];
  if (days > 1) stats.push([usageMoney(cost == null ? null : Number(cost) / days), 'A day, on average']);
  const lifetimes = usageCacheLifetimes(tokens);
  const { rows, total } = usageRows(Usage.dim), shown = Usage.showAll ? rows : rows.slice(0, usageRowLimit());
  const table = shown.map((r) => {
    const x = usageBreakdownRow(Usage.dim, r), [cov, cls] = usageCoverage(r);
    return `<tr><th scope="row"${x.mono ? ' class="mono"' : ''}>${x.sensitive ? usageSensitive(x.name) : ux(x.name)}</th><td>${usageCount(r.observations)}</td><td>${ux(UsageTools.compact(r.tokens?.input))}</td><td>${ux(UsageTools.compact(r.tokens?.output))}</td><td>${usageCostShare(r, total)[1]}</td><td class="${cls}" title="${ux(usageCoverageLine(r))}">${ux(cov)}</td></tr>`;
  }).join('');
  return `<dl class="u-stats">${stats.map(([v, l]) => `<div><dd>${ux(v)}</dd><dt>${ux(l)}</dt></div>`).join('')}</dl>
    ${lifetimes ? `<p class="note">${ux(lifetimes)}</p>` : ''}
    ${table ? `<div class="u-scroll"><table class="u-table"><thead><tr><th scope="col">${USAGE_DIMS.find(([k]) => k === Usage.dim)[1]}</th><th scope="col">Calls</th><th scope="col">Tokens in</th><th scope="col">Tokens out</th><th scope="col">Share of cost</th><th scope="col">Priced</th></tr></thead><tbody>${table}</tbody></table></div>` : ''}`;
}
// What is and isn't in the figures, in sentences.
function usageFactsHTML() {
  const t = usageCombined().totals || {}, reasons = t.unpriced_reasons || {}, from = usageRecordsFrom(), first = usageCombined().proxy_first_event_at_ms;
  const missing = Number(reasons.missing_usage || 0) + Number(reasons.incomplete_usage || 0);
  const lines = [
    `${usageBoundary()} · <span>${ux(Usage.timezone)}</span>`,
    '<span>Requests through Fusebox and imported Claude Code, Codex and Antigravity history are added up, and each call counts once.</span>',
    `<span>${ux(usageCoverageLine(t))}</span>`,
    missing ? `<span>${usageCount(missing)} ${missing === 1 ? 'call has' : 'calls have'} no complete token count, often because they were cancelled or failed. Their cost is unknown and left out. A model price can’t change that.</span>` : '',
    Number(reasons.unknown_model) ? `<span>${usageCount(reasons.unknown_model)} ${reasons.unknown_model === 1 ? 'call used a model' : 'calls used models'} without a known price. You can set prices in the settings file, under usage.pricing-overrides.</span>` : '',
    first ? `<span>Fusebox has counted since ${ux(UsageTools.dayLabel(UsageTools.localDate(Number(first), Usage.timezone)))}. Anything before that comes from imported history.</span>` : '',
    from && Usage.range.start < from ? `<span>${ux(`Before ${UsageTools.dayLabel(from)}, calls are kept as totals: retention deleted their individual records and kept their cost and tokens`)}</span>` : '',
    Usage.status?.health?.recovery_warning ? '<span>Fusebox was once stopped without warning. A few requests from just before that may be missing.</span>' : '',
    `<span>Price list</span> <span class="mono">${ux(Usage.summary?.pricing?.version || Usage.status?.pricing?.version || 'unknown')}</span>`,
  ];
  return `<ul class="u-facts">${lines.filter(Boolean).map((l) => `<li>${l}</li>`).join('')}</ul>
    <div class="u-actions">${usageButton('open-collection', 'Open usage history', 'aria-haspopup="dialog"', false, 'btn sm')}${usageButton('refresh', 'Refresh', 'title="It also refreshes by itself every minute"', Usage.loading, 'btn sm')}</div>`;
}

// ---------------------------------------------------------------- compared over time

// A snapshot's trend is immutable; hover, focus and section repaints reuse its
// aggregation. Keep only the current chart so old snapshots can be reclaimed.
let usageChartCache = null;
const usageEmptyTrend = [];
function usageChartData() {
  const trend = usageCombined().trend || usageEmptyTrend;
  const { start, end } = Usage.range, metric = Usage.metric, days = UsageTools.dates(Usage.range), period = usagePeriod(days.length);
  const shade = typeof document !== 'undefined' && document.documentElement.dataset.shade;
  const prev = usageChartCache;
  if (prev && prev.trend === trend && prev.start === start && prev.end === end && prev.metric === metric && prev.period === period && prev.shade === shade) return prev.chart;
  const chart = period === 'month' ? UsageTools.chart(UsageTools.byMonth(trend), UsageTools.months(days), metric) : UsageTools.chart(trend, days, metric);
  chart.period = period;
  usageChartCache = { trend, start, end, metric, period, shade, chart };
  return chart;
}
function usageChartHTML() {
  const u = Usage, phone = usagePhone(), c = usageChartData(), days = c.series.map((d) => d.date);
  const calls = u.metric === 'calls', showVals = days.length <= 10 && !phone, today = usageToday();
  const hover = days.indexOf(u.hoverDay);
  const seg = (name, opts, act, label) => `<div class="seg u-seg" role="group" aria-label="${label}">${opts.map(([v, l]) => `<button type="button" data-usage-act="${act}" data-value="${v}" aria-pressed="${u[name] === v}">${l}</button>`).join('')}</div>`;
  const legend = c.keys.map((k, i) => `<span><i style="background:${c.colors[i]}"></i>${ux(usageStack(k))}</span>`).join('');
  const bars = c.series.map((d, i) => {
    const h = c.max > 0 ? Math.max(d.total > 0 ? 1.5 : 0, d.total / c.max * (showVals ? 84 : 100)) : 0;
    const value = calls ? UsageTools.compact(d.total) : d.priced || !d.calls ? usageDollarsShort(d.total) : 'Unpriced';
    const segs = d.parts.map((v, k) => (v > 0 ? `<i style="flex:${Math.max(1, Math.round(v / d.total * 1000))} 1 0px;background:${c.colors[k]}"></i>` : '')).join('');
    const description = calls ? `${usageCount(d.calls)} calls` : `${usageDayCost(d)} · ${usageCount(d.calls - d.unpriced)} priced calls${d.unpriced ? ` · ${usageCount(d.unpriced)} unpriced` : ''}`;
    return `<button type="button" class="u-bar${hover >= 0 && hover !== i ? ' dim' : ''}${hover === i ? ' on' : ''}" data-usage-day="${d.date}" aria-label="${ux(usageBarLabel(d.date))}: ${ux(description)}">${showVals ? `<span class="u-bar-v">${ux(value)}</span>` : ''}<span class="u-bar-s" style="height:${h.toFixed(2)}%">${segs}</span></button>`;
  }).join('');
  const months = c.period === 'month', current = months ? today.slice(0, 7) : today;
  const labels = c.series.map((d, i) => {
    const p = UsageTools.parts(months ? `${d.date}-01` : d.date);
    // A month names its year at the first bar and every January.
    const text = months ? (i === 0 || p.m === 'Jan' ? `${p.m} '${String(p.y).slice(2)}` : p.m) : days.length <= 10 ? (phone ? p.w.slice(0, 2) : `${p.w} ${p.d}`) : p.monday ? `${p.m} ${p.d}` : '';
    return `<span${d.date === current ? ' class="now"' : ''}>${ux(text)}</span>`;
  }).join('');
  const period = UsageTools.dates(u.range).length > 31 ? `<div class="seg u-seg" role="group" aria-label="Bar per">${[['day', 'Day'], ['month', 'Month']].map(([v, l]) => `<button type="button" data-usage-act="period" data-value="${v}" aria-pressed="${c.period === v}">${l}</button>`).join('')}</div>` : '';
  return `<div class="u-chart-head"><h3>By ${months ? 'month' : 'day'}</h3>${calls ? '' : '<span class="meta u-chart-scope">Priced calls only</span>'}<span class="grow"></span>${period}${seg('stack', [['provider', 'Provider'], ['model', 'Model']], 'stack', 'Stack bars by')}${seg('metric', [['cost', 'Cost'], ['calls', 'Calls']], 'metric', 'Bar value')}</div>
    ${legend ? `<div class="u-legend">${legend}</div>` : ''}
    <div class="u-bars${days.length > 20 ? ' dense' : ''}" data-usage-bars>${bars}</div>
    <div class="u-days${days.length > 20 ? ' dense' : ''}" aria-hidden="true">${labels}</div>
    <div class="u-readout" role="status">${usageReadoutHTML(c, hover)}</div>`;
}
function usageReadoutHTML(c, hover) {
  if (!c.series.length) return '';
  const i = hover >= 0 ? hover : c.peak, d = c.series[i], calls = Usage.metric === 'calls', unit = c.period === 'month' ? 'month' : 'day';
  const now = c.period === 'month' ? usageToday().slice(0, 7) : usageToday();
  const title = `${hover >= 0 ? (unit === 'month' ? 'Month' : 'Day') : !calls && !c.max && d.calls ? `Busiest ${unit}` : `Peak ${unit}`} · ${usageBarLabel(d.date)}${d.date === now ? ', so far' : ''}`;
  const parts = d.groups.map((g, k) => (g.calls || g.priced ? `<span class="u-rp"><i style="background:${c.colors[k]}"></i><span class="u-rp-name">${ux(usageStack(c.keys[k]))}</span> <span class="mono">${ux(calls ? `${usageCount(g.calls)} calls` : usageDayCost(g))}</span>${g.unpriced ? `<span class="dim">(${calls ? '' : `${usageCount(g.calls - g.unpriced)} priced · `}${usageCount(g.unpriced)} unpriced)</span>` : ''}</span>` : '')).join('');
  // A month is before the proxy only when its last day is.
  const last = c.period === 'month' ? UsageTools.shift(`${UsageTools.shift(`${d.date}-28`, 4).slice(0, 7)}-01`, -1) : d.date;
  const before = UsageTools.beforeProxy(last, usageCombined().proxy_first_event_at_ms, Usage.timezone);
  return `<span class="${hover >= 0 ? '' : 'dim'}">${ux(title)}</span><span class="mono">${ux(usageDayCost(d))}</span><span class="fg2">${usageCount(d.calls)} call${d.calls === 1 ? '' : 's'}</span>${parts}${before ? '<span class="dim">Before the proxy was set up · history only</span>' : ''}`;
}

// Claude Code names its entrypoint in the User-Agent. The Agent SDK labels (sdk-ts,
// sdk-py, sdk-cli for `claude -p`) are reported to use the 5-hour window faster.
const USAGE_ENTRYPOINTS = {
  cli: 'Claude Code in a terminal', 'sdk-ts': 'Agent SDK · TypeScript', 'sdk-py': 'Agent SDK · Python', 'sdk-cli': 'claude -p',
  'claude-vscode': 'VS Code extension', 't3-code': 'T3 Code', 'claude-desktop': 'Claude desktop app', mcp: 'MCP server',
  'claude-code-github-action': 'GitHub Action', remote: 'Claude Code on the web',
};
const usageSdkEntrypoint = (id) => typeof id === 'string' && id.startsWith('sdk-');
const USAGE_SDK_NOTE = 'Reported to use the 5-hour window about 1.8× faster than the terminal';
function usageEntrypointData() {
  const trend = Usage.entrypoints?.trend || [];
  if (!trend.length) return null;
  const days = UsageTools.dates(Usage.range), index = new Map(days.map((d, i) => [d, i]));
  const series = days.map((date) => ({ date, sdk: 0, other: 0 }));
  let sdk = 0, other = 0;
  for (const r of trend) {
    const n = Number(r.observations || 0), day = series[index.get(r.date)];
    if (usageSdkEntrypoint(r.group)) { sdk += n; if (day) day.sdk += n; } else { other += n; if (day) day.other += n; }
  }
  const latest = [...series].reverse().find((d) => d.sdk + d.other > 0);
  return { series, sdk, other, latest, max: Math.max(0, ...series.map((d) => d.sdk + d.other)) };
}
const usageShare = (part, whole) => (whole > 0 ? `${Math.round(part / whole * 100)}%` : '—');
// Which entrypoints Claude Code calls named, by day: the SDK labels against the rest.
function usageEntrypointsHTML() {
  const c = usageEntrypointData();
  if (!c) return '';
  const phone = usagePhone(), days = c.series.map((d) => d.date), today = usageToday();
  const all = c.sdk + c.other;
  const legend = `<div class="u-legend"><span><i class="u-ep-sdk"></i>SDK labels</span><span><i class="u-ep-other"></i>Other labels</span></div>`;
  const latest = c.latest && days.length > 1
    ? `<div class="u-ep-fig"><b>${ux(usageShare(c.latest.sdk, c.latest.sdk + c.latest.other))}</b><span>${c.latest.date === today ? 'today so far' : ux(`on ${UsageTools.dayLabel(c.latest.date)}`)}</span></div>` : '';
  const bars = days.length > 1 ? c.series.map((d, i) => {
    const total = d.sdk + d.other, h = c.max > 0 ? Math.max(total > 0 ? 1.5 : 0, total / c.max * 100) : 0;
    const text = `${UsageTools.dayLabel(d.date)}: ${usageCount(d.sdk)} with an SDK label, ${usageCount(d.other)} with another${total ? `, ${usageShare(d.sdk, total)} SDK` : ''}`;
    const edge = i < 2 ? ' lft' : i > days.length - 3 ? ' rgt' : '';
    const tip = total ? `<span class="u-ep-tip${edge}" aria-hidden="true"><b>${ux(UsageTools.dayLabel(d.date))}</b><span><i class="u-ep-sdk"></i>SDK labels <span class="mono">${usageCount(d.sdk)}</span></span><span><i class="u-ep-other"></i>Other labels <span class="mono">${usageCount(d.other)}</span></span><span class="dim">SDK share ${ux(usageShare(d.sdk, total))}</span></span>` : '';
    const segs = `${d.sdk ? `<i class="u-ep-sdk" style="flex:${d.sdk} 1 0px"></i>` : ''}${d.other ? `<i class="u-ep-other" style="flex:${d.other} 1 0px"></i>` : ''}`;
    return `<span class="u-bar u-ep-bar" tabindex="0" role="img" aria-label="${ux(text)}"><span class="u-bar-s" style="height:${h.toFixed(2)}%">${segs}</span>${tip}</span>`;
  }).join('') : '';
  const labels = days.length > 1 ? c.series.map((d) => {
    const p = UsageTools.parts(d.date);
    const text = days.length <= 10 ? (phone ? p.w.slice(0, 2) : `${p.w} ${p.d}`) : p.monday ? `${p.m} ${p.d}` : '';
    return `<span${d.date === today ? ' class="now"' : ''}>${ux(text)}</span>`;
  }).join('') : '';
  return `<div class="u-ep">
    <div class="u-chart-head">${legend}</div>
    <div class="u-ep-figs"><div class="u-ep-fig"><b>${ux(usageShare(c.sdk, all))}</b><span>of ${ux(usageCount(all))} calls had an SDK label</span></div>${latest}</div>
    ${bars ? `<div class="u-bars u-ep-bars${days.length > 20 ? ' dense' : ''}">${bars}</div><div class="u-days${days.length > 20 ? ' dense' : ''}" aria-hidden="true">${labels}</div>` : ''}
    <p class="u-ep-note">Claude Code names its entrypoint in the User-Agent; Fusebox records it and passes it on unchanged. The Agent SDK labels (sdk-ts, sdk-cli) are reported to use the 5-hour window about 1.8× faster than cli (anthropics/claude-code#97074). Only calls that named one are counted.</p>
  </div>`;
}

// Output speed per model: tokens a second once generation started, from the
// timings of calls Fusebox served. Codex models split by the tier the call asked
// for, which is also what pricing uses (Fast calls can come back saying "default").
const USAGE_SPEED_TIERS = { fast: 'Fast', ultrafast: 'Ultrafast', standard: 'Standard' };
const USAGE_SPEED_ORDER = { fast: 0, ultrafast: 1, standard: 2 };
const USAGE_SPEED_ROWS = 12;
const USAGE_SPEED_PICKS = 6;
const usageSpeedFields = ['calls', 'timed', 'output', 'stream_ms', 'ttft_ms'];
const usageSpeedSum = (rows) => rows.reduce((t, r) => { for (const f of usageSpeedFields) t[f] += Number(r[f] || 0); return t; }, { calls: 0, timed: 0, output: 0, stream_ms: 0, ttft_ms: 0 });
const usageRate = (t) => (t.stream_ms > 0 ? t.output * 1000 / t.stream_ms : null);
const usageFirst = (t) => (t.timed > 0 ? t.ttft_ms / t.timed / 1000 : null);
const usageRateText = (v) => (v == null ? '—' : v < 10 ? v.toFixed(1) : numbersText(Math.round(v)));
const usageSecondsText = (v) => (v == null ? '—' : `${v < 10 ? v.toFixed(1) : Math.round(v)} s`);
const numbersText = (n) => n.toLocaleString('en-US');
const usageSpeedKey = (r) => `${r.provider ?? ''}\u0000${r.model ?? ''}`;
const usageSpeedChange = (now, before) => {
  if (now == null || before == null || before <= 0) return ['—', 'dim'];
  const d = Math.round((now / before - 1) * 100);
  return [d === 0 ? '±0%' : `${d > 0 ? '+' : '−'}${Math.abs(d)}%`, d >= 3 ? 'ok' : d <= -3 ? 'warn' : 'dim'];
};
function usageSpeedData() {
  const s = Usage.speed;
  if (!s) return null;
  const models = new Map(), before = new Map();
  for (const r of s.models || []) {
    const k = usageSpeedKey(r);
    if (!models.has(k)) models.set(k, { key: k, provider: r.provider, model: r.model, tiers: [] });
    models.get(k).tiers.push(r);
  }
  for (const r of s.previous || []) {
    const k = usageSpeedKey(r);
    if (!before.has(k)) before.set(k, []);
    before.get(k).push(r);
  }
  const list = [...models.values()].map((m) => {
    m.tiers.sort((a, b) => USAGE_SPEED_ORDER[a.speed] - USAGE_SPEED_ORDER[b.speed]);
    const total = usageSpeedSum(m.tiers), prev = before.get(m.key) || [];
    const tiers = m.tiers.map((r) => ({ ...r, rate: usageRate(r), first: usageFirst(r), before: usageRate(usageSpeedSum(prev.filter((p) => p.speed === r.speed))) }));
    return { ...m, ...total, tiers, rate: usageRate(total), first: usageFirst(total), before: usageRate(usageSpeedSum(prev)),
      fast: m.tiers.filter((r) => r.speed !== 'standard').reduce((n, r) => n + Number(r.calls || 0), 0) };
  });
  // Charted models keep their colour while they stay charted; the busiest four start.
  const keys = new Set(list.map((m) => m.key));
  let picked = Usage.speedPicked && Object.fromEntries(Object.entries(Usage.speedPicked).filter(([k]) => keys.has(k)));
  if (!picked || !Object.keys(picked).length) {
    picked = {};
    [...list].filter((m) => m.timed > 0).sort((a, b) => b.timed - a.timed).slice(0, 4).forEach((m, i) => { picked[m.key] = i; });
  }
  Usage.speedPicked = picked;
  const providers = new Set(list.filter((m) => m.fast > 0).map((m) => m.provider));
  const withFast = list.filter((m) => providers.has(m.provider));
  const fastCalls = withFast.reduce((n, m) => n + m.fast, 0), fastOf = withFast.reduce((n, m) => n + m.calls, 0);
  // The busiest model timed at both speeds, for the Fast-against-Standard figure.
  const both = [...list].sort((a, b) => b.calls - a.calls).find((m) => m.tiers.some((t) => t.speed === 'fast' && t.rate) && m.tiers.some((t) => t.speed === 'standard' && t.rate));
  const gain = both && { model: both.model, ratio: both.tiers.find((t) => t.speed === 'fast').rate / both.tiers.find((t) => t.speed === 'standard').rate };
  const calls = list.reduce((n, m) => n + m.calls, 0), timed = list.reduce((n, m) => n + m.timed, 0);
  return { list, picked, calls, timed, providers: [...providers], fastShare: fastOf ? fastCalls / fastOf : null, gain, backfilling: !!s.backfilling };
}
const usageSpeedColor = (slot) => {
  const light = typeof document !== 'undefined' && document.documentElement.dataset.shade === 'light';
  return `oklch(${light ? 0.6 : 0.74} 0.09 ${[30, 90, 150, 210, 270, 330][slot]})`;
};
// Nice steps for the value axis: 1, 2 or 5 times a power of ten, at most five lines.
function usageSpeedAxis(max) {
  if (!(max > 0)) return { top: 1, step: 1 };
  const raw = max / 4, power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map((m) => m * power).find((v) => v >= raw);
  return { top: Math.ceil(max / step) * step, step };
}
// The charted models by day (or month), one line per speed tier; Fast is dashed.
function usageSpeedChart(c) {
  const days = UsageTools.dates(Usage.range), period = usagePeriod(days.length);
  const keys = period === 'month' ? UsageTools.months(days) : days;
  if (keys.length < 2) return null;
  const index = new Map(keys.map((k, i) => [k, i])), metric = Usage.speedMetric;
  const lines = new Map();
  for (const r of Usage.speed?.trend || []) {
    const k = usageSpeedKey(r);
    if (!(k in c.picked) || !Number(r.timed)) continue;
    const id = `${k}\u0000${r.speed}`;
    if (!lines.has(id)) lines.set(id, { key: k, model: r.model, speed: r.speed, slot: c.picked[k], sums: keys.map(() => usageSpeedSum([])) });
    const i = index.get(period === 'month' ? String(r.date).slice(0, 7) : r.date);
    if (i == null) continue;
    const t = lines.get(id).sums[i];
    for (const f of usageSpeedFields) t[f] += Number(r[f] || 0);
  }
  const series = [...lines.values()].sort((a, b) => a.slot - b.slot || USAGE_SPEED_ORDER[a.speed] - USAGE_SPEED_ORDER[b.speed])
    .map((l) => ({ ...l, values: l.sums.map((t) => (metric === 'rate' ? usageRate(t) : usageFirst(t))), color: usageSpeedColor(l.slot) }));
  const max = Math.max(0, ...series.flatMap((l) => l.values.filter((v) => v != null)));
  return { keys, period, series, axis: usageSpeedAxis(max), metric };
}
const USAGE_SPEED_PLOT = 170;
function usageSpeedPlotHTML(c) {
  const chart = usageSpeedChart(c);
  if (!chart) return '<p class="u-sp-none">Pick a longer range to see speed by day.</p>';
  const { keys, series, axis, metric } = chart, phone = usagePhone(), today = usageToday();
  if (!series.length) return '<p class="u-sp-none">Click a model above to chart it.</p>';
  const x = (i) => (keys.length === 1 ? 500 : (i / (keys.length - 1)) * 1000);
  const y = (v) => (1 - v / axis.top) * 100;
  const fmt = (v) => (metric === 'rate' ? usageRateText(v) : usageSecondsText(v));
  let grid = '', ylabels = '';
  for (let v = 0; v <= axis.top + 1e-9; v += axis.step) {
    grid += `<line x1="0" x2="1000" y1="${y(v)}" y2="${y(v)}"/>`;
    ylabels += `<span style="top:${(y(v) / 100 * USAGE_SPEED_PLOT).toFixed(1)}px">${ux(metric === 'rate' ? numbersText(Math.round(v)) : `${+v.toFixed(2)}s`)}</span>`;
  }
  let paths = '', dots = '';
  const ends = [];
  for (const l of series) {
    const dash = l.speed === 'fast' ? ' stroke-dasharray="6 4"' : l.speed === 'ultrafast' ? ' stroke-dasharray="2 3"' : '';
    let run = [];
    const flush = () => {
      if (run.length > 1) paths += `<polyline points="${run.map(([i, v]) => `${x(i).toFixed(1)},${y(v).toFixed(2)}`).join(' ')}" stroke="${l.color}"${dash}/>`;
      run = [];
    };
    l.values.forEach((v, i) => { if (v == null) flush(); else run.push([i, v]); });
    flush();
    l.values.forEach((v, i) => {
      const lone = v != null && l.values[i - 1] == null && l.values[i + 1] == null;
      if (lone) dots += `<i class="u-sp-dot${l.speed === 'standard' ? '' : ' hollow'}" style="left:${(x(i) / 10).toFixed(2)}%;top:${(y(v) / 100 * USAGE_SPEED_PLOT).toFixed(1)}px;--c:${l.color}"></i>`;
    });
    const last = l.values.map((v, i) => [v, i]).filter(([v]) => v != null).pop();
    if (last) {
      dots += `<i class="u-sp-dot${l.speed === 'standard' ? '' : ' hollow'}" style="left:${(x(last[1]) / 10).toFixed(2)}%;top:${(y(last[0]) / 100 * USAGE_SPEED_PLOT).toFixed(1)}px;--c:${l.color}"></i>`;
      ends.push({ l, v: last[0], top: y(last[0]) / 100 * USAGE_SPEED_PLOT });
    }
  }
  ends.sort((a, b) => a.top - b.top);
  for (let i = 1; i < ends.length; i++) if (ends[i].top - ends[i - 1].top < 13) ends[i].top = ends[i - 1].top + 13;
  const short = (m) => String(m || 'Unknown model').replace(/^claude-/, '').replace(/^.*\//, '');
  const labels = phone ? '' : `<div class="u-sp-ends" aria-hidden="true">${ends.map((e) => `<span style="top:${e.top.toFixed(1)}px"><b>${ux(fmt(e.v))}</b> ${ux(short(e.l.model))}${e.l.speed === 'standard' ? '' : ` ${ux(USAGE_SPEED_TIERS[e.l.speed].toLowerCase())}`}</span>`).join('')}</div>`;
  const every = keys.length <= 10 ? 1 : Math.ceil(keys.length / (phone ? 4 : 7));
  const xlabels = keys.map((k, i) => {
    if (i % every && i !== keys.length - 1) return '';
    const text = chart.period === 'month' ? UsageTools.monthLabel(k) : (() => { const p = UsageTools.parts(k); return keys.length <= 10 ? (phone ? p.w.slice(0, 2) : `${p.w} ${p.d}`) : `${p.m} ${p.d}`; })();
    return `<span style="left:${(x(i) / 10).toFixed(2)}%"${k === today || k === today.slice(0, 7) && chart.period === 'month' ? ' class="now"' : ''}>${ux(text)}</span>`;
  }).join('');
  const legend = `<div class="u-legend u-sp-legend">${series.map((l) => `<span>${l.speed === 'standard' ? `<i style="background:${l.color}"></i>` : `<svg viewBox="0 0 16 8" aria-hidden="true"><line x1="0" x2="16" y1="4" y2="4" stroke="${l.color}" stroke-width="2" stroke-dasharray="${l.speed === 'fast' ? '4 3' : '1.5 2.5'}"/></svg>`}<span class="mono">${ux(l.model || 'Unknown model')}</span>${l.speed === 'standard' ? '' : ` ${ux(USAGE_SPEED_TIERS[l.speed])}`}</span>`).join('')}</div>`;
  const what = metric === 'rate' ? 'Output tokens a second' : 'Seconds to first token';
  const summary = series.map((l) => `${l.model}${l.speed === 'standard' ? '' : ` ${USAGE_SPEED_TIERS[l.speed]}`}: ${l.values.filter((v) => v != null).length ? `latest ${fmt(l.values.filter((v) => v != null).pop())}` : 'no timed calls'}`).join('; ');
  return `${legend}<div class="u-sp-plot" data-usage-speed-plot="${keys.length}" role="img" aria-label="${ux(`${what} by ${chart.period} for the charted models. ${summary}`)}">
    <div class="u-sp-y" aria-hidden="true">${ylabels}</div>
    <div class="u-sp-area"><svg viewBox="0 0 1000 100" preserveAspectRatio="none" aria-hidden="true"><g class="u-sp-grid">${grid}</g><g class="u-sp-lines">${paths}</g></svg>${dots}<span class="u-sp-xh" hidden></span><div class="u-sp-tip" hidden></div></div>
    ${labels}<div class="u-sp-x" aria-hidden="true">${xlabels}</div></div>`;
}
// The hover readout for one day of the speed chart, drawn into the plot without a repaint.
function usageSpeedHover(plot, clientX) {
  const area = plot.querySelector('.u-sp-area'), tip = plot.querySelector('.u-sp-tip'), xh = plot.querySelector('.u-sp-xh');
  const c = usageSpeedData(), chart = c && usageSpeedChart(c);
  if (!area || !chart || !chart.series.length) return;
  const box = area.getBoundingClientRect(), n = chart.keys.length;
  if (clientX == null || clientX < box.left - 8 || clientX > box.right + 8) { tip.hidden = true; xh.hidden = true; return; }
  const i = Math.max(0, Math.min(n - 1, Math.round(((clientX - box.left) / box.width) * (n - 1))));
  const fmt = (v) => (chart.metric === 'rate' ? `${usageRateText(v)} tok/s` : usageSecondsText(v));
  const rows = chart.series.map((l) => [l, l.values[i]]).sort((a, b) => (b[1] ?? -1) - (a[1] ?? -1));
  const label = chart.period === 'month' ? UsageTools.monthLabel(chart.keys[i]) : UsageTools.dayLabel(chart.keys[i]);
  tip.innerHTML = `<b>${ux(label)}</b>${rows.map(([l, v]) => `<span><i style="background:${l.color}"></i><span class="mono">${ux(l.model || 'Unknown model')}</span>${l.speed === 'standard' ? '' : ` ${ux(USAGE_SPEED_TIERS[l.speed])}`}<span class="mono v">${ux(v == null ? '—' : fmt(v))}</span></span>`).join('')}`;
  const left = n === 1 ? 0.5 : i / (n - 1);
  xh.style.left = `${(left * 100).toFixed(2)}%`; xh.hidden = false;
  tip.hidden = false;
  const width = tip.offsetWidth, px = left * box.width;
  tip.style.left = `${px + 14 + width > box.width ? Math.max(0, px - width - 14) : px + 14}px`;
}
function usageSpeedRowHTML(m, max, phone) {
  const on = m.key in Usage.speedPicked, color = on ? usageSpeedColor(Usage.speedPicked[m.key]) : '';
  const pick = `<span class="u-sp-pick${on ? ' on' : ''}" aria-hidden="true"${on ? ` style="--c:${color}"` : ''}></span>`;
  const tiers = m.tiers.length > 1 || m.tiers[0]?.speed !== 'standard';
  const sub = `${usageProvName(m.provider)}${m.tiers.length > 1 ? ` · ${m.tiers.map((t) => USAGE_SPEED_TIERS[t.speed]).join(' and ')}` : m.tiers[0]?.speed !== 'standard' ? ` · ${USAGE_SPEED_TIERS[m.tiers[0].speed]} only` : ''}`;
  const bar = (rate, kid) => `<span class="u-sp-rate${kid ? ' kid' : ''}"><b>${ux(usageRateText(rate))}</b><span class="dim">tok/s</span><span class="u-sp-bar"><i style="width:${rate == null || !max ? 0 : (rate / max * 100).toFixed(1)}%"></i></span></span>`;
  const share = m.fast ? (() => { const p = Math.round(m.fast / m.calls * 100); return `<span class="u-sp-share">${p}%<span><i style="width:${p}%"></i></span></span>`; })() : '<span class="dim">—</span>';
  const [change, changeCls] = usageSpeedChange(m.rate, m.before);
  const label = `${m.model || 'Unknown model'}, ${usageRateText(m.rate)} tokens a second${on ? ', charted' : ''}`;
  const kids = tiers && m.tiers.length > 1 ? m.tiers.map((t) => {
    const [c, cls] = usageSpeedChange(t.rate, t.before);
    if (phone) return `<span class="u-sp-kid"><span class="dim">↳ ${ux(USAGE_SPEED_TIERS[t.speed])}</span><span class="mono">${ux(usageRateText(t.rate))} tok/s</span><span class="dim">${ux(usageSecondsText(t.first))} · ${usageCount(t.calls)} calls</span></span>`;
    return `<div class="u-sp-row kid"><span class="u-sp-who">↳ ${ux(USAGE_SPEED_TIERS[t.speed])}</span>${bar(t.rate, true)}<span class="r mono fg2">${ux(usageSecondsText(t.first))}</span><span class="r">${t.speed === 'standard' ? '' : `<span class="u-ep-tag">${ux(USAGE_SPEED_TIERS[t.speed])}</span>`}</span><span class="r ${cls} u-wide">${ux(c)}</span><span class="r mono fg2 u-wide">${ux(UsageTools.compact(t.output))}</span><span class="r">${usageCount(t.calls)}</span></div>`;
  }).join('') : '';
  if (phone) return `<button type="button" class="u-sp-item" data-usage-act="speed-pick" data-value="${ux(m.key)}" aria-pressed="${on}" aria-label="${ux(label)}"><span class="u-bd-l1">${pick}${usageLogo(m.provider)}<span class="u-bd-name mono">${ux(m.model || 'Unknown model')}</span><span class="u-bd-cost mono">${ux(usageRateText(m.rate))}<span class="dim"> tok/s</span></span></span><span class="u-bd-l2"><span class="dim">${ux(usageSecondsText(m.first))} to first token · ${usageCount(m.calls)} calls${m.fast ? ` · ${Math.round(m.fast / m.calls * 100)}% Fast` : ''}</span></span>${kids}</button>`;
  return `<button type="button" class="u-sp-row${on ? ' on' : ''}" data-usage-act="speed-pick" data-value="${ux(m.key)}" aria-pressed="${on}" aria-label="${ux(label)}"><span class="u-sp-who">${pick}${usageLogo(m.provider)}<span class="cell2"><span class="mono">${ux(m.model || 'Unknown model')}</span><span class="dim">${ux(sub)}</span></span></span>${bar(m.rate)}<span class="r mono fg2">${ux(usageSecondsText(m.first))}</span><span class="r">${share}</span><span class="r ${changeCls} u-wide">${ux(change)}</span><span class="r mono fg2 u-wide">${ux(UsageTools.compact(m.output))}</span><span class="r">${usageCount(m.calls)}</span></button>${kids}`;
}
function usageSpeedHTML() {
  const c = usageSpeedData();
  if (!c) return '';
  const phone = usagePhone();
  if (!c.list.length) {
    return `<div class="u-sp"><p class="u-sp-none">${c.backfilling ? 'Adding timings to earlier calls; this fills in shortly.' : 'No timed calls in this range. Fusebox times the calls it serves; imported history has no timings.'}</p></div>`;
  }
  const providers = [...new Set(c.list.map((m) => m.provider))];
  if (Usage.speedProvider && !providers.includes(Usage.speedProvider)) Usage.speedProvider = '';
  const chips = providers.length > 1 ? `<div class="u-tabs u-sp-chips" role="group" aria-label="Provider">${[['', 'All models', c.list.length], ...providers.map((p) => [p, usageProvName(p), c.list.filter((m) => m.provider === p).length])]
    .map(([p, name, n]) => `<button type="button" data-usage-act="speed-provider" data-value="${ux(p ?? '')}" aria-pressed="${(Usage.speedProvider || '') === (p ?? '')}">${p ? usageLogo(p, 14) : ''}${ux(name)} <span class="mono dim">${n}</span></button>`).join('')}</div>` : '';
  const sort = Usage.speedSort;
  const rows = c.list.filter((m) => !Usage.speedProvider || m.provider === Usage.speedProvider).sort((a, b) => {
    if (sort === 'calls') return b.calls - a.calls;
    // Untimed models go last either way, so check before the direction swaps them.
    const [p, q] = sort === 'first' ? [a.first, b.first] : [a.rate, b.rate];
    if (p == null || q == null) return (p == null) - (q == null) || b.calls - a.calls;
    return (sort === 'first' ? p - q : q - p) || b.calls - a.calls;
  });
  const shown = Usage.speedAll ? rows : rows.slice(0, USAGE_SPEED_ROWS);
  const max = Math.max(0, ...c.list.flatMap((m) => [m.rate, ...m.tiers.map((t) => t.rate)]).filter((v) => v != null));
  const body = shown.map((m) => usageSpeedRowHTML(m, max, phone)).join('');
  const more = rows.length > USAGE_SPEED_ROWS ? `<button type="button" class="u-more" data-usage-act="speed-all">${Usage.speedAll ? `Show top ${USAGE_SPEED_ROWS}` : `Show all ${rows.length}`}</button>` : '';
  const head = (key, text, cls = '') => `<button type="button" class="u-sp-sort${cls}" data-usage-act="speed-sort" data-value="${key}" aria-pressed="${sort === key}">${text}${sort === key ? (key === 'first' ? ' ▴' : ' ▾') : ''}</button>`;
  const days = UsageTools.dates(Usage.range).length;
  const period = days === 1 ? 'day before' : `previous ${days} days`;
  const th = phone ? '' : `<div class="u-sp-th"><span>Model</span>${head('rate', 'Output speed', ' l')}${head('first', 'First token', ' r')}<span class="r">Fast</span><span class="r u-wide" title="${ux(`Output speed against the ${period}`)}">Change</span><span class="r u-wide">Tokens out</span>${head('calls', 'Calls', ' r')}</div>`;
  const stats = [[numbersText(c.list.length), 'Models'], [usageCount(c.timed), 'Timed calls'], [usageCount(c.calls - c.timed), 'Not timed']];
  if (c.fastShare != null) stats.push([`${Math.round(c.fastShare * 100)}%`, `${c.providers.length === 1 ? `${usageProvName(c.providers[0])} calls` : 'Calls'} on Fast`]);
  if (c.gain) stats.push([`×${c.gain.ratio.toFixed(1)}`, `Fast vs Standard · ${c.gain.model}`]);
  const metric = `<div class="seg u-seg" role="group" aria-label="Chart"><button type="button" data-usage-act="speed-metric" data-value="rate" aria-pressed="${Usage.speedMetric === 'rate'}">Speed</button><button type="button" data-usage-act="speed-metric" data-value="first" aria-pressed="${Usage.speedMetric === 'first'}">First token</button></div>`;
  const list = phone ? `<div class="u-sp-list">${body}${more}</div>` : `<div class="u-sp-table">${th}${body}${more}</div>`;
  return `<div class="u-sp"><div class="u-sp-top"><dl class="u-stats">${stats.map(([v, k]) => `<div><dd>${ux(v)}</dd><dt>${ux(k)}</dt></div>`).join('')}</dl></div>
    <div class="u-sp-ctl">${chips}<span class="grow"></span><span class="meta">Click a model to chart it</span></div>
    ${list}
    <div class="u-chart-head u-sp-chart-head"><h3>By ${usagePeriod(days) === 'month' ? 'month' : 'day'}</h3><span class="meta">${Usage.speedMetric === 'rate' ? 'Output tokens a second' : 'Seconds to first token'} · charted models</span><span class="grow"></span>${metric}</div>
    <div id="usage-speed-chart">${usageSpeedPlotHTML(c)}</div>
    <div class="u-foot u-sp-foot"><span>Speed is output tokens over the time after generation started, summed over calls, so long answers count more. Reasoning tokens count as output, and first token is when reasoning began.</span><span>Fast is the tier the call asked for. Not timed: failed and cancelled calls, calls without streamed content or reported output, reasoning with no known start, and answers that arrived in one piece.${c.backfilling ? ' Earlier calls are still getting their timings.' : ''}</span></div>
  </div>`;
}

const USAGE_DIMS = [['model', 'Model'], ['client', 'Client'], ['account', 'Account'], ['provider', 'Provider'], ['entrypoint', 'Entrypoint']];
// The Entrypoint tab appears once a Claude Code call has named one.
// The entrypoints read lists calls that named one; the rest of the summary's calls
// make the "No entrypoint" row. Both reads use the same range and filters.
function usageEntrypointRows(read = Usage.entrypoints, t = usageCombined().totals || {}) {
  const rows = read?.breakdown;
  if (!rows) return [];
  const sum = (f) => rows.reduce((n, r) => n + Number(f(r) || 0), 0);
  const rest = (total, f) => (total == null ? null : Math.max(0, Number(total) - sum(f)));
  const observations = rest(t.observations ?? 0, (r) => r.observations);
  if (!observations) return rows;
  return rows.concat([{ id: null, observations, estimated_cost_nanos: rest(t.estimated_cost_nanos, (r) => r.estimated_cost_nanos),
    unpriced: rest(t.unpriced ?? 0, (r) => r.unpriced), partial: rest(t.partial ?? 0, (r) => r.partial), missing_usage: rest(t.missing_usage ?? 0, (r) => r.missing_usage),
    tokens: { input: rest(t.tokens?.input, (r) => r.tokens?.input), output: rest(t.tokens?.output, (r) => r.tokens?.output) } }]);
}
const usageDims = () => USAGE_DIMS.filter(([k]) => k !== 'entrypoint' || Usage.filters.entrypoint || (Usage.entrypoints?.breakdown || []).some((r) => r.id != null));
function usageBreakdownRow(dim, r) {
  if (dim === 'entrypoint') {
    const sdk = usageSdkEntrypoint(r.id);
    return { name: r.id ?? 'No entrypoint', mono: r.id != null, sub: r.id == null ? 'Other clients, imported history and earlier calls' : USAGE_ENTRYPOINTS[r.id] || 'Claude Code',
      icon: `<span class="u-sq" aria-hidden="true"><i class="${r.id == null ? '' : sdk ? 'u-ep-sdk' : 'u-ep-other'}"></i></span>`,
      tag: sdk ? `<span class="u-ep-tag" title="${ux(USAGE_SDK_NOTE)}">SDK</span>` : '' };
  }
  if (dim === 'model') return { name: r.id || 'Unknown model', mono: true, logo: usageLogo(r.provider) };
  if (dim === 'provider') return { name: usageProvName(r.id), sub: r.accounts ? `${r.accounts} account${r.accounts === 1 ? '' : 's'}` : 'No account reported', logo: usageLogo(r.id) };
  if (dim === 'account') {
    const a = usageAccount(r.id);
    if (!a) return { name: r.id == null ? 'No account reported' : r.id, sensitive: r.id != null, sub: r.id == null ? 'Imported history does not record the account' : usageProvName(r.provider), logo: usageLogo(r.provider) };
    return { name: typeof acctLabel === 'function' ? acctLabel(a) : a.label, sub: typeof serviceName === 'function' ? serviceName(a) : typeof provName === 'function' ? provName(a) : a.provider, logo: typeof acctLogo === 'function' ? acctLogo(a, 16) : '' };
  }
  const collector = String(r.id || '').startsWith('collector:');
  return { name: r.id == null ? 'No client reported' : usageClientLabel(r.id), sensitive: r.id != null, sub: collector ? 'Collector' : '', square: true };
}
function usageCoverage(r) {
  const n = Number(r.observations || 0);
  if (r.unpriced_reasons) {
    const reasons = r.unpriced_reasons;
    const missing = Number(reasons.missing_usage || 0) + Number(reasons.incomplete_usage || 0);
    const noRate = Number(reasons.unknown_model || 0);
    if (missing && missing === Number(r.unpriced)) return [`${usageCount(missing)} missing usage`, 'warn'];
    if (noRate && noRate === Number(r.unpriced)) return [`${usageCount(noRate)} no model rate`, 'warn'];
  }
  if (n && Number(r.unpriced || 0) >= n) return ['Unpriced', 'fg2'];
  if (r.unpriced) return [`${usageCount(r.unpriced)} unpriced`, 'warn'];
  if (r.partial) return [`${usageCount(r.partial)} partial`, 'warn'];
  if (r.missing_usage) return [`${usageCount(r.missing_usage)} no usage`, 'warn'];
  return ['All', 'dim'];
}
// A row's share of the range's estimated cost: the bar's fraction and its label.
function usageCostShare(r, total) {
  const share = total > 0 && r.estimated_cost_nanos != null ? Number(r.estimated_cost_nanos) / total : 0;
  return [share, total > 0 && r.estimated_cost_nanos ? (share * 100 < 1 ? '<1%' : `${Math.round(share * 100)}%`) : '—'];
}
// The rows of a split. Of the split something is selected in, the other rows stay, so
// another can be chosen; any other split shows what the selection was made of.
function usageRows(dim) {
  const on = usageFilters(), whole = on.length === 1 && on[0] === dim && !!Usage.base;
  const from = whole ? Usage.base : Usage.summary, total = Number(from?.combined?.totals?.estimated_cost_nanos || 0);
  const rows = dim === 'entrypoint' ? usageEntrypointRows(whole ? Usage.baseEntrypoints || Usage.entrypoints : Usage.entrypoints, from?.combined?.totals) : from?.combined?.breakdowns?.[dim] || [];
  return { rows, total, speed: whole && Usage.baseSpeed ? Usage.baseSpeed : Usage.speed };
}
const usageRowLimit = () => (Usage.dim === 'model' ? 20 : 8);
// Output tokens a second of each model, both speeds together.
function usageModelRates(speed) {
  const sums = new Map();
  for (const r of speed?.models || []) sums.set(r.model, usageSpeedSum([sums.get(r.model) || {}, r]));
  return new Map([...sums].map(([model, t]) => [model, usageRate(t)]));
}
function usageWhereHTML() {
  const u = Usage, dims = usageDims();
  // A range without entrypoints has no Entrypoint split to stay on.
  if (!dims.some(([k]) => k === u.dim)) u.dim = 'model';
  const { rows, total, speed } = usageRows(u.dim), limit = usageRowLimit(), shown = u.showAll ? rows : rows.slice(0, limit);
  const model = u.dim === 'model', rates = model ? usageModelRates(speed) : null;
  const most = Math.max(0, ...rows.map((r) => Number(r.estimated_cost_nanos || 0)));
  u.rows = shown.map((r) => r.id);
  const seg = `<div class="seg" role="group" aria-label="Split by">${dims.map(([k, l]) => `<button type="button" data-usage-act="dim" data-value="${k}" aria-pressed="${u.dim === k}">${l}</button>`).join('')}</div>`;
  const body = shown.map((r, i) => {
    const x = usageBreakdownRow(u.dim, r), selected = r.id != null && u.filters[u.dim] === r.id, cost = r.estimated_cost_nanos;
    const icon = x.icon || x.logo || (x.square ? '' : '<span class="u-sq" aria-hidden="true"><i></i></span>');
    const rate = model ? rates.get(r.id) : null;
    return `<button type="button" class="u-row${selected ? ' on' : ''}" ${r.id != null ? `data-usage-act="filter-row" data-index="${i}" aria-pressed="${selected}"` : 'disabled'}><span class="u-who">${icon}<span class="cell2"><span${x.mono ? ' class="mono"' : ''}${x.sensitive ? ' data-no-i18n' : ''}>${x.sensitive ? usageSensitive(x.name) : ux(x.name)}</span>${x.sub ? `<span class="sub">${ux(x.sub)}</span>` : ''}</span>${x.tag || ''}</span>
      <span class="u-bar1" aria-hidden="true"><i style="width:${most > 0 ? (Number(cost || 0) / most * 100).toFixed(1) : 0}%"></i></span><span class="r u-c${cost == null ? ' dim' : ''}">${usageMoney(cost)}</span><span class="r u-n dim">${usageCount(r.observations)}<span class="u-n-w"> ${Number(r.observations) === 1 ? 'call' : 'calls'}</span></span><span class="r u-v dim">${model ? (rate == null ? '—' : `${usageRateText(rate)} tok/s`) : usageCostShare(r, total)[1]}</span></button>`;
  }).join('');
  const label = USAGE_DIMS.find(([k]) => k === u.dim)[1];
  const more = rows.length > limit ? `<button type="button" class="u-more" data-usage-act="show-all">${u.showAll ? `Show top ${limit}` : `Show all ${rows.length}`}</button>` : '';
  return `<section class="sec" aria-labelledby="usage-where"><div class="sec-head"><h2 class="h-sec" id="usage-where">Where it went</h2><span class="grow"></span>${seg}</div>
    <div class="card u-where"><div class="u-row u-th" aria-hidden="true"><span>${label}</span><span class="u-bar1-h"></span><span class="r">Cost</span><span class="r u-n">Calls</span><span class="r">${model ? 'Speed' : 'Share'}</span></div>
    ${body || '<p class="u-empty">Nothing was used in this period.</p>'}${more}</div>
    <p class="note">Select a row to see only that. The choice stays when you split it another way.</p></section>`;
}

// Top clients: what each client used in the range, largest estimated cost first, and
// the models it used.
const USAGE_CLIENT_ROWS = 8;
// Every token a client sent or received: cache reads and writes are kept apart from input.
const usageTokenTotal = (t = {}) => ['input', 'cache_read', 'cache_write', 'output'].reduce((n, k) => n + Number(t[k] || 0), 0);
const usageTokenSplit = (t = {}) => `${usageCount(t.input || 0)} input, ${usageCount(t.output || 0)} output, ${usageCount(t.cache_read || 0)} read from the cache, ${usageCount(t.cache_write || 0)} written to the cache`;
function usageModelBadges(r) {
  const models = r.models || [], cost = Number(r.estimated_cost_nanos || 0);
  const badges = models.slice(0, 3).map((m) => {
    const title = [m.estimated_cost_nanos != null ? UsageTools.dollars(m.estimated_cost_nanos) : 'Unpriced', `${usageCount(m.observations)} ${m.observations === 1 ? 'call' : 'calls'}`];
    if (cost > 0 && m.estimated_cost_nanos) title.push(`${usageCostShare(m, cost)[1]} of this client`);
    return `<span class="idchip static" title="${ux(title.join(' · '))}">${ux(m.id || 'Unknown model')}</span>`;
  });
  if (models.length > 3) badges.push(`<span class="idchip static" title="${ux(models.slice(3).map((m) => m.id || 'Unknown model').join(', '))}">+${models.length - 3}</span>`);
  return badges.join('') || '<span class="dim">No model reported</span>';
}
function usageClientsHTML() {
  const u = Usage, rows = usageCombined().breakdowns?.client || [], phone = usagePhone();
  const total = Number(usageCombined().totals?.estimated_cost_nanos || 0);
  const shown = u.clientsAll ? rows : rows.slice(0, USAGE_CLIENT_ROWS);
  const body = shown.map((r) => {
    const name = r.id == null ? 'No client reported' : usageSensitive(usageClientLabel(r.id));
    const [share, pct] = usageCostShare(r, total);
    const cost = r.estimated_cost_nanos != null ? UsageTools.dollars(r.estimated_cost_nanos) : 'Unpriced';
    const tokens = UsageTools.compact(usageTokenTotal(r.tokens)), split = ux(usageTokenSplit(r.tokens));
    const bar = `<span class="u-share-bar"><i style="width:${(share * 100).toFixed(1)}%"></i></span>`;
    if (phone) return `<div class="u-tc-item"><span class="u-bd-l1"><span class="u-bd-name">${name}</span><span class="u-bd-cost${cost === 'Unpriced' ? ' dim' : ''}">${ux(cost)}</span></span><span class="u-bd-l2">${bar}<span class="dim" title="${split}">${ux(pct)} · ${ux(tokens)} tokens</span></span><span class="u-tc-models">${usageModelBadges(r)}</span></div>`;
    return `<div class="u-tc-row"><span class="u-tc-name">${name}</span><span class="u-share">${bar}<span class="fg2">${ux(pct)}</span></span><span class="r u-bd-cost${cost === 'Unpriced' ? ' dim' : ''}">${ux(cost)}</span><span class="r mono fg2" title="${split}">${ux(tokens)}</span><span class="u-tc-models">${usageModelBadges(r)}</span></div>`;
  }).join('');
  const more = rows.length > USAGE_CLIENT_ROWS ? `<button type="button" class="u-more" data-usage-act="clients-all">${u.clientsAll ? `Show top ${USAGE_CLIENT_ROWS}` : `Show all ${rows.length}`}</button>` : '';
  const empty = rows.length ? '' : '<p class="u-empty">No records match these filters.</p>';
  const th = phone || !rows.length ? '' : '<div class="u-tc-th" aria-hidden="true"><span>Client</span><span>Share of cost</span><span class="r">Cost</span><span class="r">Tokens</span><span>Models</span></div>';
  return `<div class="u-tc-table">${th}${body}${empty}${more}</div>`;
}

// ---------------------------------------------------------------- usage history

// Where usage records come from, and how fresh they are: imports, collectors, the
// database. It works wherever it is put (the side panel, Settings): its buttons and forms
// are bound by their attributes, and it repaints itself there (usagePaintCollection).
function usageCollectionHTML() {
  // It may be put on a page before anything was read.
  if (!Usage.status && !usageReads.has('status') && !S.locked) setTimeout(usageLoadStatus);
  return `<div class="side-parts u-history" data-usage-collection>${usageCollectionInner()}</div>`;
}
function usagePastIssuesHTML(health) {
  const gap = health.historical_gap || {};
  const counts = [
    ['dropped', 'record dropped', 'records dropped'],
    ['rejected', 'record rejected', 'records rejected'],
    ['writer_errors', 'write error', 'write errors'],
  ].filter(([key]) => gap[key] > 0).map(([key, one, many]) =>
    `<span>${usageCount(gap[key])} ${gap[key] === 1 ? one : many}</span>`);
  if (!counts.length) return '';
  const started = health.last_gap_session_started_at_ms;
  return `<div class="notice"><div class="grow">
    <strong>Past recording issues</strong><br>${counts.join(' · ')}<br>
    ${started ? `<span>Last affected session started ${ux(usageTime(started))}.</span>` : ''}
    <span>Totals for affected sessions may be low.</span>
  </div></div>`;
}
function usageCollectionInner() {
  // Its buttons point into the reading they were drawn from, also once a newer one is here.
  const status = Usage.shown = Usage.status, health = status?.health || {};
  const word = { healthy: 'Healthy', degraded: 'Not everything could be recorded', stopped: 'Stopped', disabled: 'Switched off', error: 'Unavailable' }[health.state] || 'Loading…';
  const trouble = Usage.actionError || (!status && Usage.error);
  return `${trouble ? `<p class="notice usage-message err" role="alert">${S.private ? 'The action failed. Retry or check server logs.' : ux(trouble)}</p>` : ''}
    <section class="block u-health"><h3>Recording</h3>
      <div class="statline"><span class="dot ${usageHealthDot()}"></span><span>${ux(word)}</span>${health.last_commit_at_ms ? `<span class="dim">· last saved ${ux(usageClock(health.last_commit_at_ms))}</span>` : ''}</div>
      ${health.message ? `<p class="meta">${S.private ? 'See server status for details' : ux(health.message)}</p>` : ''}
      <div class="figs u-figs">${[['queue_depth', 'Waiting'], ['dropped', 'Dropped'], ['writer_errors', 'Write errors'], ['rejected', 'Rejected']].map(([k, l]) => `<div><b>${status ? usageCount(health[k]) : '—'}</b><span>${l}</span></div>`).join('')}</div>
      ${usageDatabaseHTML(status?.database)}
      ${health.recovery_warning ? '<div class="notice warn"><span class="dot s7 warn"></span><span class="grow">An earlier or concurrent writer may have left usage uncommitted.</span></div>' : ''}
      ${usagePastIssuesHTML(health)}
      <p class="note">A request counts once it is saved to disk. Gaps and write errors can make totals too low.</p></section>
    <section class="block"><h3>History on this server</h3><p class="note">Reads tokens and models from the history that Claude Code, Codex or Antigravity keep on this server, about every 30 seconds. Each record keeps the time it happened, not the time it was imported. What was said is never stored.</p>${['claude_code', 'codex', 'antigravity'].map(usageImportHTML).join('')}</section>
    <section class="block"><h3>History on other computers</h3><p class="note">A collector sends the same from another computer. Its credential is shown once. Last contact says it is alive; last sync says its records are saved here.</p>
      <form id="usage-enroll" class="u-inline"><input name="label" type="${S.private ? 'password' : 'text'}" value="${S.private ? '' : ux(Usage.collectorDraft)}" placeholder="${S.private ? 'Label hidden' : 'Label, e.g. Work laptop'}" aria-label="Collector label" maxlength="120" required autocomplete="off"${Usage.busy ? ' disabled' : ''}><button class="btn" type="submit"${Usage.busy ? ' disabled' : ''}>Add a collector</button></form>
      ${usageCredentialHTML()}
      <div class="u-collectors">${(status?.collectors || []).map(usageCollectorHTML).join('') || (status ? '<p class="meta">No collectors yet.</p>' : '')}</div></section>`;
}
// Repaints it wherever it is. What someone is typing is left alone unless they asked for
// something themselves.
function usagePaintCollection(asked = false) {
  for (const el of document.querySelectorAll('[data-usage-collection]')) {
    const active = document.activeElement;
    if (!asked && active?.matches('input') && el.contains(active)) continue;
    const html = usageCollectionInner();
    if (usagePainted.get(el) === html) continue;
    const selector = el.contains(active) ? usageFocusSelector(active) : null;
    el.innerHTML = html;
    usagePainted.set(el, html);
    if (selector) el.querySelector(selector)?.focus({ preventScroll: true });
  }
}
function usageLoadStatus() {
  if (S.route !== 'usage') Usage.error = '';
  return usageRead('status', '/usage/status', Usage.sequence);
}
if (typeof SIDES !== 'undefined') SIDES.collection = {
  title: () => 'Usage history',
  sub: () => '<span>Where usage comes from, and how fresh it is</span>',
  body: () => usageCollectionHTML(),
  keep: () => true, // it repaints itself, so what is typed stays
  open: () => { Usage.actionError = ''; Usage.confirm = null; usageLoadStatus(); },
  close: () => { Usage.confirm = null; Usage.actionError = ''; },
};
const usageOpenCollection = () => openSide('collection');

// The usage database on disk (null while it is off): its size, how fast it grows, its
// size cap or steady-state size, the disk space left under it, and background upkeep.
function usageDatabaseHTML(db) {
  if (!db) return '';
  const figs = [[UsageTools.bytes(db.bytes), 'Database'], [UsageTools.bytes(db.growth_bytes_per_day), 'Growth a day'], [db.disk_free_bytes == null ? 'Unknown' : UsageTools.bytes(db.disk_free_bytes), 'Free disk']];
  // Show the cap when it binds traffic (or while trimming/blocked), or where age retention levels off.
  if (db.max_bytes && (db.trimming || db.trim_blocked || !db.settles_near_bytes || db.settles_near_bytes > db.max_bytes)) {
    const dayWord = (n) => n === 1 ? 'day' : 'days';
    const span = db.min_retention_days && db.retention_days && db.min_retention_days < db.retention_days
      ? `${db.min_retention_days}–${db.retention_days} days`
      : db.retention_days ? `${db.retention_days} ${dayWord(db.retention_days)}` : '';
    figs.splice(2, 0, [UsageTools.bytes(db.max_bytes), span ? `Cap (keeps ${span})` : 'Database cap']);
  } else if (db.settles_near_bytes && db.retention_days) {
    figs.splice(2, 0, [UsageTools.bytes(db.settles_near_bytes), `Levels off, ${db.retention_days} days`]);
  }
  const notes = [
    db.compressing ? 'Compressing older records…' : '',
    db.trimming ? 'Trimming older records to stay under cap…' : '',
  ].filter(Boolean);
  return `<div class="figs u-figs u-db">${figs.map(([v, l]) => `<div><b>${ux(v)}</b><span>${l}</span></div>`).join('')}</div>${notes.map((n) => `<p class="meta" role="status">${ux(n)}</p>`).join('')}`;
}
function usageImportHTML(source) {
  const roots = (Usage.status?.imports || []).map((item, index) => ({ item, index })).filter(({ item }) => item.source === source);
  const enabled = roots.some(({ item }) => item.enabled);
  const word = (item) => (!item.enabled ? 'Disabled' : item.state === 'attention' ? 'Needs attention' : item.last_scan_at_ms ? 'Enabled · up to date' : 'Enabled · scanning');
  const archived = (root) => source === 'codex' && /(?:^|[\\/])archived_sessions[\\/]?$/.test(root);
  // Older setups sometimes enabled the entire Codex home. Its recursive
  // scan already covers both folders, including a custom CODEX_HOME.
  const codexCandidate = kind => Usage.status?.import_candidates?.find(c => c.source === 'codex' && c.kind === kind)?.root;
  const cleanPath = root => (root || '').replace(/[\\/]+$/, '');
  const codexHome = root => source === 'codex' && !!root && (
    /(?:^|[\\/])\.codex$/.test(cleanPath(root)) ||
    cleanPath(root) === codexCandidate('sessions')?.replace(/[\\/]sessions$/, ''));
  const title = (root) => archived(root) ? 'Codex archive' : usageSource(source);
  const list = roots.map(({ item, index }) => `<div class="u-import-root"><div class="statline"><span class="dot s7 ${item.enabled ? item.state === 'attention' ? 'warn' : 'ok' : 'idle'}"></span><span class="u-strong">${ux(title(item.root))}</span><span class="grow"></span><span class="fg2">${ux(word(item))}</span></div>
    <span class="mono fg2 u-path">${usageSensitive(item.root)}</span>
    ${codexHome(item.root) ? '<span class="meta">This folder also includes archived sessions.</span>' : ''}
    <span class="meta">${item.imported ? `${usageCount(item.imported)} imported · ${usageCount(item.duplicate)} duplicates · ${usageCount(item.skipped)} skipped · ${usageCount(item.unsupported)} unsupported · ${usageCount(item.failed)} failed` : 'Nothing imported yet'} · last scan ${ux(usageTime(item.last_scan_at_ms))}</span>
    ${item.last_error ? `<span class="err meta">${S.private ? 'Import error; details hidden' : ux(item.last_error)}</span>` : ''}
    <div class="u-actions">${usageButton('scan', 'Scan now', `data-source="${source}"`, !item.enabled, 'btn sm')}${usageButton('toggle-import', item.enabled ? 'Disable' : 'Enable', `data-index="${index}"`, false, 'btn sm')}</div></div>`).join('');
  const form = (key, label, placeholder, suggested = '') => {
    const value = S.private ? '' : Usage.roots[key] ?? suggested;
    return `<form data-usage-import="${source}" data-root-key="${key}" class="u-inline"><input name="root" type="${S.private ? 'password' : 'text'}" autocomplete="off" spellcheck="false" aria-label="${ux(label)} root on the server" placeholder="${S.private ? 'Path hidden · enter a root' : placeholder}" value="${ux(value)}"${Usage.busy ? ' disabled' : ''}><button class="btn" type="submit"${Usage.busy ? ' disabled' : ''}>Enable import</button></form>`;
  };
  if (source === 'codex') {
    // Each folder is submitted separately. A configured custom Codex home is
    // a better suggestion for its sibling than the server's default home.
    const active = roots.filter(({ item }) => item.enabled);
    const options = ['sessions', 'archived_sessions'].map((kind) => {
      const archive = kind === 'archived_sessions';
      const same = roots.filter(({ item }) => archived(item.root) === archive);
      if (active.some(({ item }) => codexHome(item.root) || archived(item.root) === archive)) return '';
      const label = archive ? 'Codex archive' : 'Codex history';
      const other = active.length === 1 && cleanPath(active[0].item.root);
      const path = other && /[\\/](?:archived_)?sessions$/.test(other) ? other.replace(/(?:archived_)?sessions$/, kind) : codexCandidate(kind) || '';
      return `<div class="u-import-root"><div class="statline"><span class="dot s7 idle"></span><span class="u-strong">${label}</span><span class="grow"></span><span class="fg2">${same.length ? 'Use another folder' : archive ? 'Optional' : 'Not set up'}</span></div>
        ${archive ? '<p class="meta">Import usage from the entire archive. Past totals may rise. Each response counts once.</p>' : ''}
        ${form(kind, label, '/path/to/.codex/' + kind, path)}</div>`;
    }).join('');
    return `<div class="u-import">${list}${options}</div>`;
  }
  const placeholder = { claude_code: '/path/to/.claude/projects', antigravity: '/path/to/antigravity/brain' }[source] || '/path/to/history';
  const empty = !roots.length ? `<div class="statline"><span class="dot s7 idle"></span><span class="u-strong">${ux(usageSource(source))}</span><span class="grow"></span><span class="fg2">Not set up</span></div>` : '';
  return `<div class="u-import">${list}${empty}${enabled ? '' : form(source, usageSource(source), placeholder)}</div>`;
}
// How a collector's last Antigravity quota reads went (`fusebox collector run --antigravity-quota`).
const USAGE_QUOTA_STATE = { ok: 'read', signed_out: 'agy needs a sign-in', unavailable: 'no answer from agy' };
const usageWatchKey = (k) => (k && String(k).trim()) || 'antigravity';
function usageQuotaHTML(c, i) {
  const quotas = (c.quota || []).filter((q) => q.source === 'antigravity');
  if (!quotas.length) return '';
  return quotas.map((quota) => {
    const key = usageWatchKey(quota.account_key);
    const watcher = (S.accounts || []).find((a) => a.watch && a.watch.collector_id === c.id && usageWatchKey(a.watch.account_key) === key);
    const shown = watcher ? `shown on ${usageSensitive(acctLabel(watcher))}` : 'not shown on any account';
    const who = quota.account_label && (!watcher || acctLabel(watcher) !== quota.account_label) ? ` · ${usageSensitive(quota.account_label)}` : '';
    const line = `<span class="meta${quota.state === 'ok' ? '' : ' warn'}">Antigravity quota${who} · ${ux(USAGE_QUOTA_STATE[quota.state] || quota.state)} · ${ux(usageTime(quota.read_at_ms))} · ${shown}</span>`;
    if (watcher || c.revoked) return line;
    const keyAttr = quota.account_key ? ` data-account-key="${ux(quota.account_key)}"` : '';
    return `${line}<div class="u-actions">${usageButton('watch-account', 'Show as a new account', `data-index="${i}"${keyAttr}`, false, 'btn sm')}<span class="meta">Or open an Antigravity account and pick this collector under Quota source.</span></div>`;
  }).join('');
}
function usageLiveHTML(c) {
  const live = (c.live || []).find((l) => l.source === 't3_code');
  if (!live) return '';
  const state = live.active > 0 ? `${usageCount(live.active)} active` : 'idle';
  return `<span class="meta">T3 Code live · ${state} · ${usageCount(live.turns)} turns · ${ux(usageTime(live.reported_at_ms))}</span>`;
}
function usageCollectorHTML(c, i) {
  const confirming = Usage.confirm && Usage.confirm.id === c.id ? Usage.confirm : null;
  const state = c.revoked ? ['Revoked', 'idle', 'fg2'] : ({ synced: ['Connected', 'ok', 'fg2'], contacted: ['Contacted, not synced', 'ok', 'fg2'], offline: ['Stale', 'warn', 'warn'], enrolled: ['Not yet contacted', 'idle', 'fg2'] })[c.state] || [c.state || 'Unknown', 'idle', 'fg2'];
  const range = c.time_start_ms ? ` · ${ux(usageTime(c.time_start_ms))} → ${ux(usageTime(c.time_end_ms))}` : '';
  const name = usageSensitive(c.label || c.id);
  return `<article class="u-collector${c.revoked ? ' faded' : ''}"><div class="statline"><span class="dot s7 ${state[1]}"></span><span class="u-strong">${name}</span><span class="grow"></span><span class="${state[2]}">${ux(state[0])}</span></div>
    <span class="meta">Last contact ${ux(usageTime(c.last_contact_at_ms))} · last sync ${ux(usageTime(c.last_sync_at_ms))} · ${usageCount(c.pending)} pending</span>
    <span class="meta">${(c.covered_sources || []).map(usageSource).map(ux).join(', ') || 'No sources reported yet'}${range}</span>
    ${(c.progress || []).map((p) => `<span class="meta">${ux(usageSource(p.source))} · ${ux(p.state)} · imported ${usageCount(p.imported)} · duplicates ${usageCount(p.duplicate)} · skipped ${usageCount(p.skipped)} · unsupported ${usageCount(p.unsupported)} · failed ${usageCount(p.failed)} · last scan ${ux(usageTime(p.last_scan_at_ms))} · total historical coverage unknown</span>`).join('')}
    ${usageQuotaHTML(c, i)}
    ${usageLiveHTML(c)}
    ${!c.revoked && !confirming ? `<div class="u-actions">${usageButton('rotate', 'Rotate credential', `data-index="${i}"`, false, 'btn sm')}${usageButton('revoke', 'Revoke', `data-index="${i}"`, false, 'btn sm danger')}</div>` : ''}
    ${confirming ? `<div class="u-confirm" role="alert"><span>${confirming.action === 'revoke' ? `Revoke ${name}? New uploads will be rejected. Stored records stay.` : `Rotate the credential for ${name}? The old one stops working right away. Update the collector with the replacement.`}</span><div class="u-actions">${usageButton('confirm', confirming.action === 'revoke' ? 'Confirm revoke' : 'Confirm rotation', '', false, `btn sm${confirming.action === 'revoke' ? ' u-danger' : ''}`)}${usageButton('cancel', 'Cancel', '', false, 'btn sm ghost')}</div></div>` : ''}
  </article>`;
}
function usageCredentialHTML() {
  if (!Usage.credential) return '';
  return `<div class="u-credential" role="status"><span class="u-strong">One-time credential${Usage.credentialFor ? ` for ${usageSensitive(Usage.credentialFor)}` : ''}</span><span class="meta">Copy it into the collector now. It disappears when you dismiss this.</span><span class="mono usage-secret">${S.private ? '••••••••••••' : ux(Usage.credential)}</span><div class="u-actions">${usageButton('copy-credential', 'Copy', '', false, 'btn sm')}${usageButton('dismiss-credential', 'I saved it', '', false, 'btn sm')}</div></div>`;
}

function usageFocusSelector(el) {
  if (!el || !el.closest('.usage-page, [data-usage-collection]')) return null;
  if (el.dataset.usageCols != null) return '[data-usage-cols]';
  if (el.dataset.usageDay) return `[data-usage-day="${el.dataset.usageDay}"]`;
  if (el.dataset.usageAct) return `[data-usage-act="${el.dataset.usageAct}"]${el.dataset.value ? `[data-value="${el.dataset.value}"]` : ''}${el.dataset.source ? `[data-source="${el.dataset.source}"]` : ''}${el.dataset.index ? `[data-index="${el.dataset.index}"]` : ''}`;
  const fold = el.matches?.('summary') && el.parentElement?.dataset.usageFold;
  if (fold) return `[data-usage-fold="${fold}"] > summary`;
  const form = el.closest('form');
  if (form && el.name) return `${form.id ? `#${form.id}` : `[data-root-key="${form.dataset.rootKey}"]`} [name="${el.name}"]`;
  return null;
}
// The markup each section last received; a section whose markup is unchanged is left alone.
const usagePainted = new WeakMap();
// Repaints the page's sections (all of them unless named) and the usage history where it
// is open. The first call on a fresh route draws the whole page; later calls patch only
// the sections whose markup changed, keeping focus and scroll where they were.
function usageRender(focusSelector, parts) {
  if (S.locked) return;
  if (typeof document !== 'undefined' && document.querySelectorAll && (!parts || parts.includes('collection'))) {
    usagePaintCollection(!parts);
    if (focusSelector) document.querySelector(`[data-usage-collection] ${focusSelector}`)?.focus({ preventScroll: true });
  }
  if (S.route !== 'usage') return;
  const active = document.activeElement;
  const selector = focusSelector || usageFocusSelector(active) || Usage.focus;
  Usage.focus = selector;
  const results = document.getElementById('usage-results');
  if (!results) {
    render();
    if (selector) document.querySelector(selector)?.focus({ preventScroll: true });
    return;
  }
  let lost = !active || active === document.body;
  for (const name of parts || Object.keys(USAGE_PARTS)) {
    // The forecast's explanation is inside the figure's section.
    const el = document.getElementById(`usage-part-${name === 'how' ? 'cost' : name}`), draw = USAGE_PARTS[name === 'how' ? 'cost' : name];
    if (!el || !draw) continue;
    const need = USAGE_NEEDS[name];
    if (Usage.loading && need && (!Usage.summary || !Usage[need]) && usagePainted.get(el)) continue;
    const html = draw();
    if (usagePainted.get(el) === html) continue;
    if (el.contains(active)) lost = true;
    el.innerHTML = html;
    usagePainted.set(el, html);
    if (name === 'cost' && Usage.barAt != null) usageBarAt(Usage.barAt);
  }
  results.setAttribute('aria-busy', String(Usage.loading && !Usage.summary));
  // Focus goes back where it was when a repaint took it away, or where the caller asked.
  if (selector && (focusSelector || lost || !document.contains(active))) document.querySelector(selector)?.focus({ preventScroll: true });
}
// Hover and stacking only touch the chart; the rest of the page keeps its DOM.
function usageRenderChart() {
  const el = typeof document !== 'undefined' && document.getElementById('usage-chart');
  if (!el) return;
  const focus = usageFocusSelector(document.activeElement);
  el.innerHTML = usageChartHTML();
  // The section's markup now differs from what it last received as a whole.
  const part = document.getElementById('usage-part-days');
  if (part) usagePainted.delete(part);
  if (focus) el.querySelector(focus)?.focus({ preventScroll: true });
}
// A pointer/focus move changes only selection and its readout. Retaining the bar
// elements also keeps the browser's hovered/focused target stable.
function usageHover(day) {
  if (S.route !== 'usage' || Usage.hoverDay === day) return;
  Usage.hoverDay = day;
  const el = document.getElementById('usage-chart');
  const readout = el?.querySelector('.u-readout');
  if (!readout) return usageRenderChart();
  const chart = usageChartData(), hover = chart.series.findIndex((d) => d.date === day);
  for (const bar of el.querySelectorAll('[data-usage-day]')) {
    const selected = hover >= 0 && bar.dataset.usageDay === day;
    const cls = `u-bar${hover >= 0 && !selected ? ' dim' : ''}${selected ? ' on' : ''}`;
    if (bar.className !== cls) bar.className = cls;
  }
  readout.innerHTML = usageReadoutHTML(chart, hover);
  const part = document.getElementById('usage-part-days');
  if (part) usagePainted.delete(part);
}
// The light and dark themes draw the lines and groups in other tones.
function usageThemeChanged() {
  usageRenderChart(); usageRender(undefined, ['speed']);
}
// Account changes reach account names in the filter and the tables.
function usageAccountsChanged() {
  usageRender(undefined, ['head', 'where', 'tokens']);
}
// A new forecast reaches the figure's sentence and its chart. Without one, a day's hours
// have to be read instead.
function usageForecastChanged() {
  usageRender(undefined, ['cost']);
  if (Usage.summary && !Usage.loading) usageReadHours(Usage.sequence);
}
// What each read feeds.
const USAGE_READ_PARTS = {
  summary: ['head', 'notices', 'cost', 'where', 'tokens', 'costDetails', 'speed', 'days', 'clients', 'entrypoints', 'facts'],
  status: ['notices', 'facts', 'collection'],
  entrypoints: ['where', 'entrypoints'],
  speed: ['where', 'speed'],
  costDetails: ['costDetails'],
  base: ['cost', 'where', 'tokens'], baseEntrypoints: ['where'], baseSpeed: ['where'],
};
const USAGE_LOAD_PARTS = USAGE_READ_PARTS.summary;
const usageQuery = (filters = Usage.filters) => UsageTools.query(Usage.range, filters, Usage.timezone);
function usageSelectStack(summary) {
  const combined = summary?.combined;
  if (combined?.trends?.[Usage.stack]) {
    combined.stack = Usage.stack; combined.trend = combined.trends[Usage.stack];
  }
  return summary;
}
const usageReads = new Map();
function usageCancelRead(field) {
  const controller = usageReads.get(field);
  if (!controller) return;
  usageReads.delete(field);
  controller.abort();
}
function usageCancelReads() {
  for (const field of usageReads.keys()) usageCancelRead(field);
}
function usageSuspendReads() {
  ++Usage.sequence;
  usageCancelReads();
  Usage.loading = false; Usage.loaded = false; Usage.costDetails = null; Usage.costPending = false;
}
async function usageRead(field, path, sequence) {
  usageCancelRead(field);
  const controller = new AbortController();
  usageReads.set(field, controller);
  // Keep both guards: a transport may finish even after its signal is aborted.
  const current = () => !controller.signal.aborted && usageReads.get(field) === controller && sequence === Usage.sequence;
  try {
    const value = await api(path, { signal: controller.signal });
    if (current()) {
      Usage[field] = field === 'summary' ? usageSelectStack(value) : value;
    }
  } catch (e) {
    if (current() && e.name !== 'AbortError') {
      if (field !== 'status') Usage[field] = null;
      // Without the others the page only lacks what they add.
      if (field === 'summary' || field === 'status') Usage.error = e.message === 'locked' ? 'Management authentication required.' : e.message;
    }
  } finally {
    const active = current();
    if (usageReads.get(field) === controller) usageReads.delete(field);
    if (active && field === 'costDetails') {
      Usage.costPending = false;
      Usage.costUpdated = Date.now();
    }
    if (active) usageRender(undefined, USAGE_READ_PARTS[field]);
  }
}
// Read saved prices only while the section is open. Let the usual dashboard
// reads finish first so this scan never occupies one of their reader slots.
function usageReadCosts(sequence) {
  Usage.costQuery = usageQuery();
  Usage.costPending = true;
  const read = Usage.loading ? null : usageRead('costDetails', `/usage/cost-details?${Usage.costQuery}`, sequence);
  usageRender(undefined, ['costDetails']);
  return read;
}
async function usageLoad(automatic = false) {
  const u = Usage, sequence = ++u.sequence, on = usageFilters();
  usageCancelReads();
  u.loading = true; u.error = ''; u.loaded = true;
  let query;
  try {
    query = usageQuery();
    if (query !== u.costQuery) u.costDetails = null;
    // A month may contain hundreds of thousands of price snapshots. Refresh
    // less often than the summary, but keep a requested comparison pending
    // until it finishes, even if a timer interrupts it or the summary fails.
    u.costPending = u.folds.has('costDetails') &&
      (u.costPending || !automatic || query !== u.costQuery || Date.now() - u.costUpdated >= 5 * 60000);
    usageRender(undefined, USAGE_LOAD_PARTS);
    // Each section renders as soon as its own read completes.
    await Promise.allSettled([
      usageRead('summary', `/usage/dashboard?${query}&stack=${u.stack}`, sequence),
      usageRead('entrypoints', `/usage/entrypoints?${query}`, sequence),
      usageRead('speed', `/usage/speed?${query}`, sequence),
      usageRead('status', '/usage/status', sequence),
      // The same period with nothing selected.
      ...(on.length ? [usageRead('base', `/usage/dashboard?${usageQuery({})}&stack=${u.stack}`, sequence)] : []),
      ...(on.join() === 'entrypoint' ? [usageRead('baseEntrypoints', `/usage/entrypoints?${usageQuery({})}`, sequence)] : []),
      ...(on.join() === 'model' ? [usageRead('baseSpeed', `/usage/speed?${usageQuery({})}`, sequence)] : []),
    ]);
  } catch (e) { if (sequence === u.sequence) u.error = e.message === 'locked' ? 'Management authentication required.' : e.message; }
  finally {
    if (sequence === u.sequence) {
      u.loading = false;
      if (query && u.costPending && u.summary) usageReadCosts(sequence);
      usageRender(undefined, USAGE_LOAD_PARTS);
    }
  }
  if (sequence === u.sequence && u.summary) await usageReadHours(sequence);
}
// One day's cost by the hour, when the forecast doesn't say: for another day than today,
// and for what is selected. An hour at a time, and each one only once: the past doesn't
// change (calls that end late reach back an hour or two).
async function usageReadHours(sequence) {
  const u = Usage, forecast = typeof S !== 'undefined' ? S.forecast : undefined, some = usageFilters().length > 0, today = u.range.start === usageToday();
  if (!usageByHour() || forecast === undefined || today && !some && (!forecast || usageForecast())) return;
  const key = usageHoursKey(), controller = new AbortController();
  usageCancelRead('hours');
  usageReads.set('hours', controller);
  if (u.hours?.key !== key) u.hours = { key, at: new Map(), done: false };
  const h = u.hours, now = Date.now(), known = today && usageForecast() ? new Map(forecast.day.hours.map((x) => [x.at_ms, x])) : null;
  const current = () => !controller.signal.aborted && sequence === u.sequence && u.hours === h;
  try {
    for (const { at, end } of usageDayHours()) {
      if (at >= now) break;
      if (h.at.has(at) && at < now - 3 * 3600e3 || known?.get(at)?.used === 0) continue;
      const q = new URLSearchParams(usageQuery());
      q.set('start', new Date(at).toISOString()); q.set('end', new Date(end).toISOString());
      const t = (await api(`/usage/dashboard?${q}`, { signal: controller.signal }))?.combined?.totals || {};
      if (!current()) return;
      h.at.set(at, { cost: Number(t.estimated_cost_nanos || 0), calls: Number(t.observations || 0), unpriced: Number(t.unpriced || 0) });
    }
    h.done = true; h.failed = false;
  } catch { if (current() && !h.done) h.failed = true; } finally {
    if (usageReads.get('hours') === controller) usageReads.delete('hours');
  }
  if (current()) usageRender(undefined, ['cost']);
}
// Both chart groupings arrive in the same snapshot; toggling needs no round trip.
function usageLoadStack() {
  usageSelectStack(Usage.summary); usageRenderChart();
}
// Range and filter changes read everything again.
function usageReload() {
  Object.assign(Usage, { hoverDay: null, barAt: null, summary: null, entrypoints: null, speed: null });
  if (!usageFilters().length) Object.assign(Usage, { base: null, baseEntrypoints: null, baseSpeed: null });
  return usageLoad();
}
// Another period: nothing from the last one fits.
function usageSetRange(range) {
  Object.assign(Usage, { range, customError: '', showAll: false, base: null, baseEntrypoints: null, baseSpeed: null });
  return usageReload();
}
// Selecting something, or letting go of it. What the page shows with nothing selected is
// kept, so the rest of each bar and the other rows are there at once.
function usageSetFilters(filters) {
  const u = Usage;
  if (!usageFilters().length) Object.assign(u, { base: u.summary, baseEntrypoints: u.entrypoints, baseSpeed: u.speed });
  Object.assign(u.filters, filters);
  if (usageFilters().length || !u.base) return usageReload();
  Object.assign(u, { costDetails: null, summary: usageSelectStack(u.base), entrypoints: u.baseEntrypoints || u.entrypoints, speed: u.baseSpeed || u.speed, base: null, baseEntrypoints: null, baseSpeed: null, barAt: null });
  // usageLoad renders immediately, with the comparison already marked as
  // loading. An earlier render would announce an error to screen readers.
  return usageLoad();
}
async function usageMutate(path, body, after) {
  Usage.busy = true; Usage.actionError = ''; usageRender();
  try {
    const r = await api(path, { method: 'POST', ...(body ? { body: JSON.stringify(body) } : {}) });
    if (after) after(r);
    await (S.route === 'usage' ? usageLoad() : usageLoadStatus());
  } catch (e) { Usage.actionError = e.message; }
  finally { Usage.busy = false; usageRender(); }
}
// Shows a period with nothing selected but what is given, whatever page asks and whatever
// was selected before. A client's name and id stay out of the address.
function usageOpen(preset, filters, now) {
  Object.assign(Usage, {
    preset, range: usagePresetRange(preset, now), filters: { provider: '', model: '', account: '', client: '', entrypoint: '', ...filters },
    dim: 'model', period: '', showAll: false, hoverDay: null, barAt: null, customError: '', focus: null,
    summary: null, entrypoints: null, speed: null, base: null, baseEntrypoints: null, baseSpeed: null, loaded: false, loading: false,
  });
  if (typeof document === 'undefined') return;
  if (S.route === 'usage') { render(); window.scrollTo(0, 0); return; }
  // Unless the caller already went there.
  queueMicrotask(() => { if (!/^#\/?(?:usage|activity)(?:[/?]|$)/.test(location.hash)) location.hash = '#/activity'; });
}
// One client's spending this month ('month') or today ('day').
function usageOpenClient(clientId, scope = 'month', now = new Date()) {
  if (clientId) usageOpen(scope === 'day' ? '1' : 'month', { client: clientId }, now);
}
// Today, all of it: what Home's figure is about.
const usageOpenToday = (now = new Date()) => usageOpen('1', {}, now);
function bindUsage() {
  if (usageShell && typeof document !== 'undefined' && document.getElementById) {
    for (const [name, html] of Object.entries(usageShell)) {
      const el = document.getElementById(`usage-part-${name}`);
      if (el) usagePainted.set(el, html);
    }
  }
  usageShell = null;
  if (!Usage.loaded && !Usage.loading) usageLoad();
}

if (typeof document !== 'undefined') {
  document.addEventListener('input', (event) => {
    const form = event.target.closest('[data-usage-import]');
    if (form && event.target.name === 'root') Usage.roots[form.dataset.rootKey] = event.target.value;
    if (event.target.closest('#usage-enroll')) Usage.collectorDraft = event.target.value;
  });
  document.addEventListener('submit', (event) => {
    const form = event.target;
    if (!form.matches('#usage-range, #usage-enroll, [data-usage-import]')) return;
    event.preventDefault();
    if (Usage.busy) return;
    const values = new FormData(form);
    if (form.id === 'usage-range') {
      try {
        const start = values.get('start'), through = values.get('through'), today = usageToday(), min = UsageTools.shift(today, -USAGE_HISTORY_DAYS);
        UsageTools.shift(start, 0); UsageTools.shift(through, 0);
        if (through < start) throw new Error('The end date must be on or after the start date.');
        if (start < min || through > today) throw new Error(`Choose dates between ${UsageTools.shortDate(min)}, ${min.slice(0, 4)} and ${UsageTools.shortDate(today)}, ${today.slice(0, 4)}.`);
        usageSetRange({ start, through, end: UsageTools.shift(through, 1) });
      } catch (e) { Usage.customError = e.message; usageRender(); }
    } else if (form.id === 'usage-enroll') {
      const label = String(values.get('label') || Usage.collectorDraft).trim();
      if (!label) return;
      if (Usage.credential) { Usage.actionError = 'Save and dismiss the current credential before enrolling another collector.'; usageRender(); return; }
      usageMutate('/usage/collectors', { label }, (r) => { Usage.credential = r.credential || null; Usage.credentialFor = r.collector?.label || label; Usage.collectorDraft = ''; });
    } else {
      const source = form.dataset.usageImport, key = form.dataset.rootKey;
      const root = String(values.get('root') || '').trim();
      if (!root) { Usage.actionError = 'Enter a history root on the server.'; usageRender(); return; }
      usageMutate('/usage/imports', { source, root, enabled: true }, () => { delete Usage.roots[key]; });
    }
  });
  document.addEventListener('mouseover', (event) => {
    if (usagePhone()) return;
    const bar = event.target.closest?.('[data-usage-day]');
    if (bar) usageHover(bar.dataset.usageDay);
  });
  document.addEventListener('mouseout', (event) => {
    const bars = event.target.closest?.('[data-usage-bars]');
    if (bars && !bars.contains(event.relatedTarget) && !usagePhone()) usageHover(null);
  });
  document.addEventListener('focusin', (event) => {
    const bar = event.target.closest?.('[data-usage-day]');
    if (bar && !usagePhone()) usageHover(bar.dataset.usageDay);
  });
  // The speed chart's readout follows the pointer, once a frame, without a repaint.
  let speedFrame = 0, speedAt = null;
  const speedHover = (plot, x) => {
    speedAt = [plot, x];
    if (!speedFrame) speedFrame = requestAnimationFrame(() => { speedFrame = 0; if (speedAt && document.contains(speedAt[0])) usageSpeedHover(...speedAt); });
  };
  document.addEventListener('mousemove', (event) => {
    const plot = event.target.closest?.('[data-usage-speed-plot]');
    if (plot && !usagePhone()) speedHover(plot, event.clientX);
  });
  document.addEventListener('mouseout', (event) => {
    const plot = event.target.closest?.('[data-usage-speed-plot]');
    if (plot && !plot.contains(event.relatedTarget)) speedHover(plot, null);
  });
  document.addEventListener('click', (event) => {
    const plot = event.target.closest('[data-usage-speed-plot]');
    if (plot) return speedHover(plot, event.clientX);
    const bar = event.target.closest('[data-usage-day]');
    if (bar) return usageHover(Usage.hoverDay === bar.dataset.usageDay && usagePhone() ? null : bar.dataset.usageDay);
    const el = event.target.closest('[data-usage-act]');
    if (!el || el.disabled) return;
    const act = el.dataset.usageAct, index = Number(el.dataset.index);
    if (act === 'refresh-costs') return usageReadCosts(Usage.sequence);
    if (act === 'refresh') { if (Usage.preset !== 'custom') Usage.range = usagePresetRange(Usage.preset); return usageLoad(); }
    if (act === 'last-30') return usageSetRange(UsageTools.range(30));
    if (act === 'range') {
      Usage.preset = el.dataset.value; Usage.customError = '';
      if (Usage.preset === 'custom') return usageRender('#usage-range [name="start"]', ['head']);
      return usageSetRange(usagePresetRange(Usage.preset));
    }
    if (act === 'stack') { if (Usage.stack !== el.dataset.value) { Usage.stack = el.dataset.value; usageLoadStack(); } return; }
    if (act === 'metric') { Usage.metric = el.dataset.value; return usageRenderChart(); }
    if (act === 'period') { Usage.period = el.dataset.value; Usage.hoverDay = null; return usageRenderChart(); }
    if (act === 'dim') { Usage.dim = el.dataset.value; Usage.showAll = false; return usageRender(undefined, ['where', 'tokens']); }
    if (act === 'show-all') { Usage.showAll = !Usage.showAll; return usageRender(undefined, ['where', 'tokens']); }
    if (act === 'show-facts') { usageFoldOpen('facts', true); return document.querySelector('[data-usage-fold="facts"]')?.scrollIntoView({ block: 'nearest' }); }
    if (act === 'speed-pick') {
      const picked = Usage.speedPicked || {}, key = el.dataset.value;
      if (key in picked) delete picked[key];
      else {
        const used = new Set(Object.values(picked)), slot = [...Array(USAGE_SPEED_PICKS).keys()].find((i) => !used.has(i));
        if (slot == null) { if (typeof toast === 'function') toast(`Up to ${USAGE_SPEED_PICKS} models at a time`); return; }
        picked[key] = slot;
      }
      Usage.speedPicked = picked;
      return usageRender(`[data-usage-act="speed-pick"][data-value="${CSS.escape(key)}"]`, ['speed']);
    }
    if (act === 'speed-provider') { Usage.speedProvider = el.dataset.value; Usage.speedAll = false; return usageRender(undefined, ['speed']); }
    if (act === 'speed-sort') { Usage.speedSort = el.dataset.value; return usageRender(undefined, ['speed']); }
    if (act === 'speed-all') { Usage.speedAll = !Usage.speedAll; return usageRender(undefined, ['speed']); }
    if (act === 'speed-metric') { Usage.speedMetric = el.dataset.value; return usageRender(undefined, ['speed']); }
    if (act === 'clients-all') { Usage.clientsAll = !Usage.clientsAll; return usageRender(undefined, ['clients']); }
    if (act === 'filter-row') {
      const id = Usage.rows[index];
      if (id == null) return;
      return usageSetFilters({ [Usage.dim]: Usage.filters[Usage.dim] === id ? '' : id });
    }
    if (act === 'clear-filter' || act === 'clear-filters') {
      Usage.focus = null;
      usageSetFilters(act === 'clear-filters' ? { provider: '', model: '', account: '', client: '', entrypoint: '' } : { [el.dataset.value]: '' });
      return document.querySelector(`[data-usage-act="range"][data-value="${Usage.preset}"]`)?.focus({ preventScroll: true });
    }
    if (act === 'open-collection') return usageOpenCollection();
    if (act === 'scan') return usageMutate('/usage/imports/scan', { source: el.dataset.source });
    if (act === 'toggle-import') {
      const item = Usage.shown?.imports?.[index];
      if (item) return usageMutate('/usage/imports', { source: item.source, root: item.root, enabled: !item.enabled });
    }
    if (act === 'revoke' || act === 'rotate') {
      if (Usage.credential && act === 'rotate') { Usage.actionError = 'Save and dismiss the current credential before rotating another.'; return usageRender(); }
      const collector = Usage.shown?.collectors?.[index];
      if (collector) Usage.confirm = { action: act, id: collector.id, label: collector.label || collector.id };
      return usageRender('[data-usage-act="confirm"]');
    }
    if (act === 'watch-account') {
      const collector = Usage.shown?.collectors?.[index];
      const accountKey = el.dataset.accountKey || null;
      const body = accountKey ? { account_key: accountKey } : {};
      if (collector) return usageMutate(`/usage/collectors/${encodeURIComponent(collector.id)}/watch-account`, body, () => { toast('Added an Antigravity account'); if (typeof refreshAccounts === 'function') refreshAccounts(); });
    }
    if (act === 'cancel') { Usage.confirm = null; return usageRender('#usage-enroll input'); }
    if (act === 'confirm' && Usage.confirm) {
      const c = Usage.confirm; Usage.confirm = null;
      return usageMutate(`/usage/collectors/${encodeURIComponent(c.id)}/${c.action}`, null, (r) => { if (c.action === 'rotate') { Usage.credential = r.credential || null; Usage.credentialFor = c.label; } });
    }
    if (act === 'dismiss-credential') { Usage.credential = null; Usage.credentialFor = null; return usageRender('#usage-enroll input'); }
    if (act === 'copy-credential') navigator.clipboard.writeText(Usage.credential).then(() => toast('Enrollment credential copied')).catch(() => { Usage.actionError = 'Clipboard unavailable. Turn privacy off and select the credential to copy it.'; usageRender(); });
  });
  // The cost chart reads out the bar under the pointer, or the one the arrow keys reach.
  const barUnder = (event) => {
    const cols = event.target.closest?.('[data-usage-cols]');
    if (!cols) return;
    const box = cols.getBoundingClientRect(), n = Usage.bars.length;
    usageBarAt(Math.max(0, Math.min(n - 1, Math.floor((event.clientX - box.left) / box.width * n))));
  };
  document.addEventListener('pointermove', barUnder);
  document.addEventListener('pointerdown', barUnder);
  document.addEventListener('pointerout', (event) => {
    const cols = event.target.closest?.('[data-usage-cols]');
    if (cols && event.pointerType !== 'touch' && !cols.contains(event.relatedTarget)) usageBarAt(null);
  });
  document.addEventListener('focusout', (event) => { if (event.target.matches?.('[data-usage-cols]') && document.contains(event.target)) usageBarAt(null); });
  document.addEventListener('keydown', (event) => {
    if (!event.target.matches?.('[data-usage-cols]')) return;
    const n = Usage.bars.length, now = Usage.bars.findIndex((b) => b.now), at = Usage.barAt ?? (now < 0 ? n - 1 : now);
    const to = { ArrowRight: Usage.barAt == null ? at : at + 1, ArrowLeft: Usage.barAt == null ? at : at - 1, Home: 0, End: n - 1 }[event.key];
    if (to == null || !n) return;
    event.preventDefault();
    usageBarAt(Math.max(0, Math.min(n - 1, to)));
  });
  document.addEventListener('toggle', (event) => {
    const id = event.target.dataset?.usageFold;
    if (id) usageFoldOpen(id, event.target.open);
  }, true);
  addEventListener('hashchange', () => {
    if (!/^#\/?(?:usage|activity)(?:[/?]|$)/.test(location.hash)) usageSuspendReads();
  });
  addEventListener('pagehide', usageSuspendReads);
  addEventListener('pageshow', (event) => {
    if (event.persisted && S.route === 'usage' && !S.locked) bindUsage();
  });
}

// Refresh persistent analytics while the page is open; never interrupts a source action.
if (typeof document !== 'undefined') setInterval(() => {
  if (S.locked || Usage.loading || Usage.busy || document.hidden) return;
  if (S.route !== 'usage') { if (document.querySelector('[data-usage-collection]')) usageLoadStatus(); return; }
  if (Usage.preset !== 'custom') Usage.range = usagePresetRange(Usage.preset);
  usageLoad(true);
}, 60000);
