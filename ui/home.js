'use strict';

// Home, and the panel at the side that every detail opens in.
//
// Home answers three questions in this order: does something need me, what is left on each
// account (and will it last), and what does today look like. Everything about one account,
// client, model or request opens in the same side panel (SIDES), over whatever page is open.

// ---------------------------------------------------------------- side panel

// What the side panel can show, by kind. Each has:
//   title(id), sub(id)   the panel's heading and the line under it (HTML)
//   logo(id)             its logo (HTML), when it has one
//   body(id)             its content (HTML)
//   gone(id)             true once the thing no longer exists, which closes the panel
//   keep(id)             true while a form in it is being filled in: live updates leave it be
//   open(id), close(id)  called as it opens and closes
//   page, hash(id)       the page it belongs to and its address there, so it can be linked to
// Clients, models and requests add theirs in their own files.
const SIDES = {};
const sideKey = (s) => (s ? `${s.kind}:${s.id ?? ''}` : '');

// The addresses of the pages themselves.
const PAGE_HASH = { overview: '#/home', clients: '#/clients', models: '#/models', usage: '#/activity', requests: '#/requests', config: '#/settings' };

let sideOpener = null;
// Opens a panel; over an open one it goes on top, with a way back. On the page it belongs
// to, the address follows, so it can be shared and survives a reload.
function openSide(kind, id = '', { route = false } = {}) {
  const side = SIDES[kind];
  if (!side || side.gone?.(id)) return;
  const next = { kind, id };
  if (sideKey(S.side) === sideKey(next)) return renderSide();
  if (S.side) { SIDES[S.side.kind].cover?.(S.side.id); S.sideBack.push(S.side); }
  else { sideOpener = document.activeElement; S.sideBack = []; }
  showSide(next);
  if (!route && !privateId() && !S.sideBack.length && side.hash && S.route === side.page) history.pushState(null, '', side.hash(id));
}

function showSide(next) {
  S.side = next;
  S.drawer = next?.kind === 'account' ? next.id : null;
  S.confirm = null;
  if (next) SIDES[next.kind].open?.(next.id);
  renderSide();
  document.body.style.overflow = next ? 'hidden' : '';
  if (next) $('#drawer [data-act="close-side"]')?.focus({ preventScroll: true });
}

function backSide() {
  if (!S.sideBack.length) return closeSide();
  SIDES[S.side.kind].close?.(S.side.id);
  showSide(S.sideBack.pop());
}

function closeSide({ route = false } = {}) {
  if (!S.side) return;
  for (const s of [...S.sideBack, S.side]) SIDES[s.kind].close?.(s.id);
  S.sideBack = [];
  showSide(null);
  if (!route && parseHash().side) history.replaceState(null, '', PAGE_HASH[S.route] || '#/home');
  if (sideOpener && document.contains(sideOpener)) sideOpener.focus({ preventScroll: true });
  sideOpener = null;
}

// Draws the open panel. While the same one stays open only its heading and content are
// repainted, so it keeps its place and focus.
// `force` repaints it even while a form in it is being filled in, putting back what was typed.
function renderSide({ force = false } = {}) {
  const slot = $('#lay-drawer');
  if (!slot) return;
  const s = S.side;
  const side = s && SIDES[s.kind];
  if (s && side.gone?.(s.id)) return S.sideBack.length ? backSide() : closeSide();
  if (!s) { slot.innerHTML = ''; return; }
  if ($('#drawer')?.dataset.side === sideKey(s)) {
    patchChanged('side-head', sideHeadHTML);
    if (!side.keep?.(s.id)) patchChanged('side-body', side.body, s.id);
    else if (force) { side.cover?.(s.id); keepTyped($('#side-body'), () => patch('side-body', side.body, s.id)); }
    side.drawn?.(s.id);
    return;
  }
  slot.innerHTML = `<div class="scrim" data-act="close-side"></div>
    <aside class="drawer" id="drawer" data-side="${esc(sideKey(s))}" role="dialog" aria-modal="true" aria-labelledby="side-title">
      <div class="drawer-head" id="side-head"></div>
      <div class="drawer-body" id="side-body"></div>
    </aside>`;
  writeHTML($('#side-head'), sideHeadHTML());
  writeHTML($('#side-body'), side.body(s.id));
  side.drawn?.(s.id);
}

// Runs `repaint` and puts back what was typed in the element's fields.
function keepTyped(el, repaint) {
  const field = (f) => (f.id ? `#${CSS.escape(f.id)}` : f.name ? `[name="${CSS.escape(f.name)}"]` : null);
  const typed = $$('input:not([type="checkbox"]):not([type="radio"]), textarea, select', el).map((f) => [field(f), f.value]).filter(([sel]) => sel);
  repaint();
  for (const [sel, value] of typed) { const f = $(sel, el); if (f && f.value !== value) f.value = value; }
}

function sideHeadHTML() {
  const { kind, id } = S.side;
  const side = SIDES[kind];
  const sub = side.sub?.(id) || '';
  return `${S.sideBack.length ? `<button class="icon-btn" type="button" data-act="back-side" aria-label="Back" title="Back">${ICON.back}</button>` : ''}
    ${side.logo?.(id) || ''}<div class="cell2"><h2 id="side-title">${side.title(id)}</h2>${sub ? `<span class="sub">${sub}</span>` : ''}</div>
    <button class="icon-btn" type="button" data-act="close-side" aria-label="Close" title="Close (Esc)">${ICON.x}</button>`;
}

// A part of a panel that starts folded and stays as you left it (see lastOpen in app.js).
function foldHTML(id, title, body, cls = '') {
  return `<details class="fold ${cls}" data-last="${esc(id)}"${lastOpen.has(id) ? ' open' : ''}><summary>${title}</summary><div class="fold-body">${body}</div></details>`;
}

// ---------------------------------------------------------------- forecast

// Where usage is heading (`/api/usage/forecast`): today's cost by midnight, this month's,
// each client's budget, and what is likely left of every limit when it resets. It changes
// slowly, so it is read once a minute while the dashboard is open: every page counts what
// needs you, and a client's spent budget comes from here.
const FORECAST_EVERY = 60000;
let forecastLoading = null;
function loadForecast(force = false) {
  if (S.locked || forecastLoading) return forecastLoading;
  if (!force && Date.now() - S.forecastTried < FORECAST_EVERY) return null;
  S.forecastTried = Date.now();
  const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  const stop = new AbortController();
  const late = setTimeout(() => stop.abort(), 20000);
  forecastLoading = api(`/usage/forecast?timezone=${encodeURIComponent(zone)}`, { signal: stop.signal }).catch(() => null).then((f) => {
    if (f) Object.assign(S, { forecast: f, forecastAt: Date.now() });
    if (f || !S.forecast) { S.forecast ||= NO_FORECAST(); forecastShown(); } else expireForecast();
  }).finally(() => { clearTimeout(late); forecastLoading = null; });
  return forecastLoading;
}
const NO_FORECAST = () => ({ ready: false, reason: 'unavailable', limits: {}, clients: {} });
// Without a new one the last forecast stays for ten minutes, rather than blinking away.
function expireForecast() {
  if (!S.forecast?.ready || Date.now() - S.forecastAt <= 10 * FORECAST_EVERY) return;
  S.forecast = NO_FORECAST();
  forecastShown();
}
function forecastShown() {
  if (S.locked || !S.overview) return;
  renderFaults();
  if (S.route === 'overview') patchHome();
  if (S.route === 'usage' && typeof usageForecastChanged === 'function') usageForecastChanged();
  if (S.route === 'clients' && typeof clientsForecastChanged === 'function') clientsForecastChanged();
  renderSide();
}

const usd = (nano) => `$${(Number(nano || 0) / 1e9).toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
// A forecast isn't exact to the cent, so it isn't written as if it were.
const usdAbout = (nano) => {
  const v = Number(nano || 0) / 1e9;
  return v >= 10 ? `$${Math.round(v).toLocaleString('en-US')}` : `$${v.toFixed(2)}`;
};

// Today's forecast, while it is about today: not yesterday's just after midnight.
function dayForecast() {
  const d = S.forecast?.ready && S.forecast.day;
  const now = new Date();
  return d && d.date === `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}-${String(now.getDate()).padStart(2, '0')}` ? d : null;
}

// The forecast for one of an account's windows, while it is about the same window and as
// much of it was used then as now. A few points further on, a new one is asked for.
function forecastOf(a, w) {
  if (!w?.resets_at || a.disabled || a.watch) return null;
  const f = (S.forecast?.limits?.[a.id] || []).find((x) => x.name === w.name && (x.model || null) === (w.model || null));
  if (!f || Math.abs(Date.parse(f.resets_at) - Date.parse(w.resets_at)) > 600e3) return null;
  if (Math.abs(Number(w.used) - Number(f.used)) <= 3) return f;
  if (Date.now() - S.forecastTried > 10000) setTimeout(() => loadForecast(true));
  return null;
}

// ---------------------------------------------------------------- limits

// A moment as people say it: the time today, and the day with it for any other day.
// "19:09" today, "Fri 02:40" this week, "Sun 3 Jan 14:00" after that.
const dayTime = (iso) => (daysAhead(iso) === 0 ? hm(iso) : `${daysAhead(iso) < 6 ? weekday(iso) : dayDate(iso)} ${hm(iso)}`);
// In days of the calendar: from the sixth on, a weekday alone could be read as an earlier one.
const daysAhead = (iso) => Math.round((new Date(iso).setHours(0, 0, 0, 0) - new Date().setHours(0, 0, 0, 0)) / 86400e3);
// Only the time within half a day, else only the day.
function shortTime(iso) {
  if (new Date(iso) - Date.now() < 12 * 3600e3 || daysAhead(iso) === 0) return hm(iso);
  return daysAhead(iso) < 6 ? weekday(iso) : dayDate(iso);
}
// "Claude Ultra", "ChatGPT Plus": the subscription by the name it is sold under.
const serviceName = (a) => [a.provider === 'codex' && a.kind === 'oauth' ? 'ChatGPT' : provName(a), planName(a)].filter(Boolean).join(' ');

// What a window has left now, what is likely left when it resets, and whether it lasts.
function limitState(a, w) {
  const q = quotaOf(w);
  if (!q) return null;
  const spent = q.exhausted || windowSpent(a, w);
  const f = spent ? null : forecastOf(a, w);
  const out = f?.out_at && Date.parse(f.out_at) > Date.now() ? f.out_at : null;
  const likely = f ? Math.max(0, Math.min(q.remaining, out ? 0 : f.left_at_reset)) : null;
  return { q, left: q.remaining, spent, f, out, likely };
}

// One limit: "45% left · resets Wed 00:50", a bar whose faded blocks are likely used before
// the reset, and in words what that comes to. In the list (`row`) the bar is only what is left
// now, and the words only when it resets, or runs out before that, by the day alone; its panel
// has the rest of the forecast.
function limitHTML(a, w, name = '', row = false) {
  const s = limitState(a, w);
  const label = name || windowTitle(w || { name: 'week' });
  if (!s) return `<div class="lim"><span class="lim-top"><span class="nm">${esc(label)}</span><span class="dim">Not reported yet</span></span>${limitBarHTML(null, label)}</div>`;
  const brief = !row ? '' : s.out ? `<span class="rs warn">runs out ${esc(shortTime(s.out))}</span>` : w.resets_at ? `<span class="rs">${s.spent ? 'back' : 'resets'} ${esc(shortTime(w.resets_at))}</span>` : '';
  const reset = brief || (w.resets_at ? `<span class="rs">resets ${esc(dayTime(w.resets_at))}</span>` : '<span class="rs">no reset time</span>');
  const then = row ? '' : s.spent ? (w.resets_at ? 'Full again then' : '')
    : s.out ? `<span class="warn">Runs out about ${esc(dayTime(s.out))}</span>`
      : s.f ? `Likely ${quotaPercent(s.likely)} left by then` : '';
  const range = !row && s.f && !s.out && s.f.low != null ? ` Between ${quotaPercent(s.f.low)} and ${quotaPercent(s.f.high)} left is possible.` : s.out ? ` It likely runs out about ${dayTime(s.out)}.` : '';
  const tip = w.resets_at ? ` title="${esc(`${label} resets ${fullResetTime(w.resets_at)}.${range}`)}"` : '';
  return `<div class="lim${w.group ? ' grp' : ''}"${tip}><span class="lim-top"><span class="nm">${esc(label)}</span>${s.spent ? '<b class="err">Used up</b>' : `<b>${quotaPercent(s.left)} left</b>`}${reset}</span>
    ${limitBarHTML(row ? { ...s, f: null, likely: null } : s, label, w.resets_at)}${then ? `<span class="then">${then}</span>` : ''}</div>`;
}

// Twenty blocks of 5%: `lit` percent of them, of which the last `fading` percent are faded.
// Anything above nothing shows at least one.
function blocksHTML(lit, fading = 0) {
  const blocks = (v) => (v > 0 ? Math.max(1, Math.round(Math.min(100, v) / 5)) : 0);
  const all = blocks(lit), stay = Math.min(all, blocks(lit - fading));
  return Array.from({ length: 20 }, (_, i) => (i < stay ? '<i class="on"></i>' : i < all ? '<i class="go"></i>' : '<i></i>')).join('');
}

function limitBarHTML(s, label, resetsAt = '') {
  if (!s) return `<span class="lbar" role="img" aria-label="${esc(label)}: not reported">${blocksHTML(0)}</span>`;
  const left = s.spent ? 0 : s.left;
  // One that runs out is all in one colour: that nothing stays is said beside it.
  const stays = s.likely == null || s.out ? left : Math.min(left, s.likely);
  // Bars turn orange only when under 15% is left (red when used up).
  const cls = s.spent ? 'err' : left < 15 ? 'warn' : '';
  const text = `${quotaPercent(left)} left${s.out ? ', likely to run out before it resets' : s.f ? `, likely ${quotaPercent(s.likely)} when it resets` : ''}`;
  return `<span class="lbar ${cls}" role="meter" aria-label="${esc(label)}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${Math.round(left)}" aria-valuetext="${esc(text)}"${resetsAt ? ` data-quota-reset="${esc(resetsAt)}"` : ''}>${blocksHTML(left, left - stays)}</span>`;
}

// Limits for one model (Claude's Fable weekly, Antigravity's Claude & GPT group) show on
// Home when asked for, and by themselves once they run low.
const modelLimits = (a) => {
  const main = [windowOf(a, true), windowOf(a, false)];
  return [...(a.quota?.windows || []).filter((w) => !w.model && quotaOf(w) && !main.includes(w)), ...scopedWindows(a)];
};
const limitName = (w) => (w.model ? scopedTitle(w) : plainTitle(w).replace(/^Weekly · /, 'Weekly, '));
const lowLimit = (a, w) => { const s = limitState(a, w); return !!s && (s.spent || !!s.out || s.left <= 25); };

// ---------------------------------------------------------------- account rows

// What an account is doing when that isn't simply being ready, in words.
function accountStateText(a) {
  const st = acctState(a);
  if (st.cls === 'disabled') return ['Switched off', 'dim'];
  if (st.cls === 'error') return [st.signin ? 'Signed out' : st.word, 'err'];
  if (st.cls === 'cooling') {
    if (st.kind === 'credit') return ['Out of credit', 'err'];
    if (st.resetUnknown) return ['Paused, reset time unknown', 'warn'];
    return [st.model === '*' ? `Paused until ${dayTime(st.until)}` : `${st.model} paused until ${dayTime(st.until)}`, 'warn'];
  }
  if (st.cls.startsWith('watch')) return st.word === 'Ready' ? ['Only watched', 'dim'] : [st.word, 'warn'];
  return ['', ''];
}

function accountStateHTML(a) {
  const [text, cls] = accountStateText(a);
  // A watched account's own runs (T3 Code, through a collector) light the lamp too.
  const n = !text || text === 'Only watched' ? inFlight(a) : 0;
  if (n) return `<span class="acc-state live" data-state="${esc(a.id)}"><span class="dot ok lamp s7"></span><span class="long">${plural(n, a.watch ? 'run' : 'request')} now</span><span class="brief">${n} now</span></span>`;
  return `<span class="acc-state ${cls}" data-state="${esc(a.id)}">${esc(text)}</span>`;
}

const paused = (a) => { const st = acctState(a); return st.cls === 'cooling' && st.model === '*'; };
// Whether it gets requests now. An error that isn't about its sign-in or a hold doesn't stop
// that: the next one may work, and Fusebox sends it.
const running = (a) => {
  if (a.watch) return false;
  const st = acctState(a);
  return st.cls === 'ready' || (st.cls === 'cooling' && st.model !== '*') || (st.cls === 'error' && !st.signin && !st.hold && !st.accountOnHold);
};

// When the account itself likely runs out: its own 5-hour or weekly limit, whichever is
// first, in milliseconds; null when both last. A limit for one model leaves it working.
function firstOut(a) {
  const outs = [windowOf(a, true), windowOf(a, false)].map((w) => limitState(a, w)?.out).filter(Boolean).map((t) => Date.parse(t));
  return outs.length ? Math.min(...outs) : null;
}

const HOME_SORTS = [['out', 'Runs out first'], ['reset', 'Weekly reset first'], ['order', 'My order']];
function sortedSubs(list) {
  const week = (a) => windowOf(a, false);
  const rank = (a) => {
    if (a.disabled) return [9, 0];
    if (S.homeSort === 'reset') { const at = Date.parse(week(a)?.resets_at); return [Number.isFinite(at) ? 1 : 2, at || 0]; }
    if (S.homeSort !== 'out') return [1, 0];
    if (paused(a)) return [0, 0];
    if (!running(a)) return [4, 0];
    const out = firstOut(a);
    if (out) return [1, out];
    const s = limitState(a, week(a));
    return s ? [2, s.likely ?? s.left] : [3, 0];
  };
  const keyed = list.map((a, i) => ({ a, i, r: rank(a) }));
  keyed.sort((x, y) => x.r[0] - y.r[0] || x.r[1] - y.r[1] || x.i - y.i);
  return keyed.map((x) => x.a);
}

function accountWhoHTML(a, detail, more = '') {
  return `<div class="who">${acctLogo(a)}<div class="cell2"><button class="name-btn" type="button" data-act="open-acc" data-id="${esc(a.id)}">${esc(acctLabel(a))}</button><span class="sub">${detail}</span>${accountStateHTML(a)}${more ? `<span class="sub">${more}</span>` : ''}${bankedLineHTML(a)}${renewalLineHTML(a)}</div></div>`;
}

function subRowHTML(a) {
  const more = [a.quota?.subscription_inactive ? 'subscription inactive' : '', a.watch ? esc(watchReadText(a)) : ''].filter(Boolean).join(' · ');
  const short = windowOf(a, true);
  const long = windowOf(a, false);
  const limitsOnly = !a.quota?.windows?.length && a.quota?.limits?.length;
  const models = modelLimits(a).filter((w) => S.homeModels || lowLimit(a, w));
  const of = (w) => (/^\d+h$/.test(w.name) ? 'five' : 'week');
  const extra = (kind) => models.filter((w) => of(w) === kind).map((w) => limitHTML(a, w, limitName(w), true)).join('');
  const none = !short && noShortLimit(a);
  const five = short ? limitHTML(a, short, windowTitle(short), true) : none ? '<span class="dim none">No 5-hour limit</span>' : limitHTML(a, null, '5-hour', true);
  const cells = limitsOnly ? `<div class="c-both">${quotaLimitsHTML(a, true)}</div>`
    : `<div class="c-five${none && !extra('five') ? ' bare' : ''}">${five}${extra('five')}</div><div class="c-week">${long ? limitHTML(a, long, windowTitle(long), true) : limitHTML(a, null, 'Weekly', true)}${extra('week')}</div>`;
  return `<div class="acc-row click${a.disabled ? ' off' : ''}" role="listitem" data-open="${esc(a.id)}">${accountWhoHTML(a, esc(serviceName(a)), more)}${cells}<span class="chev" aria-hidden="true">${ICON.chev}</span></div>`;
}

function otherRowHTML(a) {
  const c = a.counters || {};
  const uses = c.requests ? `${plural(c.requests, 'request')} since Fusebox started · used ${liveAgo(a.last_used)}` : 'Not used since Fusebox started';
  return `<div class="acc-row plain click${a.disabled ? ' off' : ''}" role="listitem" data-open="${esc(a.id)}">${accountWhoHTML(a, `${esc(provName(a))} · ${esc(authName(a))}`)}<div class="c-both dim">${uses}${c.failures ? ` · <span class="err">${fmt(c.failures)} failed</span>` : ''}</div><span class="chev" aria-hidden="true">${ICON.chev}</span></div>`;
}

// ---------------------------------------------------------------- what needs you

// Faults that ask for something to be done. A pause that ends by itself, and a limit that
// will run out, aren't among them: the account's own row says so.
const WAITS_ITSELF = new Set(['quota', 'rate_limit', 'pace', 'provider']);
function needsList() {
  return allNeeds().filter((x) => !x.hidden);
}
function allNeeds() {
  const list = faultsList().filter((f) => !WAITS_ITSELF.has(f.kind)).map((f) => {
    const a = f.id ? accountById(f.id) : null;
    const name = a ? acctLabel(a) : f.label ? who(f.label) : '';
    const prov = a ? provName(a) : f.provider || '';
    // An API key's label can open with its provider's name already.
    const of = [name.startsWith(prov) ? '' : prov, name].filter(Boolean).join(' · ');
    const detail = privateText(f.detail || '');
    const base = { key: f.key || '', title: `${f.title}${of ? ` · ${of}` : ''}`, detail, act: 'open-acc', id: f.id || '', button: 'See what’s wrong' };
    if (f.kind === 'signin' || f.signin) return { ...base, title: `${name} was signed out of ${a && a.provider === 'codex' ? 'ChatGPT' : prov}`, detail: 'It takes no work until you sign in again.', act: 'signin-again', button: 'Sign in again' };
    if (f.kind === 'failures' || f.requests) return { ...base, act: 'show-failed', button: 'See requests' };
    if (f.kind === 'credit') return { ...base, title: `${name} is out of credit`, detail: 'Add credit with the provider. Until then Fusebox skips this key.' };
    if (f.kind === 'storage') return { ...base, title: f.title, act: 'go', id: '#/settings/usage', button: 'Open settings' };
    return base;
  });
  return [...list, ...clientNeeds()];
}

// Clients Fusebox refuses now, and why: the same state and words as on Clients. It comes from
// the running totals, so it doesn't wait for a forecast.
function clientNeeds() {
  if (!S.config.values || !S.config.clientUsage || typeof namedBudgetState !== 'function') return [];
  const hidden = hiddenNeeds();
  return (S.config.values['named-clients'] || []).map((client) => {
    const b = namedBudgetState(client);
    if (!b?.blocked || b.kind === 'refreshing') return null;
    const name = namedName(client);
    const spent = b.kind === 'cap_reached';
    const title = !spent ? `${name} is refused: its budget can’t be counted` : b.action?.scope === 'day' ? `${name} has used its tokens for today` : `${name} has used its budget for this month`;
    const more = b.action?.kind === 'collection' ? { act2: 'usage-history', button2: 'Open usage history' } : { act2: 'client-spending', button2: 'See spending', scope: b.action?.scope || 'month' };
    const key = `budget:${client.id}:${b.kind}:${b.action?.scope || ''}`;
    return { key, local: true, hidden: hidden.includes(key), title, detail: spent ? `Its requests are refused until ${b.action?.scope === 'day' ? 'midnight, server time' : 'next month'}.` : `${b.reasons.join('. ')}.`, act: 'open-client', id: client.id, button: spent ? 'Change budget' : 'Open the client', ...more };
  }).filter(Boolean);
}
// Hiding one of these is this browser's own, and ends when the client is let through again.
const hiddenNeeds = () => { try { return JSON.parse(store.get('hidden-needs') || '[]'); } catch { return []; } };
function hideNeed(key) {
  store.set('hidden-needs', JSON.stringify([...new Set([...hiddenNeeds(), key])]));
  renderFaults();
  $('#home-needs button')?.focus();
}
function showNeeds() {
  store.del('hidden-needs');
  if (S.dismissedFaults) return restoreFaults();
  renderFaults();
}

// Clients' budgets need the settings and the running totals.
let homeClients = null;
function loadHomeClients() {
  // The last client was removed: look once more, so what it needed goes away too.
  const last = !S.overview?.named_clients && !!S.config.clientUsage && !!S.config.values?.['named-clients']?.length;
  if (homeClients || !(S.overview?.named_clients || last) || S.locked || typeof loadClientUsage !== 'function') return;
  homeClients = Promise.resolve(S.config.values ? null : loadConfig()).then(() => loadClientUsage(last)).then(() => {
    const keys = clientNeeds().map((x) => x.key), hidden = hiddenNeeds(), still = hidden.filter((k) => keys.includes(k));
    if (still.length !== hidden.length) store.set('hidden-needs', JSON.stringify(still));
    renderFaults();
  }).catch(() => {}).finally(() => { homeClients = null; });
}

function needsHTML() {
  if (!S.overview) return '';
  const list = needsList();
  const n = (S.faultList ? S.dismissedFaults : 0) + allNeeds().filter((x) => x.hidden).length;
  const rows = list.map((x) => `<li class="need"><div class="cell2"><h3>${esc(x.title)}</h3>${x.detail ? `<p>${esc(x.detail)}</p>` : ''}</div>
      <span class="need-acts">${x.act2 ? `<button class="btn" type="button" data-act="${x.act2}" data-id="${esc(x.id)}"${x.scope ? ` data-scope="${x.scope}"` : ''}>${x.button2}</button>` : ''}<button class="btn" type="button" data-act="${x.act}" data-id="${esc(x.id)}">${x.button}</button>${x.key ? `<button class="icon-btn" type="button" data-act="${x.local ? 'need-hide' : 'fault-dismiss'}" data-id="${esc(x.key)}" aria-label="Hide “${esc(x.title)}” until it is solved" title="Hide until it is solved">${ICON.x}</button>` : ''}</span></li>`).join('');
  const hidden = n ? `<p class="meta">${plural(n, 'message')} hidden until solved. <button class="linkbtn" type="button" data-act="faults-restore">Show again</button></p>` : '';
  // On a phone they are one line until it is opened, so the subscriptions stay in view.
  if (rows && PHONE.matches) {
    const open = !!S.needsOpen;
    return `<div class="card needs-box"><button class="needs-line" type="button" data-act="needs-toggle" aria-expanded="${open}"><span class="dot err s7" aria-hidden="true"></span><span class="grow">${list.length === 1 ? esc(list[0].title) : `${list.length} things need you`}</span>${ICON.chev}</button>
      ${open ? `<ul class="needs" aria-label="Needs you">${rows}</ul>` : ''}</div>${open ? hidden : ''}`;
  }
  return `${rows ? `<ul class="card needs" aria-label="Needs you">${rows}</ul>` : ''}${hidden}`;
}

// ---------------------------------------------------------------- home

const COUNT_WORDS = ['', 'one thing needs', 'two things need', 'three things need', 'four things need'];
const anyRunning = () => (S.accounts || []).some((a) => !a.disabled && !a.watch && running(a));
// When the first paused one of these accounts comes back by itself.
function nextBack(accounts) {
  const at = accounts.filter((a) => !a.disabled && paused(a) && !acctState(a).resetUnknown).map((a) => acctState(a).until).sort((x, y) => Date.parse(x) - Date.parse(y));
  return at[0] || null;
}
const workingSubs = () => (S.accounts || []).filter((a) => !a.disabled && metered(a) && !a.watch);
function homeTitle() {
  if (S.live === 'offline') return 'Fusebox isn’t answering';
  const n = needsList().length;
  if (!(S.accounts || []).some((a) => !a.disabled)) return 'No account to work with yet';
  if (!anyRunning()) return 'Nothing can take work right now';
  const subs = workingSubs(), up = subs.filter(running).length;
  if (!n && up < subs.length) return `${up} of ${plural(subs.length, 'subscription')} can take work`;
  if (!n) return 'Everything is running';
  return `Running, but ${COUNT_WORDS[n] || `${n} things need`} you`;
}

function homeHeadHTML() {
  const subs = workingSubs(), title = homeTitle();
  const up = subs.filter(running).length;
  const first = subs.filter(running).map((a) => ({ a, at: firstOut(a) })).filter((x) => x.at).sort((x, y) => x.at - y.at)[0];
  const back = subs.length && !up ? nextBack(subs) : null;
  const more = !subs.length ? '' : [/can take work$/.test(title) ? '' : `<span>${up} of ${plural(subs.length, 'subscription')} can take work.</span>`, back ? `<span>The first is back about ${esc(dayTime(back))}.</span>` : '',
    first ? `<span>${esc(acctLabel(first.a))} will likely be the first to run out, about ${esc(dayTime(first.at))}.</span>` : ''].filter(Boolean).join(' ');
  const lead = S.live === 'offline' ? '<p class="lead">Trying to reach it again. What you see is from before.</p>'
    : more ? `<p class="lead${up === subs.length ? ' wide' : ''}">${more}</p>` : '';
  return `<div><h1 class="h-page">${esc(title)}</h1>${lead}<p class="live-line" id="home-live">${homeLiveHTML()}</p></div>`;
}

function homeLiveHTML() {
  const o = S.overview;
  const c = seriesCounters(o.series);
  const down = S.live === 'offline';
  const day = dayForecast();
  const word = down ? 'Not connected' : S.live === 'live' ? 'Connected' : 'Connecting…';
  return `<span class="fg2"><span class="dot s7 ${down ? 'err' : S.live === 'live' ? 'ok' : 'idle'}"></span>${word}</span>
    ${day ? `<span class="fg2">${usd(day.so_far)} today, likely ${usdAbout(day.likely)} by midnight</span>` : ''}
    <span class="wide">${plural(o.active || 0, 'request')} now</span><span class="wide">${fmt(c.requests || 0)} in the last hour</span>
    ${c.failed ? `<button class="linkbtn" type="button" data-act="show-failed">${fmt(c.failed)} failed</button>` : ''}`;
}

const homeSubs = () => (S.accounts || []).filter(metered);
function homeSubsHTML() {
  const list = homeSubs();
  if (!list.length) return '';
  const anyModel = list.some((a) => !a.disabled && modelLimits(a).length);
  const seg = `<div class="seg" role="group" aria-label="Order">${HOME_SORTS.map(([id, label]) => `<button type="button" data-act="home-sort" data-id="${id}" aria-pressed="${S.homeSort === id}">${label}</button>`).join('')}</div>`;
  return `<div class="sec-head"><h2 class="h-sec">Subscriptions</h2><span class="grow"></span>${list.length > 1 && !PHONE.matches ? seg : ''}</div>
    <div class="card acc-list" role="list" aria-label="Subscriptions"><div class="acc-row acc-th" aria-hidden="true"><span></span><span>5 hours</span><span>This week</span></div>${sortedSubs(list).map(subRowHTML).join('')}</div>
    <div class="under">${list.length > 1 && PHONE.matches ? seg : ''}<span class="grow"></span>
      ${anyModel ? `<button class="linkbtn" type="button" data-act="home-models" aria-pressed="${!!S.homeModels}">${S.homeModels ? 'Hide limits for one model' : 'Show limits for one model'}</button>` : ''}
      <button class="linkbtn" type="button" data-act="open-panel" data-panel="connect">Connect an account</button></div>`;
}

function homeOtherHTML() {
  const list = (S.accounts || []).filter((a) => !metered(a)).sort((x, y) => (x.disabled ? 1 : 0) - (y.disabled ? 1 : 0));
  if (!list.length) return '';
  const keys = list.every((a) => a.kind === 'api-key' || a.kind === 'service-account');
  return `<div class="sec-head"><h2 class="h-sec">${keys ? 'API keys' : 'API keys and other accounts'}</h2><span class="meta">No usage limits</span><span class="grow"></span>${homeSubs().length ? '' : '<button class="linkbtn" type="button" data-act="open-panel" data-panel="connect">Connect an account</button>'}</div>
    <div class="card acc-list" role="list" aria-label="API keys and other accounts">${list.map(otherRowHTML).join('')}</div>`;
}

function homeTodayHTML() {
  const f = S.forecast;
  if (!f) return '';
  const d = dayForecast();
  if (!d) {
    return f.reason === 'history' ? '<p class="meta">Forecasts start after three full days of use.</p>' : '';
  }
  const more = d.usual > 0 ? d.likely / d.usual : 1;
  // Compared with days of the same kind: work days with work days, weekends with weekends.
  const kind = d.kind === 'weekend' ? 'weekend day' : 'work day';
  const usual = `A usual ${kind} is ${usdAbout(d.usual)}`;
  return `<section class="card today" aria-labelledby="today-title"><div class="today-text"><h2 class="h-sec" id="today-title">Today</h2>
      <p class="fig">${usd(d.so_far)}</p><p>Likely about ${usdAbout(d.likely)} by midnight.</p>
      <p class="meta">${more > 1.15 ? `${usual}, so today is busier.` : more < 0.85 ? `${usual}, so today is quieter.` : `${usual}.`} Counted at API prices.</p>
      <button class="linkbtn" type="button" data-act="spend-today">See where it went</button></div>
    <div class="today-chart"><div class="lg"><i class="l1"></i>today<i class="l2"></i>forecast<i class="l3"></i>usual day</div>${dayChartHTML(d)}</div></section>`;
}

function homeHTML() {
  if (firstRun()) return firstDayHTML();
  loadForecast();
  loadHomeClients();
  return `<div class="page-head" id="home-head">${homeHeadHTML()}</div>
    <section class="sec" id="home-needs">${needsHTML()}</section>
    <div id="home-start">${homeStartHTML()}</div>
    <section class="sec" id="home-subs" aria-label="Subscriptions">${homeSubsHTML()}</section>
    <div id="ov-push">${pushAskHTML()}</div>
    <div id="home-today">${homeTodayHTML()}</div>
    <section class="sec" id="home-other" aria-label="API keys and other accounts">${homeOtherHTML()}</section>`;
}

// The first day: connect something. The second step waits until there is something to use.
const START_STEP = () => {
  const keyed = S.overview.client_keys.length > 0 || S.overview.named_clients > 0;
  return `<h2 class="h-sec">Point a tool at Fusebox</h2>
        <p class="meta">${keyed ? 'Each computer or tool has its own key. <a class="linkbtn" href="#/clients">Get one on Clients</a>, or use these settings with a key you have.' : 'Pick your tool and use these settings. No key is needed yet.'}</p>
        <div class="setup" data-setup="">${setupHTML()}</div><p class="meta">This makes way as soon as the first request arrives.</p>`;
};
function firstDayHTML() {
  return `<div class="page-head" id="home-first"><div><h1 class="h-page">Two steps and you’re running</h1><p class="lead">Fusebox puts your AI subscriptions behind one address. Connect one, then point a tool at it.</p></div></div>
    <ol class="card first-steps">
      <li><span class="no">1</span><div><h2 class="h-sec">Connect a subscription or an API key</h2>
        <p class="meta">Claude, ChatGPT, Gemini, Grok, Kimi, Meta and more. In a terminal: <code>fusebox login claude</code></p>
        <div class="actions"><button class="btn primary" type="button" data-act="open-panel" data-panel="connect">Connect an account</button></div></div></li>
      <li><span class="no">2</span><div>${START_STEP()}</div></li></ol>`;
}
// With accounts connected and nothing gone through yet: the step that is left, over Home.
const homeStartHTML = () => (neverServed() ? `<ol class="card first-steps"><li><span class="no">2</span><div>${START_STEP()}</div></li></ol>` : '');

const homeParts = () => [['home-head', homeHeadHTML], ['ov-push', pushAskHTML], ['home-needs', needsHTML], ['home-start', homeStartHTML], ['home-subs', homeSubsHTML], ['home-today', homeTodayHTML], ['home-other', homeOtherHTML]];
function patchHome() {
  if (S.route !== 'overview' || S.locked || !S.overview) return;
  const first = !!$('#home-first');
  if (first !== firstRun()) return render();
  if (first) return;
  for (const [id, fn] of homeParts()) patchChanged(id, fn);
}
// A request or a tick changes only the live line (and the first one ends the start).
function patchHomeLive() {
  if ($('#home-start')?.firstElementChild && !neverServed()) patchChanged('home-start', homeStartHTML);
  patchChanged('home-live', homeLiveHTML);
}

// ---------------------------------------------------------------- charts over time

// A line that is known up to now and likely after it, with the range it may take. The
// numbers live beside it (CHARTS) for the pointer and the arrow keys to read out.
const CHARTS = {};
const CHART_AT = {}; // where the pointer or the arrow keys were, so a repaint keeps it
function pointAt(points, x) {
  if (points.length && x <= points[0][0]) return points[0][1];
  for (let i = 1; i < points.length; i++) {
    if (x > points[i][0]) continue;
    const [p, q] = [points[i - 1], points[i]];
    return p[1] + (q[1] - p[1]) * ((x - p[0]) / ((q[0] - p[0]) || 1));
  }
  return points.at(-1)?.[1] ?? 0;
}

function timeChartHTML(c) {
  CHARTS[c.id] = c;
  const X = (t) => (((t - c.from) / ((c.to - c.from) || 1)) * 100).toFixed(2);
  const Y = (v) => (100 - (v / (c.max || 1)) * 100).toFixed(2);
  const line = (points) => points.map(([t, v]) => `${X(t)},${Y(v)}`).join(' ');
  const last = c.known.at(-1) || [c.now, 0];
  return `<div class="tchart" data-chart="${esc(c.id)}"><div class="ty" aria-hidden="true">${c.ys.map(([v, text]) => `<span style="top:${Y(v)}%">${esc(text)}</span>`).join('')}</div>
    <div class="tplot" tabindex="0" role="img" aria-label="${esc(c.label)}"><svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
      ${c.ys.map(([v]) => `<line class="tgrid" x1="0" x2="100" y1="${Y(v)}" y2="${Y(v)}"/>`).join('')}
      ${c.low?.length && c.high?.length ? `<polygon class="tband" points="${line(c.high)} ${line([...c.low].reverse())}"/>` : ''}
      ${c.usual?.length ? `<polyline class="tusual" points="${line(c.usual)}"/>` : ''}
      ${c.known.length ? `<polyline class="tknown" points="${line(c.known)}"/>` : ''}${c.ahead.length ? `<polyline class="tahead${c.bad ? ' bad' : ''}" points="${line(c.ahead)}"/>` : ''}
      <line class="tnow" x1="${X(c.now)}" x2="${X(c.now)}" y1="0" y2="100"/></svg>
      <b class="tdot" style="left:${X(last[0])}%;top:${Y(last[1])}%"></b><span class="thair" hidden></span></div>
    <div class="tx" aria-hidden="true">${c.xs.map(([t, text]) => `<span style="left:${X(t)}%">${esc(text)}</span>`).join('')}</div><div class="ttip" role="status" hidden></div></div>`;
}

function chartHover(plot, part) {
  const c = CHARTS[plot.parentElement.dataset.chart];
  if (!c) return;
  const f = Math.max(0, Math.min(1, part));
  CHART_AT[c.id] = f;
  const tip = $('.ttip', plot.parentElement), hair = $('.thair', plot);
  tip.textContent = c.tip(c.from + f * (c.to - c.from));
  tip.hidden = hair.hidden = false;
  hair.style.left = `${f * 100}%`;
  const half = tip.offsetWidth / 2, width = plot.clientWidth;
  tip.style.left = `${plot.offsetLeft + Math.max(half - plot.offsetLeft, Math.min(width - half, f * width))}px`;
}
function chartLeave(plot) {
  $('.ttip', plot.parentElement).hidden = true;
  $('.thair', plot).hidden = true;
}
document.addEventListener('pointermove', (e) => {
  const plot = e.target.closest?.('.tplot');
  if (!plot) return;
  const box = plot.getBoundingClientRect();
  chartHover(plot, (e.clientX - box.left) / box.width);
});
document.addEventListener('pointerout', (e) => {
  const plot = e.target.closest?.('.tplot');
  if (plot && !plot.contains(e.relatedTarget)) chartLeave(plot);
});
document.addEventListener('focusout', (e) => { if (e.target.matches?.('.tplot')) chartLeave(e.target); });
document.addEventListener('focusin', (e) => {
  const at = e.target.matches?.('.tplot') && CHART_AT[e.target.parentElement.dataset.chart];
  if (at != null && at !== false) chartHover(e.target, at);
});
document.addEventListener('keydown', (e) => {
  if (!e.target.matches?.('.tplot') || !/^Arrow(Left|Right)$/.test(e.key)) return;
  e.preventDefault();
  const c = CHARTS[e.target.parentElement.dataset.chart];
  const from = CHART_AT[c.id] ?? (c.now - c.from) / (c.to - c.from);
  chartHover(e.target, Number(from) + (e.key === 'ArrowRight' ? 0.04 : -0.04));
});

// Round dollar lines for a scale: about three, at 1, 2 or 5 times a power of ten.
function dollarLines(max) {
  const raw = max / 3 || 1;
  const p = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map((n) => n * p).find((n) => n >= raw) || p;
  const lines = [];
  for (let v = 0; v <= max; v += step) lines.push([v, v === 0 ? '$0' : step < 1 ? `$${v.toFixed(2)}` : `$${Math.round(v)}`]);
  return lines;
}

// Today's cost adding up over the day, beside a usual day's.
function dayChartHTML(d) {
  // An hour ends where the next one starts, and the last at midnight: clock changes can make
  // one half as long or twice.
  const start = d.hours[0].at_ms, end = new Date(d.hours.at(-1).at_ms).setHours(24, 0, 0, 0);
  const now = Math.min(end, Math.max(start, Date.now()));
  const n = (v) => Number(v || 0) / 1e9;
  const known = [[start, 0]], usual = [[start, 0]], ahead = [[now, n(d.so_far)]];
  let used = 0, norm = 0, left = 0;
  for (const [i, h] of d.hours.entries()) {
    const to = d.hours[i + 1]?.at_ms ?? end;
    used += n(h.used); norm += n(h.usual);
    usual.push([to, norm]);
    if (to <= now) known.push([to, used]);
    else { left += n(h.ahead); ahead.push([to, n(d.so_far) + left]); }
  }
  known.push([now, n(d.so_far)]);
  // The range opens up from now to midnight.
  const scale = (total) => (left > 0 ? ahead.map(([t, v]) => [t, n(d.so_far) + (v - n(d.so_far)) * ((n(total) - n(d.so_far)) / left)]) : ahead);
  const high = scale(d.high), low = scale(d.low);
  const max = Math.max(n(d.high), norm, n(d.likely), 0.01) * 1.05;
  const marks = [0, 6, 12, 18].map((i) => d.hours[i]).filter(Boolean).map((h) => [h.at_ms, hm(h.at_ms)]);
  const cents = (v) => usd(v * 1e9), about = (v) => usdAbout(v * 1e9);
  return timeChartHTML({ id: 'day', from: start, to: end, now, max, ys: dollarLines(max), xs: [...marks, [end, '24:00']], known, usual, ahead, high, low,
    label: `Cost today: ${usd(d.so_far)} so far, likely ${usdAbout(d.likely)} by midnight. A usual day ends at ${usdAbout(d.usual)}.`,
    tip: (t) => `${hm(t)} · ${t <= now ? cents(pointAt(known, t)) : `likely ${about(pointAt(ahead, t))}`} · usually ${about(pointAt(usual, t))}` });
}

// What is left of an account's weekly limit since it began, and where that is heading.
function windowChartHTML(a, w) {
  const { f, out } = limitState(a, w) || {};
  const len = windowSeconds(w);
  if (!f || !len || !f.ahead?.length) return '';
  const to = Date.parse(w.resets_at), from = to - len * 1000, now = Math.min(to, Math.max(from, Date.now()));
  const left = (list) => list.map(([t, used]) => [t, Math.max(0, 100 - used)]);
  const q = quotaOf(w);
  const known = [...left((f.readings || []).filter(([t]) => t >= from && t < now)), [now, q ? q.remaining : 100 - f.used]];
  const ahead = [known.at(-1), ...left(f.ahead.filter(([t]) => t > now))];
  if (out && ahead.at(-1)[0] < to) ahead.push([to, 0]);
  const spread = (end) => {
    const last = ahead.at(-1)[1];
    return ahead.map(([t, v]) => [t, Math.max(0, Math.min(100, v + (end - last) * ((t - now) / ((to - now) || 1))))]);
  };
  const ranged = !out && f.low != null && f.high != null;
  const xs = [];
  const day = new Date(from); day.setHours(24, 0, 0, 0);
  for (; day.getTime() < to; day.setDate(day.getDate() + 1)) {
    const at = day.getTime();
    if ((at - from) / (to - from) > 0.03 && (to - at) / (to - from) > 0.03) xs.push([at, weekday(new Date(at).toISOString())]);
  }
  return timeChartHTML({ id: `limit-${a.id}`, from, to, now, max: 100, ys: [[0, '0%'], [50, '50%'], [100, '100%']], xs, known, ahead, usual: null,
    low: ranged ? spread(f.low) : null, high: ranged ? spread(f.high) : null, bad: !!out,
    label: `${windowTitle(w)} limit: ${quotaPercent(known.at(-1)[1])} left now, ${out ? `likely to run out ${dayTime(out)}` : `likely ${quotaPercent(f.left_at_reset)} left at the reset`}.`,
    // Fusebox may have started following the window after it began.
    tip: (t) => (t < known[0][0] ? `${weekday(new Date(t).toISOString())} ${hm(t)} · no reading` : `${weekday(new Date(t).toISOString())} ${hm(t)} · ${t <= now ? '' : 'likely '}${quotaPercent(pointAt(t <= now ? known : ahead, t))} left`) });
}

// ---------------------------------------------------------------- an account's panel

SIDES.account = {
  page: 'overview',
  hash: (id) => `#/accounts/${encodeURIComponent(id)}`,
  gone: (id) => !!S.accounts && !accountById(id),
  logo: (id) => acctLogo(accountById(id), 24),
  title: (id) => esc(acctLabel(accountById(id))),
  sub: (id) => { const a = accountById(id); return `${esc(serviceName(a))} · ${esc(authName(a))} · ${a.last_used ? `used ${liveAgo(a.last_used)}` : 'not used yet'}`; },
  open: (id) => { loadActivity(id, true); loadRequests(); loadForecast(); },
  close: () => { S.billing = null; S.watchConfirm = null; S.release = null; },
  // An open billing form keeps its date picker: it repaints itself.
  keep: (id) => S.billing?.id === id,
  body: accountBodyHTML,
};

function accountBodyHTML(id) {
  const a = accountById(id);
  if (!a) return '';
  return `<div id="det-root" class="side-parts">${detailBodyHTML()}</div>`;
}

function detailBodyHTML() {
  const a = accountById(S.drawer);
  if (!a) return '';
  const st = acctState(a);
  const windows = (a.quota?.windows || []).filter((w) => quotaOf(w)).sort((x, y) => (x.model ? 1 : 0) - (y.model ? 1 : 0) || (windowSeconds(x) || 0) - (windowSeconds(y) || 0));
  const long = windowOf(a, false);
  const onOff = a.watch ? '' : `<div class="line"><div class="cell2"><span>${a.disabled ? 'Switched off' : 'In use'}</span><span class="note">${a.disabled ? 'It gets no work until you switch it on.' : 'Switch off to send it no more work.'}</span></div>
      <button class="switch" type="button" role="switch" aria-checked="${!a.disabled}" data-act="toggle" data-id="${esc(a.id)}" aria-label="Use ${esc(acctLabel(a))}"></button></div>`;
  // What the faded blocks mean, while a bar can have them.
  const fades = windows.some((w) => { const s = limitState(a, w); return s?.f && !s.out; });
  const limits = metered(a) ? `<section class="block" aria-label="What’s left"><h3>What’s left</h3>
      ${windows.length ? `<div class="lims named">${windows.map((w) => limitHTML(a, w, w.group && !w.model ? windowTitle(w) : limitName(w))).join('')}</div>${fades ? '<div class="lg"><i class="k1"></i>likely left at the reset<i class="k2 blocks"></i>likely used before then</div>' : ''}` : a.quota?.limits?.length ? '' : '<p class="note">The provider hasn’t reported any limits yet.</p>'}
      ${noShortLimit(a) ? '<p class="note">This plan has no 5-hour limit.</p>' : ''}
      ${a.quota?.limits?.length ? `<div class="quota-limits">${quotaLimitsHTML(a)}</div>` : ''}
      ${detBankedHTML(a)}${windowStarterHTML(a)}</section>` : '';
  const chart = long ? windowChartHTML(a, long) : '';
  const s = long && limitState(a, long);
  const heading = chart ? `<section class="block"><h3>This week, and where it’s heading</h3>${chart}
      <p class="note">${s?.out ? `At the usual pace for these days it runs out about ${esc(dayTime(s.out))}, before it resets ${esc(dayTime(long.resets_at))}.` : `At the usual pace for these days about ${quotaPercent(s?.likely ?? 0)} is left when it resets ${esc(dayTime(long.resets_at))}.`}</p></section>` : '';
  return `${accountErrorHTML(a)}${accountPauseHTML(a, st)}${detWatchHTML(a)}${onOff}${limits}${heading}${accountUsersHTML(a, windows)}${a.watch ? '' : detPriorityHTML(a)}
    ${a.watch ? '' : foldHTML(`${a.id}|fix`, 'Fix a problem', accountFixHTML(a))}
    ${foldHTML(`${a.id}|hour`, 'Last hour', `<div class="load" id="det-load">${detLoadHTML()}</div>${sinceStartHTML(a)}`)}
    ${foldHTML(`${a.id}|sessions`, 'Conversations on this account', `<div id="det-sess">${detSessionsHTML()}</div>`)}
    ${foldHTML(`${a.id}|signin`, 'Sign-in and details', detSigninHTML(a))}
    <div class="line"><button class="linkbtn" type="button" data-act="account-requests" data-id="${esc(a.id)}">See its requests</button><span class="grow"></span>${S.confirm === a.id
      ? `<button class="btn ghost" type="button" data-act="cancel-delete">Keep</button><button class="btn danger" type="button" data-act="delete" data-id="${esc(a.id)}">Remove</button>`
      : `<button class="btn danger" type="button" data-act="confirm-delete" data-id="${esc(a.id)}">Remove account</button>`}</div>`;
}

function sinceStartHTML(a) {
  const c = a.counters || {};
  const parts = [plural(c.requests || 0, 'request'), c.failures ? `${fmt(c.failures)} failed` : '', c.cancelled ? `${fmt(c.cancelled)} cancelled` : ''].filter(Boolean);
  return `<p class="note"><span>Since Fusebox started:</span> <span>${parts.join(' · ')}</span> · ${aggregateTokensHTML(c, 'input_tokens')} <span>in</span> · ${aggregateTokensHTML(c, 'output_tokens')} <span>out</span> · ${aggregateTokensHTML(c, 'cache_tokens')} <span>cached</span></p>`;
}

// What is paused on the account and until when, with a way to end it.
function accountPauseHTML(a, st) {
  if (st.cls !== 'cooling') return '';
  const reason = { quota: 'The limit is used up.', rate_limit: 'The provider asked to slow down.', checking: 'Fusebox is checking what is left.', credit: 'The key is out of credit.' };
  const rows = Object.entries(a.cooldowns || {}).sort((x, y) => Date.parse(y[1]) - Date.parse(x[1])).map(([m, t]) => `<div class="cell2"><span>${m === '*' ? 'The whole account' : `<span class="mono">${esc(m)}</span>`} ${m === '*' && a.quota_reset_unknown ? 'is paused; the provider gave no reset time' : `is paused until ${esc(dayTime(t))}`}</span><span class="note">${reason[(a.cooldown_kinds || {})[m]] || reason.rate_limit}</span></div>`).join('');
  return `<section class="notice warn" aria-label="Paused"><div class="pause-rows">${rows}</div><button class="btn sm" type="button" data-act="reset" data-id="${esc(a.id)}" title="The provider may refuse again">End the pause</button></section>`;
}

// Who used the week, and the last one of its kind folded away.
function accountUsersHTML(a, windows) {
  const parts = windows.map((w) => {
    const share = usedByHTML(a, w);
    return share ? [w, share] : null;
  }).filter(Boolean);
  if (!parts.length) return '';
  const main = parts.find(([w]) => !w.model && w.name === 'week') || parts[0];
  const rest = parts.filter((p) => p !== main);
  const name = (w) => (w.model ? scopedTitle(w) : windowTitle(w));
  return `<section class="block"><h3>${main[0].name === 'week' && !main[0].model ? 'Who used it this week' : `Who used it: ${esc(name(main[0]))}`}</h3>${main[1]}
    ${rest.length ? foldHTML(`${a.id}|users`, 'Who used the other limits', rest.map(([w, html]) => `<h4>${esc(name(w))}</h4>${html}`).join('')) : ''}</section>`;
}

function accountFixHTML(a) {
  const tested = S.acctTest && S.acctTest.id === a.id ? S.acctTest : null;
  const result = tested?.result ? (tested.result.ok
    ? `<p class="note ok" role="status">It answered “${esc(tested.result.reply || 'ok')}” in ${ms(tested.result.ms)} · ${esc(tested.result.model)}</p>`
    : `<p class="note err" role="status">It failed with ${tested.result.status || 'no answer'} · ${esc(privateText(tested.result.error) || 'failed')}</p>`) : '';
  return `<div class="actions"><button class="btn" type="button" data-act="test" data-id="${esc(a.id)}" ${a.disabled || tested?.running ? 'disabled' : ''}>${tested?.running ? 'Testing…' : 'Test it'}</button>
      ${a.kind === 'oauth' ? `<button class="btn" type="button" data-act="refresh" data-id="${esc(a.id)}">Check again</button>` : ''}
      ${canSignIn(a) ? `<button class="btn" type="button" data-act="signin-again" data-id="${esc(a.id)}">Sign in again</button>` : ''}</div>
    ${result}<p class="note">A test sends one small request to this account only. It counts against the limit and may start a 5-hour limit.</p>
    ${a.kind === 'oauth' ? '<p class="note">Check again renews the sign-in and reads the limits.</p>' : ''}`;
}

// ---------------------------------------------------------------- connecting an account

SIDES.connect = {
  title: () => ({ key: 'Add an API key', vertex: 'Add a Vertex AI service account' }[S.panel] || (LOGIN[S.panel] ? `Sign in with ${LOGIN[S.panel].name}` : 'Connect an account')),
  sub: () => (S.panel === 'connect' ? 'A subscription or an API key' : ''),
  body: () => `<div id="acct-panel">${panelHTML()}</div>`,
  keep: () => true, // it repaints itself (acct-panel), so what is typed stays
  close: () => { S.panel = null; S.login = null; clearTimeout(pollTimer); },
};

function openPanel(panel) {
  S.panel = panel;
  if (panel !== 'vertex-done' && !LOGIN[panel]) S.login = null;
  if (S.side?.kind === 'connect') { patch('acct-panel', panelHTML); patch('side-head', sideHeadHTML); }
  else openSide('connect');
  $('#acct-panel input, #acct-panel textarea, #acct-panel button')?.focus();
}
