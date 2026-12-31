'use strict';

// Activity, requests: the newest requests as they arrive, and one of them in the side
// panel: which account answered and why, what it cost in time and tokens, and the rest.
// Its other half, cost and speed, is in usage.js.

// ---------------------------------------------------------------- what a request says

const ROUTING_REASON = {
  expiring_reset: 'Saved reset ends soon',
  new_session: 'New conversation',
  session_reused: 'Same conversation',
  parent_session: 'Stayed with the conversation it came from',
  observed_via_collector: 'Direct',
  quota_exhausted: 'Moved: limit used up',
  account_disabled: 'Moved: account switched off',
  account_removed: 'Moved: account removed',
  account_unavailable: 'Moved: account not available',
  model_unavailable: 'Moved: account doesn’t have this model',
  temporary_detour: 'Moved this once: account busy',
  missing_session: 'No conversation id',
  affinity_disabled: 'Conversations don’t stay on one account',
  retry_same: 'Tried again on the same account',
};
const MOVED = /^(quota_exhausted|account_|model_unavailable|temporary_detour)/;
const ROUTING_WARNING = {
  missing_session_id: ['No session ID', 'The client supplied no stable session identifier. Later requests may use another account and lose cache reuse.'],
  connection_only: ['Connection only', 'This assignment lasts for the WebSocket connection. A reconnect without a stable session identifier may use another account.'],
  response_id_only: ['Response ID only', 'This assignment relies on a previous response ID held in memory. A stable session identifier is needed to preserve it across server restarts.'],
  affinity_disabled: ['Affinity off', 'Session affinity is disabled. Requests from this session may use different accounts.'],
  inferred_session: ['Inferred session', 'The client sent no session ID, so this conversation was recognised by its first message. Conversations that start the same way share an account; send x-fusebox-session-id to keep them apart.'],
};
const SESSION_SOURCE = {
  previous_response_id: 'a previous response ID',
  websocket_connection: 'this WebSocket connection',
  generated_response: 'a generated response ID',
  prompt_cache_key: 'the prompt cache key',
  conversation_start: 'the conversation’s first message, as the client sent no session ID',
  t3_code: 'T3 Code thread',
};
const STRATEGY_PICK = {
  'least-used': 'the account with the most left',
  'smart-quota': 'the account whose limit or saved reset ends first',
  'round-robin': 'the next account in turn',
  'fill-first': 'the first account with room',
};
const COUNT = ['zero', 'one', 'two', 'three', 'four', 'five'];

const routingReason = (reason) => ROUTING_REASON[reason] || (reason || '').replaceAll('_', ' ');
const isErr = (r) => r.status >= 400 && r.status !== 499;
const isRerouted = (r) => MOVED.test(r.routing_reason || '');

// Why a request went where it did, in a sentence or two, from its routing record.
function whySentence(r) {
  const pick = STRATEGY_PICK[r.routing_strategy] || 'the account your rule picked';
  const base = isErr(r) && !r.account ? 'No account could take this request.' : {
    expiring_reset: 'A new conversation. It went to an account with a saved reset that ends soon, so that its limit is used first. The conversation stays there.',
    new_session: `A new conversation. It went to ${pick}. It stays there from now on.`,
    session_reused: 'The same conversation, so it stayed on its account. That keeps the provider’s cache working.',
    parent_session: 'Another conversation started this one, so it went to the same account. That keeps the provider’s cache working.',
    temporary_detour: 'The conversation’s own account was busy, so another one took this request. The conversation itself stays where it was.',
    quota_exhausted: 'The conversation’s account ran out, so the conversation moved here and stays here. The provider’s cache starts empty.',
    account_disabled: 'The conversation’s account was switched off, so the conversation moved here and stays here. The provider’s cache starts empty.',
    account_removed: 'The conversation’s account was removed, so the conversation moved here and stays here. The provider’s cache starts empty.',
    account_unavailable: 'The conversation’s account wasn’t available, so the conversation moved here and stays here. The provider’s cache starts empty.',
    model_unavailable: 'The conversation’s account doesn’t have this model, so the conversation moved here and stays here.',
    missing_session: `The tool didn’t say which conversation this belongs to. It went to ${pick}.`,
    affinity_disabled: `Conversations don’t stay on one account now. It went to ${pick}.`,
    retry_same: 'It was tried again on the same account.',
    observed_via_collector: 'T3 Code ran this by itself and a collector reported it. Fusebox didn’t send it.',
  }[r.routing_reason] || (r.account ? `It went to ${pick}.` : '');
  const count = Math.max(r.attempts || 0, r.routing_attempts?.length || 0);
  const tries = count > 1 ? ` It took ${COUNT[count] || count} tries.` : '';
  let end = '';
  if (r.status === 499) end = ` ${cancellationText(r)}`;
  else if (isErr(r) && r.account) end = count > 1 ? ' It still failed.' : ' It failed there, and nothing was tried again.';
  const chunks = r.chunks ? ` It was split into ${r.chunks} parts.` : '';
  return base + tries + chunks + end;
}

const cancellationText = (r) => ({
  downstream_disconnect: 'Connection closed before completion.',
  downstream_write_timeout: 'Timed out sending the response to the client.',
  downstream_write_error: 'Connection error while sending the response to the client.',
  downstream_read_error: 'Connection error while reading from the client.',
  downstream_queue_limit: 'Connection ended because the pending request limit was reached.',
  server_shutdown: 'Fusebox stopped or restarted before the answer was complete.',
}[r.failure_kind] || 'Connection ended before completion.');

function tokensText(r, field) {
  const completeness = usageState(r);
  if (completeness === 'missing') return '<span class="dim" title="No provider token usage was reported; consumption is unknown.">Unknown</span>';
  const partial = completeness === 'partial';
  return `<span title="${Number(r[field] || 0).toLocaleString('en-US')} reported tokens${partial ? '; partial usage, total consumption is unknown' : ''}">${partial ? '≥' : ''}${fmt(r[field] || 0)}</span>`;
}

function requestTokensHTML(r) {
  if (usageState(r) === 'missing') return '<span class="dim">Unknown · provider usage not reported</span>';
  return `${tokensText(r, 'input_tokens')} in · ${tokensText(r, 'output_tokens')} out · ${tokensText(r, 'cache_tokens')} cached${usageState(r) === 'partial' ? ' · partial usage' : ''}`;
}

// A provider's or Fusebox's own message, without what privacy hides: emails, keys, links,
// addresses, the names of clients and accounts, and paths on the server.
const LINKS = /\b(https?|wss?|socks5h?):\/\/[^\s"'<>”)\]]+/gi;
const KEY_TEXT = /\b(?:fbx_|sk-|xai-|AIza|eyJ|ya29\.)[\w.~+/=-]{8,}/g;
const TOKEN_TEXT = /(?<=\bbearer\s+)[^\s"',;]{8,}/gi;
const IP6_TEXT = /(?<![\w:])\[?(?:(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}|(?:[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*)?::(?:(?:[0-9a-f]{1,4}:)*(?:\d{1,3}(?:\.\d{1,3}){3}|[0-9a-f]{1,4}))?)(?![\w:])(?:\](?::\d+)?)?/gi;
const IP4_TEXT = /\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?(?:\/\d+)?\b/g;
const HOST_TEXT = /\b(?:[a-z0-9-]+\.)+[a-z]{2,}:\d{2,5}\b|[^\s"'<(]+@localhost\b/gi;
function privateText(text) {
  if (!S.private) return String(text ?? '');
  const names = [...(S.config?.values?.['named-clients'] || []).flatMap((c) => [c.label, c.id]), ...(S.requests || []).flatMap((r) => [r.key_label, r.account]), ...(S.accounts || []).flatMap((a) => [a.label, a.provider === 'openai-compat' ? a.group : null, a.watch?.collector_label, a.watch?.account_key]),
    ...(S.config?.values?.['openai-compatibility'] || []).map((p) => p.name), /^(?:localhost|127\.|\[?::1)/.test(location.hostname) ? null : location.hostname];
  let out = String(text ?? '').replace(LINKS, (m, scheme) => `${scheme}://${HIDDEN}`).replace(KEY_TEXT, HIDDEN).replace(TOKEN_TEXT, HIDDEN).replace(IP6_TEXT, (m) => (m === '::' ? m : HIDDEN)).replace(IP4_TEXT, HIDDEN).replace(HOST_TEXT, HIDDEN);
  for (const name of [...new Set(names)].filter((n) => n?.length > 1).sort((a, b) => b.length - a.length)) {
    out = out.replace(new RegExp(`(?<![\\p{L}\\p{N}])${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![\\p{L}\\p{N}])`, 'giu'), HIDDEN);
  }
  return who(out).replace(/(?:~|\/(?:home|Users|root|var|etc|opt|srv|data|mnt|tmp|private)|[A-Za-z]:\\)[^\s"'`<>,;)]*/g, HIDDEN);
}

// Why it failed or stopped, or that it moved: the line under a row that isn't plain.
function errLineText(r) {
  if (r.status === 499) return cancellationText(r);
  return r.error && r.status >= 400 ? privateText(r.error) : failureText(r.failure_kind);
}
const statusText = (r) => (r.failure_kind === 'server_shutdown' ? 'Shutdown' : isErr(r) ? 'Failed' : r.status === 499 ? 'Cancelled' : 'Done');
const statusCls = (r) => (isErr(r) ? 'err' : r.status === 499 ? 'dim' : '');
const statusCell = (r) => `<span class="${statusCls(r)}"${r.status === 499 ? ` title="${esc(cancellationText(r))}"` : ''}><span>${statusText(r)}</span>${isErr(r) ? ` <span class="mono">${esc(r.status)}</span>` : ''}</span>`;

// Who sent it: the client by its name, or the program when its key has none.
const reqClientName = (r) => (r.key_label ? keyText(r.key_label) : r.client_app || CLIENT[r.client] || r.client || '');
const reqClient = (r) => (S.config?.values?.['named-clients'] || []).find((c) => c.id === r.key) || null;
// An account that is gone is known only by the label the log kept.
// Hidden names leave only an email or a masked key of it, whose own hiding says what it was.
const goneAccount = (label) => (S.private && label && !/^\S*[@…]\S*$/.test(label) ? HIDDEN : who(label)) || '';
const reqAcctName = (r) => (accountOf(r) ? acctLabel(accountOf(r)) : goneAccount(r.account));
const reqEndpoint = (r) => (r.transport === 'images' ? '/v1/images' : r.transport === 'video' ? '/v1/videos' : ENDPOINT[r.client] || '') + (r.transport === 'ws' ? ' (websocket)' : '');
// The time today, with the day before it for any other day.
const reqTime = (r) => {
  const when = new Date(r.ts), now = new Date();
  if (when.toDateString() === now.toDateString()) return clock(r.ts);
  if (r.id >= 0) return `${weekday(r.ts)} ${hm(r.ts)}`;
  const year = when.getFullYear() === now.getFullYear() ? '' : ' ' + when.getFullYear();
  return `${UsageTools.localTimeText(r.ts, 'monthDay')}${year} ${hm(r.ts)}`;
};

// ---------------------------------------------------------------- the list

function textMatches(r) {
  const q = S.filter.trim().toLowerCase();
  if (!q) return true;
  const acct = accountOf(r);
  const attempts = (r.routing_attempts || []).flatMap((a) => [a.account, a.previous_account, a.reason, routingReason(a.reason)]);
  return [r.model, r.account, acct && acctLabel(acct), acct && provName(acct), r.provider, r.client, CLIENT[r.client], r.client_app, r.client_version, r.failure_kind, String(r.status), r.error,
    r.source?.ip, r.source?.login, r.key_label,
    r.session_id, r.session_source, statusText(r), r.routing_strategy, r.routing_reason, routingReason(r.routing_reason),
    r.routing_warning, ...(ROUTING_WARNING[r.routing_warning] || []), ...attempts,
  ].some((s) => s != null && String(s).toLowerCase().includes(q));
}

// What the list is narrowed down to, each by its exact id (failed or not comes on top).
// Entries from before accounts had ids are matched by the account they are shown with.
const requestFilter = (r) => (!S.reqAcc || (r.account_id || accountOf(r)?.id) === S.reqAcc)
  && (!S.reqSess || r.session_id === S.reqSess)
  && (!S.reqClient || r.key === S.reqClient)
  && (!S.reqModel || r.model === S.reqModel)
  && textMatches(r);
// Requests on screen, newest first. Paused, they are the ones that were there then: they
// stay, and can be opened, however many come after them.
let pausedRequests = null;
const heldRequests = () => (S.paused && pausedRequests) || S.requests;
const visibleRequests = () => (S.paused && !pausedRequests ? S.requests.slice(S.pending) : heldRequests()).filter(requestFilter);
const CHIPS = { all: () => true, errors: isErr, cancelled: (r) => r.status === 499 && r.failure_kind !== 'server_shutdown', rerouted: isRerouted };
const chipFilter = () => CHIPS[S.reqChip] || CHIPS.all;
const shownRequests = (base = visibleRequests()) => base.filter(chipFilter());

// How many requests each chip would show, in one pass.
function chipCounts(base) {
  const n = { all: 0, errors: 0, cancelled: 0, rerouted: 0 };
  for (const r of base) {
    n.all++;
    if (isErr(r)) n.errors++;
    if (CHIPS.cancelled(r)) n.cancelled++;
    if (isRerouted(r)) n.rerouted++;
  }
  return n;
}

function pauseHTML() {
  const label = S.paused ? (S.pending ? `Resume · ${S.pending} new` : 'Resume') : 'Pause';
  return `<button class="btn" type="button" data-act="pause" aria-pressed="${S.paused}"><span class="dot s7 ${S.paused ? 'warn' : 'ok'}"></span>${label}</button>`;
}

// A client's name now, or else the one the log last knew it by.
const clientNameOf = (key) => { const c = reqClient({ key }); return (c && (c.label || c.id)) || S.requests.find((r) => r.key === key)?.key_label || key; };

const REQ_SHOW = [['all', 'All'], ['errors', 'Failed'], ['cancelled', 'Cancelled'], ['rerouted', 'Moved to another account']];
function reqToolsHTML(base = visibleRequests()) {
  const counts = chipCounts(base);
  const seg = `<div class="seg q-show" role="group" aria-label="Show">${REQ_SHOW.map(([id, label]) => `<button type="button" data-act="req-chip" data-id="${id}" aria-pressed="${S.reqChip === id}"><span>${id === 'rerouted' && PHONE.matches ? 'Moved' : label}</span> <span class="n">${counts[id]}</span></button>`).join('')}</div>`;
  const chips = [];
  const chip = (key, what) => chips.push(onlyChipHTML(`data-req-clear="${key}"`, what));
  if (S.reqAcc) {
    const a = accountById(S.reqAcc);
    const gone = a ? '' : goneAccount(heldRequests().find((r) => r.account_id === S.reqAcc)?.account);
    chip('reqAcc', a ? `<span data-no-i18n>${esc(acctLabel(a))}</span> <span>(${esc(serviceName(a))})</span>` : gone ? `<span data-no-i18n>${esc(gone)}</span> <span>(removed)</span>` : '<span>an account that is gone</span>');
  }
  if (S.reqClient) chip('reqClient', `<span data-no-i18n>${esc(keyText(clientNameOf(S.reqClient)))}</span>`);
  if (S.reqModel) chip('reqModel', `<span class="mono">${esc(S.reqModel)}</span>`);
  if (S.reqSess) chip('reqSess', `<span>conversation</span> <span class="mono">${esc(S.reqSess.slice(0, 8))}</span>`);
  return `${seg}${chips.length ? `<div class="only-chips">${chips.join('')}</div>` : ''}`;
}

// Saved results stay separate from the live feed. Negative ids remain stable
// across restarts without colliding with an in-memory request.
let savedRequests = null;
const requestModes = () => `<div class="q-modes"><div class="seg" role="group" aria-label="Request list">
  <button type="button" data-history="live" aria-pressed="${!savedRequests}">Live</button>
  <button type="button" data-history="saved" aria-pressed="${!!savedRequests}">Saved history</button></div>
  <span class="note">${savedRequests ? 'Proxy requests kept with usage history, up to 50,000.' : 'Fusebox remembers the last 300 requests since it started.'}</span></div>`;

function leaveHistory() {
  savedRequests?.controller?.abort();
  savedRequests = null;
}

function showHistory(session = '') {
  leaveHistory();
  savedRequests = { q: session, account: '', outcome: '', hours: '', cursors: [null], page: null };
  render();
  return loadHistory();
}

async function loadHistory() {
  const h = savedRequests;
  h.controller?.abort();
  const controller = h.controller = new AbortController();
  h.error = '';
  h.page = null;
  patch('saved-list', historyResultsHTML);
  try {
    const body = JSON.stringify({ q: h.q, outcome: h.outcome, account: h.account || null, since: h.since || null, before: h.cursors.at(-1) });
    const data = await api('/usage/requests', { method: 'POST', body, signal: controller.signal });
    if (!controller.signal.aborted) h.page = data;
  } catch (e) {
    if (!controller.signal.aborted) h.error = e.status === 503 ? 'Usage history is disabled or unavailable.' : 'Could not load request history. Try again.';
  }
  if (savedRequests === h && !controller.signal.aborted) patch('saved-list', historyResultsHTML);
}

const historyProgram = (r) => [r.client_app, r.client_version].filter(Boolean).join(' ');
const failureText = (code) => (code || '').replaceAll('_', ' ');
function historyResultsHTML() {
  const h = savedRequests;
  if (!h) return '';
  if (h.error) return `<p class="notice warn" role="alert">${esc(h.error)}</p>`;
  if (!h.page) return skeletonHTML();
  const { items, total, accounts, failures, next, dropped, outcomes = {} } = h.page;
  const counts = Object.entries({ success: 'Done', failed: 'Failed', unknown: 'Unknown result', cancelled: 'Client cancellations', shutdown: 'Server shutdowns' })
    .filter(([key]) => outcomes[key]).map(([key, label]) => `<span><span>${label}</span> <b>${fmt(outcomes[key])}</b></span>`).join('');
  const stats = accounts.map((a) => [esc(reqAcctName(a)), fmt(a.requests), ms(a.latency_ms),
    a.ttft_ms == null ? '—' : ms(a.ttft_ms), a.cache_percent == null ? '—' : esc(a.cache_percent) + '%', fmt(a.cache_samples)]);
  const problems = failures.map((f) => [esc(f.program), esc(f.provider || '—'), esc(f.model),
    `${esc(f.status)} · ${esc(failureText(f.failure))}`, fmt(f.count)]);
  const table = (name, columns, rows, note) => {
    if (!rows.length) return '';
    const records = rows.map(([first, ...fields]) => `<tr><th scope="row" data-no-i18n>${first}</th>${fields.map((v, i) =>
      `<td><span class="q-col" aria-hidden="true">${columns[i + 1]}</span>${v}</td>`).join('')}</tr>`).join('');
    return `<div class="q-hour">${foldHTML('requests|' + name, name,
      `<div class="q-summary"><table><thead><tr>${columns.map((c) => `<th scope="col">${c}</th>`).join('')}</tr></thead><tbody>${records}</tbody></table></div><p class="note">${note}</p>`)}</div>`;
  };
  return `${dropped ? `<p class="notice warn"><span>History records lost since startup</span> · ${fmt(dropped)}</p>` : ''}
    ${counts ? `<div class="q-outcomes">${counts}</div>` : ''}
    ${table('Account performance', ['Account', 'Done', 'Average time', 'First token', 'Cached input', 'Samples'], stats, 'Up to 50 accounts by successful requests. Cache share uses only complete reports with cache counts.')}
    ${table('Common failures', ['Program', 'Provider', 'Model', 'Failure', 'Requests'], problems, 'Up to 20 groups across all matches. Cancellations and shutdowns are counted separately.')}
    <div class="q-modes"><span class="note" role="status">${total ? `${(h.cursors.length - 1) * 50 + 1}–${(h.cursors.length - 1) * 50 + items.length} / ${total}` : 'No requests match.'}</span>
      <div class="actions">${h.cursors.length > 1 ? '<button type="button" class="btn" data-history="newer">Newer</button>' : ''}${next ? '<button type="button" class="btn" data-history="older">Older</button>' : ''}</div></div>
    ${items.length ? `<div class="card q-list">${items.map(reqRowHTML).join('')}</div>` : ''}`;
}

function historyHTML() {
  const h = savedRequests;
  const choices = (key, label, options) => `<select name="${key}" aria-label="${label}">${options.map(([id, name]) =>
    `<option value="${esc(id)}"${id === h[key] ? ' selected' : ''}>${esc(name)}</option>`).join('')}</select>`;
  return `<form class="q-history" id="saved-form">
    <div class="searchbox">${ICON.search}<label class="sr-only" for="saved-query">Search history</label><input id="saved-query" name="q" type="search" maxlength="128" placeholder="Model, version, status or ID…" value="${esc(h.q)}" autocomplete="off" spellcheck="false"></div>
    ${choices('outcome', 'Outcome', [['', 'All outcomes'], ['success', 'Done'], ['failed', 'Failed'], ['unknown', 'Unknown result'], ['retried', 'Retried'], ['cancelled', 'Client cancellations'], ['shutdown', 'Server shutdowns']])}
    ${choices('account', 'Account', [['', 'All accounts'], ...S.accounts.map((a) => [a.id, acctLabel(a)])])}
    ${choices('hours', 'Period', [['', 'All dates'], ['1', 'Last hour'], ['24', 'Last 24 hours'], ['168', 'Last 7 days']])}
    <button class="btn" type="submit">Search</button></form>
    <div class="sec" id="saved-list">${historyResultsHTML()}</div>`;
}

if (typeof document !== 'undefined') {
  document.addEventListener('submit', (e) => {
    if (e.target.id !== 'saved-form' || !savedRequests) return;
    e.preventDefault();
    const h = savedRequests;
    Object.assign(h, Object.fromEntries(new FormData(e.target)), { cursors: [null] });
    h.since = h.hours ? Date.now() - Number(h.hours) * 3600000 : null;
    loadHistory();
  });
  document.addEventListener('click', (e) => {
    const button = e.target.closest('[data-history]');
    if (!button) return;
    const action = button.dataset.history;
    if (action === 'session') { closeSide({ route: true }); return showHistory(button.dataset.id); }
    if (action === 'live') { leaveHistory(); return render(); }
    if (action === 'saved') return showHistory();
    const h = savedRequests;
    if (!h?.page) return;
    if (action === 'older' && h.page.next) h.cursors.push(h.page.next);
    else if (action === 'newer' && h.cursors.length > 1) h.cursors.pop();
    else return;
    loadHistory();
  });
}

function unavailableHTML(snapshot) {
  if (!snapshot) return '';
  const labels = { disabled: 'Switched off', sign_in: 'Needs sign-in', refused: 'Provider refusal', stalled: 'Upstream stalled', paused: 'Temporarily paused',
    checking_quota: 'Checking quota', five_hour: '5-hour quota exhausted', seven_day: 'Weekly quota exhausted', quota: 'Quota exhausted', rate_limit: 'Rate limited', busy: 'At capacity', overloaded: 'Provider overloaded', available: 'Available' };
  const rows = Object.entries(snapshot.counts).map(([k, count]) => [esc(labels[k] || k), esc(count)]);
  if (snapshot.earliest_retry) rows.push(['Earliest timed retry', esc(fullResetTime(snapshot.earliest_retry))]);
  return `<section class="block"><h3>Accounts at failure</h3>${pairsHTML(rows)}</section>`;
}

// What was searched for may be a name, so turning privacy on empties the field.
let searchedInPrivate = false;
function requestsHTML() {
  if (S.private && !searchedInPrivate) {
    S.filter = '';
    if (savedRequests?.q) {
      savedRequests.q = '';
      savedRequests.cursors = [null];
      loadHistory();
    }
  }
  searchedInPrivate = S.private;
  syncRequestsHash();
  if (savedRequests) return `<div class="activity-page">${activityHeadHTML('requests')}<section class="sec">${requestModes()}${historyHTML()}</section></div>`;
  const base = visibleRequests();
  return `<div class="activity-page">${activityHeadHTML('requests')}
    <section class="sec">
      ${requestModes()}
      <div class="q-tools"><div id="req-tools">${reqToolsHTML(base)}</div>
        <div class="q-find"><div class="searchbox">${ICON.search}<label class="sr-only" for="req-filter">Find a request</label><input id="req-filter" type="search" placeholder="Client, model or account…" value="${esc(S.filter)}" autocomplete="off" spellcheck="false"></div><span id="req-pause">${pauseHTML()}</span></div></div>
      <div class="q-hour">${foldHTML('requests|hour', 'Last hour', `<div id="req-hour">${lastOpen.has('requests|hour') ? hourHTML() : ''}</div>`)}</div>
      <div id="req-list">${reqListHTML(base)}</div>
    </section></div>`;
}

function reqListHTML(base = visibleRequests()) {
  // The whole log is on its way (the first paint fetched only the newest few).
  if (!S.requestsFull) return skeletonHTML();
  const rows = shownRequests(base);
  return `<div class="card q-list" id="req-body">${rows.map(reqRowHTML).join('') || noRequestsHTML()}</div>`;
}
const noRequestsHTML = () => `<p class="q-none" id="req-empty">${S.requests.length ? 'No requests match.' : 'No requests yet. They appear here the moment a client sends one.'}</p>`;

const isFresh = (r) => (S.fresh.get(r.id) || 0) > Date.now();

// One request: when, the model, from whom to whom, how long, and how it ended. What went
// wrong, or that it moved, is on a line of its own.
function reqRowHTML(r) {
  const a = accountOf(r);
  const err = errLineText(r);
  const note = err || (isRerouted(r) ? routingReason(r.routing_reason) : '');
  const to = reqAcctName(r);
  const mark = r.provider ? logo(r.provider, a ? a.group : r.account, a && a.kind, 14) : '';
  return `<button class="q-row${isFresh(r) ? ' fresh' : ''}" type="button" data-req="${esc(r.id)}" data-act="open-side" data-kind="request" data-id="${esc(r.id)}" aria-haspopup="dialog">
    <span class="q-time" title="${esc(fullResetTime(r.ts))}">${esc(reqTime(r))}</span><span class="q-model mono">${esc(r.model)}</span>
    <span class="q-route"><span class="q-when">${esc(reqTime(r).replace(/:\d\d$/, (s) => (reqTime(r).length === 8 ? '' : s)))}</span><span class="q-who">${esc(reqClientName(r))}</span><span class="dim" aria-hidden="true">→</span>${mark}<span class="q-who">${to ? esc(to) : '<span>no account</span>'}</span></span>
    <span class="q-took">${ms(r.latency_ms)}</span><span class="q-result">${statusCell(r)}</span>${note ? `<span class="q-note ${isErr(r) ? 'err' : ''}">${esc(note)}</span>` : ''}<span class="chev" aria-hidden="true">${ICON.chev}</span></button>`;
}

// A live arrival goes on top without re-rendering the list (a frame's worth at a time,
// oldest first), and what is being read stays where it is on the screen.
let scrollRest = 0;
function insertRequests(logs) {
  patchChanged('req-tools', reqToolsHTML);
  patchHour();
  const body = $('#req-body');
  if (!body) return;
  const kept = new Map(S.requests.map((r) => [String(r.id), r]));
  // What the history no longer holds goes from the page too: it couldn't be opened.
  for (const row of body.querySelectorAll('[data-req]')) {
    if (kept.has(row.dataset.req)) continue;
    if (row === document.activeElement) row.previousElementSibling?.focus({ preventScroll: true });
    row.remove();
  }
  const chip = chipFilter();
  const rows = logs.filter((log) => kept.get(String(log.id)) === log && requestFilter(log) && chip(log) && !body.querySelector(`[data-req="${log.id}"]`));
  if (rows.length) $('#req-empty')?.remove();
  else {
    if (!body.querySelector('[data-req]')) writeHTML(body, noRequestsHTML());
    return;
  }
  const first = body.firstElementChild;
  const box = first?.getBoundingClientRect();
  body.insertAdjacentHTML('afterbegin', rows.reverse().map(reqRowHTML).join(''));
  // Only once the top of the list has scrolled off: at the top, new rows push down.
  // Screens scroll by whole pixels; what is left over goes with the next one.
  if (!(box?.top < 0)) { scrollRest = 0; return; }
  // By its lower edge: a first row has no line above it, and gets one now.
  const moved = () => first.getBoundingClientRect().bottom - box.bottom + scrollRest;
  window.scrollBy(0, moved());
  scrollRest = Math.max(-1, Math.min(1, moved()));
}

function refreshRequests() {
  if (!S.paused) pausedRequests = null;
  else pausedRequests ||= S.requests.slice(S.pending);
  const base = visibleRequests();
  patchChanged('req-tools', reqToolsHTML, base);
  patch('req-list', reqListHTML, base);
  patchChanged('req-pause', pauseHTML);
  patchHour();
}

// ---------------------------------------------------------------- the last hour

// Everything through Fusebox in the last 60 minutes, whatever the list is narrowed to.
function hourHTML() {
  const now = Math.floor(Date.now() / 60000), known = new Map((S.overview?.series || []).map((b) => [b.minute, b]));
  const series = Array.from({ length: 60 }, (_, i) => known.get(now - 59 + i) || { minute: now - 59 + i, requests: 0, failed: 0, cancelled: 0, tokens: 0 });
  const c = seriesCounters(series), all = c.requests || 0, ended = all - (c.cancelled || 0), ok = ended - (c.failed || 0);
  const speeds = hourSpeeds(series), rate = tokRate(speeds.output, speeds.stream_ms);
  const stats = [[fmt(all), 'Requests'], [ended ? `<span title="Of the requests that weren’t cancelled">${(ok / ended * 100).toFixed(ok === ended ? 0 : 1)}%</span>` : '—', 'Succeeded'], [fmt(c.failed || 0), 'Failed'], [fmt(c.cancelled || 0), 'Cancelled'],
    [aggregateTokensHTML(c, 'input_tokens'), 'Tokens in'], [aggregateTokensHTML(c, 'output_tokens'), 'Tokens out'], [aggregateTokensHTML(c, 'cache_tokens'), 'Cached'],
    [rate == null ? '<span title="No answer in the last hour streamed long enough to time">—</span>' : `${fmt(rate)} <small>tok/s</small>`, 'Output speed'], [fmt(S.overview?.active || 0), 'Under way now'], ...usageStats(c)];
  const tier = { fast: 'Fast', ultrafast: 'Ultrafast' };
  const models = speeds.models.map((m) => `<li><span><span class="mono">${esc(m.model)}</span>${tier[m.speed] ? ` <span class="tag">${tier[m.speed]}</span>` : ''}</span><span class="dim">${fmt(tokRate(m.output, m.stream_ms))} tok/s</span></li>`).join('');
  return `<dl class="stats">${stats.map(([v, k]) => `<div><dt>${k}</dt><dd>${v}</dd></div>`).join('')}</dl>
    <div><div class="bars h72">${barsHTML(series)}</div><div class="axis" aria-hidden="true"><span>60 min ago</span><span>now</span></div></div>
    ${models ? `<div class="q-speeds"><h3>Output speed by model</h3><ul>${models}</ul></div>` : ''}<p class="note">Everything through Fusebox, also what the list doesn’t show now.</p>`;
}
// Output speed over the answers that could be timed, and per model and tier, busiest first.
function hourSpeeds(series) {
  const sum = { output: 0, stream_ms: 0 }, models = new Map();
  for (const b of series) {
    sum.output += b.timed_output || 0; sum.stream_ms += b.stream_ms || 0;
    for (const m of b.speeds || []) {
      const key = `${m.model}\u0000${m.speed}`, at = models.get(key) || { model: m.model, speed: m.speed, output: 0, stream_ms: 0 };
      at.output += m.output || 0; at.stream_ms += m.stream_ms || 0;
      models.set(key, at);
    }
  }
  return { ...sum, models: [...models.values()].sort((a, b) => b.output - a.output) };
}
const patchHour = () => { if (lastOpen.has('requests|hour')) patchChanged('req-hour', hourHTML); };

// ---------------------------------------------------------------- its address

// #/requests?acc=…&client=…&model=…&sess=…&show=failed: what is shown can be shared and
// survives a reload. What is typed in the search field stays out of it, and while privacy
// is on so do the account and the client: an account's id is often its email.
const REQ_SHOW_NAMES = { errors: 'failed', cancelled: 'cancelled', rerouted: 'moved' };
const REQ_PARAMS = { acc: 'reqAcc', client: 'reqClient', model: 'reqModel', sess: 'reqSess' };
function requestsHash() {
  const q = new URLSearchParams();
  for (const [name, key] of Object.entries(REQ_PARAMS)) if (S[key] && !(S.private && ['acc', 'client'].includes(name))) q.set(name, S[key]);
  if (REQ_SHOW_NAMES[S.reqChip]) q.set('show', REQ_SHOW_NAMES[S.reqChip]);
  return `#/requests${q.toString() ? `?${q}` : ''}`;
}
// The filter openRequests asked for, until the page it went to picks it up.
let askedRequests = null;
function readRequestsHash(query) {
  leaveHistory();
  const asked = askedRequests;
  askedRequests = null;
  if (asked) { Object.assign(S, asked); return; }
  const was = S.reqAcc || S.reqClient || S.reqModel || S.reqSess;
  for (const [name, key] of Object.entries(REQ_PARAMS)) S[key] = query.get(name) || null;
  S.reqChip = Object.keys(REQ_SHOW_NAMES).find((k) => REQ_SHOW_NAMES[k] === query.get('show')) || 'all';
  // An address that names what to show means just that, not that and an earlier search.
  const now = S.reqAcc || S.reqClient || S.reqModel || S.reqSess;
  if (now && now !== was) S.filter = '';
}
// Keeps the address bar in step with the filters.
function syncRequestsHash() {
  const hash = requestsHash();
  if (location.hash !== hash) history.replaceState(null, '', hash);
  routedQuery = parseHash().query.toString();
}
// Goes to the list with exactly this filter: what isn't given is cleared. `show` is one of
// REQ_SHOW, `acc`, `client` and `model` are exact ids (a client's id, or its key's when it
// has no name), `sess` a conversation's, and `text` goes in the search field.
function openRequests({ show = 'all', text = '', acc = null, sess = null, client = null, model = null } = {}) {
  leaveHistory();
  const filter = { reqChip: show, filter: text, reqAcc: acc || null, reqSess: sess || null, reqClient: client || null, reqModel: model || null };
  Object.assign(S, filter);
  if (S.route === 'requests') { syncRequestsHash(); render(); window.scrollTo(0, 0); return; }
  askedRequests = filter;
  location.hash = requestsHash();
}

if (typeof document !== 'undefined') {
  document.addEventListener('click', (e) => {
    const el = e.target.closest('[data-req-clear]');
    if (!el) return;
    S[el.dataset.reqClear] = null;
    syncRequestsHash();
    refreshRequests();
    $('.q-show [aria-pressed="true"]')?.focus({ preventScroll: true });
  });
  document.addEventListener('toggle', (e) => {
    if (e.target.dataset?.last === 'requests|hour' && e.target.open && $('#req-hour')) writeHTML($('#req-hour'), hourHTML());
  }, true);
  // Without new requests the hour still moves on.
  setInterval(() => { if (S.route === 'requests' && !document.hidden && !S.locked) patchHour(); }, 15000);
}

function cachePolicyHTML(r) {
  const p = r.cache_policy;
  const d = r.cache_diagnostics;
  if (!p && !d) return '';
  const labels = { provider_default: 'Provider default', prewarm: 'Prewarm', automatic: 'Automatic', explicit: 'Explicit boundaries',
    explicit_no_breakpoints: 'Explicit without boundaries', none: 'No cache controls', rejected: 'Rejected',
    caller: 'Caller key', session: 'Session', client: 'Client', workspace: 'Workspace',
    session_fallback: 'Session fallback', not_sent: 'No cache key sent' };
  const results = { cache_hit: 'Cache hit', cache_miss: 'Cache miss', comparison_response_not_found: 'Comparison response not found', unavailable: 'Unavailable' };
  const reasons = { model_changed: 'Model changed', prompt_cache_key_changed: 'Prompt cache key changed',
    service_tier_changed: 'Service tier changed', tools_changed: 'Tools changed', text_format_changed: 'Text format changed',
    reasoning_effort_changed: 'Reasoning effort changed', verbosity_changed: 'Verbosity changed',
    context_compacted: 'Context compacted', input_changed: 'Input changed' };
  const counts = [];
  if (d?.type === 'cache_miss') {
    for (const [key, label] of [['comparison_reusable_tokens', 'Comparison reusable tokens'], ['cache_missed_tokens', 'Cache missed tokens']]) {
      if (Number.isSafeInteger(d[key]) && d[key] >= 0) counts.push(`<span>${label}</span>: ${esc(fmt(d[key]))}`);
    }
  }
  const reported = d
    ? `<p><span>Provider-reported result</span>: <span>${Object.hasOwn(results, d.type) ? results[d.type] : 'Unavailable'}</span>${d.type === 'cache_miss' ? ` · <span>${Object.hasOwn(reasons, d.reason) ? reasons[d.reason] : 'Unknown cache miss reason'}</span>` : ''}</p>${counts.length ? `<p>${counts.join(' · ')}</p>` : ''}`
    : '<p>No provider cache diagnostics reported; cache reuse is unconfirmed.</p>';
  const policy = p ? `<p><span>Fusebox policy</span> · <span>Requested</span>: ${esc(labels[p.requested] || p.requested)} · <span>Applied</span>: ${esc(labels[p.applied] || p.applied)} · ${esc(labels[p.key_scope] || p.key_scope)}</p>${p.downgrade_reason ? `<p>${esc(p.downgrade_reason)}</p>` : ''}` : '';
  return `${reported}${policy}`;
}

// Controls Fusebox took off a request before sending it (`control_downgrades`).
const DROPPED_CONTROL = {
  speed_fast_subscription: 'Fast mode: sent at standard speed (subscription without fast mode)',
  speed_fast_unsupported_model: 'Fast mode: sent at standard speed (model has no fast mode)',
  service_tier_not_enabled: 'Service tier', verbosity_unsupported: 'Verbosity', prefill_unsupported: 'Assistant prefill',
};
const droppedText = (r) => (r.control_downgrades || []).map((d) => DROPPED_CONTROL[d] || d).join(' · ');

// ---------------------------------------------------------------- its side panel

// The requests a panel was opened for. The log keeps only the newest 300, and one that is
// being read shouldn't close because others arrived.
const openedRequests = new Map();
const requestOf = (id) => openedRequests.get(Number(id)) || savedRequests?.page?.items.find((r) => r.id === Number(id)) || heldRequests().find((r) => r.id === Number(id)) || null;

SIDES.request = {
  gone: (id) => !requestOf(id),
  title: (id) => `<span class="mono">${esc(requestOf(id).model || 'Unknown model')}</span>`,
  sub: (id) => {
    const r = requestOf(id);
    const today = new Date(r.ts).toDateString() === new Date().toDateString();
    return `<span>${today ? 'Today' : esc(dayDate(r.ts))}</span> <span>${esc(clock(r.ts))}</span>${r.client_app ? ` · <span>${esc(historyProgram(r))}</span>` : ''}`;
  },
  open: (id) => {
    const r = requestOf(id);
    if (openedRequests.size > 20) openedRequests.delete(openedRequests.keys().next().value);
    if (r) openedRequests.set(r.id, r);
    // The client behind the key is known by the settings.
    if (r?.key && !S.config.values && typeof loadConfig === 'function') loadConfig().then(renderSide).catch(() => {});
  },
  close: (id) => { openedRequests.delete(Number(id)); },
  body: requestBodyHTML,
};

const pairsHTML = (rows) => `<dl class="q-pairs">${rows.filter(([, v]) => v).map(([k, v]) => `<dt>${k}</dt><dd>${v}</dd>`).join('')}</dl>`;

function requestBodyHTML(id) {
  const r = requestOf(id);
  if (!r) return '';
  const a = accountOf(r);
  const client = reqClient(r);
  const err = isErr(r) && errLineText(r);
  const name = `<span data-no-i18n>${esc(reqAcctName(r))}</span>`;
  const head = r.failure_kind === 'server_shutdown' ? '<h3>Shutdown</h3>' : isErr(r) ? `<h3 class="err"><span>Failed</span> <span class="mono">${esc(r.status)}</span></h3>` : r.status === 499 ? '<h3>Cancelled</h3>'
    : `<h3>${reqAcctName(r) ? `<span>Answered by</span> ${name}` : 'Answered'}</h3>`;
  const warning = ROUTING_WARNING[r.routing_warning];
  const refused = isErr(r) && client && /budget|limit/i.test(r.error || '') && !r.account;
  const main = [
    ['Client', esc(reqClientName(r))],
    ['Account', reqAcctName(r) ? `${name}${a ? ` <span class="dim">${esc(serviceName(a))}</span>` : ''}` : '<span>None</span>'],
    ['Took', ms(r.latency_ms)],
    ['First token after', r.ttft_ms == null ? '' : ms(r.ttft_ms)],
    ['Tokens', requestTokensHTML(r)],
    ['Status', esc(r.status || '')],
    ['Left out', esc(droppedText(r))],
  ];
  const acts = [
    a ? `<button class="btn" type="button" data-act="open-acc" data-id="${esc(a.id)}">Open the account</button>` : '',
    client ? `<button class="btn" type="button" data-act="open-client" data-id="${esc(client.id)}">${refused ? 'Change the budget' : 'Open the client'}</button>` : '',
    r.session_id ? `<button class="btn" type="button" ${r.id < 0 ? 'data-history="session"' : 'data-act="filter-session"'} data-id="${esc(r.session_id)}">Only this conversation</button>` : '',
  ].join('');
  const cache = cachePolicyHTML(r);
  return `<div class="side-parts"><section class="block">${head}<p>${esc(whySentence(r))}</p>${err ? `<p class="errbox">${esc(err)}</p>` : ''}</section>
    ${unavailableHTML(r.unavailable)}
    ${pairsHTML(main)}
    ${acts ? `<div class="actions">${acts}</div>` : ''}
    ${foldHTML('request|route', 'How it was sent', requestRouteHTML(r, warning))}
    ${cache ? foldHTML('request|cache', 'Prompt cache', `<div class="q-cache">${cache}</div>`) : ''}</div>`;
}

function requestAttemptHTML(t, showModel) {
  const account = accountById(t.account_id);
  const label = account ? acctLabel(account) : goneAccount(t.account) || '—';
  const transport = { http: 'HTTP', sse: 'HTTP stream', ws: 'WebSocket', connect_rpc: 'Connect RPC' }[t.transport];
  const target = S.private || !t.destination ? '' : t.destination === 'custom' ? 'Custom upstream' : t.destination;
  const failure = { upstream_connect: 'Connection failed', upstream_send: 'Send failed', upstream_stalled: 'Timed out',
    upstream_empty_completion: 'Empty response', account_busy: 'Account busy', upstream_overloaded: 'Provider overloaded', credential_refresh: 'Sign-in failed' }[t.failure];
  const result = t.failure === 'server_shutdown' ? 'Shutdown' : t.status === 499 ? 'Cancelled' : failure || (t.status >= 400 ? 'Failed' : t.status ? 'Done' : '');
  const previous = t.previous_account && accountById(t.previous_account);
  const previousLabel = previous ? acctLabel(previous) : goneAccount(t.previous_account_label);
  const from = previousLabel && t.previous_account !== t.account_id ? `<span data-no-i18n>${esc(previousLabel)}</span> → ` : '';
  const detail = [showModel && t.model, transport || (t.status ? 'Before sending' : ''), target, result, t.status, t.elapsed_ms == null ? '' : ms(t.elapsed_ms)]
    .filter(Boolean).map((part) => `<span>${esc(part)}</span>`).join(' · ');
  return `<li>${from}<span data-no-i18n>${esc(label)}</span>${t.reason ? ` <span class="dim">${esc(routingReason(t.reason))}</span>` : ''}
    ${detail ? `<div class="meta">${detail}</div>` : ''}</li>`;
}

function requestRouteHTML(r, warning) {
  const kind = { images: 'Image', video: 'Video', ws: 'WebSocket', collector: 'T3 Code (collector)' }[r.transport] || '';
  const attempts = r.routing_attempts || [];
  const showModel = !S.private && new Set(attempts.map(t => t.model).filter(Boolean)).size > 1;
  const tried = attempts.map(t => requestAttemptHTML(t, showModel)).join('');
  const count = Math.max(r.attempts || 0, r.routing_attempts?.length || 0);
  const source = r.session_source ? SESSION_SOURCE[r.session_source] : '';
  return `${pairsHTML([
    ['Program', esc(historyProgram(r))],
    ['Request ID', esc(r.logical_request_id || '')],
    ['API format', esc(CLIENT[r.client] || r.client || '')],
    ['Endpoint', `<span class="mono">${esc(reqEndpoint(r))}</span>`],
    ['Kind', kind],
    ['Key', r.key_label ? esc(keyText(r.key_label)) : ''],
    ['Address', r.source ? `<span class="mono">${esc(sourceText(r.source))}</span>` : ''],
    ['Conversation', r.session_id ? `<span class="mono" title="${esc(r.session_id)}">${esc(r.session_id.slice(0, 8))}</span>` : '<span>none</span>'],
    ['Recognised by', source ? `<span>${esc(source)}</span>` : r.session_source ? `<span class="mono">${esc(r.session_source)}</span>` : ''],
    ['Rule', r.routing_strategy ? `<span>${esc(ROUTING_LABEL[r.routing_strategy] || r.routing_strategy)}</span>` : ''],
    ['Reason', r.routing_reason ? `<span>${esc(routingReason(r.routing_reason))}</span>` : ''],
    ['Tries', count > 1 ? esc(count) : ''],
    ['Parts', r.chunks ? esc(r.chunks) : ''],
  ])}${tried && (count > 1 || r.routing_attempts[0].transport) ? `<h4>Accounts it tried</h4><ol class="q-tried">${tried}</ol>` : ''}${warning ? `<p class="note"><b>${esc(warning[0])}</b> <span>${esc(warning[1])}</span></p>` : ''}`;
}
