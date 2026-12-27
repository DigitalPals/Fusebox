'use strict';

// Trying a model, in its side panel (SIDES.model in models.js). Send: one question to the
// model, through routing like any request, streamed back. Check without sending: what
// Fusebox would send upstream (the model it becomes, the account, passed on or translated,
// the request with credentials redacted, dropped controls or the refusal), for the question
// typed or for any request pasted here, with its format, headers and client.
//
// Loaded before app.js; everything here runs only after app.js has defined S,
// esc, patch and the other helpers it uses.

const PLAY_FORMATS = [['', 'Work it out'], ['responses', 'Responses'], ['chat', 'Chat Completions'], ['messages', 'Claude Messages'], ['gemini', 'Gemini']];

// A request as a tool of the model's own maker would write it.
function sampleRequest(id) {
  const text = 'Say hello in one sentence.';
  const messages = [{ role: 'user', content: text }];
  const provider = modelInfo(id).provider;
  const body = provider === 'claude' ? { model: id, max_tokens: 256, messages }
    : provider === 'codex' ? { model: id, input: text }
      : provider === 'gemini' ? { contents: [{ role: 'user', parts: [{ text }] }] } : { model: id, messages };
  return JSON.stringify(body, null, 2);
}

function newPlay(id) {
  S.play = { id, model: id, prompt: 'Explain a fuse box in one sentence.', busy: '', abort: null, out: '', error: '', answer: null, stopped: false,
    request: sampleRequest(id), format: '', headers: '', client: '', inspected: null, inspectError: '', inspectDetail: '', veiled: {} };
}

// What was typed or pasted here before names were hidden and may hold one: a request, its
// headers, a question or a name with an address, key or client in it. A note stands in for it.
function veilPlay() {
  const P = S.play;
  if (!P) return;
  if (!S.private) { P.veiled = {}; return; }
  const holds = (text) => playText(text) !== text;
  P.veiled = { prompt: P.veiled.prompt || holds(P.prompt), model: P.veiled.model || holds(P.model), headers: P.veiled.headers || !!P.headers.trim(), request: P.veiled.request || P.request !== sampleRequest(P.id) };
}

function closePlay() {
  S.play?.abort?.abort();
  S.play = null;
}

function stopPlay() {
  S.play?.abort?.abort();
}

// "Try a model" from the search: the model that answered last and still can, else a first one.
function openPlay() {
  // Who can answer is only known once the routes are read, on the Models page or in a panel.
  const can = (id) => modelListed(id) && (!S.routes || !!modelNow(id).next);
  const listed = S.models.filter((m) => m.provider !== 'fusebox');
  const id = S.requests.find((r) => !isErr(r) && can(r.model))?.model
    || (listed.find((m) => m.id.startsWith('claude-') && can(m.id)) || listed.find((m) => can(m.id)) || listed[0])?.id;
  if (!id) return openPanel('connect');
  openSide('model', id);
  $('#play-prompt')?.focus();
}

// Which client a pasted request is from. The settings with the clients may come in later, and
// privacy may change, so this field is drawn apart from the ones that are typed in.
function playClientHTML() {
  const P = S.play;
  const names = S.config.values?.['named-clients'];
  const name = (c, i) => (S.private ? `Client ${i + 1}` : namedName(c));
  return `<label for="play-client">Client</label><select id="play-client" data-play="client"${names ? '' : ' disabled'}><option value="">No client</option>${(names || []).map((c, i) => `<option value="${esc(c.id)}"${c.id === P.client ? ' selected' : ''}>${esc(name(c, i))}</option>`).join('')}</select>`;
}

// A field, or the note in its place.
const playField = (key, label, field, hidden = false) => (S.play.veiled[key] ? `<div class="field"><span${hidden ? ' class="sr-only"' : ''}>${label}</span><p class="note m-veiled">${VEILED}</p></div>`
  : `<div class="field"><label${hidden ? ' class="sr-only"' : ''} for="play-${key}">${label}</label>${field}</div>`);

function playHTML() {
  const P = S.play;
  if (!P) return '';
  return `<section class="block play" aria-label="Try it"><h3>Try it</h3>
    <form id="play-form" class="block">${playField('prompt', 'Your question', `<textarea id="play-prompt" data-play="prompt" rows="3" required>${esc(P.prompt)}</textarea>`, true)}
      <div class="actions" id="play-acts">${playActsHTML()}</div></form>
    <div id="play-result">${playResultHTML()}</div>
    ${foldHTML('play|name', 'Use another name for it', playField('model', 'Name to ask for', `<input id="play-model" data-play="model" list="play-models" value="${esc(P.model)}" autocomplete="off" spellcheck="false"><datalist id="play-models">${modelOptions()}</datalist><small>Add how hard it should think in brackets, such as <span class="mono">${esc(P.id)}(high)</span>.</small>`))}
    ${foldHTML('play|own', 'Check a request of your own', `<form id="inspect-form" class="block"><p class="note">Paste what a tool sends, to see what Fusebox makes of it. Nothing is sent, so it uses no limit.</p>
      ${playField('request', 'Request', `<textarea id="play-request" data-play="request" class="mono${P.request === sampleRequest(P.id) ? '' : ' veil'}" rows="8" spellcheck="false" required>${esc(P.request)}</textarea>`)}
      <div class="m-two"><div class="field"><label for="play-format">Format</label><select id="play-format" data-play="format">${PLAY_FORMATS.map(([v, label]) => `<option value="${v}"${P.format === v ? ' selected' : ''}>${label}</option>`).join('')}</select></div>
        <div class="field" id="play-client-box">${playClientHTML()}</div></div>
      ${playField('headers', 'Headers, one per line', `<textarea id="play-headers" data-play="headers" class="mono veil" rows="2" spellcheck="false" placeholder="user-agent: claude-cli/2.1.318 (external, cli)">${esc(P.headers)}</textarea>`)}
      <div class="actions"><button class="btn" type="submit">Check this request</button></div></form>`)}</section>`;
}

function playActsHTML() {
  const { busy } = S.play;
  return `<button class="btn primary" type="submit"${busy ? ' disabled' : ''}>${busy === 'send' ? 'Answering…' : 'Send'}</button>
    ${busy === 'send' ? '<button class="btn" type="button" data-act="stop-play">Stop</button>' : `<button class="btn" type="button" data-act="check-play"${busy ? ' disabled' : ''}>${busy ? 'Checking…' : 'Check without sending'}</button>`}`;
}

// Any text without the addresses, keys and names of clients and accounts in it while those
// are hidden.
const KEYS = /\b(?:fbx_|sk-|xai-|AIza|eyJ)[\w.-]{8,}/g;
function playText(text) {
  let shown = String(text ?? '');
  if (!S.private) return shown;
  shown = String(who(shown.replace(KEYS, HIDDEN)));
  const names = [...(S.config.values?.['named-clients'] || []).map((c) => c.label), ...(S.accounts || []).map((a) => a.label)].filter((n) => n?.length > 2);
  for (const name of names) shown = shown.replaceAll(name, HIDDEN);
  const id = S.play?.client;
  return id ? shown.replace(new RegExp(`(?<![\\w-])${id.replace(/[^\w-]/g, '\\$&')}(?![\\w-])`, 'g'), HIDDEN) : shown;
}

// The answer with who gave it and how fast, or what a check found.
function playResultHTML() {
  const P = S.play;
  if (!P) return '';
  if (P.inspectError) return `<p class="play-out err" role="alert">${esc(playText(P.inspectError))}${P.inspectDetail && !S.private ? `: ${esc(P.inspectDetail)}` : ''}</p>`;
  if (P.inspected) return inspectedHTML(P.inspected);
  if (!P.out && !P.error && !P.answer && !P.stopped && P.busy !== 'send') return '';
  const text = `<div class="play-out" id="play-out" tabindex="0" aria-label="Answer"${P.out ? '' : ' hidden'}>${esc(playText(P.out))}</div>`;
  const error = P.error ? `<p class="play-out err" role="alert">${esc(playText(P.error))}</p>` : '';
  const wait = P.busy === 'send' && !P.out ? '<p class="meta" id="play-wait">Waiting for the first word…</p>' : '';
  return `${text}${error}${wait}<div role="status">${P.answer ? answerHTML(P.answer) : P.stopped ? '<p class="meta">Stopped.</p>' : ''}</div>`;
}

function answerHTML(r) {
  const a = r.account && ((S.accounts || []).find((x) => x.label === r.account || x.id === r.account) || null);
  const name = r.account ? esc(a ? acctLabel(a) : who(r.account)) : '';
  const speed = r.output && r.first != null && r.total - r.first >= 50 ? tokRate(r.output, r.total - r.first) : null;
  const parts = [r.first != null && `First word after ${ms(Math.round(r.first))}`, `${ms(Math.round(r.total))} in all`, speed && `${fmt(speed)} tokens a second`, r.input != null && `${fmt(r.input)} tokens in, ${fmt(r.output)} out`].filter(Boolean);
  return `<p class="meta play-meta">${name ? `<span>Answered by <b>${name}</b></span>` : ''}${parts.map((p) => `<span>${p}</span>`).join('')}</p><p class="note">It counts as a request from the client “dashboard”.</p>`;
}

const SENT_AS = { passthrough: 'Passed on as it is', translated: 'Translated' };
const ROUTE_STATE = { ready: 'ready', cooling: 'paused', signin: 'signed out', account_on_hold: 'on hold', held: 'held by Google', disabled: 'switched off' };
function inspectedHTML(r) {
  const row = (label, value) => (value ? `<div class="inspect-row"><span class="dim">${label}</span><span>${value}</span></div>` : '');
  const chip = (text) => `<span class="idchip static">${esc(text)}</span>`;
  const model = [r.requested_model && r.requested_model !== r.model ? `${chip(playText(r.requested_model))} → ` : '', r.model ? chip(playText(r.model)) : '', r.reasoning_suffix ? ` <span class="meta">${esc(r.reasoning_suffix)}</span>` : ''].join('');
  const how = [r.mapped && `<span>Renamed by client <b>${esc(S.private ? HIDDEN : r.mapped.client)}</b></span>`, r.group && `<span>Fallback ${chip(r.group.name)}</span> ${r.group.order.map(chip).join(' → ')}`, r.background_model && '<span>Claude Code’s background work</span>'].filter(Boolean).join('<br>');
  const label = (id) => { const a = accountById(id); return a ? acctLabel(a) : who(id); };
  const acct = r.account ? `<button class="linkbtn" type="button" data-act="open-acc" data-id="${esc(r.account.id)}">${esc(accountById(r.account.id) ? label(r.account.id) : who(r.account.label || r.account.id))}</button> <span class="meta"><span>${esc(PROVIDER[r.account.provider] || r.account.provider)}${r.account.subscription ? ' subscription' : ''}</span> · <span class="mono">${esc(r.account.upstream_model)}</span></span>` : '';
  const shape = r.shape ? `<span>${SENT_AS[r.shape.path] || esc(r.shape.path)}</span> <span class="meta">${esc(r.shape.wire)}${r.shape.upstream_stream ? ' · streamed' : ''}</span>` : '';
  const others = (r.route || []).filter((s) => s.account !== r.account?.id);
  const route = others.map((s) => `<span class="inspect-step"><span>${esc(label(s.account))}</span> <span class="meta">${ROUTE_STATE[s.state] || esc(s.state)}${s.fallback ? ' · only if the others can’t' : ''}</span></span>`).join('');
  const req = r.request;
  const headers = req ? req.headers.map(([k, v]) => `${k}: ${v}`).join('\n') : '';
  const notes = (r.notes || []).map((n) => `<p class="note">${esc(playText(n))}</p>`).join('');
  return `<div class="inspect-out" role="status" aria-label="What would be sent">
      ${r.refusal ? `<p class="play-out err"><span>Refused with ${r.refusal.status}</span>: ${esc(playText(r.refusal.message))}</p>` : '<p><b>Nothing was sent.</b> This is what would happen.</p>'}
      ${row('Goes to', acct)}${row('Model', model)}${row('Why', how)}${row('Sent as', shape)}
      ${row('Left out', (r.dropped_controls || []).map((d) => `<span>${esc(DROPPED_CONTROL[d] || d)}</span>`).join(' · '))}${row('After that', route)}
      ${req ? foldHTML('play|sent', 'The exact request', `<p class="mono inspect-url">POST ${esc(req.url)} · ${fmt(req.bytes)} bytes</p>${S.private ? `<p class="note m-veiled">${VEILED}</p>` : `<pre class="play-out mono" tabindex="0" aria-label="The exact request">${esc(headers)}\n\n${esc(JSON.stringify(req.body, null, 2))}</pre>`}${notes}`)
        : notes}</div>`;
}

function parseHeaderLines(text) {
  const out = {};
  for (const line of String(text || '').split('\n')) {
    const at = line.indexOf(':');
    if (at <= 0) continue;
    out[line.slice(0, at).trim()] = line.slice(at + 1).trim();
  }
  return out;
}

function patchPlay() {
  if (!S.play) return;
  patchChanged('play-acts', playActsHTML);
  patchChanged('play-result', playResultHTML);
}
const clearPlay = (P) => Object.assign(P, { out: '', error: '', answer: null, stopped: false, inspected: null, inspectError: '', inspectDetail: '' });

// What would be sent for the question typed, or (`own`) for the request pasted.
async function runInspect(own = false) {
  const P = S.play;
  if (!P || P.busy) return;
  clearPlay(P);
  const model = P.model.trim() || P.id;
  let ask = { format: 'chat', body: { model, stream: true, stream_options: { include_usage: true }, messages: [{ role: 'user', content: P.prompt }] } };
  if (own) {
    let body;
    try { body = JSON.parse(P.request); } catch (e) {
      // The reason quotes the request, so it is shown apart.
      Object.assign(P, { inspectError: 'The request isn’t JSON', inspectDetail: e.message });
      return patchPlay();
    }
    ask = { body, format: P.format || undefined, headers: parseHeaderLines(P.headers), client: P.client.trim() || undefined };
    // Gemini names the model in the address instead of the request.
    if ((P.format === 'gemini' || (!P.format && body.contents)) && !body.model) ask.model = model;
  }
  P.busy = 'check';
  patchPlay();
  try {
    const headers = { 'content-type': 'application/json' };
    if (S.key) headers.authorization = `Bearer ${S.key}`;
    const res = await fetch('/api/inspect', { method: 'POST', headers, body: JSON.stringify(ask) });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(data.error?.message || data.error || res.statusText);
    P.inspected = data;
  } catch (e) {
    P.inspectError = e.message;
  }
  P.busy = '';
  if (S.play === P) { patchPlay(); $('#play-result')?.scrollIntoView({ block: 'nearest' }); }
}

async function runPlay() {
  const P = S.play;
  if (!P || P.busy || !P.prompt.trim()) return;
  Object.assign(clearPlay(P), { busy: 'send', abort: new AbortController() });
  patchPlay();
  $('[data-act="stop-play"]')?.focus();
  const started = performance.now();
  let first = null;
  let usage = null;
  let account = null;
  try {
    const headers = { 'content-type': 'application/json' };
    if (S.key) headers.authorization = `Bearer ${S.key}`;
    const res = await fetch('/api/playground', { method: 'POST', headers, body: JSON.stringify({ model: P.model.trim() || P.id, prompt: P.prompt }), signal: P.abort.signal });
    account = res.headers.get('x-fusebox-account');
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data.error?.message || data.error || res.statusText);
    }
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = '';
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      let cut;
      while ((cut = buf.indexOf('\n\n')) >= 0) {
        const block = buf.slice(0, cut);
        buf = buf.slice(cut + 2);
        for (const line of block.split('\n')) {
          if (!line.startsWith('data:')) continue;
          const data = line.slice(5).trim();
          if (!data || data === '[DONE]') continue;
          let v;
          try { v = JSON.parse(data); } catch { continue; }
          if (v.error) throw new Error(v.error.message || 'The request failed');
          const delta = v.choices?.[0]?.delta || {};
          if ((delta.content || delta.reasoning_content) && first == null) first = performance.now() - started;
          if (delta.content) {
            P.out += delta.content;
            if (S.play === P) playWord(P);
          }
          if (v.usage) usage = v.usage;
        }
      }
    }
    P.answer = { account, first, total: performance.now() - started, input: usage ? usage.prompt_tokens || 0 : null, output: usage?.completion_tokens || 0 };
  } catch (e) {
    if (e.name === 'AbortError') P.stopped = true;
    else P.error = e.message;
  }
  Object.assign(P, { busy: '', abort: null });
  if (S.play !== P) return;
  const focused = document.activeElement?.dataset?.act === 'stop-play';
  patchPlay();
  if (focused) $('#play-acts [type="submit"]')?.focus();
}

// The answer grows in place, following its end unless someone scrolled up to read.
function playWord(P) {
  const out = $('#play-out');
  if (!out) return;
  const atEnd = out.scrollHeight - out.scrollTop - out.clientHeight < 24;
  out.hidden = false;
  $('#play-wait')?.remove();
  out.textContent = playText(P.out);
  if (atEnd) out.scrollTop = out.scrollHeight;
}

document.addEventListener('input', (e) => {
  const field = e.target.dataset?.play;
  if (field && S.play) S.play[field] = e.target.value;
  // What is pasted while names are hidden shows as dots; the example request may be read.
  if (field === 'request' && S.play) e.target.classList.toggle('veil', e.target.value !== sampleRequest(S.play.id));
});
document.addEventListener('click', (e) => {
  const act = e.target.closest('[data-act]')?.dataset.act;
  if (act === 'stop-play') stopPlay();
  else if (act === 'check-play') runInspect();
});
document.addEventListener('submit', (e) => {
  if (e.target.id === 'play-form') { e.preventDefault(); runPlay(); }
  else if (e.target.id === 'inspect-form') { e.preventDefault(); runInspect(true); }
});
document.addEventListener('keydown', (e) => {
  if (!(e.key === 'Enter' && (e.metaKey || e.ctrlKey))) return;
  if (e.target.id === 'play-prompt') { e.preventDefault(); runPlay(); }
  else if (['play-request', 'play-headers'].includes(e.target.id)) { e.preventDefault(); runInspect(true); }
});
