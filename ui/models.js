'use strict';

// The Models page: fallbacks (one name for several models), every model the accounts can
// use, and the rules for a provider's models. One model opens in the side panel: try it
// (playground.js), who answers next and why others don't, hide it, and what it can do.
//
// Loaded before app.js; everything here runs only after app.js has defined S, esc, patch
// and the other helpers it uses.

// ---------------------------------------------------------------- what there is

const FAMILIES = [
  ['claude', 'Claude', 'claude', /^claude-/],
  ['gpt', 'GPT & Codex', 'codex', /^(gpt-|codex-|o\d|chatgpt-)/],
  ['gemini', 'Gemini', 'gemini', /^(gemini-|gemma-|imagen-|veo-|text-embedding)/],
  ['grok', 'Grok', 'xai', /^grok-/],
  ['kimi', 'Kimi', 'kimi', /^(kimi-|moonshot-)/],
  ['muse', 'Meta', 'meta', /^muse-/],
  ['swe', 'Devin', 'devin', /^swe-/],
];
const ROUTING_LABEL = { 'smart-quota': 'Resets soonest first', 'least-used': 'Most left first', 'round-robin': 'Take turns', 'fill-first': 'One at a time' };

const routeSteps = (id) => (S.routes?.models || {})[id] || [];
let modelsById = { list: null, byId: new Map() };
function modelInfo(id) {
  if (modelsById.list !== S.models) modelsById = { list: S.models, byId: new Map(S.models.map((m) => [m.id, m])) };
  return modelsById.byId.get(id) || {};
}
// `team/model` reaches only the accounts with the team/ prefix; the model is `model`.
const modelPrefix = (id) => modelInfo(id).prefix;
const unprefixed = (id) => { const p = modelPrefix(id); return p ? id.slice(p.length + 1) : id; };
const modelListed = (id) => modelInfo(id).id === id;
const lastPart = (id) => id.slice(id.indexOf('/') + 1);

// Who makes a model, by its name; a compatible provider's models go under its own name.
function modelMaker(m) {
  if (m.provider === 'openai-compat') {
    const group = routeSteps(m.id).map((s) => accountById(s.account)).find(Boolean)?.group || 'Compatible';
    return { key: `compat:${group}`, name: S.private ? 'Compatible' : group, logoKey: ['openai-compat', group], compat: true };
  }
  const f = FAMILIES.find(([, , , re]) => re.test(lastPart(m.id).toLowerCase()));
  return f ? { key: f[0], name: f[1], logoKey: [f[2], null], compat: false } : { key: 'other', name: 'Other', logoKey: ['compat', null], compat: false };
}

function modelFamilies() {
  const fams = new Map();
  for (const m of S.models) {
    if (m.provider === 'fusebox') continue; // a fallback's name: listed under Fallbacks
    const maker = modelMaker(m);
    if (!fams.has(maker.key)) fams.set(maker.key, { ...maker, ids: [] });
    fams.get(maker.key).ids.push(m.id);
  }
  const order = (f) => { const i = FAMILIES.findIndex(([k]) => k === f.key); return i >= 0 ? i : f.key === 'other' ? 999 : 100; };
  return [...fams.values()].sort((a, b) => order(a) - order(b) || a.name.localeCompare(b.name));
}

// `claude-opus-5-6` is version 5.6 of the line claude-opus, `gpt-6.2-sol` 6.2 of gpt-sol.
// Dates in a name are no version.
function modelVersion(id) {
  const words = [], numbers = [];
  for (const part of lastPart(id).toLowerCase().split(/[-_:]/)) {
    const [, word, number] = part.match(/^([a-z]*)(\d+(?:\.\d+)?)?$/) || [null, part];
    if (word && word !== 'preview' && word !== 'latest') words.push(word);
    if (number && !/^\d{4,}$/.test(number)) numbers.push(number);
  }
  return { line: words.join('-'), version: Number(numbers[0]?.includes('.') ? numbers[0] : numbers.slice(0, 2).join('.')) || 0 };
}

// A maker's models, the ones to show first apart from the rest: in use this month, added
// by hand, renamed, failing, or the newest of a current line.
function splitModels(ids, { used, always = () => false }) {
  const of = new Map(ids.map((id) => [id, modelVersion(id)]));
  const newest = new Map();
  let major = 0;
  for (const { line, version } of of.values()) {
    newest.set(line, Math.max(newest.get(line) || 0, version));
    major = Math.max(major, Math.floor(version));
  }
  const uses = (id) => used.get(id)?.calls || 0;
  const sorted = [...ids].sort((a, b) => uses(b) - uses(a) || of.get(b).version - of.get(a).version || a.localeCompare(b));
  if (ids.length <= 6) return { first: sorted, more: [] };
  const front = (id) => uses(id) > 0 || always(id) || (of.get(id).version === newest.get(of.get(id).line) && Math.floor(of.get(id).version) === major);
  const first = sorted.filter(front);
  return first.length ? { first, more: sorted.filter((id) => !front(id)) } : { first: sorted.slice(0, 6), more: sorted.slice(6) };
}

// How much each model was used in the last 30 days, with its usual speed. It decides what
// is listed first, so it is read once in a while rather than kept live.
const MODEL_USE_EVERY = 10 * 60000;
let modelUseLoading = false;
function loadModelUse() {
  if (modelUseLoading || S.locked || (S.modelUse && Date.now() - S.modelUseAt < MODEL_USE_EVERY)) return;
  modelUseLoading = true;
  const query = new URLSearchParams({ start: new Date(Date.now() - 30 * 864e5).toISOString(), end: new Date().toISOString() });
  api(`/usage/speed?${query}`).then((r) => modelUseFrom(r.models), () => null).then((use) => {
    S.modelUse = use || S.modelUse || new Map();
    S.modelUseAt = Date.now();
    patchModelList();
    if (S.side?.kind === 'model') renderSide();
  }).finally(() => { modelUseLoading = false; });
}
function modelUseFrom(rows) {
  const use = new Map();
  for (const r of rows || []) {
    const m = use.get(r.model) || { calls: 0, timed: 0, output: 0, stream_ms: 0, ttft_ms: 0 };
    m.calls += r.calls;
    // Fast answers are timed apart; the usual speed is the standard one.
    if (r.timed && (r.speed === 'standard' || !m.timed)) for (const k of ['timed', 'output', 'stream_ms', 'ttft_ms']) m[k] = r[k] || 0;
    use.set(r.model, m);
  }
  return use;
}
// Without a usage history the request log says what is in use.
function modelsInUse() {
  if (S.modelUse?.size) return S.modelUse;
  const use = new Map();
  for (const r of S.requests) use.set(r.model, { calls: (use.get(r.model)?.calls || 0) + 1 });
  return use;
}

// ---------------------------------------------------------------- who answers

// The limit that will stop this model first on an account.
function modelLimitOf(a, id) {
  const name = String(id).toLowerCase();
  const applies = (w) => (w.covers ? covers(w, name) : !w.model || name.includes(w.model.toLowerCase()));
  return (a.quota?.windows || []).filter((w) => quotaOf(w) && applies(w)).sort((x, y) => quotaOf(x).remaining - quotaOf(y).remaining)[0] || null;
}

// What an account has left for a model, or why it is passed over (`skip`).
function routeStepText(step, a) {
  const st = acctState(a);
  const no = (text, cls) => ({ text, sub: '', cls, skip: true });
  if (a.watch) return no('Only watched', 'dim');
  if (step.state === 'disabled' || a.disabled) return no('Switched off', 'dim');
  if (step.state === 'account_on_hold' || st.accountOnHold) return no('On hold by Anthropic', 'err');
  // Held out until a sign-in, even after its error was cleared or the account reset.
  if (step.state === 'signin') return no('Signed out', 'err');
  if (step.state === 'held' || st.hold) return no(st.hold?.kind === 'verify' ? 'Google asks to verify it' : 'Suspended by Google', 'err');
  if (step.state === 'cooling' || (st.cls === 'cooling' && st.model === '*')) {
    if (st.resetUnknown) return no('Used up, reset time unknown', 'warn');
    return no(`Paused until ${dayTime(step.until || st.until)}`, 'warn');
  }
  if (st.cls === 'error' && st.signin) return no('Signed out', 'err');
  const ready = (text, cls = '', sub = '') => ({ text, sub, cls, skip: false });
  if (step.banked_reset_expires_at) return ready('Has a saved reset', 'warn', `use it before ${dayTime(step.banked_reset_expires_at)}`);
  if (st.cls === 'error') return ready('Its last request failed', 'warn');
  const w = modelLimitOf(a, step.upstream);
  const q = quotaOf(w);
  if (q) return ready(`${quotaPercent(q.remaining)} left`, q.cls || '', w.model ? scopedTitle(w) : windowTitle(w));
  if (step.fallback) return ready('Only if the others can’t');
  return ready('Ready');
}

// The accounts for a model in the order they would be asked.
const modelRoute = (id) => routeSteps(id).map((step) => ({ step, a: accountById(step.account) })).filter((x) => x.a).map((x) => ({ ...x, t: routeStepText(x.step, x.a) }));

// Who answers next; or, when nobody can, why not and what would help.
function modelNow(id) {
  const route = modelRoute(id);
  const next = route.find((x) => x.step.next && !x.t.skip) || route.find((x) => !x.t.skip);
  if (next) return { next: next.a };
  if (!route.length) return { cls: 'dim', short: 'No account has it', text: 'None of your accounts has this model.' };
  const signin = route.find((x) => x.t.text === 'Signed out' && canSignIn(x.a));
  if (signin) return { cls: 'err', short: 'Waits for you to sign in', text: 'It works again once you sign in.', signin: signin.a };
  if (route.some((x) => x.step.state === 'account_on_hold' || acctState(x.a).accountOnHold)) return { cls: 'err', short: 'Its account is on hold', text: 'Its account is on hold. Check claude.ai, and sign in again once that is solved.' };
  if (route.some((x) => x.step.state === 'held' || acctState(x.a).hold)) return { cls: 'err', short: 'Its account is held by Google', text: 'Google holds its account. Open the account to see what to do.' };
  const back = route.filter((x) => x.step.state === 'cooling' && x.step.until).sort((x, y) => Date.parse(x.step.until) - Date.parse(y.step.until))[0];
  if (back) return { cls: 'warn', short: `Paused until ${dayTime(back.step.until)}`, text: `Every account for it is paused. The first is back ${dayTime(back.step.until)}.` };
  if (route.some((x) => x.t.cls === 'warn')) return { cls: 'warn', short: 'Paused, reset time unknown', text: 'Every account for it is paused, and the provider gave no reset time.' };
  return { cls: 'dim', short: 'Its accounts are switched off', text: 'Every account for it is switched off.' };
}

function failuresByModel() {
  const hourAgo = Date.now() - 3600e3;
  const out = {};
  for (const r of S.requests) {
    if (Date.parse(r.ts) < hourAgo) break;
    if (isErr(r)) (out[r.model] ||= []).push(r);
  }
  return out;
}

// What the model list shows of the last hour's failures: each model failing three or
// more times, with how often and its latest error.
let modelFails = new Map();
function failureMarks(fails) {
  const marks = new Map();
  for (const [m, l] of Object.entries(fails)) if (l.length >= 3) marks.set(m, `${l.length}\u0000${l[0].status}\u0000${l[0].error || ''}`);
  return marks;
}

// ---------------------------------------------------------------- the page

// Drawing the page again takes the cursor out of a field. The same field gets it back, where
// it was, before the next key arrives.
function keepCursor() {
  const el = document.activeElement;
  if (!el?.id || el === document.body) return () => {};
  const { id, selectionStart: from, selectionEnd: to } = el;
  return () => {
    const now = document.getElementById(id);
    const active = document.activeElement;
    if (!now || now === el || (active && active !== document.body && active !== now)) return;
    now.focus({ preventScroll: true });
    if (from != null) now.setSelectionRange?.(from, to);
  };
}

function modelsHTML() {
  // render() puts this in place right away; the cursor goes back after it.
  queueMicrotask(keepCursor());
  loadModelUse();
  loadModelRules();
  return `<form id="config-form" class="models-page" novalidate aria-label="Models">
    <div class="page-head"><div><h1 class="h-page">Models</h1><p class="lead">Every model your accounts can use. Open one to try it, hide it, or see which account answers next.</p></div><span class="grow"></span><button class="btn" type="button" data-act="add-model">Add a model</button></div>
    <div id="models-note">${modelsNoteHTML()}</div>
    <section class="sec" id="models-fallbacks" aria-labelledby="fallbacks-title"><div class="sec-head"><h2 class="h-sec" id="fallbacks-title">Fallbacks</h2><span class="grow"></span><button class="linkbtn" type="button" data-act="edit-fallback" data-id="">New fallback</button><span id="fallback-new-mark">${newFallbackMark()}</span></div>
      <div class="card m-sets"><div id="models-groups">${groupsCardHTML()}</div><div id="models-background">${backgroundHTML()}</div></div></section>
    <section class="sec" aria-labelledby="all-models-title"><div class="sec-head"><h2 class="h-sec" id="all-models-title">All models</h2><span class="meta" id="models-count">${modelsCountText()}</span><span class="grow"></span>
        <div class="searchbox" id="models-search">${modelSearchHTML()}</div></div>
      <p class="meta" id="models-head">${modelsHeadHTML()}</p>
      <div id="models-root">${modelsBodyHTML()}</div><div id="models-hidden">${hiddenModelsHTML()}</div></section>
    <div class="card m-rules" id="models-rules">${modelRulesHTML()}</div>
  </form>${configEndHTML()}`;
}

// What was searched for before names were hidden: it may be one. It comes back with them.
let veiledFilter = '';
const VEILED = 'Hidden while names are hidden';
function modelSearchHTML() {
  return `${ICON.search}<label class="sr-only" for="model-filter">Find a model</label><input id="model-filter" type="text" placeholder="${S.private && veiledFilter ? VEILED : 'Find a model'}" value="${esc(S.modelFilter)}" autocomplete="off" spellcheck="false" enterkeyhint="search"><button class="clear" type="button" data-act="clear-model-filter" aria-label="Clear"${S.modelFilter ? '' : ' hidden'}>×</button>`;
}

// Names were just hidden, or shown again (S.private), here or in another tab. What people
// typed or pasted themselves goes out of sight at once, is kept, and comes back.
function modelsPrivacy() {
  if (S.private) {
    if (S.modelFilter) veiledFilter = S.modelFilter;
    S.modelFilter = '';
  } else {
    S.modelFilter ||= veiledFilter;
    veiledFilter = '';
  }
  veilPlay();
  const back = keepCursor();
  if ($('#models-search')) {
    patch('models-search', modelSearchHTML);
    filterModels(S.modelFilter);
  }
  patch('models-play', playHTML);
  if (S.side?.kind === 'model') patchModelSide(S.side.id);
  back();
}

function patchModels() {
  patchChanged('models-note', modelsNoteHTML);
  patchChanged('models-groups', groupsCardHTML);
  patchChanged('fallback-new-mark', newFallbackMark);
  patchChanged('models-count', modelsCountText);
  patchChanged('models-head', modelsHeadHTML);
  patchModelList();
}

const modelsNoteHTML = () => removedNoteHTML() + lostFixesHTML();
// Models someone added that Fusebox has since learned, and so took off the list.
function removedNoteHTML() {
  const seen = Date.parse(store.get('removedSeen') || '') || 0;
  const list = (S.routes?.removed_models || []).filter((r) => Date.parse(r.at) > seen && Date.now() - Date.parse(r.at) < 7 * 864e5);
  if (!list.length) return '';
  const names = list.map((r) => r.model).join(', ');
  return `<div class="notice"><div class="cell2"><span>Fusebox now knows ${esc(names)}, so ${list.length === 1 ? 'it was' : 'they were'} removed from the models you added.</span></div><button class="btn sm" type="button" data-act="dismiss-removed">OK</button></div>`;
}

// The fallbacks: the newest list from the server, which also follows changes made elsewhere.
const fallbacks = () => S.routes?.groups || savedRules()?.['model-groups'] || {};
const isFallback = (name) => Object.hasOwn(fallbacks(), name);
const chainHTML = (g) => `<span class="chain">${groupModels(g).map((m) => `<span class="idchip static">${esc(m)}</span>`).join(`<span class="dim">${groupBalanced(g) ? 'and' : 'then'}</span>`)}</span>`;
const fallbackHow = (g) => (groupBalanced(g) ? 'Ask for this name and Fusebox spreads conversations over these.' : 'Ask for this name and Fusebox tries these in order.');

const UNSAVED = '<span class="unsaved">Not saved</span>';
const newFallbackMark = () => (fallbackDrafts[''] ? UNSAVED : '');
function groupsCardHTML() {
  const q = S.modelFilter.trim().toLowerCase();
  const groups = Object.entries(fallbacks()).filter(([name, g]) => !q || 'fallbacks'.includes(q) || `${name} ${groupModels(g).join(' ')}`.toLowerCase().includes(q));
  // Changed here and removed somewhere else: still there to decide about.
  const lost = Object.keys(fallbackDrafts).filter((name) => name && !isFallback(name)).map((name) => `<div class="m-set"><div class="cell2"><span class="mono">${esc(name)}</span><span class="sub">Removed somewhere else</span>${UNSAVED}</div>
    <button class="linkbtn" type="button" data-act="edit-fallback" data-id="${esc(name)}" aria-label="Edit ${esc(name)}">Edit</button></div>`).join('');
  if (!groups.length && lost) return lost;
  if (!groups.length) return q ? '' : '<p class="m-set meta">Give several models one name, and the next one takes over when a model can’t answer.</p>';
  return groups.map(([name, g]) => `<div class="m-set"><div class="cell2"><button class="name-btn mono" type="button" data-act="open-side" data-kind="model" data-id="${esc(name)}">${esc(name)}</button><span class="sub">${fallbackHow(g)}</span>${fallbackDrafts[name] ? UNSAVED : ''}</div>
    <button class="linkbtn" type="button" data-act="edit-fallback" data-id="${esc(name)}" aria-label="Edit ${esc(name)}">Edit</button>${chainHTML(g)}</div>`).join('') + lost;
}

const modelOptions = (own = '') => [...new Set([...Object.keys(fallbacks()), ...S.models.map((m) => m.id)])].filter((id) => id !== own).map((id) => `<option value="${esc(id)}">`).join('');

// Where Claude Code's own small calls go. It saves with the page's save bar.
function backgroundHTML() {
  const path = ['background-model'];
  const id = configId(path);
  const loaded = !!S.config.values;
  const value = loaded ? configGet(path) : S.routes?.background_model;
  return `<div class="m-set m-bg"><div class="cell2"><label for="${id}">Claude Code’s background work</label><span class="sub">Small jobs, such as naming a conversation, go to this model.</span></div>
    <div class="field"><input id="${id}" type="text" list="background-models" data-cfg="${configPath(path)}" data-nullable="true" value="${esc(value ?? '')}" placeholder="What it asks for" autocomplete="off" spellcheck="false"${loaded ? '' : ' disabled'}>
      <datalist id="background-models">${modelOptions()}</datalist></div></div>`;
}

// Repaints that row, but never under someone typing in it: what they type is in the settings
// already, and the field follows once they leave it.
function paintBackground() {
  const field = document.getElementById(configId(['background-model']));
  if (field && field === document.activeElement) return;
  patchChanged('models-background', backgroundHTML);
}

function modelsCountText() {
  if (!S.routes) return '';
  const accounts = new Set(Object.values(S.routes.models || {}).flatMap((steps) => steps.map((s) => s.account)));
  return `${plural(S.models.filter((m) => m.provider !== 'fusebox').length, 'model')} from ${plural(accounts.size, 'account')}`;
}

// The rule that picks an account, in words.
function modelsHeadHTML() {
  const r = S.routes || S.overview;
  const n = r.request_retry || 1;
  return `<span>${r.session_affinity ? 'The next conversation goes by this rule:' : 'The next request goes by this rule:'}</span> <b>${esc(ROUTING_LABEL[r.routing] || r.routing)}</b>. ${r.session_affinity ? '<span>It then stays on that account.</span> ' : ''}${n > 1 ? `<span>When an account fails, up to ${n} are tried.</span> ` : ''}<a class="linkbtn" href="#/settings/routing">Change the rule</a>`;
}

// Makers folded shut, and makers showing all their models.
const makersShut = new Set();
const makersAll = new Set();

// One maker with its rows: what matches the search, or what matters first.
function makerView(f, fails, q) {
  const targetOf = (id) => {
    const base = unprefixed(id).toLowerCase();
    return routeSteps(id).map((s) => s.upstream).find((u) => u && u.toLowerCase() !== base && lastPart(u).toLowerCase() !== base && !(f.key === 'kimi' && !f.compat));
  };
  const row = (id) => ({ id, prefix: modelPrefix(id), added: !!modelInfo(id).added, target: targetOf(id), fails: (fails[id] || []).length });
  let first, more = [];
  if (q) {
    const { first: front, more: rest } = splitModels(f.ids, { used: modelsInUse() });
    first = [...front, ...rest].map(row).filter((r) => f.name.toLowerCase().includes(q) || `${r.id} ${r.target || ''}`.toLowerCase().includes(q));
  } else {
    // The copies with an account's prefix are on the model itself, unless there is no such model.
    const ids = f.ids.filter((id) => !modelPrefix(id) || !modelListed(unprefixed(id)));
    const rows = new Map(ids.map((id) => [id, row(id)]));
    const split = splitModels(ids, { used: modelsInUse(), always: (id) => rows.get(id).added || !!rows.get(id).target || rows.get(id).fails >= 3 });
    first = split.first.map((id) => rows.get(id));
    more = split.more.map((id) => rows.get(id));
  }
  return { ...f, first, more, total: first.length + more.length };
}

function modelRowHTML(r) {
  const now = modelNow(r.id);
  const state = now.next ? `<span class="dim">Next: <span>${esc(acctLabel(now.next))}</span></span>` : `<span class="${now.cls}">${esc(now.short)}</span>`;
  const only = r.prefix ? `<span class="sub">only accounts with ${esc(r.prefix)}/</span>` : '';
  const tags = `${r.target ? `<span class="sub">short for <span class="mono">${esc(r.target)}</span></span>` : ''}${only}${r.added ? '<span class="tag">Added by you</span>' : ''}${fixDrafts[r.id] ? UNSAVED : ''}`;
  return `<li><button class="m-row" type="button" data-act="open-side" data-kind="model" data-id="${esc(r.id)}"><span class="m-id"><span class="mono">${esc(r.id)}</span>${tags}</span>
    <span class="m-next">${r.fails >= 3 ? `<span class="err">Failed ${r.fails} times this hour</span>` : state}</span><span class="chev" aria-hidden="true">${ICON.chev}</span></button></li>`;
}

function makerHTML(v, q) {
  const open = !!q || !makersShut.has(v.key);
  const all = makersAll.has(v.key);
  const rows = open ? [...v.first, ...(all ? v.more : [])] : [];
  const failing = [...v.first, ...v.more].filter((r) => r.fails >= 3).length;
  const more = open && v.more.length ? `<li><button class="m-more" type="button" data-act="maker-more" data-id="${esc(v.key)}" aria-expanded="${all}">${all ? 'Show fewer' : `Show ${v.more.length} more`}</button></li>` : '';
  return `<h3><button class="m-head" type="button" data-act="maker-fold" data-id="${esc(v.key)}" aria-expanded="${open}"${q ? ' disabled' : ''}>${logo(v.logoKey[0], v.logoKey[1], null, 18)}<span>${esc(v.name)}</span><span class="n">${v.total}</span>${failing ? `<span class="err">${failing} failing</span>` : ''}<span class="grow"></span><span class="chev" aria-hidden="true">${ICON.chev}</span></button></h3>
    ${open ? `<ul>${rows.map(modelRowHTML).join('')}${more}</ul>` : ''}`;
}

function modelsBodyHTML() {
  // Route order arrives on its own the first time the page opens (loadRoutes).
  if (!S.routes) return skeletonHTML();
  const q = S.modelFilter.trim().toLowerCase();
  const fails = failuresByModel();
  modelFails = failureMarks(fails);
  const views = modelFamilies().map((f) => makerView(f, fails, q)).filter((v) => v.total);
  if (!views.length) {
    if (!q) return `<div class="card pad"><p>No models yet.</p><p class="meta">Connect an account to see what it can use.</p><div class="actions"><button class="btn" type="button" data-act="open-panel" data-panel="connect">Connect an account</button></div></div>`;
    return Object.keys(fallbacks()).some((name) => name.toLowerCase().includes(q)) ? '' : `<p class="empty-line"><span>No model with that name.</span> <button class="linkbtn" type="button" data-act="add-model">Add it yourself</button></p>`;
  }
  return views.map((v) => `<section class="card m-maker" data-fam="${esc(v.key)}" aria-label="${esc(v.name)}">${makerHTML(v, q)}</section>`).join('');
}

// Repaints the makers whose rows changed, and only those.
function patchModelList(only = null) {
  const root = $('#models-root');
  if (!root) return;
  const q = S.modelFilter.trim().toLowerCase();
  const fails = failuresByModel();
  const views = S.routes ? modelFamilies().map((f) => makerView(f, fails, q)).filter((v) => v.total) : [];
  const cards = [...root.children];
  if (!views.length || views.length !== cards.length || views.some((v, i) => cards[i].dataset.fam !== v.key)) {
    writeHTML(root, modelsBodyHTML());
  } else {
    views.forEach((v, i) => {
      if (only && ![...v.first, ...v.more].some((r) => only.has(r.id))) return;
      const html = makerHTML(v, q);
      if (painted.get(cards[i]) !== html) writeHTML(cards[i], html);
    });
    modelFails = failureMarks(fails);
  }
  if (!only) patchChanged('models-hidden', hiddenModelsHTML);
}

// A live request reaches the model list only through its failures: when they change, only
// the makers of the models concerned are redrawn. An open model shows its own at once.
function patchModelFailures() {
  if (S.side?.kind === 'model') patchChanged('md-fails', modelFailuresHTML, S.side.id);
  if (!$('#models-root') || !S.routes) return;
  const marks = failureMarks(failuresByModel());
  const changed = new Set([...marks.keys(), ...modelFails.keys()].filter((m) => marks.get(m) !== modelFails.get(m)));
  if (changed.size) patchModelList(changed);
}

function filterModels(text) {
  S.modelFilter = text;
  const q = text.trim().toLowerCase();
  $('[data-act="clear-model-filter"]')?.toggleAttribute('hidden', !text);
  patchChanged('models-groups', groupsCardHTML);
  // Hidden rather than redrawn: something may be typed in it.
  const background = !q || 'claude code’s background work haiku'.includes(q);
  $('#models-background')?.toggleAttribute('hidden', !background);
  $('#models-fallbacks')?.toggleAttribute('hidden', !background && !$('#models-groups')?.children.length);
  patchModelList();
}

// ---------------------------------------------------------------- rules in the configuration

// The settings this page shows. They are read once for the whole dashboard (loadConfig), so
// whichever page or panel is open when they arrive gets them.
let rulesAwaited = false;
async function loadModelRules() {
  const c = S.config;
  if (c.values || c.msg || rulesAwaited) return;
  rulesAwaited = true;
  await loadConfig();
  // Another page's read may be under way already.
  while (c.loading) await new Promise((done) => { setTimeout(done, 60); });
  rulesAwaited = false;
  modelRulesChanged();
}

function modelRulesChanged() {
  if (S.route === 'models') {
    paintBackground();
    patch('models-rules', modelRulesHTML);
    patchChanged('models-hidden', hiddenModelsHTML);
    configUpdateFoot();
  }
  if (S.side?.kind === 'model') renderSide();
}

// Whether two values are the same, whatever the order of their fields.
const inOrder = (v) => (Array.isArray(v) ? v.map(inOrder) : v && typeof v === 'object' ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, inOrder(v[k])])) : v ?? null);
const sameValue = (a, b) => JSON.stringify(inOrder(a)) === JSON.stringify(inOrder(b));

// The newest settings read here. They are the saved ones, unless someone else changed a
// setting that also has unsaved changes in this window (see takeConfig).
let newerRules = null;
const savedRules = () => (newerRules && newerRules.over === S.config.saved ? newerRules.values : S.config.saved);

// Takes new settings while keeping what is typed but not saved yet, on this page or another.
// `edit` is the change just saved: a setting that also has unsaved changes gets it too.
// When someone else changed a setting that has unsaved changes here, those keep the version
// they were made to, so that saving them is refused instead of writing over the newer one.
function takeConfig(result, edit = null) {
  const c = S.config;
  const drafts = configChanges();
  const fresh = result.values;
  const keys = Object.keys(drafts);
  const expected = configClone(c.saved || {});
  const own = configClone({ ...fresh, ...drafts });
  if (edit && keys.length) { edit(expected); edit(own); }
  if (keys.some((key) => !sameValue(expected[key], fresh[key]))) {
    for (const key of Object.keys(fresh)) {
      if (!keys.includes(key)) c.saved[key] = configClone(fresh[key]);
      c.values[key] = own[key];
    }
    newerRules = { over: c.saved, values: configClone(fresh) };
    return;
  }
  const { secrets, errors } = c;
  const raw = rawDirty() ? c.raw : null;
  acceptConfig(result);
  for (const key of keys) c.values[key] = own[key];
  if (keys.length) Object.assign(c, { secrets, errors });
  if (raw) c.raw = raw;
}

// Someone else changed the very thing being saved; `now` is what it is.
class RuleConflict extends Error {
  constructor(now) { super('It was changed somewhere else in the meantime.'); this.now = now; }
}

// Saves one change at once, for a control in the side panel. `edit` makes it to the values it
// is given. `about` picks out the thing it changes and `was` is that thing as the person saw
// it: when the file moved on, the change is made to the newer file only while that is still
// what it was. Otherwise nothing is saved and RuleConflict says what it is now.
const FILE_FIRST = 'You changed the settings file and didn’t save it yet. Save or undo that first, under Settings.';
let ruleSaving = false;
async function saveRule(edit, text, { about = null, was = null } = {}) {
  const c = S.config;
  if (ruleSaving || c.busy) throw new Error('Another change is being saved. Try again in a moment.');
  if (rawDirty()) throw new Error(FILE_FIRST);
  ruleSaving = true;
  const newest = (values) => { if (S.routes) S.routes.groups = configClone(values['model-groups'] || {}); };
  const read = async () => {
    const result = await api('/config/settings');
    const file = { values: configClone(result.values), revision: result.revision, fresh: true };
    takeConfig(result);
    newest(file.values);
    return file;
  };
  try {
    let file = c.saved ? { values: savedRules(), revision: c.revision, fresh: false } : await read();
    for (let tries = 0; ; tries++) {
      const next = configClone(file.values);
      edit(next);
      const changes = Object.fromEntries(Object.entries(next).filter(([key, value]) => !sameValue(value, file.values[key])));
      const none = !Object.keys(changes).length;
      const moved = about && !sameValue(about(file.values), was);
      // What this window has may be old: look before calling it done or a conflict.
      if ((none || moved) && !file.fresh) { file = await read(); continue; }
      if (none) { toast(text); break; }
      if (moved) throw new RuleConflict(about(file.values));
      try {
        const result = await api('/config/settings', { method: 'PATCH', body: JSON.stringify({ revision: file.revision, changes }) });
        newest(result.values);
        takeConfig(result, edit);
        // What is worth reading stays in the bar; the rest is said in passing.
        if (result.restart_required || result.rewritten) configSaved(result); else toast(text);
        break;
      } catch (e) {
        if (e.status !== 409 || tries >= 3) throw e;
        file = await read();
      }
    }
    refreshModels();
  } finally {
    ruleSaving = false;
    modelRulesChanged();
    if (S.route === 'models') patchModels();
  }
}

function modelRulesHTML() {
  const c = S.config;
  const broken = Object.keys(c.errors).some((id) => /^setting-(oauth-|extra-models|model-capabilities)/.test(id));
  if (broken) lastOpen.add('models|rules');
  const body = c.values ? `<p class="meta">These rules are for the accounts you signed in to. An API key has its own, next to the key in <a class="linkbtn" href="#/settings/providers">Settings</a>.</p><div class="m-rules-body">${configModelsHTML()}</div>`
    : c.msg ? `<p class="note err" role="alert">${esc(privateError(c.msg.text))}</p><div class="actions"><button class="btn" type="button" data-act="retry-model-rules">Try again</button></div>` : skeletonHTML();
  return foldHTML('models|rules', 'Rules for all models of a provider', body);
}

// Lists of hidden models: one per provider for the accounts signed in to it, and one per key.
function hideLists(values) {
  const out = [];
  for (const [provider, list] of Object.entries(values?.['oauth-excluded-models'] || {})) out.push({ provider, list });
  for (const [provider, , field] of CONFIG_PROVIDERS) for (const entry of values?.[field] || []) if (entry['excluded-models']) out.push({ provider, list: entry['excluded-models'] });
  return out;
}
const sameModel = (a, b) => String(a).trim().toLowerCase() === String(b).trim().toLowerCase();
function rulePattern(pattern, id) {
  const literal = (x) => x.replace(/[.+?^${}()|[\]\\]/g, '\\$&');
  return new RegExp(`^${pattern.trim().split('*').map(literal).join('.*')}$`, 'i').test(id);
}

// Models hidden by name that no account offers any more.
function hiddenModels() {
  const names = new Map();
  for (const { list } of hideLists(savedRules())) for (const name of list) if (name.trim() && !name.includes('*') && !modelListed(name.trim())) names.set(name.trim().toLowerCase(), name.trim());
  return [...names.values()].sort((a, b) => a.localeCompare(b));
}
function hiddenModelsHTML() {
  const q = S.modelFilter.trim().toLowerCase();
  const list = hiddenModels().filter((id) => !q || id.toLowerCase().includes(q));
  if (!list.length) return '';
  const fold = foldHTML('models|hidden', `<span>Hidden models <span class="n">${list.length}</span></span>`, `<ul class="m-hidden">${list.map((id) => `<li><button class="name-btn mono" type="button" data-act="open-side" data-kind="model" data-id="${esc(id)}">${esc(id)}</button><button class="linkbtn" type="button" data-act="offer-model" data-id="${esc(id)}" data-value="1" aria-label="Offer ${esc(id)} again">Offer it again</button></li>`).join('')}</ul>`);
  return `<div class="card m-rules">${fold}</div>`;
}

// What the names of a model are on the provider's side, which is what a rule hides.
const hiddenNow = new Map(); // id -> its names, for models hidden from an open panel
let offering = null; // { id, on, models }: a change the model list doesn't show yet
const providerNames = (id) => [...new Map((routeSteps(id).length ? routeSteps(id).map((s) => s.upstream) : hiddenNow.get(id) || [id]).map((n) => [n.toLowerCase(), n])).values()];

// Whether tools can ask for a model: true, false (hidden by its name), or null when no
// account has it at all.
function modelOffered(id) {
  if (offering?.id === id && offering.models === S.models) return offering.on;
  if (modelListed(id)) return true;
  const names = providerNames(id);
  return hideLists(savedRules()).some(({ list }) => list.some((p) => names.some((n) => sameModel(p, n)))) ? false : null;
}

// The rule that hides a model, for every account of the providers that have it.
function hideModel(values, id) {
  for (const { step, a } of routeSteps(id).map((step) => ({ step, a: accountById(step.account) }))) {
    if (!a) continue;
    const add = (list) => (list.some((p) => sameModel(p, step.upstream)) ? list : [...list, step.upstream]);
    if (a.kind !== 'api-key') {
      const rules = (values['oauth-excluded-models'] ||= {});
      rules[a.provider] = add(rules[a.provider] || []);
      continue;
    }
    const field = a.provider === 'openai-compat' ? 'openai-compatibility' : `${a.provider}-api-key`;
    for (const entry of values[field] || []) {
      if (a.provider !== 'openai-compat' || sameModel(entry.name, a.group)) entry['excluded-models'] = add(entry['excluded-models'] || []);
    }
  }
}
function showModel(values, names) {
  const keep = (list) => list.filter((p) => !names.some((n) => sameModel(p, n)));
  const rules = values['oauth-excluded-models'] || {};
  for (const provider of Object.keys(rules)) {
    rules[provider] = keep(rules[provider]);
    if (!rules[provider].length) delete rules[provider];
  }
  for (const [, , field] of CONFIG_PROVIDERS) for (const entry of values[field] || []) {
    if (!entry['excluded-models']) continue;
    entry['excluded-models'] = keep(entry['excluded-models']);
    if (!entry['excluded-models'].length) delete entry['excluded-models'];
  }
}

// Where a model is hidden by one of its names, which is what its switch changes.
const hiddenIn = (values, names) => hideLists(values).filter(({ list }) => list.some((p) => names.some((n) => sameModel(p, n)))).map((x) => x.provider).sort();
let offerMoved = null; // the model whose switch was changed somewhere else first

async function offerModel(id, on) {
  const names = providerNames(id);
  if (!on) hiddenNow.set(id, names);
  offerMoved = null;
  const steps = S.routes;
  const seen = savedRules();
  try {
    // The rule is worked out from who has the model now, also when it is made again.
    await saveRule((values) => (on ? showModel(values, names) : withRoutes(steps, () => hideModel(values, id))), on ? `${id} is offered again` : `${id} is hidden`,
      seen ? { about: (values) => hiddenIn(values, names), was: hiddenIn(seen, names) } : {});
    offering = { id, on, models: S.models };
  } catch (e) {
    if (e instanceof RuleConflict) {
      offering = null;
      offerMoved = id;
      refreshModels();
    }
    if (!(e instanceof RuleConflict) || S.side?.kind !== 'model') toast(e.message);
  }
  if (S.side?.kind === 'model') renderSide();
}
function withRoutes(routes, run) {
  const now = S.routes;
  S.routes = routes;
  try { return run(); } finally { S.routes = now; }
}

// ---------------------------------------------------------------- adding a model

const MODEL_EXAMPLE = {
  claude: 'claude-opus-6', codex: 'gpt-7', gemini: 'gemini-4-pro', vertex: 'gemini-4-pro', antigravity: 'gemini-4-pro',
  kimi: 'kimi-k4', xai: 'grok-5', meta: 'muse-spark-2', devin: 'swe-2',
};

// Providers a model can be added for: the connected ones (compatible providers list their own).
function addModelProviders() {
  const have = new Set((S.accounts || []).map((a) => a.provider));
  return Object.keys(MODEL_EXAMPLE).filter((p) => have.has(p));
}

function guessProvider(id) {
  const f = FAMILIES.find(([, , , re]) => re.test(id.trim().toLowerCase()));
  return f && addModelProviders().includes(f[2]) ? f[2] : null;
}

SIDES['add-model'] = {
  title: () => 'Add a model',
  sub: () => 'One that is too new for Fusebox to know',
  body: () => `<div id="models-panel">${addModelHTML()}</div>`,
  open: () => { S.addModel ||= { provider: null, picked: false, model: '' }; },
  close: () => { S.addModel = null; },
  keep: () => true, // it repaints itself, so what is typed stays
};

function addModelHTML() {
  const m = S.addModel;
  if (!m) return '';
  const provs = addModelProviders();
  const p = provs.includes(m.provider) ? m.provider : provs[0];
  const off = m.busy ? ' disabled' : '';
  const lists = (S.accounts || []).some((a) => ['claude', 'codex'].includes(a.provider) && a.kind !== 'api-key');
  return `<form class="side-parts" data-form="add-model" aria-label="Add a model">
    <div class="block"><div class="field"><label for="add-model-id">Name</label><input id="add-model-id" type="text" name="model" value="${esc(m.model || '')}" placeholder="${esc(MODEL_EXAMPLE[p] || '')}" autocomplete="off" spellcheck="false" required${off}><small>Exactly as the provider writes it. Your tools ask for this name.</small></div>
      ${provs.length ? `<div class="field"><span>Provider</span><div class="seg" role="group" aria-label="Provider">${provs.map((id) => `<button type="button" data-act="add-model-provider" data-id="${id}" aria-pressed="${p === id}"${off}>${logo(id, null, null, 14)}${esc(PROVIDER[id])}</button>`).join('')}</div></div>` : '<p class="note err">Connect an account first.</p>'}
      <div class="actions"><button class="btn primary" type="submit"${provs.length ? off : ' disabled'}>Add model</button><button class="btn ghost" type="button" data-act="close-side">Cancel</button></div>
      <p class="msg${m.err ? ' err' : ''}" id="add-model-msg" aria-live="polite">${esc(privateText(m.msg || ''))}</p>
      <p class="note">You can use it right away, on every account of that provider. Fusebox takes it off your list once it knows the model itself.</p></div>
    ${lists ? '<div class="block"><h3>Or look for new ones</h3><p class="note">Claude and ChatGPT accounts say which models they have. Fusebox asks them every few hours.</p><div class="actions"><button class="btn" type="button" data-act="check-models"${off}>Check Claude and Codex for new models</button></div></div>' : ''}
  </form>`;
}

function patchModelsPanel() { patch('models-panel', addModelHTML); }

function openAddModel(provider) {
  if (S.addModel?.busy) return;
  S.addModel = { provider: provider || null, picked: !!provider, model: S.addModel?.model || '' };
  if (S.side?.kind === 'add-model') patchModelsPanel(); else openSide('add-model');
  $('#models-panel input[name="model"]')?.focus();
}

async function submitAddModel(form) {
  const m = S.addModel;
  if (!m || m.busy) return;
  if (rawDirty()) { Object.assign(m, { model: form.elements.model.value, msg: FILE_FIRST, err: true }); return patchModelsPanel(); }
  const provider = addModelProviders().includes(m.provider) ? m.provider : addModelProviders()[0];
  const model = form.elements.model.value.trim();
  // Nothing in it can change until the answer is there, so nothing typed gets lost.
  Object.assign(m, { model, busy: true, msg: '', err: false });
  patchModelsPanel();
  try {
    await api('/models/added', { method: 'POST', body: JSON.stringify({ provider, model }) });
    if (S.addModel === m) {
      if (S.side?.kind === 'add-model') { if (S.sideBack.length) backSide(); else closeSide(); } else {
        // Another panel is open over it by now: it is done all the same.
        S.sideBack = S.sideBack.filter((s) => s.kind !== 'add-model');
        S.addModel = null;
        renderSide();
      }
    }
    if ($('#model-filter')) { $('#model-filter').value = ''; filterModels(''); }
    toast(`Added ${model}`);
    addedModelsChanged((values) => { const all = (values['extra-models'] ||= {}); if (!(all[provider] || []).some((x) => sameModel(x, model))) all[provider] = [...(all[provider] || []), model]; });
  } catch (e) {
    Object.assign(m, { busy: false, msg: e.message, err: true });
    if (S.addModel !== m || S.side?.kind !== 'add-model') return toast(e.message);
    patchModelsPanel();
    $('#add-model-id')?.focus();
  }
}

// The server added or removed the one model in the file as it is, so nobody's change is lost.
// The list is in the settings here too: the next save must know the newer one.
function addedModelsChanged(edit) {
  refreshAccounts();
  if (S.config.values && !S.config.busy) api('/config/settings').then((fresh) => { takeConfig(fresh, edit); modelRulesChanged(); }).catch(() => {});
}

async function checkModels(btn) {
  btn.disabled = true;
  btn.textContent = 'Checking…';
  const m = S.addModel;
  try {
    const r = await api('/models/check', { method: 'POST' });
    let msg = r.new.length ? `New: ${r.new.join(', ')}.`
      : r.asked ? `Asked ${plural(r.asked, 'account')}; nothing new.` : 'Every account was checked in the last 10 minutes.';
    if (r.in_progress) {
      const pending = 'Some accounts are still being checked; results will appear automatically.';
      msg = r.asked || r.new.length ? `${msg} ${pending}` : pending;
    }
    if (m) Object.assign(m, { msg, err: false, model: $('#models-panel input[name="model"]')?.value || m.model });
    refreshAccounts();
  } catch (e) {
    if (m) Object.assign(m, { msg: e.message, err: true });
  }
  patchModelsPanel();
}

async function removeModel(id, provider) {
  if (rawDirty()) return toast(FILE_FIRST);
  try {
    await api('/models/added', { method: 'DELETE', body: JSON.stringify({ provider, model: id }) });
    if (S.side?.kind === 'model' && S.side.id === id) { if (S.sideBack.length) backSide(); else closeSide(); }
    delete fixDrafts[id];
    toast(`Removed ${id}`);
    addedModelsChanged((values) => {
      const all = values['extra-models'] || {};
      for (const key of Object.keys(all)) { all[key] = all[key].filter((x) => key !== provider || !sameModel(x, id)); if (!all[key].length) delete all[key]; }
    });
  } catch (e) {
    toast(e.message);
  }
}

// ---------------------------------------------------------------- a fallback's form

// A fallback in one form, wherever it comes from; null for one that doesn't exist.
const plainFallback = (g) => (g ? { models: [...groupModels(g)], balance: groupBalanced(g) } : null);
const fallbackIn = (groups, name) => plainFallback(groups && Object.hasOwn(groups, name) ? groups[name] : null);
// What is being edited. `seen` holds each fallback by name as the person last saw it.
const fallbackDraft = (id, g = fallbackIn(fallbacks(), id)) => ({ id, name: id, models: [...(g?.models || [])], balance: !!g?.balance, add: '', err: '', busy: false, confirm: false, conflict: null, seen: id ? { [id]: g } : {} });
const fallbackTouched = (f) => f.name !== f.id || !!f.add || !sameValue({ models: f.models, balance: f.balance }, (f.id && f.seen[f.id]) || { models: [], balance: false });

// Changes to a fallback, by its name ('' for a new one), whose panel was closed before they
// were saved: they are there when it is opened again. Cancel and Save end them.
const fallbackDrafts = {};
function keepFallback() {
  const f = S.fallback;
  if (f && !f.done && (f.busy || f.conflict || fallbackTouched(f))) fallbackDrafts[f.id] = f;
}
SIDES.fallback = {
  title: (id) => (id ? `Edit <span class="mono">${esc(id)}</span>` : 'New fallback'),
  sub: () => 'One name for several models',
  open: (id) => {
    // Another one can still be open underneath (from the search): its changes are kept.
    if (S.fallback && S.fallback.id !== id) keepFallback();
    if (S.fallback?.id !== id) S.fallback = fallbackDrafts[id] || fallbackDraft(id);
    delete fallbackDrafts[id];
    S.fallback.confirm = false;
    fallbackMoved(); // it may have changed while its panel was closed
  },
  close: () => {
    keepFallback();
    S.fallback = null;
    if (S.route === 'models') patchModels();
  },
  // Removed somewhere else: what was changed here stays, to decide about.
  gone: (id) => {
    const f = S.fallback?.id === id ? S.fallback : fallbackDrafts[id];
    return !!id && !isFallback(id) && !(f && (f.busy || f.conflict || fallbackTouched(f)));
  },
  keep: () => { fallbackMoved(); return true; }, // it repaints itself, so what is typed stays
  body: () => `<div id="fallback-root">${fallbackFormHTML()}</div>`,
};

// The fallback changed somewhere else while it is open here: an untouched form follows it,
// one with changes says so.
function fallbackMoved() {
  const f = S.fallback;
  if (!f?.id || f.busy || f.conflict) return;
  const now = fallbackIn(fallbacks(), f.id);
  if (sameValue(now, f.seen[f.id])) return;
  if (now && !fallbackTouched(f)) { S.fallback = fallbackDraft(f.id, now); return patchFallback(); }
  f.conflict = { name: f.id, now, act: 'save' };
  patch('fallback-conflict', fallbackConflictHTML);
}

// What someone else made of it, and the choice between the two.
function fallbackConflictHTML() {
  const x = S.fallback?.conflict;
  if (!x) return '';
  const { name, now, act } = x;
  const other = name !== S.fallback.id;
  const button = (id, label) => `<button class="btn sm" type="button" data-act="${id}">${label}</button>`;
  const title = other ? 'Another fallback got this name in the meantime.' : now ? 'This fallback was changed somewhere else in the meantime.' : 'This fallback was removed somewhere else in the meantime.';
  const how = now ? `<span class="note">${now.balance ? 'Now it spreads conversations over:' : 'Now it tries in order:'}</span>${chainHTML(now)}` : '';
  const choice = act === 'remove' ? button('fallback-mine', 'Remove it anyway') + button('fallback-theirs', 'Keep it')
    : other ? button('fallback-mine', 'Replace it with mine')
      : now ? button('fallback-mine', 'Save mine over it') + button('fallback-theirs', 'Take the newer one') : button('fallback-mine', 'Save mine again') + button('fallback-theirs', 'Leave it removed');
  return `<section class="notice warn m-conflict" role="alert"><div class="cell2"><span>${title}</span><span class="note">Nothing was saved. Your changes are still below.</span>${how}${other ? '<span class="note">Give yours another name, or replace that one.</span>' : ''}</div><div class="actions">${choice}</div></section>`;
}

function fallbackFormHTML() {
  const f = S.fallback;
  if (!f) return '';
  const last = f.models.length - 1;
  const move = (i, by, label, icon) => `<button class="icon-btn" type="button" data-act="fallback-move" data-id="${i}" data-value="${by}" aria-label="Move ${esc(f.models[i])} ${label}"${i + by < 0 || i + by > last ? ' disabled' : ''}>${icon}</button>`;
  const rows = f.models.map((m, i) => `<li><span class="dim">${f.balance ? '' : i + 1}</span><span class="cell2"><span class="mono">${esc(m)}</span>${modelListed(m.replace(/\(.*\)$/, '')) ? '' : '<span class="sub warn">No account offers this now</span>'}</span>
      ${move(i, -1, 'up', '↑')}${move(i, 1, 'down', '↓')}<button class="icon-btn" type="button" data-act="fallback-drop" data-id="${i}" aria-label="Remove ${esc(m)}">${ICON.x}</button></li>`).join('');
  return `<form class="side-parts" data-form="fallback" aria-label="Fallback">
    <div id="fallback-conflict">${fallbackConflictHTML()}</div>
    <fieldset class="side-parts"${f.busy ? ' disabled' : ''}><div class="field"><label for="fallback-name">Name</label><input id="fallback-name" type="text" value="${esc(f.name)}" placeholder="best-coder" autocomplete="off" spellcheck="false" required><small>Your tools ask for this name. Use the name of a real model to give that model a backup.</small></div>
    <div class="block"><h3 id="fallback-how">How it picks a model</h3><div class="seg" role="group" aria-labelledby="fallback-how"><button type="button" data-act="fallback-how" data-value="" aria-pressed="${!f.balance}">In order</button><button type="button" data-act="fallback-how" data-value="1" aria-pressed="${f.balance}">Spread out</button></div>
      <p class="note">${f.balance ? 'New conversations start on different models. Each one then stays on its model.' : 'The first model answers. When it can’t, the next one takes over.'}</p></div>
    <div class="block"><h3>Models</h3>${rows ? `<ol class="card m-order">${rows}</ol>` : '<p class="note">Add the first model below.</p>'}
      <div class="m-add"><div class="field"><label class="sr-only" for="fallback-add">Model to add</label><input id="fallback-add" type="text" list="fallback-models" value="${esc(f.add)}" placeholder="Name of a model" autocomplete="off" spellcheck="false"><datalist id="fallback-models">${S.models.filter((m) => !isFallback(m.id) && !f.models.includes(m.id)).map((m) => `<option value="${esc(m.id)}">`).join('')}</datalist></div><button class="btn" type="button" data-act="fallback-add">Add</button></div></div></fieldset>
    <div class="block"><p class="msg err" role="alert">${esc(privateText(f.err))}</p><div class="actions"><button class="btn primary" type="submit"${f.busy ? ' disabled' : ''}>${f.busy ? 'Saving…' : 'Save'}</button><button class="btn ghost" type="button" data-act="fallback-cancel">Cancel</button><span class="grow"></span>${!f.id ? '' : f.confirm
      ? '<button class="btn ghost" type="button" data-act="fallback-keep">Keep</button><button class="btn danger" type="button" data-act="fallback-remove">Remove</button>' : '<button class="btn danger" type="button" data-act="fallback-ask">Remove fallback</button>'}</div></div>
  </form>`;
}

function openFallback(id) {
  openSide('fallback', id);
  if (!id) $('#fallback-name')?.focus();
}
const patchFallback = () => patch('fallback-root', fallbackFormHTML);
const leaveFallback = () => { S.fallback.done = true; return S.sideBack.length ? backSide() : closeSide(); };

function addToFallback() {
  const f = S.fallback;
  const name = f.add.trim();
  if (!name) return true;
  f.err = f.models.some((m) => sameModel(m, name)) ? `${name} is in the list already.`
    : isFallback(name) && name !== f.name.trim() ? 'A fallback can’t hold another fallback, only models.' : '';
  if (f.err) return false;
  Object.assign(f, { models: [...f.models, name], add: '' });
  return true;
}

// What stops a fallback from being saved, or nothing.
function fallbackProblem(f, taken) {
  const name = f.name.trim();
  if (!name || /\s/.test(name)) return 'Give it a name without spaces.';
  if (name !== f.id && taken.includes(name)) return 'Another fallback has that name.';
  return f.models.length ? '' : 'Add at least one model.';
}

async function saveFallback(over = false) {
  const f = S.fallback;
  if (f.busy) return;
  // `over`: they chose to replace the one that has the name.
  if (addToFallback()) f.err = fallbackProblem(f, over ? [] : Object.keys(fallbacks()));
  if (f.err) return patchFallback();
  const name = f.name.trim();
  const value = f.balance ? { models: f.models, balance: true } : f.models;
  await storeFallback('save', (groups) => {
    const out = Object.entries(groups).map(([k, g]) => (k === f.id ? [name, value] : [k, g]));
    return Object.fromEntries(out.some(([k]) => k === name) ? out.map(([k, g]) => [k, k === name ? value : g]) : [...out, [name, value]]);
  }, `Saved ${name}`, name);
}

function removeFallback() {
  const { id, busy } = S.fallback;
  if (!busy) return storeFallback('remove', (groups) => Object.fromEntries(Object.entries(groups).filter(([k]) => k !== id)), `Removed ${id}`, '');
}

// Saves while the fallback opened, and one by the name it gets, are still what was seen here.
async function storeFallback(act, change, text, name) {
  const f = S.fallback;
  const names = [...new Set([f.id, name].filter(Boolean))];
  Object.assign(f, { busy: true, err: '', conflict: null });
  patchFallback();
  try {
    await saveRule((values) => { values['model-groups'] = change(values['model-groups'] || {}); }, text,
      { about: (values) => names.map((n) => fallbackIn(values['model-groups'], n)), was: names.map((n) => (Object.hasOwn(f.seen, n) ? f.seen[n] : null)) });
    // The panel under this one is about the fallback by its old name.
    S.sideBack = S.sideBack.filter((s) => (name || !(s.kind === 'model' && s.id === f.id)) && !(s.kind === 'fallback' && s.id === f.id && name !== f.id)).map((s) => (s.kind === 'model' && s.id === f.id ? { ...s, id: name } : s));
    if (S.fallback === f && S.side?.kind === 'fallback') return leaveFallback();
    // Its panel was closed, or another one is over it, by now: it is done all the same.
    if (fallbackDrafts[f.id] === f) delete fallbackDrafts[f.id];
    if (S.fallback === f) { S.fallback = null; S.sideBack = S.sideBack.filter((s) => s.kind !== 'fallback'); renderSide(); }
    if (S.route === 'models') patchModels();
    return;
  } catch (e) {
    if (e instanceof RuleConflict) {
      const i = names.findIndex((n, at) => !sameValue(e.now[at], Object.hasOwn(f.seen, n) ? f.seen[n] : null));
      f.conflict = { name: names[i], now: e.now[i], act };
      f.confirm = false;
    } else f.err = e.message;
  }
  f.busy = false;
  if (S.fallback !== f || S.side?.kind !== 'fallback') return toast(`${f.name.trim()} was not saved. Open it to see why.`);
  patchFallback();
  $('#fallback-conflict')?.scrollIntoView({ block: 'nearest' });
}

// The person's choice about a conflict: this version over the one they have now seen, or that one.
function settleFallback(mine) {
  const f = S.fallback;
  const { name, now, act } = f.conflict;
  if (mine) {
    Object.defineProperty(f.seen, name, { value: now, enumerable: true, configurable: true, writable: true });
    return act === 'remove' ? removeFallback() : saveFallback(true);
  }
  if (!now) return leaveFallback();
  S.fallback = fallbackDraft(f.id, now);
  patchFallback();
  $('#fallback-name')?.focus();
}

// ---------------------------------------------------------------- one model's panel

SIDES.model = {
  page: 'models',
  hash: (id) => `#/models/${encodeURIComponent(id)}`,
  logo: (id) => { const m = modelInfo(id); if (m.provider === 'fusebox' || !m.id) return ''; const maker = modelMaker(m); return logo(maker.logoKey[0], maker.logoKey[1], null, 24); },
  title: (id) => `<span class="mono">${esc(id)}</span>`,
  sub: (id) => {
    const m = modelInfo(id);
    if (!m.id) return modelOffered(id) === false ? 'Hidden' : 'Not offered now';
    if (m.provider === 'fusebox') return 'Fallback';
    return [esc(modelMaker(m).name), m.prefix ? `only accounts with ${esc(m.prefix)}/` : '', m.added ? 'Added by you' : ''].filter(Boolean).join(' · ');
  },
  open: (id) => {
    if (S.play?.id !== id) { closePlay(); newPlay(id); }
    loadRequests();
    if (!S.routes || S.routesStale) loadRoutes();
    loadModelRules();
    loadModelUse();
  },
  close: (id) => { keepFix(id); closePlay(); fixConflict = null; offerMoved = null; if (S.route === 'models') patchModels(); },
  cover: (id) => keepFix(id),
  drawn: (id) => restoreFix(id),
  // Its parts repaint one by one, so an answer coming in and what is typed stay as they are.
  keep: (id) => { patchModelSide(id); return true; },
  body: (id) => `<div class="side-parts">${modelSideParts().map(([part, fn]) => `<div id="${part}">${fn(id)}</div>`).join('')}</div>`,
};

const modelSideParts = () => [['md-now', modelNowHTML], ['md-fails', modelFailuresHTML], ['md-play', (id) => (canTry(id) ? `<div id="models-play">${playHTML()}</div>` : '')], ['md-next', modelNextHTML],
  ['md-offer', modelOfferHTML], ['md-facts', modelFactsHTML], ['md-fix', modelFixHTML], ['md-foot', modelFootHTML]];

function patchModelSide(id) {
  if ($('#drawer')?.dataset.side !== sideKey(S.side)) return;
  patchChanged('side-head', sideHeadHTML);
  for (const [part, fn] of modelSideParts()) {
    // What is being tried is only added or taken away as a whole.
    if (part === 'md-play') { if (canTry(id) !== !!$('#models-play')) patch(part, fn, id); }
    // Nor is the form for a correction drawn again under someone who is in it.
    else if (part !== 'md-fix' || !(formTouched($('#md-fix form')) || $('#md-fix form')?.contains(document.activeElement))) patchChanged(part, fn, id);
  }
  // An answer coming in writes itself.
  if (S.play?.busy !== 'send') patchChanged('play-result', playResultHTML);
  // The settings came in, or privacy changed: only this field, not what is typed beside it.
  if (S.play) patchChanged('play-client-box', playClientHTML);
  if (S.config.saved) $('#md-fix [type="submit"]')?.removeAttribute('disabled');
}
const formTouched = (form) => !!form?.elements && [...form.elements].some((el) => (el.options ? [...el.options].some((o) => o.selected !== o.defaultSelected && (o.defaultSelected || el.selectedIndex > 0)) : el.name && el.value !== el.defaultValue));
const canTry = (id) => modelListed(id) || isFallback(id);

// Why it can't answer now, or why it is gone.
function modelNowHTML(id) {
  if (isFallback(id)) return '';
  if (!modelListed(id)) {
    if (modelOffered(id) === false) return '';
    const rule = hideLists(savedRules()).flatMap(({ list }) => list).find((p) => p.includes('*') && rulePattern(p, id));
    if (rule) return `<section class="notice"><div class="cell2"><span>A rule hides it: <span class="mono">${esc(rule)}</span></span></div><button class="btn sm" type="button" data-act="open-model-rules">See the rule</button></section>`;
    return `<section class="notice"><div class="cell2"><span>None of your accounts offers this model now.</span></div><button class="btn sm" type="button" data-act="add-model">Add a model</button></section>`;
  }
  if (!S.routes) return '';
  const now = modelNow(id);
  if (now.next) return '';
  return `<section class="notice ${now.cls === 'dim' ? '' : 'warn'}"><div class="cell2"><span>No account can take it now</span><span class="note">${esc(now.text)}</span></div>${now.signin ? `<button class="btn sm" type="button" data-act="signin-again" data-id="${esc(now.signin.id)}">Sign in again</button>` : ''}</section>`;
}

function modelFailuresHTML(id) {
  const list = failuresByModel()[id] || [];
  if (!list.length) return '';
  const why = privateText(list[0].error || '').replace(/^\d{3}[^:]*:\s*/, '').slice(0, 160);
  return `<section class="notice${list.length >= 3 ? ' bad' : ''}"><div class="cell2"><span>${list.length === 1 ? 'Failed once in the last hour' : `Failed ${list.length} times in the last hour`}</span><span class="note"><span>Last: ${list[0].status}</span>${why ? ` · <span>${esc(why)}</span>` : ''}</span></div><button class="btn sm" type="button" data-act="view-model" data-id="${esc(id)}">See requests</button></section>`;
}

function fallbackPartHTML(id) {
  const g = fallbacks()[id];
  const own = modelListed(id) && modelInfo(id).provider !== 'fusebox';
  const rows = groupModels(g).map((m, i) => {
    const known = m.replace(/\(.*\)$/, '');
    const now = known === id && !own ? null : modelNow(known);
    const state = !now ? '' : now.next ? `<span class="dim">${esc(acctLabel(now.next))}</span>` : `<span class="${now.cls}">${esc(now.short)}</span>`;
    return `<li><button class="m-step" type="button" data-act="open-side" data-kind="model" data-id="${esc(known)}"${known === id ? ' disabled' : ''}><span class="dim">${groupBalanced(g) ? '' : i + 1}</span><span class="mono ellipsis">${esc(m)}</span><span class="m-left">${state}</span></button></li>`;
  }).join('');
  return `<section class="block"><h3>${groupBalanced(g) ? 'Spreads conversations over' : 'Tries in order'}</h3>${own ? '<p class="note">This model has a backup: others take over when it can’t answer.</p>' : ''}
    <ol class="card m-steps">${rows}</ol><div class="actions"><button class="btn" type="button" data-act="edit-fallback" data-id="${esc(id)}">Edit this fallback</button></div></section>`;
}

// The accounts in the order they would be asked, each with what it has left.
function modelNextHTML(id) {
  const fallback = isFallback(id) ? fallbackPartHTML(id) : '';
  if (!modelListed(id) || modelInfo(id).provider === 'fusebox') return fallback;
  if (!S.routes) return `<section class="block"><h3>Who answers next</h3>${skeletonHTML()}</section>`;
  const route = modelRoute(id);
  if (!route.length) return fallback;
  let n = 0;
  const sorted = [...route.filter((x) => !x.t.skip), ...route.filter((x) => x.t.skip)];
  const rows = sorted.map(({ a, t }) => `<li><button class="m-step" type="button" data-act="open-acc" data-id="${esc(a.id)}"><span class="dim">${t.skip ? '' : ++n}</span><span class="cell2"><span${t.skip ? ' class="dim"' : ''}>${esc(acctLabel(a))}</span><span class="sub">${esc(serviceName(a))}</span></span>
      <span class="m-left"><span class="${t.cls}">${esc(t.text)}</span>${t.sub ? `<span class="sub">${esc(t.sub)}</span>` : ''}</span></button></li>`).join('');
  const r = S.routes;
  return `${fallback}<section class="block"><h3>Who answers next</h3><p class="note"><span>Rule:</span> <b>${esc(ROUTING_LABEL[r.routing] || r.routing)}</b>. <a class="linkbtn" href="#/settings/routing">Change</a></p><ol class="card m-steps">${rows}</ol></section>`;
}

const accountsText = (n, name) => `${n} ${name} ${n === 1 ? 'account' : 'accounts'}`;
// Which accounts hiding a model is for: all of the providers that have it.
function hideReach(id) {
  const providers = new Map();
  for (const { a } of modelRoute(id)) providers.set(a.provider === 'openai-compat' ? `compat:${a.group}` : a.provider, a);
  return [...providers.values()].map((a) => accountsText((S.accounts || []).filter((x) => x.provider === a.provider && x.group === a.group && !x.watch).length, provName(a)));
}

function modelOfferHTML(id) {
  if (modelInfo(id).provider === 'fusebox') return '';
  const on = modelOffered(id);
  if (on == null) return '';
  const reach = on ? hideReach(id) : [];
  const names = on ? otherNames(id) : [];
  const more = reach.length ? ` <span>This covers ${esc(reach.join(' and '))}.</span>${names.length ? ' <span>Its other names go too.</span>' : ''}` : '';
  return `<div class="line"><div class="cell2"><span>Offer this model</span><span class="note"><span>${on ? 'Switch off to hide it from your tools.' : 'Your tools can’t see it or ask for it.'}</span>${more}</span>${offerMoved === id ? '<span class="note warn" role="alert">This was changed somewhere else in the meantime, so nothing was saved. The switch shows how it is now.</span>' : ''}</div>
    <button class="switch" type="button" role="switch" aria-checked="${on}" data-act="offer-model" data-id="${esc(id)}" data-value="${on ? '' : '1'}" aria-label="Offer this model"${on && !S.routes ? ' disabled' : ''}></button></div>`;
}

// The other names the same model answers to: aliases, and copies for accounts with a prefix.
function otherNames(id) {
  const target = routeSteps(id)[0]?.upstream?.toLowerCase();
  if (!target) return [];
  const { provider } = modelInfo(id);
  return S.models.filter((m) => m.id !== id && m.provider === provider && routeSteps(m.id)[0]?.upstream?.toLowerCase() === target).map((m) => m.id);
}

function modelFactsHTML(id) {
  if (!canTry(id)) return '';
  const c = modelInfo(id).capabilities || {};
  const rows = [];
  const row = (label, html) => rows.push(`<div class="kv"><span>${label}</span><span>${html}</span></div>`);
  const nameHTML = (name) => `<span class="m-name"><span class="mono">${esc(name)}</span>${copyBtn(name, `Copy ${esc(name)}`, 'Name copied')}</span>`;
  row('Name to ask for', nameHTML(id));
  const upstream = routeSteps(id)[0]?.upstream;
  if (upstream && upstream.toLowerCase() !== unprefixed(id).toLowerCase()) row('The provider’s name', `<span class="mono">${esc(upstream)}</span>`);
  const names = otherNames(id);
  if (names.length) row('Other names', names.map(nameHTML).join(''));
  const yes = (v) => (v ? 'Yes' : 'No');
  if (c.context_window) row('Room for a conversation', `${c.context_window.toLocaleString('en-US')} tokens`);
  if (c.max_output_tokens) row('Longest answer', `${c.max_output_tokens.toLocaleString('en-US')} tokens`);
  if (c.input_modalities) row('Reads images', yes(c.input_modalities.includes('image')));
  if (c.output_modalities?.includes('image')) row('Makes images', 'Yes');
  if (c.tool_calling != null) row('Uses tools', yes(c.tool_calling));
  if (c.reasoning_efforts?.length) row('Thinking levels', esc(c.reasoning_efforts.join(', ')));
  const use = S.modelUse?.get(id);
  if (use?.calls) row('Used in 30 days', plural(use.calls, 'request'));
  if (use?.stream_ms) row('Speed', `${fmt(tokRate(use.output, use.stream_ms))} tokens a second`);
  if (use?.timed && use.ttft_ms) row('Starts to answer in', ms(Math.round(use.ttft_ms / use.timed)));
  const unknown = modelInfo(id).provider !== 'fusebox' && !c.context_window && !c.max_output_tokens ? '<p class="note">The provider doesn’t say how much it can read or write.</p>' : '';
  return `<section class="block"><h3>${modelInfo(id).provider === 'fusebox' ? 'About this name' : 'About this model'}</h3><div>${rows.join('')}</div>${unknown}</section>`;
}

const correctionIn = (values, id) => { const all = values?.['model-capabilities'] || {}; return Object.hasOwn(all, id) ? all[id] : null; };
let fixConflict = null; // { id, now, clear }: a correction someone else changed first; `clear`: it was to be taken away

function fixConflictHTML(id) {
  if (fixConflict?.id !== id) return '';
  const { now, clear } = fixConflict;
  const said = now && [now.context_window && `<span>${now.context_window.toLocaleString('en-US')} tokens of room</span>`, now.max_output_tokens && `<span>answers up to ${now.max_output_tokens.toLocaleString('en-US')} tokens</span>`,
    now.input_modalities && `<span>${now.input_modalities.includes('image') ? 'reads images' : 'doesn’t read images'}</span>`, now.tool_calling != null && `<span>${now.tool_calling ? 'uses tools' : 'doesn’t use tools'}</span>`].filter(Boolean).join(', ');
  return `<section class="notice warn m-conflict" role="alert"><div class="cell2"><span>This was changed somewhere else in the meantime.</span><span class="note">${clear ? 'Nothing was saved.' : 'Nothing was saved. Your changes are still below.'}</span><span class="note">${now ? `<span>Now it says:</span> ${said || '<span>something this form doesn’t show</span>'}` : 'Now it is what the provider says.'}</span></div>
    <div class="actions"><button class="btn sm" type="button" data-act="fix-mine">${clear ? 'Use what the provider says' : 'Save mine over it'}</button><button class="btn sm" type="button" data-act="fix-theirs">Take the newer one</button></div></section>`;
}

// What the form says for a correction; 'file' for images it has no words for.
function fixValues(own) {
  const input = own?.input_modalities;
  const plain = !input || configEqual(input, ['text', 'image']) || configEqual(input, ['text']);
  return {
    context_window: String(own?.context_window ?? ''), max_output_tokens: String(own?.max_output_tokens ?? ''),
    images: !input ? '' : !plain ? 'file' : input.includes('image') ? 'yes' : 'no', tools: own?.tool_calling == null ? '' : own.tool_calling ? 'yes' : 'no',
  };
}

// Correcting what tools are told about a model. Only its own form: it saves at once.
function modelFixHTML(id) {
  if (!canTry(id)) return '';
  const own = correctionIn(savedRules(), id);
  const c = modelInfo(id).capabilities || {};
  const says = fixValues(own);
  const number = (key, label) => `<div class="field"><label for="fix-${key}">${label}</label><input id="fix-${key}" name="${key}" type="number" min="1" step="1" inputmode="numeric" value="${esc(says[key])}" placeholder="${esc(c[key] ?? '')}"></div>`;
  const pick = (key, label, more = '') => `<div class="field"><label for="fix-${key}">${label}</label><select id="fix-${key}" name="${key}">${[['', 'From the provider'], ['yes', 'Yes'], ['no', 'No']].map(([v, text]) => `<option value="${v}"${v === says[key] ? ' selected' : ''}>${text}</option>`).join('')}${more}</select></div>`;
  const images = pick('images', 'Reads images', says.images === 'file' ? `<option value="file" selected>${esc(own.input_modalities.join(', '))}</option>` : '');
  const tools = pick('tools', 'Uses tools');
  return foldHTML('model|fix', 'Correct what it can do', `<p class="note">For when the provider says nothing, or gets it wrong. Tools read this; it doesn’t change the model.</p>
    <div id="md-fix-conflict">${fixConflictHTML(id)}</div>
    <form class="m-fix" data-form="model-fix" data-id="${esc(id)}" data-was="${esc(JSON.stringify(own))}">${number('context_window', 'Room for a conversation (tokens)')}${number('max_output_tokens', 'Longest answer (tokens)')}${images}${tools}
      <div class="actions"><button class="btn" type="submit"${S.config.saved ? '' : ' disabled'}>Save</button><button class="btn ghost" type="reset" hidden>Undo</button><button class="btn ghost" type="button" data-act="model-unfix" data-id="${esc(id)}"${own ? '' : ' hidden'}>Use what the provider says</button></div></form>`);
}

// The override a filled-in form stands for, over the one there was (which may hold more).
function modelFixValue(fields, old) {
  const out = { ...(old || {}) };
  const set = (key, value) => { if (value == null) delete out[key]; else out[key] = value; };
  set('context_window', fields.context_window ? Number(fields.context_window) : null);
  set('max_output_tokens', fields.max_output_tokens ? Number(fields.max_output_tokens) : null);
  if (fields.images !== 'file') set('input_modalities', { yes: ['text', 'image'], no: ['text'] }[fields.images]);
  set('tool_calling', { yes: true, no: false }[fields.tools]);
  return Object.keys(out).length ? out : null;
}

const fixFields = (form) => Object.fromEntries(new FormData(form));
const fixForm = (id) => { const form = $('#md-fix form'); return form?.dataset.id === id ? form : null; };

// Saves over the correction they were just shown: what the form says now, not what it said
// when the conflict came up. One that changed yet again is a conflict again.
function settleFix() {
  const { id, now, clear } = fixConflict;
  const form = fixForm(id);
  if (clear) return saveModelFix(id, null, now);
  if (form?.reportValidity()) return saveModelFix(id, fixFields(form), now);
}

// What a field said when it was drawn or last saved.
const fixShown = (el) => (el.options ? ([...el.options].find((o) => o.defaultSelected) || el.options[0])?.value : el.defaultValue);
const fixTyped = (el) => el.value !== fixShown(el);
// What is filled in for a correction and not saved, by model, while its panel isn't open.
const fixDrafts = {};
function keepFix(id) {
  const form = fixForm(id);
  if (!form?.elements) return;
  if (!formTouched(form)) return void delete fixDrafts[id];
  fixDrafts[id] = { values: Object.fromEntries([...form.elements].filter((el) => el.name && fixTyped(el)).map((el) => [el.name, el.value])), was: form.dataset.was };
}
// A model that isn't in the list, perhaps only for a moment, has no panel to go on in: what was
// typed for it is said here, and stays until it is back or let go.
function lostFixesHTML() {
  return Object.keys(fixDrafts).filter((id) => !canTry(id)).map((id) => `<div class="notice"><div class="cell2"><span class="mono">${esc(id)}</span><span class="note">It isn’t offered now, so your correction isn’t saved yet.</span></div><button class="btn sm" type="button" data-act="drop-fix" data-id="${esc(id)}">Discard it</button></div>`).join('');
}
function restoreFix(id) {
  const draft = fixDrafts[id], form = draft && fixForm(id);
  if (!form?.elements) return;
  delete fixDrafts[id];
  for (const [key, value] of Object.entries(draft.values)) if (form.elements[key]) form.elements[key].value = value;
  form.dataset.was = draft.was;
  markFix(form);
}
// Undo shows while something in it isn't saved.
function markFix(form) {
  const undo = form.querySelector?.('[type="reset"]');
  if (undo) undo.hidden = !formTouched(form);
}
// Whether loading the page again would lose something typed on Models.
const modelEditsWaiting = () => Object.keys(fallbackDrafts).length > 0 || Object.keys(fixDrafts).length > 0
  || (!!S.fallback && !S.fallback.done && fallbackTouched(S.fallback)) || formTouched($('#md-fix form'));

// A correction was saved: the form stays the one it is, and only what it says changes, so
// nothing is lost of what is being typed or selected in it. `mine` tells what was typed since
// and stays. The field someone is in waits until they leave it, or save (`all`).
function fixSaved(id, mine = fixTyped, all = false) {
  const form = fixForm(id);
  if (!form) return;
  const own = correctionIn(savedRules(), id), now = fixValues(own);
  // What only the file can say has an option of its own, which has to be drawn.
  if (now.images === 'file' || form.elements.images?.value === 'file') return patch('md-fix', modelFixHTML, id);
  form.fixWaits = false;
  for (const [key, value] of Object.entries(now)) {
    const el = form.elements[key];
    const says = mine(el, key) ? el.value : value;
    if (!all && el === document.activeElement && el.value !== says) { form.fixWaits = true; continue; }
    if (el.options) for (const o of el.options) o.defaultSelected = o.value === value; else el.defaultValue = value;
    if (el.value !== says) el.value = says;
  }
  form.dataset.was = JSON.stringify(own);
  patch('md-fix-conflict', fixConflictHTML, id);
  const undo = $('#md-fix [data-act="model-unfix"]');
  if (undo) undo.hidden = !own;
  markFix(form);
}

// `was` is the correction the form was filled in over.
async function saveModelFix(id, fields, was) {
  const saved = (values) => correctionIn(values, id);
  const here = () => S.side?.kind === 'model' && S.side.id === id;
  const asked = fixForm(id), before = asked && fixFields(asked);
  try {
    await saveRule((values) => {
      const all = { ...(values['model-capabilities'] || {}) };
      const value = fields && modelFixValue(fields, all[id]);
      if (value) Object.defineProperty(all, id, { value, enumerable: true, configurable: true, writable: true }); else delete all[id];
      values['model-capabilities'] = all;
    }, `Saved ${id}`, { about: saved, was });
    if (fixConflict?.id === id) fixConflict = null;
    if (!here()) { // another panel is open by now
      const draft = fixDrafts[id];
      if (draft && Object.entries(draft.values).every(([key, value]) => before?.[key] === value)) delete fixDrafts[id];
      else if (draft) draft.was = JSON.stringify(saved(savedRules()));
      if (S.route === 'models') patchModels();
      return;
    }
    const form = fixForm(id);
    // What was typed since this was sent stays, as a new edit of what is saved now. So does all
    // that is typed in the form of a panel that was opened again meanwhile.
    fixSaved(id, form === asked ? (el, key) => el.value !== before[key] : fixTyped);
  } catch (e) {
    if (!(e instanceof RuleConflict)) return toast(e.message);
    if (!here()) return toast(`${id} was changed somewhere else, so your correction was not saved.`);
    fixConflict = { id, now: e.now, clear: !fields };
    patch('md-fix-conflict', fixConflictHTML, id);
    $('#md-fix-conflict')?.scrollIntoView({ block: 'nearest' });
  }
}

function modelFootHTML(id) {
  const m = modelInfo(id);
  if (!m.added) return '';
  return `<div class="line"><div class="cell2"><span>You added this model</span><span class="note">It leaves your list by itself once Fusebox knows it.</span></div><button class="btn danger" type="button" data-act="remove-model" data-id="${esc(id)}" data-provider="${esc(m.provider)}">Remove</button></div>`;
}

// ---------------------------------------------------------------- what is clicked and typed

const MODEL_ACTS = {
  'add-model': (id, el) => openAddModel(el.dataset.provider),
  'add-model-provider': (id) => {
    Object.assign(S.addModel, { provider: id, picked: true, model: $('#models-panel input[name="model"]')?.value || '' });
    patchModelsPanel();
    $(`#models-panel [data-act="add-model-provider"][data-id="${id}"]`)?.focus();
  },
  'check-models': (id, el) => checkModels(el),
  'remove-model': (id, el) => removeModel(id, el.dataset.provider),
  'dismiss-removed': () => {
    store.set('removedSeen', (S.routes?.removed_models || []).map((r) => r.at).sort().pop() || new Date().toISOString());
    patchChanged('models-note', modelsNoteHTML);
  },
  'drop-fix': (id) => { delete fixDrafts[id]; patchChanged('models-note', modelsNoteHTML); },
  'clear-model-filter': () => { $('#model-filter').value = ''; filterModels(''); $('#model-filter').focus(); },
  'view-model': (id) => openRequests({ show: 'errors', model: id }),
  'maker-fold': (id) => { if (!makersShut.delete(id)) makersShut.add(id); patchModelList(); },
  'maker-more': (id) => { if (!makersAll.delete(id)) makersAll.add(id); patchModelList(); },
  'offer-model': (id, el) => offerModel(id, el.dataset.value === '1'),
  'retry-model-rules': () => { S.config.msg = null; loadModelRules(); patch('models-rules', modelRulesHTML); },
  'open-model-rules': () => {
    lastOpen.add('models|rules');
    if (S.route === 'models') { closeSide(); patch('models-rules', modelRulesHTML); } else location.hash = '#/models';
    setTimeout(() => $('#models-rules summary')?.focus(), 60);
  },
  'model-unfix': (id, el) => saveModelFix(id, null, JSON.parse(el.closest('form').dataset.was)),
  'edit-fallback': (id) => openFallback(id),
  'fallback-how': (id, el) => { S.fallback.balance = el.dataset.value === '1'; patchFallback(); $(`[data-act="fallback-how"][data-value="${el.dataset.value}"]`)?.focus(); },
  'fallback-add': () => { addToFallback(); patchFallback(); $('#fallback-add')?.focus(); },
  'fallback-move': (id, el) => {
    const { models } = S.fallback;
    const from = Number(id), to = from + Number(el.dataset.value);
    models.splice(to, 0, ...models.splice(from, 1));
    patchFallback();
    // The same arrow on the same model, or the other one at the end of the list.
    const at = (by) => $(`[data-act="fallback-move"][data-id="${to}"][data-value="${by}"]:not(:disabled)`);
    (at(el.dataset.value) || at(-Number(el.dataset.value)))?.focus();
  },
  'fallback-drop': (id) => { S.fallback.models.splice(Number(id), 1); patchFallback(); $('#fallback-add')?.focus(); },
  'fallback-cancel': () => leaveFallback(),
  'fallback-ask': () => { S.fallback.confirm = true; patchFallback(); $('[data-act="fallback-keep"]')?.focus(); },
  'fallback-keep': () => { S.fallback.confirm = false; patchFallback(); $('[data-act="fallback-ask"]')?.focus(); },
  'fallback-remove': () => removeFallback(),
  'fallback-mine': () => settleFallback(true),
  'fallback-theirs': () => settleFallback(false),
  'fix-mine': () => settleFix(),
  'fix-theirs': () => { const { id } = fixConflict; fixConflict = null; patch('md-fix', modelFixHTML, id); $('#fix-context_window')?.focus(); },
};

document.addEventListener('click', (e) => {
  const el = e.target.closest('[data-act]');
  if (el && Object.hasOwn(MODEL_ACTS, el.dataset.act)) MODEL_ACTS[el.dataset.act](el.dataset.id, el);
});

document.addEventListener('reset', (e) => {
  if (e.target.dataset?.form !== 'model-fix') return;
  e.preventDefault();
  fixConflict = null;
  fixSaved(e.target.dataset.id, () => false, true);
});

document.addEventListener('input', (e) => {
  if (e.target.form?.dataset?.form === 'model-fix') return markFix(e.target.form);
  if (e.target.id === 'model-filter') return filterModels(e.target.value);
  if (e.target.id === 'fallback-name') { S.fallback.name = e.target.value; return; }
  if (e.target.id === 'fallback-add') { S.fallback.add = e.target.value; return; }
  if (e.target.id !== 'add-model-id' || !S.addModel) return;
  // Pick the provider from the name until one is chosen by hand.
  S.addModel.model = e.target.value;
  const guess = !S.addModel.picked && guessProvider(e.target.value);
  if (guess && guess !== S.addModel.provider) {
    S.addModel.provider = guess;
    for (const b of $$('[data-act="add-model-provider"]')) b.setAttribute('aria-pressed', String(b.dataset.id === guess));
    e.target.placeholder = MODEL_EXAMPLE[guess] || '';
  }
});

document.addEventListener('focusout', (e) => {
  const form = e.target.form;
  if (form?.fixWaits) setTimeout(() => { if (form.isConnected && form.fixWaits) fixSaved(form.dataset.id); }, 0);
  if (S.route === 'models' && e.target.id === configId(['background-model'])) setTimeout(paintBackground, 0);
});

document.addEventListener('keydown', (e) => {
  if (e.key !== 'Enter' || e.isComposing) return;
  // Enter in these fields isn't meant for the form around them.
  if (e.target.id === 'model-filter') e.preventDefault();
  else if (e.target.id === 'fallback-add' && S.fallback?.add.trim()) { e.preventDefault(); MODEL_ACTS['fallback-add'](); }
});

document.addEventListener('submit', (e) => {
  const form = e.target.closest('form[data-form]');
  const kind = form?.dataset.form;
  if (kind === 'add-model') { e.preventDefault(); submitAddModel(form); }
  else if (kind === 'fallback') { e.preventDefault(); saveFallback(); }
  else if (kind === 'model-fix') { e.preventDefault(); if (form.fixWaits) fixSaved(form.dataset.id, fixTyped, true); saveModelFix(form.dataset.id, fixFields(form), JSON.parse(form.dataset.was)); }
});
