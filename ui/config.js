'use strict';

// Settings: one page with everything that isn't about one account, client or model. Each
// setting is described once, in SETTING_GROUPS, and the page, its search field, Find
// anything and the save bar all read it there. The controls, the save bar and the review
// sheet also work on the other pages that hold settings (CONFIG_PAGES).
//
// Edits collect in S.config.values until they are saved; S.config.saved is what the file
// says. One kind of edit at a time: the form, or the settings file as text.

const CONFIG_OAUTH = [['claude', 'Claude'], ['codex', 'Codex'], ['antigravity', 'Antigravity'], ['kimi', 'Kimi'], ['xai', 'Grok'], ['meta', 'Meta'], ['devin', 'Devin'], ['vertex', 'Vertex AI']];
const CONFIG_PROVIDERS = [
  ['claude', 'Claude', 'claude-api-key'], ['codex', 'OpenAI / Codex', 'codex-api-key'],
  ['gemini', 'Gemini', 'gemini-api-key'], ['vertex', 'Vertex AI', 'vertex-api-key'],
  ['kimi', 'Kimi', 'kimi-api-key'], ['xai', 'Grok / xAI', 'xai-api-key'], ['meta', 'Meta', 'meta-api-key'],
  ['compat', 'OpenAI-compatible', 'openai-compatibility'],
];
const configClone = (value) => JSON.parse(JSON.stringify(value));
const configEqual = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const configPath = (path) => esc(JSON.stringify(path));
const configId = (path) => `setting-${path.map((part) => encodeURIComponent(part)).join('-')}`;
const configGet = (path, root = S.config.values) => path.reduce((v, part) => v?.[part], root);

function configSet(path, value) {
  let parent = S.config.values;
  for (let i = 0; i < path.length - 1; i++) {
    const key = path[i];
    if (!Object.hasOwn(parent, key) || parent[key] == null) {
      Object.defineProperty(parent, key, { value: typeof path[i + 1] === 'number' ? [] : {}, writable: true, enumerable: true, configurable: true });
    }
    parent = parent[key];
  }
  Object.defineProperty(parent, path[path.length - 1], { value, writable: true, enumerable: true, configurable: true });
}

const isMap = (v) => !!v && typeof v === 'object' && !Array.isArray(v);
// A setting that isn't in the file is what it is by default: what the server says, else off,
// empty or nothing. So a switch turned on and off again is no change.
const unsetValue = (def, other) => (def !== undefined ? def : typeof other === 'boolean' ? false : Array.isArray(other) ? [] : null);
function sameSetting(a, b, def) {
  if (isMap(a) && isMap(b)) return [...new Set([...Object.keys(a), ...Object.keys(b)])].every((key) => sameSetting(a[key], b[key], isMap(def) ? def[key] : undefined));
  // null is an answer of its own (management-allow-remote has three).
  return configEqual(a === undefined ? unsetValue(def, b) : a, b === undefined ? unsetValue(def, a) : b);
}
// A value to save without the parts that only say the default and aren't in the file: older
// releases refuse a file that names a setting they don't know, whatever it says.
function onlyChanged(value, saved, def) {
  if (!isMap(value) || !isMap(saved)) return value;
  return Object.fromEntries(Object.entries(value).filter(([key, v]) => Object.hasOwn(saved, key) || !sameSetting(v, undefined, isMap(def) ? def[key] : undefined))
    .map(([key, v]) => [key, onlyChanged(v, saved[key], isMap(def) ? def[key] : undefined)]));
}
const sameAsSaved = (path) => sameSetting(configGet(path), configGet(path, S.config.saved), configGet(path, S.config.defaults));

function configChanges() {
  const c = S.config;
  if (!c.values || !c.saved) return {};
  return Object.fromEntries(Object.entries(c.values).filter(([key]) => !sameAsSaved([key])));
}

function configDirty() { return Object.keys(configChanges()).length > 0; }


function configHelp(path, text) {
  return text ? `<small id="${configId(path)}-help">${esc(text)}</small>` : '';
}

// What the server says can name a client, an address, a folder or a link. While those are
// hidden, so are they in there.
const IN_TEXT = /https?:\/\/[^\s"'”)]+|\b\d{1,3}(?:\.\d{1,3}){3}(?:\/\d+)?\b|(?:~|\b[A-Za-z]:)?[\\/][\w.@-]+[\\/][^\s"'”):]*/g;
function privateError(text) {
  if (!S.private) return String(text ?? '');
  let out = String(hideEmails(text) ?? '').replace(IN_TEXT, HIDDEN);
  for (const c of configGet(['named-clients']) || []) for (const name of [c.label, c.id]) {
    if (name) out = out.replace(new RegExp(`(?<![\\w-])${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![\\w-])`, 'g'), '••••••');
  }
  return out;
}

// The input of a text, number or secret setting. `scale` shows a value in a larger unit than
// the file keeps (megabytes for bytes); `private` hides it while emails and keys are hidden.
function configInput(path, label, opts = {}) {
  const value = configGet(path);
  const id = configId(path);
  const error = S.config.errors[id];
  const secret = opts.type === 'password';
  const editing = S.config.secrets[JSON.stringify(path)];
  const scaled = opts.scale && typeof value === 'number' ? Number((value / opts.scale).toPrecision(12)) : value;
  const shown = secret && value && !editing ? '' : scaled ?? '';
  const placeholder = secret && value && !editing ? 'Saved key · leave unchanged' : opts.placeholder || '';
  const hide = opts.private && S.private;
  return `<input id="${id}" data-cfg="${configPath(path)}" ${opts.nullable ? 'data-nullable="true"' : ''} ${opts.scale ? `data-scale="${opts.scale}"` : ''}
    type="${hide ? 'password' : opts.type || 'text'}" value="${esc(shown)}" placeholder="${esc(placeholder)}" ${secret ? 'data-secret="true"' : ''}
    ${opts.mono === false ? 'style="font-family:var(--sans)"' : 'spellcheck="false"'} ${opts.disabled ? 'disabled' : ''}
    ${opts.required && !(secret && value) ? 'required' : ''} ${opts.min != null ? `min="${opts.min}"` : ''}
    ${opts.max != null ? `max="${opts.max}"` : ''} ${opts.type === 'number' ? `step="${opts.scale ? 'any' : '1'}"` : ''}
    ${secret || hide ? 'autocomplete="new-password"' : 'autocomplete="off"'}
    aria-describedby="${opts.help ? `${id}-help ` : ''}${id}-error" ${error ? 'aria-invalid="true"' : ''}>`;
}
const configErrorHTML = (path) => `<small id="${configId(path)}-error" class="cfg-error" data-error-for="${configId(path)}">${esc(S.config.errors[configId(path)] || '')}</small>`;

// A secret's input with its Show and Clear buttons.
function configSecretHTML(path, label, opts = {}) {
  return `<div class="cfg-secret">${configInput(path, label, opts)}${S.private ? '' : `<button type="button" class="btn ghost" data-config-act="reveal" data-path="${configPath(path)}" aria-label="Show ${esc(label)}">Show</button>`}
    ${configGet(path) && !opts.bare ? `<button type="button" class="btn ghost" data-config-act="clear-secret" data-path="${configPath(path)}" aria-label="Clear ${esc(label)}">Clear</button>` : ''}</div>`;
}

// A labelled field. `bare` keeps the label for screen readers only (list rows).
function configField(path, label, opts = {}) {
  const badge = opts.restart ? '<span class="cfg-badge">Needs a restart</span>' : '';
  return `<div class="field ${opts.wide ? 'wide' : ''} ${opts.cls || ''}"><label for="${configId(path)}"${opts.bare ? ' class="sr-only"' : ''}>${esc(label)}${badge}</label>
    ${opts.type === 'password' ? configSecretHTML(path, label, opts) : configInput(path, label, opts)}
    ${configHelp(path, opts.help)}${configErrorHTML(path)}</div>`;
}

// The buttons of a choice between a few short options.
function configSeg(path, options) {
  const value = JSON.stringify(configGet(path) ?? null);
  return `<div class="seg" role="group" aria-labelledby="${configId(path)}-label">${options.map(([v, text]) => `<button type="button" data-config-act="choice" data-path="${configPath(path)}" data-value="${esc(JSON.stringify(v))}" aria-pressed="${value === JSON.stringify(v)}">${esc(text)}</button>`).join('')}</div>`;
}
function configChoice(path, label, options, help = '') {
  return `<div class="cfg-choice wide"><span id="${configId(path)}-label">${esc(label)}</span>
    ${configSeg(path, options)}
    ${configHelp(path, help)}</div>`;
}

// Option cards for a choice whose options need a sentence each (routing strategy).
function configCards(path, options) {
  const value = configGet(path);
  return `<div class="opt-cards" role="group" aria-labelledby="${configId(path)}-label">${options.map(([v, title, desc]) => `<button type="button" class="opt-card" aria-pressed="${value === v}" data-config-act="choice" data-path="${configPath(path)}" data-value="${esc(JSON.stringify(v))}"><b>${esc(title)}</b><span>${esc(desc)}</span></button>`).join('')}</div>`;
}

function configToggle(path, { help = '', disabled = false, on = !!configGet(path) } = {}) {
  const id = configId(path);
  return `<button id="${id}" type="button" class="switch" role="switch" aria-checked="${on}" aria-labelledby="${id}-label"
      ${help ? `aria-describedby="${id}-help"` : ''} data-config-act="switch" data-path="${configPath(path)}"${disabled ? ' disabled' : ''}></button>`;
}
function configSwitch(path, label, help = '', restart = false) {
  const id = configId(path);
  return `<div class="cfg-toggle wide"><div><label id="${id}-label" for="${id}">${esc(label)}${restart ? '<span class="cfg-badge">Needs a restart</span>' : ''}</label>${configHelp(path, help)}</div>
    ${configToggle(path, { help })}</div>`;
}

function configRemove(path, label = 'Remove row') {
  return `<button type="button" class="btn danger" data-config-act="remove" data-path="${configPath(path)}" aria-label="${esc(label)}">Remove</button>`;
}

function configListHead(title, help, addLabel, addAttrs, primary = false) {
  return `<div class="cfg-list-head"><div class="cell2"><h3>${esc(title)}</h3>${help ? `<p class="cfg-description">${esc(help)}</p>` : ''}</div>
    ${addLabel ? `<button type="button" class="btn sm${primary ? ' primary' : ''}" ${addAttrs}>${esc(addLabel)}</button>` : ''}</div>`;
}

// `words` renames the rows for lists that aren't patterns: { add, item, one, placeholder }.
function configStrings(path, label, help = '', secret = false, empty = '', words = null) {
  const list = configGet(path) || [];
  const w = words || (secret ? { add: 'Add key', item: 'API key', one: 'API key', placeholder: 'Enter an API key' } : { add: 'Add pattern', item: 'Model pattern', one: 'pattern', placeholder: 'claude-*' });
  return `<div class="cfg-list wide">${configListHead(label, help, w.add, `data-config-act="add-string" data-path="${configPath(path)}"`)}
    ${list.length ? list.map((_, i) => `<div class="cfg-row">${configField([...path, i], `${w.item} ${i + 1}`, { type: secret ? 'password' : 'text', required: true, bare: true, placeholder: w.placeholder })}${configRemove([...path, i], `Remove ${w.one} ${i + 1}`)}</div>`).join('')
      : `<p class="cfg-empty">${esc(empty || (secret ? 'No keys configured.' : 'No models excluded.'))}</p>`}</div>`;
}

function configAliases(path, oauth = false) {
  const list = configGet(path) || [];
  return `<div class="cfg-list wide">${configListHead(oauth ? 'Model aliases' : 'Allowed models and aliases', oauth ? 'Expose an upstream model under a name your clients use.' : 'Leave empty to allow all available models. An alias changes the name clients use.', 'Add model', `data-config-act="add-alias" data-path="${configPath(path)}"${oauth ? ' data-oauth="true"' : ''}`)}
    ${list.length ? list.map((_, i) => {
      const fork = [...path, i, 'fork'];
      return `<div class="cfg-row">${configField([...path, i, 'name'], `Upstream model ${i + 1}`, { required: true, bare: true, placeholder: oauth ? 'claude-sonnet-5-5' : 'Upstream model' })}
      <span class="arrow" aria-hidden="true">→</span>${configField([...path, i, 'alias'], `Alias ${i + 1}`, { required: oauth, nullable: !oauth, bare: true, cls: 'alias', placeholder: oauth ? 'sonnet' : 'Same as upstream' })}
      ${oauth ? `<button type="button" class="fork" role="switch" aria-checked="${!!configGet(fork)}" data-config-act="switch" data-path="${configPath(fork)}" id="${configId(fork)}" title="Serve both the original name and the alias"><span class="switch sm" aria-hidden="true"${configGet(fork) ? ' data-on="true"' : ''}></span>Keep original</button>` : ''}
      ${configRemove([...path, i], `Remove model ${i + 1}`)}</div>`;
    }).join('') : `<p class="cfg-empty">${oauth ? 'No model aliases configured.' : 'All models from this provider are allowed.'}</p>`}</div>`;
}

function configHeaders(path) {
  const headers = configGet(path) || {};
  return `<div class="cfg-list wide">${configListHead('Extra HTTP headers', 'Sent with requests to this provider.', 'Add header', `data-config-act="add-header" data-path="${configPath(path)}"`)}
    ${Object.entries(headers).map(([key], i) => `<div class="cfg-row"><div class="field"><label class="sr-only" for="${configId([...path, i, 'key'])}">Header name ${i + 1}</label>
      <input id="${configId([...path, i, 'key'])}" type="text" value="${esc(key)}" data-header-path="${configPath(path)}" data-header-key="${esc(key)}" data-header-index="${i}" required autocomplete="off" spellcheck="false">
      <small class="cfg-error" data-header-error="true">${esc(S.config.errors[configId([...path, i, 'key'])] || '')}</small></div>
      <span class="arrow" aria-hidden="true">:</span>${configField([...path, key], `${key} value`, { bare: true, private: true, placeholder: 'Value' })}
      <button type="button" class="btn danger" data-config-act="remove-header" data-path="${configPath(path)}" data-key="${esc(key)}" aria-label="Remove ${esc(key)} header">Remove</button></div>`).join('') || '<p class="cfg-empty">No extra headers configured.</p>'}</div>`;
}


// ---------------------------------------------------------------- every setting

const MB = 1048576;
// One setting. `kind` picks its control; `old` holds what it was called before, for the
// searches; `on` leaves it out while it has nothing to do.
const setting = (kind, path, label, help = '', old = '', more = {}) => ({ kind, path, key: path.join('.'), label, help, old, ...more });
const onOff = (path, label, help, old, more) => setting('switch', path, label, help, old, more);
const number = (path, label, unit, help, old, more) => setting('number', path, label, help, old, { unit, min: 0, ...more });
const text = (path, label, help, old, more) => setting('text', path, label, help, old, more);
const choice = (path, label, help, old, options, more) => setting('choice', path, label, help, old, { options, ...more });
// Something with a layout of its own: `html` draws it whole.
const block = (path, label, old, html, more) => setting('block', path, label, '', old, { html, ...more });

// Groups in the order of the page; those with a `note` are folded under Advanced.
const SETTING_GROUPS = [
  { id: 'sharing', title: 'Sharing work between accounts', rows: sharingRows },
  { id: 'notifications', title: 'Notifications', rows: notificationRows },
  { id: 'access', title: 'Access', rows: () => [
    setting('secret', ['management-key'], 'Dashboard key', 'Protects this dashboard and its API. Without one, they only open on the computer Fusebox runs on.', 'management key password'),
    onOff(['management-allow-remote'], 'Open the dashboard from other computers', configGet(['management-key']) ? 'They need the dashboard key.' : 'This needs a dashboard key first.', 'remote dashboard access localhost only', { value: (v) => v !== false }),
  ] },
  { id: 'look', title: 'Look', sub: 'Only in this browser, and right away', rows: () => [
    setting('local', ['theme'], 'Colours', '', 'theme dark light match system', { html: () => localSeg('theme', S.theme, [['system', 'Follow the system'], ['light', 'Light'], ['dark', 'Dark']]) }),
    setting('local', ['language'], 'Language', '', 'chinese english 中文 语言', { html: () => localSeg('language', window.fuseboxLanguage?.current || 'en', [['en', 'English'], ['zh', '中文']]) }),
    setting('local', ['private'], 'Hide emails and keys', 'For screenshots and screen sharing. Copy buttons still work.', 'privacy labels paths', { html: () => `<button type="button" class="switch" role="switch" aria-checked="${!!S.private}" aria-labelledby="setting-private-label" aria-describedby="setting-private-help" data-config-act="look-private"></button>` }),
  ] },
  { id: 'finetune', title: 'Sharing work, in detail', note: 'What to hold back, and when to forget', rows: finetuneRows },
  { id: 'server', title: 'Server', note: 'Address, port, HTTPS', rows: () => {
    const tls = !!configGet(['tls', 'enable']);
    return [
      text(['host'], 'Address Fusebox listens on', '127.0.0.1 is for this computer only; 0.0.0.0 also lets other computers in.', 'bind address host listen', { restart: true, private: true, placeholder: '127.0.0.1' }),
      number(['port'], 'Port', '', '', 'bind', { min: 1, max: 65535, restart: true }),
      onOff(['tls', 'enable'], 'HTTPS', 'For your tools and this dashboard. It needs a certificate.', 'tls ssl', { restart: true }),
      text(['tls', 'cert'], 'Certificate file', '', 'tls certificate path', { on: tls, wide: true, private: true, placeholder: '/etc/fusebox/cert.pem' }),
      text(['tls', 'key'], 'Private key file', '', 'tls private key path', { on: tls, wide: true, private: true, placeholder: '/etc/fusebox/key.pem' }),
      text(['auth-dir'], 'Folder for sign-ins', 'Fusebox keeps and reads the sign-in of each account here.', 'credentials directory oauth files', { wide: true, private: true, required: true }),
    ];
  } },
  { id: 'reach', title: 'Reaching providers', note: 'Proxy, retries, waiting times', rows: reachRows },
  { id: 'keys', title: 'Provider keys', note: 'API keys, their addresses and models', rows: () => [
    block(['provider-keys'], 'Provider keys', `api key base url proxy override prefix headers models excluded models label disable openai compatible openrouter ollama ${CONFIG_PROVIDERS.map((p) => `${p[1]} ${p[2]}`).join(' ')}`, configProvidersHTML),
  ] },
  { id: 'cache', title: 'Cache', note: 'How prompts and results are used again', rows: () => [
    choice(['prompt-cache', 'scope'], 'Share the prompt cache within', 'A client’s conversations can share it, or a workspace a tool names in the x-fusebox-cache-workspace header. A cache key the tool sends itself always wins.', 'prompt cache key scope session', [['session', 'One conversation'], ['client', 'One client'], ['workspace', 'One workspace']]),
    text(['prompt-cache', 'namespace'], 'Prompt version', 'Optional. Change it to start a fresh cache after changing a prompt or tools that everyone shares.', 'cache namespace', { placeholder: 'None' }),
    choice(['prompt-cache', 'on-incompatible'], 'When a provider can’t use a tool’s cache marks', 'Leave them out, let the provider cache by its own rules, or refuse the request before it is sent.', 'incompatible cache hints drop automatic reject', [['drop', 'Leave them out'], ['automatic', 'Provider’s own rules'], ['reject', 'Refuse the request']]),
    number(['embeddings', 'cache-seconds'], 'Keep embedding results for', 'seconds', '0 keeps none. Kept in memory, apart for each client, account and model. Using one again costs no tokens.', 'reuse identical embedding results cache', { max: 86400 }),
    number(['embeddings', 'cache-bytes'], 'Memory for embedding results', 'MB', '', 'embedding cache capacity bytes', { max: 268435456, scale: MB }),
  ] },
  { id: 'sizes', title: 'Sizes and load', note: 'How much Fusebox takes in at once', rows: () => [
    number(['request-limits', 'max-in-flight'], 'Requests at the same time', '', '0 means no limit. More than this are refused with status 503. Websockets don’t count.', 'concurrent http requests max in flight'),
    number(['request-limits', 'max-in-flight-body-bytes'], 'All requests together', 'MB', 'The size of what is being handled at one time. 0 means no limit.', 'combined request bodies bytes', { scale: MB }),
    number(['request-limits', 'text-body-bytes'], 'Largest text request', 'MB', '', 'text request limit body bytes', { min: 1, max: 268435456, scale: MB }),
    number(['request-limits', 'media-body-bytes'], 'Largest image or video request', 'MB', 'Uploads included.', 'media request limit body bytes', { min: 1, max: 268435456, scale: MB }),
    number(['stream-limits', 'event-bytes'], 'Largest piece of a text answer', 'MB', '', 'text response event limit bytes stream', { min: 1024, max: 268435456, scale: MB }),
    number(['stream-limits', 'media-event-bytes'], 'Largest piece of an image, audio or video answer', 'MB', 'Set it at least as high as for text.', 'media response event limit bytes stream', { min: 1024, max: 268435456, scale: MB }),
    number(['stream-limits', 'bootstrap-bytes'], 'Hold back before passing an answer on', 'MB', 'Fusebox can still move to another account while it holds back the start.', 'buffer before streaming bootstrap bytes', { min: 1024, max: 67108864, scale: MB }),
    number(['embeddings', 'concurrency'], 'Parts of an embedding request sent at once', '', 'For Google. More is faster and uses more of the provider’s capacity.', 'concurrent embedding chunks', { min: 1, max: 16 }),
  ] },
  { id: 'history', title: 'Usage history and logs', note: 'What Fusebox keeps', rows: () => [
    setting('local', ['usage'], 'Usage history', 'Tokens and cost of each request, never its text. How long it is kept, its size, and history from other computers.', 'collection collector import database storage retention prices enabled', { html: () => '<button type="button" class="btn" data-config-act="named-collection">Open</button>' }),
    onOff(['debug'], 'Detailed logs', 'For finding a problem.', 'debug logging diagnostics', { restart: true }),
    choice(['log-format'], 'Write logs as', 'JSON is for programs that collect logs.', 'log format diagnostics', [['text', 'Text'], ['json', 'JSON']], { restart: true }),
  ] },
  { id: 'notices', title: 'Compatibility notices', note: 'Settings Fusebox doesn’t use', rows: () => [
    block(['ignored'], 'Compatibility notices', 'ignored settings cliproxyapi diagnostics', configNoticesHTML),
  ] },
  { id: 'file', title: 'Settings file', note: 'config.yaml, for everything else', rows: () => [
    block(['yaml'], 'Settings file', 'yaml config.yaml edit file text raw reload', configFileHTML),
  ] },
];

// What sits on another page: found here too, with the way there.
const SETTINGS_ELSEWHERE = [
  ['Model groups and fallbacks', 'model-groups spread alias one name for several models', '#/models', 'Models'],
  ['Claude Code’s background work', 'background-model haiku', '#/models', 'Models'],
  ['Other names for models', 'model rules oauth-model-alias aliases upstream', '#/models', 'Models'],
  ['Hidden models', 'model rules oauth-excluded-models excluded', '#/models', 'Models'],
  ['Added models', 'model rules extra-models newer', '#/models', 'Models'],
  ['Model limits and abilities', 'model-capabilities metadata overrides context output tokens image tool calls', '#/models', 'Models'],
  ['Client keys', 'named-clients api-keys shared keys endpoint address set up', '#/clients', 'Clients'],
  ['Client budgets and limits', 'named-clients usd-per-month tokens-per-day requests-per-minute models addresses user-agents expires codex-usage trust-client-identity', '#/clients', 'Clients'],
  ['Which account goes first', 'priority order first last', '#/home', 'Home'],
  ['Connect an account or an API key', 'provider sign in login subscription', '#/home', 'Home'],
];

const MODEL_SETTINGS = { 'model-groups': 'Model groups', 'background-model': 'Claude Code’s background work', 'oauth-model-alias': 'Other names for models', 'oauth-excluded-models': 'Hidden models', 'extra-models': 'Added models', 'model-capabilities': 'Model limits and abilities' };

function sharingRows() {
  const keeps = !!configGet(['session-affinity']);
  const soonest = configGet(['routing']) === 'smart-quota';
  const resets = !!configGet(['banked-resets']);
  const auto = !!configGet(['banked-reset-policy', 'auto-redeem']);
  return [
    setting('cards', ['routing'], keeps ? 'Which account gets the next conversation' : 'Which account gets the next request', '', 'account selection routing strategy smart quota balancing least used round robin fill first', { options: [
      ['smart-quota', 'Resets soonest first', 'Uses up what would expire first. Best for most people.'],
      ['least-used', 'Most left first', 'Keeps all accounts about equally full.'],
      ['round-robin', 'Take turns', keeps ? 'One conversation each, in order.' : 'One request each, in order.'],
      ['fill-first', 'One at a time', 'Uses one account until it is empty, then the next.'],
    ] }),
    onOff(['session-affinity'], 'Keep a conversation on one account', 'Makes the provider’s cache work, so your limits last longer. It moves when that account runs out or is switched off.', 'session affinity pinned sessions'),
    onOff(['banked-resets'], 'Show saved resets', 'Some Claude and ChatGPT plans can save a reset of their limits for later. Fusebox looks every 30 minutes, in a way the provider doesn’t officially offer.', 'banked resets'),
    onOff(['banked-reset-policy', 'auto-redeem'], 'Use saved resets automatically', soonest && resets
      ? 'One at a time: when every account of a provider has used 95% of its week, or an hour before the reset expires, even if nothing was used.'
      : `This needs ${[soonest ? '' : '“Resets soonest first”', resets ? '' : '“Show saved resets”'].filter(Boolean).join(' and ')} above.`, 'banked reset policy auto redeem automatically use expiring resets', { disabled: !(soonest && resets) && !auto }),
    ...windowStarterRows(),
  ];
}

// Starting 5-hour limits early: when, for which accounts, and with which model.
function windowStarterRows() {
  const path = ['window-starter'];
  const p = configGet(path) || { mode: 'off', accounts: [] };
  const on = p.mode !== 'off', hours = p.mode === 'working-hours';
  return [
    choice([...path, 'mode'], 'Start 5-hour limits early', 'Sends one small Claude request when no limit is running, so the next reset comes sooner. It uses a little of the subscription and does not make the week’s limit larger.', 'window starter idle usage windows working hours timezone weekdays starter accounts model', [['off', 'Off'], ['always', 'Always'], ['working-hours', 'During working hours']]),
    block([...path, 'accounts'], 'Accounts to start', 'starter accounts', windowAccountsHTML, { on }),
    block([...path, 'weekdays'], 'Working days', 'weekdays', windowDaysHTML, { on: hours }),
    text([...path, 'start'], 'From', '24-hour clock, such as 09:00.', 'start time working hours', { on: hours, required: true, placeholder: '09:00' }),
    text([...path, 'end'], 'Until', '24-hour clock. A night counts for the day it starts on.', 'end time working hours', { on: hours, required: true, placeholder: '17:00' }),
    text([...path, 'timezone'], 'Time zone', 'Such as Europe/Amsterdam. Summer time is taken into account.', 'working hours timezone iana', { on: hours, required: true }),
    text([...path, 'model'], 'Model for the small request', 'A Claude model the chosen accounts have, by its own name.', 'starter model', { on, required: true }),
  ];
}
function windowAccountsHTML() {
  const chosen = configGet(['window-starter', 'accounts']) || [];
  const accounts = (S.accounts || []).filter((a) => a.window_starter_supported);
  const missing = chosen.filter((id) => !accounts.some((a) => a.id === id));
  const pick = (id, name) => `<label class="cfg-starter-account"><input type="checkbox" data-config-act="window-account" data-id="${esc(id)}" ${chosen.includes(id) ? 'checked' : ''}><span>${name}</span></label>`;
  return `<h3>Accounts to start</h3>
    ${accounts.length ? accounts.map((a) => pick(a.id, `<span>${esc(acctLabel(a))}</span>${a.disabled ? ' <span class="dim">switched off</span>' : ''}${noShortLimit(a) ? ' <span class="dim">no 5-hour limit</span>' : ''}`)).join('') : '<p class="note">No connected account can be chosen. This works for Claude subscriptions.</p>'}
    ${missing.map((id) => pick(id, `<span class="dim">Not connected any more</span> <span class="mono">${esc(S.private ? HIDDEN : id)}</span>`)).join('')}
    <p class="note">Nothing is sent for an account you don’t choose, or one that is busy, used up or switched off.</p>`;
}

const WEEKDAYS = [[1, 'Mon'], [2, 'Tue'], [3, 'Wed'], [4, 'Thu'], [5, 'Fri'], [6, 'Sat'], [7, 'Sun']];
function windowDaysHTML() {
  const path = ['window-starter', 'weekdays'];
  const chosen = configGet(path) || [];
  return `<h3 id="starter-days-label">Working days</h3><div class="seg" id="${configId(path)}" tabindex="-1" role="group" aria-labelledby="starter-days-label">${WEEKDAYS.map(([n, name]) => `<button type="button" data-config-act="window-day" data-day="${n}" aria-pressed="${chosen.includes(n)}">${name}</button>`).join('')}</div>${configErrorHTML(path)}`;
}

function finetuneRows() {
  const soonest = configGet(['routing']) === 'smart-quota';
  const only = soonest ? '' : ' Only for “Resets soonest first”.';
  return [
    number(['five-hour-reserve-percent'], 'Keep some of the 5-hour limit for running conversations', '%', `Below this, new conversations prefer another account while this one is busy. If every account is that low, what is left is still used. 0 keeps nothing back.${only}`, '5-hour reserve for existing sessions percent smart quota', { max: 100 }),
    number(['banked-reset-policy', 'expiry-priority-hours'], 'Use an account first when its saved reset expires within', 'hours', `168 hours is a week. 0 switches this off.${only}`, 'prefer resets expiring within banked reset policy expiry', { max: 8760 }),
    onOff(['latency-routing'], 'Choose the faster account when two are equal', `Goes by how fast each answered lately. Running conversations stay where they are.${only}`, 'latency routing prefer faster account quota scores tie'),
    number(['session-affinity-idle-seconds'], 'Forget a quiet conversation after', 'hours', 'Then it may go to another account.', 'forget idle sessions session affinity idle', { min: 60, scale: 3600, disabled: !configGet(['session-affinity']) }),
    number(['provider-session-idle-seconds'], 'Start a new session at the provider after', 'minutes', 'When a conversation was quiet this long. The chat itself stays as it was.', 'rotate provider sessions after inactivity idle', { min: 1, max: 86400, scale: 60 }),
    onOff(['force-model-prefix'], 'Use accounts with a prefix only when asked', 'A tool then writes prefix/model to use them. Other requests go to accounts without a prefix.', 'require model prefixes force'),
  ];
}

function reachRows() {
  return [
    text(['proxy-url'], 'Proxy', 'For all traffic to providers. HTTP, HTTPS or SOCKS5; a provider key can have its own.', 'upstream proxy url socks5', { wide: true, private: true, placeholder: 'socks5://127.0.0.1:1080' }),
    number(['request-retry'], 'Accounts to try before giving up', '', 'At most 10. With 0, one account is still tried.', 'request retry account attempts'),
    number(['first-token-timeout-seconds'], 'Wait for an answer to start', 'seconds', 'After that the next account is tried. 0 waits without end.', 'first token timeout wait for a stream to start', { max: 3600 }),
    number(['stream-limits', 'pre-output-timeout-seconds'], 'Give up on an answer that hasn’t started after', 'seconds', 'For all tries together. The request then ends, so nothing is paid for twice. 0 switches this off.', 'total wait for response to start pre output timeout', { max: 3600 }),
    onOff(['codex-websockets'], 'Faster connection for Codex', 'Keeps one websocket open to the provider for each Codex that uses one.', 'native codex websockets'),
    onOff(['claude-cloak'], 'Make other tools look like Claude Code', 'Only for requests that go to a Claude subscription.', 'claude code compatibility cloak'),
    onOff(['claude-subscription-fast-mode'], 'Fast mode on Claude subscriptions', 'Claude bills it to usage credits only, so switch it on when every Claude account has them. Off sends these requests at normal speed.', 'claude subscription fast mode speed credits'),
    onOff(['translation', 'allow-service-tier'], 'Pass on a faster OpenAI tier when translating', 'When a tool asks for one. It can cost more.', 'preserve service tier translation priority'),
    block(['client-identities'], 'Versions Fusebox reports to providers', 'client identities learned profiles versions runtime', clientIdentitiesHTML),
  ];
}

function notificationRows() {
  const event = (key, label, help, old) => onOff(['notifications', key], label, help, `events ${old}`);
  return [
    block(['push'], 'This device', 'push phone browser other devices turn on', pushDeviceHTML),
    event('sign-in-expired', 'An account was signed out', 'It takes no work until you sign in again.', 'sign-in expired'),
    event('provider-exhausted', 'All accounts of a provider are empty', 'Used up or unavailable, and again when one is back.', 'provider out of capacity exhausted'),
    event('account-used-up', 'One account used up a limit', 'Its 5-hour or weekly limit, while others carry on.', 'account limit used up'),
    event('runs-out-early', 'An account will likely run out before its reset', 'At the pace it is used now.', 'forecast pace early'),
    event('account-errors', 'An account has errors', 'It reports one, or three of its requests fail within an hour.', 'account errors failed'),
    event('client-new-address', 'A key is used from a new address', 'Or is refused at one its client doesn’t allow.', 'new client address security'),
    event('banked-resets', 'A saved reset changes', 'A new one arrives, one is used automatically or expires, or one needs a look.', 'banked resets'),
    event('renewals', 'A subscription renews in two days', 'Or ends then, after you cancelled it. The date is the provider’s, or the one you set on the account.', 'subscription renewals billing'),
    event('renewals-day-before', 'A subscription renews tomorrow', 'The same reminder, a day before.', 'subscription renewals a day before billing'),
    block(['notifications', 'webhooks'], 'Also send to a chat', 'webhook discord slack teams telegram ntfy chat and webhooks', configWebhooksHTML),
  ];
}

const settingRows = (group) => group.rows().filter((r) => r.on !== false);
const settingGroup = (id) => SETTING_GROUPS.find((g) => g.id === id);

// One setting as a row: what it is at the left, its control at the right.
function settingHTML(r) {
  const at = `data-setting="${esc(r.key)}" tabindex="-1"`;
  const hit = S.config.hit === r.key ? ' hit' : '';
  if (r.kind === 'block') return `<div class="set wide${hit}" ${at}>${r.html()}</div>`;
  const id = configId(r.path);
  const badge = r.restart ? ' <span class="cfg-badge">Needs a restart</span>' : '';
  const opts = { ...r, type: r.kind === 'number' ? 'number' : r.kind === 'secret' ? 'password' : 'text', min: r.scale && r.min ? r.min / r.scale : r.min, max: r.scale && r.max ? r.max / r.scale : r.max };
  const field = ['number', 'text', 'secret'].includes(r.kind);
  const label = field ? `<label for="${id}">${esc(r.label)}</label>` : `<span id="${id}-label">${esc(r.label)}</span>`;
  const words = `<div class="set-text"><span class="set-name">${label}${badge}</span>${configHelp(r.path, r.help)}</div>`;
  if (r.kind === 'cards') return `<div class="set wide${hit}" ${at}><h3 id="${id}-label">${esc(r.label)}</h3>${configCards(r.path, r.options)}</div>`;
  const control = r.kind === 'switch' ? configToggle(r.path, { help: r.help, disabled: r.disabled, ...(r.value ? { on: r.value(configGet(r.path)) } : {}) })
    : r.kind === 'choice' ? configSeg(r.path, r.options)
    : r.kind === 'local' ? r.html()
    : r.kind === 'secret' ? `<div class="field">${configSecretHTML(r.path, r.label, opts)}${configErrorHTML(r.path)}</div>`
    : `<div class="field"><span class="set-input">${configInput(r.path, r.label, opts)}${r.unit ? `<span class="unit">${esc(r.unit)}</span>` : ''}</span>${configErrorHTML(r.path)}</div>`;
  const cls = r.wide || r.kind === 'secret' ? ' wide' : r.kind === 'number' ? ' num' : r.kind === 'choice' ? ' seg-row' : field ? ' txt' : '';
  return `<div class="set${cls}${hit}" ${at}>${words}<div class="set-ctl">${control}</div></div>`;
}

const localSeg = (name, value, options) => `<div class="seg" role="group" aria-labelledby="setting-${name}-label">${options.map(([v, label]) => `<button type="button" data-config-act="look-${name}" data-section="${v}" aria-pressed="${value === v}">${esc(label)}</button>`).join('')}</div>`;

// These act at once and are kept in the browser, so they have nothing to do with saving.
function lookAction(act, value) {
  if (act === 'look-private') return togglePrivacy();
  if (act === 'look-theme') {
    S.theme = value;
    if (value === 'system') store.del('theme'); else store.set('theme', value);
    applyTheme();
    return render();
  }
  if (act === 'look-language' && value !== window.fuseboxLanguage?.current) {
    // Another language loads the page again.
    if (configDirty() || rawDirty()) return configSay('err', 'Save or undo your changes first; another language loads the page again.');
    return window.fuseboxLanguage?.set(value);
  }
}

// Called as names and keys are hidden (applyPrivacy in app.js): what was searched for may be one.
function settingsPrivacy() {
  if (S.private) Object.assign(S.config, { q: '', reveal: false });
}

// ---------------------------------------------------------------- finding a setting

// A text as the page shows it in another language, or nothing in English.
const shownAs = (text) => (typeof window === 'undefined' ? '' : window.FUSEBOX_I18N?.tr?.(text)) || '';
const settingWords = (group, r) => plain([r.label, r.help, r.old, r.key, r.key.replace(/\./g, ' '), group.title, shownAs(r.label), shownAs(group.title)].join(' '));
const elsewhereWords = ([label, words, , page]) => plain([label, words, page, shownAs(label), shownAs(page)].join(' '));

// For Find anything (paletteItems in app.js).
function settingsIndex() {
  return [
    ...SETTING_GROUPS.flatMap((g) => settingRows(g).map((r) => ({ label: r.label, words: settingWords(g, r), hash: `#/settings/${encodeURIComponent(r.key)}`, hint: 'Setting' }))),
    ...SETTINGS_ELSEWHERE.map((x) => ({ label: x[0], words: elsewhereWords(x), hash: x[2], hint: `Setting on ${x[3]}` })),
  ];
}

// Where an address leads: `#/settings/<setting>` or a group, or a section of the Config page
// there used to be, which notifications and bookmarks still name.
const OLD_SECTIONS = { routing: 'sharing', connections: 'reach', providers: 'keys', diagnostics: 'history' };
function settingPlace(name) {
  const all = SETTING_GROUPS.flatMap((g) => settingRows(g).map((r) => ({ group: g, key: r.key })));
  const exact = all.find((x) => x.key === name);
  if (exact) return exact;
  const group = settingGroup(OLD_SECTIONS[name] || name);
  if (group) return { group };
  const field = String(name).split('.')[0];
  const provider = CONFIG_PROVIDERS.find(([p, , f]) => f === field || `${p}-keys` === field);
  if (provider) return { group: settingGroup('keys'), provider: provider[0], entry: `${provider[2]}:${Number(name.split('.')[1]) || 0}` };
  return all.find((x) => x.key.startsWith(`${name}.`)) || all.find((x) => name.startsWith(`${x.key}.`) || x.key.split('.')[0] === field) || null;
}

// Opens the page at a setting (onRoute): its fold open, the row marked and in sight.
function settingsGo(name) {
  const c = S.config;
  Object.assign(c, { hit: null, go: null, q: '', later: null });
  if (!name) return;
  // Which rows there are, and which key an account is, is only known with the settings.
  if (!c.values) c.later = name;
  const account = /^key-(\d+)$/.exec(name);
  if (account) {
    const at = c.values ? providerKeyHash(S.accounts?.[Number(account[1])]) : '';
    const own = at.slice('#/settings/'.length) || 'keys';
    if (c.values && S.route === 'config') { S.sub = own; history.replaceState(null, '', `#/settings/${own}`); }
    name = own;
  }
  const place = settingPlace(name);
  if (!place) return;
  c.hit = place.key || null;
  c.go = place.key ? `[data-setting="${place.key}"]` : `#settings-${place.group.id}`;
  if (place.group.note) c.opens[`adv:${place.group.id}`] = true;
  if (place.provider) { c.provider = place.provider; c.opens[place.entry] = true; }
}

// Goes to the place asked for once it is on the page.
function settingsArrive() {
  const go = S.config.go;
  if (!go || !$(go)) return;
  S.config.go = null;
  // After onRoute, which starts every page at its top.
  setTimeout(() => {
    const el = $(go);
    if (!el) return;
    el.scrollIntoView({ block: el.matches('.set') && el.offsetHeight < innerHeight * 0.7 ? 'center' : 'start' });
    el.focus({ preventScroll: true });
  }, 0);
}

// An API key's own settings (address, models, headers): where its account's panel links to.
// Until the settings are there the link says which account it is by its place in the list,
// and settingsGo finds the key once they are.
function providerKeyHash(a) {
  if (a?.kind !== 'api-key') return '';
  const of = (x) => x.kind === 'api-key' && x.provider === a.provider && x.group === a.group && x.label === a.label;
  if (!S.config.values) { const i = (S.accounts || []).findIndex((x) => x.id === a.id); return i < 0 ? '#/settings/keys' : `#/settings/key-${i}`; }
  for (const [provider, , field] of CONFIG_PROVIDERS) {
    const own = (configGet([field]) || []).map((e, i) => [e, i]).filter(([e]) => (provider === 'compat' ? e.name && e.name === a.group : a.provider === provider && (e.label === a.label || maskEnds(e['api-key'], a.label))));
    // Two keys that look the same: the first account is the first key.
    const nth = (S.accounts || []).filter(of).findIndex((x) => x.id === a.id);
    if (own.length) return `#/settings/${field}.${(own[nth] || own[0])[1]}`;
  }
  return '#/settings/keys';
}
// "xai-K2…AbCd" is how the server shows a key.
const maskEnds = (key, mask) => { const [start, end] = String(mask).split('…'); return !!end && String(key).startsWith(start) && String(key).endsWith(end); };

// ---------------------------------------------------------------- the page

function settingsListHTML() {
  const c = S.config;
  const q = plain(c.q);
  const card = (g, rows) => `<div class="card set-list">${rows.map(settingHTML).join('')}</div>`;
  const section = (g, rows) => `<section class="sec" id="settings-${g.id}" tabindex="-1" aria-labelledby="settings-${g.id}-title"><div class="sec-head"><h2 class="h-sec" id="settings-${g.id}-title">${esc(g.title)}</h2>${g.sub ? `<span class="meta">${esc(g.sub)}</span>` : ''}</div>${card(g, rows)}</section>`;
  if (q) {
    const found = SETTING_GROUPS.map((g) => [g, settingRows(g).filter((r) => settingWords(g, r).includes(q))]).filter(([, rows]) => rows.length);
    const other = SETTINGS_ELSEWHERE.filter((x) => elsewhereWords(x).includes(q));
    return found.map(([g, rows]) => section(g, rows)).join('')
      + (other.length ? `<section class="sec"><h2 class="h-sec">On another page</h2><ul class="card set-else">${other.map(([label, , hash, page]) => `<li><a href="${hash}"><span>${esc(label)}</span><span class="dim">${esc(page)}</span><span class="chev" aria-hidden="true">${ICON.chev}</span></a></li>`).join('')}</ul></section>` : '')
      || '<p class="meta" role="status">Nothing found. Every setting is also in config.yaml, under “Settings file”.</p>';
  }
  return SETTING_GROUPS.filter((g) => !g.note).map((g) => section(g, settingRows(g))).join('')
    + `<section class="sec" aria-labelledby="settings-advanced"><div class="sec-head"><h2 class="h-sec" id="settings-advanced">Advanced</h2><span class="meta">Most people never need these</span></div><div class="card set-list">${SETTING_GROUPS.filter((g) => g.note).map(advancedHTML).join('')}</div></section>`;
}

// A folded group. Its content is only drawn while it is open: the settings file, for one,
// is read when someone wants to see it.
function advancedHTML(g) {
  const id = `adv:${g.id}`;
  const open = !!S.config.opens[id];
  return `<details class="adv" id="settings-${g.id}" tabindex="-1" data-cfg-open="${id}"${open ? ' open' : ''}><summary><span>${esc(g.title)}</span><span class="note">${esc(g.note)}</span><span class="unsaved" data-unsaved-in="${g.id}"></span></summary><div class="adv-body">${open ? settingRows(g).map(settingHTML).join('') : ''}</div></details>`;
}

function configHTML() {
  const waiting = configWaitHTML('Settings');
  if (waiting) return waiting;
  const c = S.config;
  if (c.later) settingsGo(c.later);
  if (!S.private) c.reveal = false; // the file is shown for as long as things are hidden, once asked
  const restart = { host: 'address', 'bind address': 'address', tls: 'HTTPS', debug: 'detailed logs', 'debug logging': 'detailed logs', 'usage storage': 'usage history' };
  return `<div class="page-head"><div><h1 class="h-page">Settings</h1><p class="lead">Settings for one account, client or model are on that account, client or model.</p></div></div>
    ${c.restart_fields.length ? `<div class="notice warn" role="status"><p>Restart Fusebox to apply changes to ${esc(c.restart_fields.map((f) => restart[f] || f).join(', '))}.</p></div>` : ''}
    <div class="searchbox set-find">${ICON.search}<label class="sr-only" for="settings-q">Find a setting</label><input id="settings-q" type="search" placeholder="Find a setting, by its new or old name" value="${esc(c.q || '')}" autocomplete="off" spellcheck="false"></div>
    <form id="config-form" aria-label="Settings" novalidate><fieldset id="settings-fields" ${c.busy ? 'disabled' : ''}><div class="settings" id="settings-list">${settingsListHTML()}</div></fieldset></form>
    ${configEndHTML()}`;
}

// What a page of settings shows until the settings are there; '' once they are.
function configWaitHTML(title) {
  const c = S.config;
  if (c.values) return '';
  if (!c.loading && !c.msg) loadConfig();
  if (!c.msg) return skeletonHTML();
  return `<div class="lock"><h1>${title}</h1><p class="err" role="alert">${esc(c.msg.text)}</p><button class="btn" type="button" data-config-act="reload">Try again</button></div>`;
}

// Model groups: one name for several models. A group is a list (tried in order) or,
// when its new sessions are spread across the models, { models, balance: true }.
const groupModels = (g) => (Array.isArray(g) ? g : g?.models || []);
const groupBalanced = (g) => !Array.isArray(g) && !!g?.balance;

// What Fusebox says it is when it speaks to a provider, and which clients it learned that from.
function clientIdentitiesHTML() {
  const c = S.config;
  const details = c.identities ? (S.private ? 'Hidden while emails and keys are hidden.' : JSON.stringify(c.identities, null, 2)) : 'Not read yet.';
  return `<h3>Versions Fusebox reports to providers</h3>
    <p class="note">It learns these from clients that have “Learn from this client” switched on. Forget drops what it learned and keeps the versions set in the file.</p>
    <div class="actions"><button type="button" class="btn" data-config-act="identity-reload"${c.identitiesBusy ? ' disabled' : ''}>Read again</button>
    <button type="button" class="btn" data-config-act="identity-reset"${c.identitiesBusy ? ' disabled' : ''}>Forget what it learned</button></div>
    ${c.identitiesError ? `<p class="note err" role="alert">${esc(c.identitiesError)}</p>` : ''}
    <details class="cfg-more" data-cfg-open="identities"${c.opens?.identities ? ' open' : ''}><summary>Versions, and where they come from</summary><pre class="code">${esc(details)}</pre></details>`;
}

async function loadClientIdentities() {
  const c = S.config;
  if (c.identitiesBusy) return;
  c.identitiesBusy = true; c.identitiesError = '';
  try { c.identities = await api('/client-identities'); }
  catch (e) { c.identitiesError = e.message; }
  finally { c.identitiesBusy = false; if (S.route === 'config') render(); }
}

async function resetClientIdentities() {
  const c = S.config;
  if (c.identitiesBusy) return;
  c.identitiesBusy = true; c.identitiesError = '';
  try { c.identities = await api('/client-identities/reset', { method: 'POST' }); }
  catch (e) { c.identitiesError = e.message; }
  finally { c.identitiesBusy = false; if (S.route === 'config') render(); }
}

// Where a webhook URL delivers, as the server decides it (src/push/webhooks.rs).
function webhookKind(url) {
  let u;
  try { u = new URL(url); } catch { return null; }
  const host = u.hostname.toLowerCase();
  const under = (d) => host === d || host.endsWith(`.${d}`);
  if ((under('discord.com') || under('discordapp.com')) && u.pathname.startsWith('/api/webhooks/')) return 'Discord';
  if (host === 'hooks.slack.com') return 'Slack';
  if (['webhook.office.com', 'logic.azure.com', 'powerplatform.com', 'powerautomate.com'].some(under)) return 'Teams';
  if (host === 'api.telegram.org') return 'Telegram';
  if (host.split('.').includes('ntfy')) return 'ntfy';
  return 'Webhook';
}
const webhookHost = (url) => { try { return new URL(url).host; } catch { return ''; } };

// Chat and webhook destinations: shown by kind and host only (the rest is the secret).
function configWebhooksHTML() {
  const hooks = configGet(['notifications', 'webhooks']) || [];
  const w = S.config.webhooks;
  const kind = webhookKind(w.draft.trim());
  const rows = hooks.map((url, i) => {
    const result = w.results[url];
    return `<div class="hook-row"><span class="cell2"><span>${esc(webhookKind(url) || 'Webhook')}</span><span class="mono meta">${esc(S.private ? HIDDEN : webhookHost(url))}</span></span>
      <span class="hook-result ${result?.ok ? 'ok' : result ? 'err' : ''}" role="status">${esc(result ? privateError(result.text) : '')}</span>
      <span class="actions"><button type="button" class="btn sm" data-config-act="hook-test" data-index="${i}"${w.testing === url ? ' disabled' : ''}>${w.testing === url ? 'Sending…' : 'Send test'}</button>
      <button type="button" class="btn sm danger" data-config-act="remove" data-path="${configPath(['notifications', 'webhooks', i])}" aria-label="Remove the ${esc(webhookKind(url) || 'webhook')} destination">Remove</button></span></div>`;
  }).join('');
  return `<div class="cfg-list wide">${configListHead('Also send to a chat', 'Discord, Slack, Teams, Telegram, ntfy, or any address that takes a JSON POST. Paste the address the service gives you; for Telegram, the sendMessage address with ?chat_id=.')}
    ${rows}
    <div class="hook-add"><div class="field"><label class="sr-only" for="hook-draft">Address of the chat</label>
      <input id="hook-draft" type="${S.private ? 'password' : 'url'}" value="${esc(w.draft)}" placeholder="https://discord.com/api/webhooks/…" autocomplete="off" spellcheck="false" aria-describedby="hook-draft-note">
      <small id="hook-draft-note" class="${w.error ? 'cfg-error' : ''}">${esc(w.error || (kind ? `Sends as ${kind}.` : ''))}</small></div>
      <button type="button" class="btn" data-config-act="hook-add">Add</button></div></div>`;
}

function webhookAction(act, index) {
  const c = S.config;
  const w = c.webhooks;
  if (act === 'hook-add') {
    const url = w.draft.trim();
    let ok = false;
    try { const u = new URL(url); ok = ['https:', 'http:'].includes(u.protocol) && !!u.hostname; } catch {}
    if (!ok) { w.error = 'Paste the whole https:// address the service gave you.'; render(); return $('#hook-draft')?.focus(); }
    const hooks = configGet(['notifications', 'webhooks']) || [];
    if (!hooks.includes(url)) configSet(['notifications', 'webhooks'], [...hooks, url]);
    Object.assign(w, { draft: '', error: '' });
    c.msg = null; render();
    return $('#hook-draft')?.focus();
  }
  if (act === 'hook-test') {
    const url = (configGet(['notifications', 'webhooks']) || [])[Number(index)];
    if (!url) return;
    w.testing = url; render();
    api('/push/webhooks/test', { method: 'POST', body: JSON.stringify({ url }) })
      .then(() => { w.results[url] = { ok: true, text: 'Sent' }; })
      .catch((e) => { w.results[url] = { ok: false, text: e.message }; })
      .finally(() => { w.testing = null; if (S.route === 'config') render(); });
  }
}

document.addEventListener('input', (e) => {
  if (e.target.id !== 'hook-draft') return;
  const w = S.config.webhooks;
  w.draft = e.target.value; w.error = '';
  const note = $('#hook-draft-note');
  const kind = webhookKind(w.draft.trim());
  if (note) { note.className = ''; note.textContent = kind ? `Sends as ${kind}.` : ''; }
});
document.addEventListener('keydown', (e) => {
  if (e.target.id === 'hook-draft' && e.key === 'Enter') { e.preventDefault(); webhookAction('hook-add'); }
});

// Provider ids here are config groups; the logo sprite knows them as account providers.
const configLogo = (provider, name, size = 16) => logo(provider === 'compat' ? 'openai-compat' : provider, name, 'api-key', size);
// "sk-ant-…f3e2", or dots while emails and keys are hidden.
const configMask = (key) => (!key ? 'No key' : S.private ? '••••…••••' : key.length > 12 ? `${key.slice(0, 7)}…${key.slice(-4)}` : '••••');

function configProvidersHTML() {
  const c = S.config;
  const [provider, label, field] = CONFIG_PROVIDERS.find(([p]) => p === c.provider);
  const entries = configGet([field]) || [];
  const compatible = provider === 'compat';
  return `<div class="line"><div class="cell2"><h3>API keys from providers</h3><p class="note">Used beside your subscriptions. Leave a saved key empty to keep it.</p></div><button type="button" class="btn" data-config-act="add-provider">${compatible ? 'Add a provider' : 'Add a key'}</button></div>
    <div class="cfg-tabs" role="group" aria-label="Provider">${CONFIG_PROVIDERS.map(([p, name, f]) => `<button type="button" data-config-act="provider" data-provider="${p}" aria-pressed="${p === provider}">${configLogo(p, null, 14)}${esc(name)}<span class="n">${configGet([f])?.length || 0}</span></button>`).join('')}</div>
    ${entries.length ? entries.map((entry, i) => {
      const path = [field, i];
      const openKey = `${field}:${i}`;
      const title = (!S.private && (compatible ? entry.name : entry.label)) || (compatible ? `Provider ${i + 1}` : `${label} key ${i + 1}`);
      const meta = compatible ? `${plural((entry['api-keys'] || []).length, 'key')} · ${plural((entry.models || []).length, 'model')}` : configMask(entry['api-key']);
      return `<details class="cfg-provider" data-cfg-open="${openKey}" ${c.opens[openKey] ? 'open' : ''}>
        <summary>${configLogo(provider, entry.name || entry['base-url'])}<span class="nm">${esc(title)}</span>
          ${compatible && entry.disabled ? '<span class="badge">Switched off</span>' : entry.prefix ? `<span class="badge">${esc(who(entry.prefix))}/</span>` : ''}
          <span class="meta-r">${esc(meta)}</span><span class="cfg-chevron" aria-hidden="true">›</span></summary>
        <div class="cfg-provider-body"><div class="cfg-grid">
          ${compatible ? configField([...path, 'name'], 'Provider name', { required: true, mono: false, private: true }) : configField([...path, 'label'], 'Label', { nullable: true, mono: false, private: true, placeholder: 'Optional' })}
          ${configField([...path, 'base-url'], 'Base URL', { type: 'url', private: true, required: compatible, nullable: !compatible, placeholder: compatible ? 'http://localhost:11434/v1' : 'Provider default' })}
          ${!compatible ? configField([...path, 'api-key'], 'API key', { type: 'password', required: true, wide: true }) : ''}
          ${compatible ? configStrings([...path, 'api-keys'], 'API keys', 'Leave empty for local servers that do not require authentication.', true) : ''}
          ${compatible ? configAliases([...path, 'models']) : ''}
          ${compatible ? configSwitch([...path, 'disabled'], 'Switch this provider off', 'It stays here but gets no requests.') : ''}
          <details class="cfg-advanced wide" data-cfg-open="${openKey}:advanced" ${c.opens[`${openKey}:advanced`] ? 'open' : ''}><summary>More options<span class="cfg-chevron" aria-hidden="true">›</span></summary>
            <div><div class="cfg-grid">${configField([...path, 'prefix'], 'Model prefix', { nullable: true, placeholder: 'team', help: 'A tool writes prefix/model to use this key.' })}
              ${configField([...path, 'proxy-url'], 'Its own proxy', { nullable: true, private: true, placeholder: 'The proxy for all providers' })}</div>
            ${compatible ? '' : configAliases([...path, 'models'])}
            ${configStrings([...path, 'excluded-models'], 'Hidden models', 'Models this key must not be used for; * stands for anything.')}
            ${configHeaders([...path, 'headers'])}</div>
          </details></div>
          <div class="cfg-provider-foot"><button type="button" class="btn danger" data-config-act="remove" data-path="${configPath(path)}">Remove ${esc(title)}</button></div>
        </div></details>`;
    }).join('') : `<p class="note">${compatible ? 'None yet. OpenRouter, Ollama and other services that work like OpenAI’s go here.' : 'None yet.'}</p>`}`;
}

function configModelsHTML() {
  const known = CONFIG_OAUTH.map(([p]) => p);
  const sections = ['oauth-model-alias', 'oauth-excluded-models', 'extra-models'];
  const names = [...new Set([...known, ...sections.flatMap((f) => Object.keys(configGet([f]) || {}))])];
  const provider = S.config.oauthProvider;
  const count = (p) => sections.reduce((n, f) => n + (configGet([f, p]) || []).length, 0);
  return `<div class="cfg-tabs" role="group" aria-label="Provider">${names.map((p) => `<button type="button" data-config-act="oauth-provider" data-provider="${esc(p)}" aria-pressed="${p === provider}">${logo(p, null, null, 14)}${esc((CONFIG_OAUTH.find(([id]) => id === p) || [, PROVIDER[p] || p])[1])}<span class="n">${count(p)}</span></button>`).join('')}</div>
    ${configAliases(['oauth-model-alias', provider], true)}
    <div class="cfg-divider"></div>
    ${configStrings(['oauth-excluded-models', provider], 'Excluded models', 'Model names or patterns these accounts must not serve. Use * as a wildcard.')}
    <div class="cfg-divider"></div>
    ${configStrings(['extra-models', provider], 'Added models', 'Models released after this version of Fusebox, served by every account of this provider. Each is removed once Fusebox or the provider’s model list knows it.', false, 'No models added.', { add: 'Add model', item: 'Model', one: 'model', placeholder: 'claude-opus-6' })}
    <div class="cfg-divider"></div>${configModelMetadataHTML()}`;
}

function configModelMetadataHTML() {
  const entries = configGet(['model-capabilities']) || {};
  const models = S.models || [];
  const choices = models.filter((m) => !Object.hasOwn(entries, m.id));
  return `<div class="cfg-list wide">${configListHead('Model metadata overrides', 'Provider discovery supplies model limits where available. Use documented values for custom models here. Empty fields inherit discovery; overrides apply to the exact public model ID, including its prefix or alias.')}
    <div class="setup-model"><label for="metadata-model">Model</label><select id="metadata-model">${choices.map((m) => `<option value="${esc(m.id)}">${esc(m.id)}</option>`).join('')}</select><button type="button" class="btn sm" data-config-act="metadata-add"${choices.length ? '' : ' disabled'}>Add override</button></div>
    ${Object.keys(entries).map((id) => {
      const path = ['model-capabilities', id];
      return `<section class="cfg-entry"><div class="cfg-list-head"><span class="mono">${esc(id)}</span><button type="button" class="btn danger" data-config-act="metadata-remove" data-name="${esc(id)}">Remove override</button></div>
        <div class="cfg-grid">${configField([...path, 'context_window'], 'Context tokens', { type: 'number', min: 1, nullable: true })}${configField([...path, 'max_output_tokens'], 'Output tokens', { type: 'number', min: 1, nullable: true })}
        ${configChoice([...path, 'input_modalities'], 'Image input', [[null, 'From provider'], [['text', 'image'], 'Supported'], [['text'], 'Text only']], 'Other input modalities can be set in config.yaml.')}
        ${configChoice([...path, 'tool_calling'], 'Tool calls', [[null, 'From provider'], [true, 'Supported'], [false, 'Unsupported']])}</div></section>`;
    }).join('')}</div>`;
}


function configNoticesHTML() {
  const list = S.config.ignored;
  return list.length ? `<p class="note">These are in the file but do nothing in Fusebox.</p><ul class="cfg-notices">${list.map((s) => `<li>${esc(s)}</li>`).join('')}</ul>`
    : '<p class="note">None. Every setting in the file is one Fusebox knows.</p>';
}

// The whole file, for settings the page doesn't cover.
const rawDirty = () => S.config.raw.text != null && S.config.raw.text !== S.config.raw.saved;

function editRaw(text) { S.config.raw.text = text; S.config.msg = null; configUpdateFoot(); }

function configFileHTML() {
  const c = S.config;
  return `<div class="line"><div class="cell2"><h3>Edit config.yaml as text</h3><p class="note">${S.private ? '' : `<span class="mono">${esc(home(c.path))}</span> · `}<span>Fusebox checks it before using it.</span></p></div>
      <button type="button" class="btn" data-config-act="reload"${c.busy ? ' disabled' : ''}>Read the file again</button></div>
    <p class="note warn" id="file-wait" hidden>Save or undo your other changes first.</p>${configYamlHTML()}`;
}

function configYamlHTML() {
  const c = S.config;
  const r = c.raw;
  if (S.private && !c.reveal) {
    return `<div class="line"><p class="note grow">The file holds your keys in plain text, so it stays hidden while emails and keys are.</p>
      <button type="button" class="btn" data-act="reveal-config">Show it</button></div>`;
  }
  if (r.text == null) {
    if (!r.failed) loadRawConfig();
    return r.failed ? `<p class="note err" role="alert">${esc(r.failed)}</p>` : `<div class="skel-rows" aria-busy="true" aria-label="Loading">${'<div class="skel"></div>'.repeat(4)}</div>`;
  }
  return `<label class="sr-only" for="cfg-yaml">config.yaml</label>
    <textarea id="cfg-yaml" class="editor" spellcheck="false" autocapitalize="off" autocomplete="off">${esc(r.text)}</textarea>`;
}

async function loadRawConfig() {
  const r = S.config.raw;
  if (r.loading) return;
  r.loading = true;
  try {
    const res = await api('/config');
    Object.assign(r, { text: res.text, saved: res.text, revision: res.revision });
  } catch (e) { r.failed = e.message; }
  r.loading = false;
  if (S.route === 'config' && S.config.raw === r) configRepaint();
}

// Where someone was in the settings file, for when it is drawn or read again under them.
let fileAt = null;
function leaveFile() {
  const ta = $('#cfg-yaml');
  if (ta?.isConnected) fileAt = { at: Date.now(), top: ta.scrollTop, left: ta.scrollLeft, caret: [ta.selectionStart, ta.selectionEnd], focused: document.activeElement === ta };
}
function backToFile() {
  const ta = $('#cfg-yaml');
  if (!ta?.isConnected || !fileAt) return;
  const { at, top, left, caret, focused } = fileAt;
  fileAt = null;
  if (Date.now() - at > 15000) return; // they went elsewhere in between
  if (focused && (!document.activeElement || document.activeElement === document.body)) { ta.focus({ preventScroll: true }); try { ta.setSelectionRange(...caret); } catch {} }
  Object.assign(ta, { scrollTop: top, scrollLeft: left });
}

// ------------------------------------------------------------ review before saving

// Lines of `before` and `after` as unchanged (' '), removed ('-') and added ('+').
function lineDiff(before, after) {
  const x = before.split('\n');
  const y = after.split('\n');
  let start = 0;
  while (start < x.length && start < y.length && x[start] === y[start]) start++;
  let ex = x.length;
  let ey = y.length;
  while (ex > start && ey > start && x[ex - 1] === y[ey - 1]) { ex--; ey--; }
  const a = x.slice(start, ex);
  const b = y.slice(start, ey);
  const mid = [];
  if (a.length * b.length > 4e6) {
    a.forEach((t) => mid.push(['-', t]));
    b.forEach((t) => mid.push(['+', t]));
  } else {
    // Longest common subsequence, from the end, then walked from the start.
    const lcs = Array.from({ length: a.length + 1 }, () => new Uint32Array(b.length + 1));
    for (let i = a.length - 1; i >= 0; i--) for (let j = b.length - 1; j >= 0; j--) {
      lcs[i][j] = a[i] === b[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
    }
    let i = 0;
    let j = 0;
    while (i < a.length || j < b.length) {
      if (i < a.length && j < b.length && a[i] === b[j]) { mid.push([' ', a[i]]); i++; j++; }
      else if (i < a.length && (j === b.length || lcs[i + 1][j] >= lcs[i][j + 1])) mid.push(['-', a[i++]]);
      else mid.push(['+', b[j++]]);
    }
  }
  return [...x.slice(0, start).map((t) => [' ', t]), ...mid, ...x.slice(ex).map((t) => [' ', t])];
}

// Changed lines with three lines around them; longer unchanged runs fold away.
function diffHTML(ops) {
  const near = ops.map((_, i) => ops.slice(Math.max(0, i - 3), i + 4).some(([t]) => t !== ' '));
  const out = [];
  for (let i = 0; i < ops.length; i++) {
    if (near[i]) { const [t, text] = ops[i]; out.push(`<span class="dl ${t === '+' ? 'add' : t === '-' ? 'del' : ''}"><b aria-hidden="true">${t}</b>${esc(text) || ' '}</span>`); continue; }
    let j = i;
    while (j < ops.length && !near[j]) j++;
    out.push(`<span class="dl fold">⋯ ${plural(j - i, 'unchanged line')}</span>`);
    i = j - 1;
  }
  return out.join('');
}

// The changes as lines of config.yaml. `notes` say what they mean when that isn't obvious
// (a restart, who gets in); `title` asks the question.
let reviewAsked = 0; // the last preview asked for; an older answer comes too late
function openReview(before, after, run, { returnFocus = '[data-config-act="save"]', notes = [], title = 'Save these changes?' } = {}) {
  const ops = lineDiff(before, after);
  S.config.review = { ops, run, returnFocus, notes, title, added: ops.filter(([t]) => t === '+').length, removed: ops.filter(([t]) => t === '-').length };
  render();
  $('[data-config-act="review-save"]')?.focus();
}

function closeReview() {
  const focus = S.config.review?.returnFocus || '[data-config-act="save"]';
  S.config.review = null;
  render();
  $(focus)?.focus();
}

async function confirmReview() {
  const review = S.config.review;
  if (!review) return;
  S.config.review = null;
  await review.run();
}

function configReviewHTML() {
  const r = S.config.review;
  if (!r) return '';
  const summary = r.added || r.removed ? [r.added && plural(r.added, 'line') + ' added', r.removed && plural(r.removed, 'line') + ' removed'].filter(Boolean).join(', ') : 'No change to the file';
  return `<div class="scrim light" data-config-act="review-cancel"></div>
    <div class="review" role="dialog" aria-modal="true" aria-labelledby="review-title">
      <div class="review-head"><h2 id="review-title">${esc(r.title)}</h2><span class="meta">${esc(summary)}</span></div>
      ${r.notes.length ? `<ul class="review-notes">${r.notes.map((n) => `<li>${esc(n)}</li>`).join('')}</ul>` : ''}
      <pre class="diff" tabindex="0" aria-label="Changes in config.yaml">${S.private ? '<span class="dl fold">Hidden while emails and keys are hidden.</span>' : diffHTML(r.ops)}</pre>
      <div class="review-foot"><button type="button" class="btn ghost" data-config-act="review-cancel">Keep editing</button><button type="button" class="btn primary" data-config-act="review-save">Save</button></div>
    </div>`;
}

// A sheet belongs to the page it was asked on: going anywhere else is "Keep editing".
window.addEventListener?.('hashchange', () => { reviewAsked++; S.config.review = null; });
document.addEventListener('keydown', (e) => {
  const sheet = S.config.review && $('.review');
  if (!sheet) return;
  if (e.key === 'Escape') { e.preventDefault(); e.stopImmediatePropagation(); closeReview(); } else if (e.key === 'Tab') trapFocus(e, sheet);
});

// Repaints the page after something that took a while. By then another page may be open,
// which only has the mark on the Settings tab to follow.
function configRepaint() {
  if (!CONFIG_PAGES.includes(S.route)) return configMarks();
  // Someone may be typing by then: go on in the same field, at the same place.
  const el = document.activeElement;
  const at = el && typeof focusSelector === 'function' ? focusSelector(el) : null;
  const caret = at && /^(INPUT|TEXTAREA)$/.test(el.tagName || '') && el.type !== 'number' ? [el.selectionStart, el.selectionEnd] : null;
  leaveFile();
  render();
  const now = at && (!document.activeElement || document.activeElement === document.body) ? $(at) : null;
  now?.focus({ preventScroll: true });
  if (now && caret?.[0] != null) try { now.setSelectionRange(...caret); } catch {}
  backToFile();
}

async function saveRawConfig() {
  const c = S.config;
  if (c.busy || c.review || !rawDirty()) return;
  openReview(c.raw.saved, c.raw.text, writeRawConfig, { title: 'Save the settings file?' });
}

async function writeRawConfig() {
  const c = S.config;
  const ta = $('#cfg-yaml');
  const pos = ta ? [ta.selectionStart, ta.scrollTop] : null;
  const [oldKey, text, raw] = [c.saved['management-key'], c.raw.text, c.raw];
  c.busy = true; c.msg = null; render();
  try {
    const res = await api('/config', { method: 'PUT', body: JSON.stringify({ text, revision: c.raw.revision }) });
    acceptConfig(await api('/config/settings'));
    Object.assign(c.raw, { text: raw.text, saved: text, revision: res.revision });
    keepDashboardKey(oldKey);
    configSaved(res);
    refreshAccounts();
  } catch (e) { configFailed(e); }
  c.busy = false; busyOver(); configRepaint();
  const ta2 = $('#cfg-yaml');
  if (ta2 && pos) { ta2.focus({ preventScroll: true }); ta2.selectionStart = ta2.selectionEnd = pos[0]; ta2.scrollTop = pos[1]; }
}

// ------------------------------------------------------------ what isn't saved yet

// Every changed setting: what it is called and the group it is in (none for those of the
// Models page). A changed key nothing here describes goes by its own name.
function changedSettings() {
  const changed = configChanges();
  if (!Object.keys(changed).length) return [];
  const out = [], seen = new Set();
  for (const g of SETTING_GROUPS) {
    for (const r of g.rows()) if (r.kind !== 'local' && Object.hasOwn(changed, r.path[0]) && !sameAsSaved(r.path)) { out.push({ label: r.label, group: g.id, row: r }); seen.add(r.path[0]); }
  }
  for (const [, name, field] of CONFIG_PROVIDERS) if (Object.hasOwn(changed, field)) { out.push({ label: `${name} keys`, group: 'keys' }); seen.add(field); }
  for (const key of Object.keys(changed)) if (!seen.has(key)) out.push({ label: MODEL_SETTINGS[key] || key, group: null });
  return out;
}

// The bar only shows while there is something to save or to say.
function configFootState() {
  const c = S.config;
  if (rawDirty()) return { dirty: true, file: true, msg: c.msg || { kind: '', text: 'The settings file has changes that aren’t saved' } };
  const n = changedSettings().length;
  const id = Object.keys(c.errors).find((k) => c.errors[k]);
  const row = id && SETTING_GROUPS.flatMap((g) => g.rows()).find((r) => configId(r.path) === id);
  const msg = id ? { kind: 'err', text: row ? `${row.label}: ${c.errors[id]}` : c.errors[id] } : c.msg || (n ? { kind: '', text: `${n} ${n === 1 ? 'change' : 'changes'} not saved` } : null);
  return { dirty: n > 0, msg };
}

function configFootHTML() {
  const c = S.config;
  const f = configFootState();
  const off = c.busy || c.reading ? ' disabled' : '';
  if (c.reloadConfirm) {
    return `<span class="msg" role="alert">Reading the file again drops your unsaved changes.</span><span class="grow"></span>
      <button class="btn" type="button" data-config-act="cancel-reload">Keep editing</button><button class="btn danger" type="button" data-config-act="confirm-reload">Read it and drop them</button>`;
  }
  if (!f.msg) return '';
  return `<span class="msg ${f.msg.kind}" role="status">${f.msg.lines ? f.msg.lines.map((l) => `<span>${esc(l)}</span>`).join(' ') : esc(f.msg.server ? privateError(f.msg.text) : f.msg.text)}</span><span class="grow"></span>
    ${f.msg.reload ? `<button type="button" class="btn" data-config-act="reload"${off}>Read the file again</button>` : ''}
    ${f.dirty ? `<button type="button" class="linkbtn" data-config-act="changes"${off}>See changes</button><button type="button" class="btn" data-config-act="discard"${off}>Undo</button>
    <button type="button" class="btn primary" data-config-act="save" title="${MOD}S"${off}>${c.busy ? 'Saving…' : 'Save'}</button>`
      : '<button type="button" class="btn" data-config-act="dismiss">OK</button>'}`;
}

// The pages that hold settings. Each wraps its controls in `<form id="config-form">` and
// ends with configEndHTML(): the save bar and the review sheet. render() binds the form.
const CONFIG_PAGES = ['config', 'clients', 'models'];
const configEndHTML = () => `<div class="cfg-foot" id="config-foot" aria-live="polite"${configFootState().msg || S.config.reloadConfirm ? '' : ' hidden'}>${configFootHTML()}</div>
    ${configReviewHTML()}`;

function configSay(kind, text, more = {}) {
  S.config.msg = text ? { kind, text, ...more } : null;
  configUpdateFoot();
}

// The bar, the marks on folded groups and on the Settings tab, and which half of the page
// can be used, after any edit.
function configUpdateFoot() {
  const foot = $('#config-foot');
  if (foot) { foot.innerHTML = configFootHTML(); foot.hidden = !foot.innerHTML.trim(); }
  configMarks();
}

function configMarks() {
  S.config.clash = clashes(); // one that was settled by hand is over
  const changed = changedSettings();
  const file = rawDirty();
  for (const el of $$('[data-unsaved-in]')) {
    const n = el.dataset.unsavedIn === 'file' ? Number(file) : changed.filter((x) => x.group === el.dataset.unsavedIn).length;
    el.textContent = n ? 'Not saved' : '';
  }
  // The form or the file: the other one waits. On Models everything waits for the file.
  for (const el of $$('#settings-list .set')) {
    const isFile = el.dataset.setting === 'yaml';
    el.inert = isFile ? false : file;
    if (isFile) { const ta = $('#cfg-yaml'), wait = $('#file-wait'); if (ta) ta.readOnly = changed.length > 0; if (wait) wait.hidden = !changed.length; }
  }
  // While the file is read again on request nothing can be typed that its answer would wipe.
  const form = $('#config-form');
  if (form) form.inert = !!S.config.reading || (S.route === 'models' && file);
  for (const tab of $$('.tabs [data-tab="config"], .mtabs [data-tab="config"]')) {
    const on = file || changed.length > 0;
    let mark = tab.querySelector('.unsaved-mark');
    if (on && !mark) { mark = document.createElement('b'); mark.className = 'unsaved-mark'; mark.innerHTML = '<span class="sr-only">Unsaved changes</span>'; tab.append(mark); } else if (!on) mark?.remove();
  }
}

// The settings as the server has them now. Edits on this page are gone after this:
// takeSettings puts them back on top.
function acceptConfig(result) {
  const c = S.config;
  Object.assign(c, { values: result.values, saved: configClone(result.values), defaults: result.defaults, revision: result.revision,
    path: result.path, ignored: result.ignored || [], restart_fields: result.restart_fields || [], errors: {}, secrets: {}, reloadConfirm: false,
    raw: { text: null, saved: null, revision: '', loading: false } });
}

// `quiet` keeps what is shown until the new settings are there, and every edit. Whoever asks
// while they are on their way waits for the same answer; only a reload asked for by hand,
// which drops the edits, comes after a quiet read.
let configLoading = null, configQuiet = false;
function loadConfig(quiet = false) {
  if (configLoading) return configQuiet && !quiet ? configLoading.then(() => loadConfig()) : configLoading;
  if (S.config.loading || S.config.busy) return Promise.resolve();
  configQuiet = quiet;
  return (configLoading = readConfig(quiet).finally(() => { configLoading = null; }));
}
async function readConfig(quiet) {
  const c = S.config;
  c.loading = true;
  if (!quiet) { Object.assign(c, { msg: null, reading: true, reloadConfirm: false }); configUpdateFoot(); }
  try {
    const now = await api('/config/settings');
    if (quiet) takeSettings(now); else { acceptConfig(now); c.clash = []; }
    if (c.opens['adv:reach']) loadClientIdentities();
  } catch (e) { if (!quiet) c.msg = { kind: 'err', text: e.message, server: true }; }
  Object.assign(c, { loading: false, reading: false });
  settleDrafts();
  if (quiet && S.route === 'clients') clientsChanged(); else configRepaint();
  // A form that is open already keeps what is being typed in it.
  if (['client', 'new-client'].includes(S.side?.kind)) { if ($('#side-body form')) renderSide(); else clientSidePaint(); }
}

// Reads the settings again if someone else saved them since, keeping every edit here. For
// what shows saved settings while it stays open (loadClientUsage asks each time).
async function refreshSettings() {
  const c = S.config;
  const at = c.revision;
  const still = () => c.values && c.revision === at && !c.busy && !c.loading;
  if (!still()) return;
  const now = await api('/config/settings').catch(() => null);
  if (!now || now.revision === at || !still()) return;
  takeSettings(now);
  settleDrafts();
  if (S.route === 'config' || S.route === 'models') configRepaint(); else configMarks();
  if (S.side?.kind === 'client') renderSide();
}

function configError(path, message) {
  const id = configId(path);
  if (message) S.config.errors[id] = message; else delete S.config.errors[id];
  const field = document.getElementById(id);
  if (field) { if (message) field.setAttribute('aria-invalid', 'true'); else field.removeAttribute('aria-invalid'); }
  const text = document.querySelector(`[data-error-for="${CSS.escape(id)}"]`);
  if (text) text.textContent = message || '';
}

function configValidate() {
  const c = S.config;
  c.errors = {};
  const invalidPaths = [];
  const invalid = (path, message) => { invalidPaths.push(path); configError(path, message); };
  const v = c.values;
  const changed = configChanges();
  for (const input of document.querySelectorAll('[data-header-path]')) {
    if (!input.checkValidity()) invalid([...JSON.parse(input.dataset.headerPath), Number(input.dataset.headerIndex), 'key'], input.validationMessage);
  }
  // Numbers by the range the setting itself names.
  for (const r of SETTING_GROUPS.flatMap((g) => settingRows(g))) {
    if (r.kind === 'number' && !r.disabled && r.path[0] in changed && !configEqual(configGet(r.path), configGet(r.path, c.saved))) {
      const n = configGet(r.path);
      const [min, max] = [r.min || 0, r.max ?? Infinity].map((x) => (r.scale ? Number((x / r.scale).toPrecision(3)) : x));
      const range = min > 0 && min < 0.01 ? `Enter a number above 0, at most ${max}.` : `Enter a number from ${min} to ${max}.`;
      if (!Number.isInteger(n) || n < (r.min || 0) || n > (r.max ?? Infinity)) invalid(r.path, max === Infinity ? `Enter ${min === 0 ? 'a number, 0 or more' : `${min} or more`}.` : range);
    } else if (r.kind === 'text' && r.required && r.path[0] in changed && r.path[0] !== 'window-starter' && !String(configGet(r.path) ?? '').trim()) invalid(r.path, 'Fill this in.');
  }
  if ('host' in changed && v.host) {
    let valid = false;
    if (v.host.includes(':')) { try { valid = !!new URL(`http://[${v.host}]/`).hostname; } catch {} }
    else { const parts = v.host.split('.'); valid = parts.length === 4 && parts.every((p) => /^(0|[1-9]\d{0,2})$/.test(p) && Number(p) <= 255); }
    if (!valid) invalid(['host'], 'Enter an IPv4 or IPv6 address.');
  }
  if ('banked-reset-policy' in changed && v['banked-reset-policy']['auto-redeem'] && !v['banked-reset-policy']['expiry-priority-hours']) invalid(['banked-reset-policy', 'expiry-priority-hours'], 'Enter 1 or more: resets are used automatically.');
  if ('window-starter' in changed) {
    const p = v['window-starter'];
    if (!/^claude-[a-zA-Z0-9._-]+$/.test(p.model || '')) invalid(['window-starter', 'model'], 'Enter a Claude model’s own name, without options or a prefix.');
    try { new Intl.DateTimeFormat('en', { timeZone: p.timezone }).format(); } catch { invalid(['window-starter', 'timezone'], 'Enter a time zone, such as Europe/Amsterdam.'); }
    if (!p.weekdays?.length) invalid(['window-starter', 'weekdays'], 'Choose at least one working day.');
    if (!/^([01]\d|2[0-3]):[0-5]\d$/.test(p.start || '')) invalid(['window-starter', 'start'], 'Enter a 24-hour time, such as 09:00.');
    else if (p.start === p.end) invalid(['window-starter', 'start'], 'Enter a start time different from the end time.');
    if (!/^([01]\d|2[0-3]):[0-5]\d$/.test(p.end || '')) invalid(['window-starter', 'end'], 'Enter a 24-hour time, such as 17:00.');
  }
  if ('model-groups' in changed) {
    for (const [name, g] of Object.entries(v['model-groups'] || {})) {
      if (!name || /\s/.test(name) || !groupModels(g).length) { invalid(['model-groups'], `Give the group ${name || 'without a name'} a name without spaces and at least one model.`); break; }
    }
  }
  const checkURL = (path, proxy = false, required = false) => {
    const value = configGet(path);
    if (!value) { if (required) invalid(path, 'Enter its address.'); return; }
    // CLIProxyAPI's spelling for "no proxy, not even the default one".
    if (proxy && ['direct', 'none'].includes(value.trim())) return;
    try { const u = new URL(value); if (!u.hostname || !(proxy ? ['http:', 'https:', 'socks5:', 'socks5h:'] : ['http:', 'https:']).includes(u.protocol)) throw new Error(); }
    catch { invalid(path, proxy ? 'Use a complete HTTP, HTTPS or SOCKS5 URL.' : 'Use a complete HTTP or HTTPS URL.'); }
  };
  if ('tls' in changed && v.tls.enable) {
    if (!v.tls.cert?.trim()) invalid(['tls', 'cert'], 'Enter a certificate path.');
    if (!v.tls.key?.trim()) invalid(['tls', 'key'], 'Enter a private key path.');
  }
  if ('proxy-url' in changed) checkURL(['proxy-url'], true);
  for (const [provider, , field] of CONFIG_PROVIDERS) {
    if (!(field in changed)) continue;
    (v[field] || []).forEach((entry, i) => {
      const path = [field, i];
      if (provider === 'compat') {
        if (!entry.name?.trim()) invalid([...path, 'name'], 'Enter a provider name.');
        (entry['api-keys'] || []).forEach((key, j) => { if (!key.trim()) invalid([...path, 'api-keys', j], 'Enter an API key or remove this row.'); });
      } else if (!entry['api-key']?.trim()) invalid([...path, 'api-key'], 'Enter an API key.');
      checkURL([...path, 'base-url'], false, provider === 'compat');
      checkURL([...path, 'proxy-url'], true);
      (entry.models || []).forEach((model, j) => { if (!model.name?.trim()) invalid([...path, 'models', j, 'name'], 'Enter an upstream model name.'); });
      (entry['excluded-models'] || []).forEach((pattern, j) => { if (!pattern.trim()) invalid([...path, 'excluded-models', j], 'Enter a model pattern or remove this row.'); });
      for (const [name, value] of Object.entries(entry.headers || {})) {
        if (!/^[!#$%&'*+.^_`|~\w-]+$/.test(name) || /[\r\n]/.test(value)) invalid([...path, 'headers', name], 'Use a valid HTTP header name and value.');
      }
    });
  }
  if ('oauth-model-alias' in changed) for (const [provider, aliases] of Object.entries(v['oauth-model-alias'] || {})) aliases.forEach((alias, i) => {
    for (const key of ['name', 'alias']) if (!alias[key]?.trim()) invalid(['oauth-model-alias', provider, i, key], `Enter ${key === 'name' ? 'an upstream model name' : 'an alias'}.`);
  });
  if ('oauth-excluded-models' in changed) for (const [provider, patterns] of Object.entries(v['oauth-excluded-models'] || {})) patterns.forEach((pattern, i) => {
    if (!pattern.trim()) invalid(['oauth-excluded-models', provider, i], 'Enter a model pattern or remove this row.');
  });
  if ('extra-models' in changed) for (const [provider, models] of Object.entries(v['extra-models'] || {})) models.forEach((model, i) => {
    if (!/^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$/.test(model.trim())) invalid(['extra-models', provider, i], 'Enter a model id like claude-opus-6, or remove this row.');
  });
  if (Object.keys(c.errors).length) { configShowError(invalidPaths[0]); return false; }
  return true;
}

// Goes to the setting that can't be saved as it is, whatever page or fold it is in.
function configShowError(path) {
  const c = S.config;
  const id = configId(path);
  const onModels = path[0] in MODEL_SETTINGS;
  if (path[0] === 'oauth-model-alias' || path[0] === 'oauth-excluded-models' || path[0] === 'extra-models') c.oauthProvider = path[1];
  const provider = CONFIG_PROVIDERS.find(([, , field]) => path[0] === field);
  if (provider) {
    c.provider = provider[0];
    c.opens[`${provider[2]}:${path[1]}`] = c.opens[`${provider[2]}:${path[1]}:advanced`] = true;
  }
  const group = provider ? settingGroup('keys') : SETTING_GROUPS.find((g) => settingRows(g).some((r) => configId(r.path) === id || r.path[0] === path[0]));
  if (!onModels) c.q = '';
  if (group?.note) c.opens[`adv:${group.id}`] = true;
  const go = () => { const el = document.getElementById(id); el?.scrollIntoView({ block: 'center' }); el?.focus({ preventScroll: true }); };
  const page = onModels ? 'models' : 'config';
  if (S.route !== page) { location.hash = PAGE_HASH[page]; return setTimeout(go, 100); }
  render(); go();
}

// Someone else may save between your edit and your save: another tab, another tool. Their
// change is never written over unseen. Every save names the revision it was made against and
// the server refuses it (409) once the file moved on; then the newer settings are taken in,
// and what you changed is put on top part by part (mergeEdits). Where both changed the same
// thing yours stays on the page, unsaved, and you are told (clash): saving again is a choice.

// `mine` and `theirs` both started as `base`. `clash` collects the places both changed.
function mergeEdits(base, mine, theirs, path, clash) {
  if (configEqual(mine, base)) return theirs;
  if (configEqual(theirs, base) || configEqual(mine, theirs)) return mine;
  if (isMap(base) && isMap(mine) && isMap(theirs)) {
    const out = {};
    for (const key of new Set([...Object.keys(theirs), ...Object.keys(mine)])) {
      const value = mergeEdits(base[key], mine[key], theirs[key], [...path, key], clash);
      if (value !== undefined) Object.defineProperty(out, key, { value, writable: true, enumerable: true, configurable: true });
    }
    return out;
  }
  clash.push(path);
  return mine;
}

// Takes in newer settings and puts the edits that aren't saved yet back on top. For a save's
// own answer `sent` holds what the settings it is about were here as it left: what was typed
// since is a new edit on top of the saved one.
function takeSettings(result, sent = {}) {
  const c = S.config;
  const { saved, values, secrets, errors } = c;
  const raw = rawDirty() ? c.raw : null;
  const clash = clashes().filter((path) => !Object.hasOwn(sent, path[0]));
  const edits = [...new Set([...Object.keys(configChanges()), ...Object.keys(sent)])].filter((key) => !Object.hasOwn(sent, key) || !configEqual(values[key], sent[key]));
  acceptConfig(result);
  for (const key of edits) {
    const own = Object.hasOwn(sent, key);
    const value = mergeEdits(own ? sent[key] : saved[key], values[key], result.values[key], [key], own ? [] : clash);
    if (value === undefined) delete c.values[key]; else configSet([key], configClone(value));
  }
  c.clash = clash;
  if (edits.length) Object.assign(c, { secrets, errors });
  if (raw) c.raw = raw;
}

// The places both sides changed that are still unsaved here, and what they are called.
const clashes = () => (S.config.clash || []).filter((path) => !sameAsSaved(path));
function clashName(path) {
  const key = path.join('.');
  const row = SETTING_GROUPS.flatMap((g) => g.rows()).find((r) => key === r.key || key.startsWith(`${r.key}.`) || r.key.startsWith(`${key}.`));
  const provider = CONFIG_PROVIDERS.find(([, , field]) => field === path[0]);
  return row ? row.label : provider ? `${provider[1]} keys` : MODEL_SETTINGS[path[0]] || key;
}
const clashLines = (paths) => [...new Set(paths.map(clashName))].map((name) => `“${name}” was changed somewhere else too.`);
class ClashError extends Error {
  // A line is a text, or { field, now } for a value that hides with names (clientLine).
  constructor(lines, other = false) { super(lines.filter((l) => typeof l === 'string').join(' ')); Object.assign(this, { lines, other }); }
}

// What a save of these settings sends: the edits as they are by then. A clash stops it once.
function editsOf(keys, told = false) {
  return () => {
    const paths = told ? [] : clashes().filter((path) => keys.includes(path[0]));
    if (paths.length) {
      S.config.clash = clashes().filter((path) => !paths.includes(path));
      throw new ClashError([...clashLines(paths), 'Save again to use yours, or undo to keep theirs.']);
    }
    const changes = configChanges();
    return Object.fromEntries(keys.filter((key) => Object.hasOwn(changes, key)).map((key) => [key, onlyChanged(changes[key], S.config.saved[key], S.config.defaults?.[key])]));
  };
}

// Sends what `make` gives. When the file moved on, `make` is asked again with the newer
// settings taken in; it throws when they changed the very thing this save is about.
async function patchSettings(make, more = {}) {
  const send = () => { const changes = make(); return api('/config/settings', { method: 'PATCH', body: JSON.stringify({ revision: S.config.revision, changes, ...more }) }); };
  try { return await send(); } catch (e) {
    if (e.status !== 409) throw e;
    takeSettings(await api('/config/settings'));
    return send();
  }
}

// Edits to other settings that aren't saved yet stay as they are.
async function configPatch(make) {
  let sent = {};
  const result = await patchSettings(() => {
    const changes = make();
    sent = configClone(Object.fromEntries(Object.keys(changes).map((key) => [key, S.config.values[key]])));
    return changes;
  });
  takeSettings(result, sent);
  // The setup texts read the keys from the overview; keep them current until it refreshes.
  Object.assign(S.overview, { client_keys: result.values['api-keys'] || [], named_clients: (result.values['named-clients'] || []).length });
  return result;
}

// What a save says: a plain "Saved" in passing, or in the bar what is worth reading.
function configSaved(result) {
  const text = [result.restart_required ? 'Saved. Restart Fusebox to use every change.' : '',
    result.rewritten ? 'The layout of config.yaml couldn’t be kept, so its comments are gone. The original is in config.yaml.bak.' : ''].filter(Boolean).join(' ');
  S.config.msg = text ? { kind: 'ok', text } : null;
  if (!text) toast('Saved');
}
function configFailed(e) { S.config.msg = { kind: 'err', text: e.message, lines: e.lines, server: !e.lines, reload: e.status === 409 }; }

// A changed dashboard key must also open the dashboard for this browser's next request.
function keepDashboardKey(old) {
  const key = S.config.saved['management-key'];
  if (old === key) return;
  S.key = key;
  if (key) store.set('key', key); else store.del('key');
  ws?.close();
}

// What a change means when that isn't plain from the setting itself: a restart, or who gets
// in. Such changes are looked at once more before they are saved.
function configConsequences(changes) {
  const v = S.config.values, was = S.config.saved;
  const moved = 'host' in changes || 'port' in changes || ('tls' in changes && v.tls?.enable !== was.tls?.enable);
  const away = !dashboardIsLocal();
  const notes = [];
  if (moved) notes.push('After a restart, this dashboard and all your tools need the new address.');
  else if ('tls' in changes || 'debug' in changes || 'log-format' in changes) notes.push('It takes effect after you restart Fusebox.');
  if ('management-key' in changes) {
    notes.push(v['management-key'] ? 'Other browsers and tools that use the dashboard have to enter the new key. This browser stays signed in.'
      : 'Without a dashboard key, the dashboard only opens on the computer Fusebox runs on.');
    if (!v['management-key'] && away) notes.push('You are on another computer now, so you will be locked out.');
  }
  if ('management-allow-remote' in changes) {
    notes.push(v['management-allow-remote'] === false ? 'The dashboard will only open on the computer Fusebox runs on.' : 'Anyone with the dashboard key can open the dashboard from another computer.');
    if (v['management-allow-remote'] === false && away) notes.push('You are on another computer now, so you will be locked out.');
  }
  if ('auth-dir' in changes) notes.push('Accounts whose sign-ins aren’t in the new folder disappear from Fusebox.');
  return [...new Set(notes)];
}

async function saveConfig() {
  const c = S.config;
  if (c.reading) return;
  if (rawDirty()) return saveRawConfig();
  if (c.busy || c.review || !configDirty() || !configValidate()) return;
  const notes = configConsequences(configChanges());
  if (notes.length) return reviewConfig(notes);
  return commitConfig(Object.keys(configChanges()));
}

// The changes as lines of the file, before saving or just to see them.
async function reviewConfig(notes = configConsequences(configChanges()), returnFocus = '[data-config-act="save"]') {
  const c = S.config;
  if (c.busy || c.reading || c.review) return;
  if (rawDirty()) return openReview(c.raw.saved, c.raw.text, writeRawConfig, { returnFocus, title: 'Save the settings file?' });
  if (!configDirty() || !configValidate()) return;
  const keys = Object.keys(configChanges());
  // The sheet shows theirs beside yours, so it is also the answer to a clash.
  const told = clashes().length ? clashLines(clashes()) : [];
  c.clash = [];
  const asked = ++reviewAsked;
  c.busy = true; c.msg = null; render();
  try {
    let shown;
    const make = editsOf(keys, !!told.length);
    const preview = await patchSettings(() => { shown = JSON.stringify(configChanges()); return make(); }, { dry_run: true });
    c.busy = false; busyOver();
    if (asked !== reviewAsked) return configRepaint();
    // Something was typed meanwhile, so this isn't what a save would write any more.
    if (shown !== JSON.stringify(configChanges())) return reviewConfig(undefined, returnFocus);
    openReview(preview.before, preview.after, () => commitConfig(keys), { returnFocus, notes: [...told, ...notes] });
  } catch (e) { c.busy = false; busyOver(); configFailed(e); configRepaint(); }
}

// A save disables what it is about for a moment, and with it whatever had the focus.
function holdFocus() {
  const el = document.activeElement;
  const at = el && typeof focusSelector === 'function' ? focusSelector(el) : null;
  return () => { if (at && (!document.activeElement || document.activeElement === document.body)) $(at)?.focus({ preventScroll: true }); };
}

async function commitConfig(keys) {
  const c = S.config;
  const back = holdFocus();
  const oldKey = c.saved['management-key'];
  c.busy = true; c.msg = null; render();
  try {
    const result = await configPatch(editsOf(keys));
    configSaved(result);
    keepDashboardKey(oldKey);
    refreshAccounts();
  } catch (e) { configFailed(e); }
  c.busy = false; busyOver(); configRepaint(); back();
}

function discardConfig() {
  const c = S.config;
  if (c.busy || c.reading) return;
  if (rawDirty()) Object.assign(c.raw, { text: c.raw.saved });
  else Object.assign(c, { values: configClone(c.saved), secrets: {} });
  Object.assign(c, { errors: {}, msg: null, reloadConfirm: false, clash: [] });
  render();
}

function bindConfig() {
  const form = $('#config-form');
  configMarks();
  if (!form) return;
  settingsArrive();
  // On the form, which stays: a fold or a search draws the text area anew.
  form.addEventListener('keydown', (e) => {
    if (e.target.id !== 'cfg-yaml' || e.key !== 'Tab' || e.shiftKey || e.target.readOnly) return;
    e.preventDefault();
    e.target.setRangeText('  ', e.target.selectionStart, e.target.selectionEnd, 'end');
    editRaw(e.target.value);
  });
  form.addEventListener('submit', (e) => { e.preventDefault(); saveConfig(); });
  form.addEventListener('input', (e) => {
    if (e.target.id === 'cfg-yaml') return editRaw(e.target.value);
    const input = e.target.closest('[data-cfg]');
    if (!input) return;
    const path = JSON.parse(input.dataset.cfg);
    let value = input.type === 'number' ? (input.value === '' ? null : Number(input.value)) : input.value;
    if (input.dataset.scale && value != null) value = Math.round(value * Number(input.dataset.scale));
    if (input.dataset.nullable && value === '') value = null;
    if (input.dataset.secret) S.config.secrets[JSON.stringify(path)] = true;
    configSet(path, value);
    configError(path, ''); S.config.msg = null;
    configUpdateFoot();
  });
  const updateHeaderName = (e) => {
    const input = e.target.closest('[data-header-path]');
    if (input) {
      const path = JSON.parse(input.dataset.headerPath);
      const headers = configGet(path);
      const old = input.dataset.headerKey;
      const name = input.value.trim();
      if (!name || (name !== old && Object.hasOwn(headers, name))) {
        input.setCustomValidity('Use a unique, nonempty header name.');
        if (e.type === 'change') input.reportValidity();
        return;
      }
      input.setCustomValidity('');
      if (old !== name) {
        Object.defineProperty(headers, name, { value: headers[old], writable: true, enumerable: true, configurable: true });
        delete headers[old];
        const row = input.closest('.cfg-row');
        const valueInput = row.querySelector('[data-cfg]');
        const oldId = valueInput.id;
        valueInput.dataset.cfg = JSON.stringify([...path, name]);
        valueInput.id = configId([...path, name]);
        row.querySelector(`label[for="${CSS.escape(oldId)}"]`).htmlFor = valueInput.id;
        row.querySelector(`label[for="${CSS.escape(valueInput.id)}"]`).textContent = `${name} value`;
        row.querySelector('[data-error-for]').dataset.errorFor = valueInput.id;
        row.querySelector('[data-error-for]').id = `${valueInput.id}-error`;
        valueInput.setAttribute('aria-describedby', `${valueInput.id}-error`);
        row.querySelector('[data-config-act="remove-header"]').dataset.key = name;
        input.dataset.headerKey = name;
      }
      S.config.msg = null; configUpdateFoot();
    }
  };
  form.addEventListener('input', updateHeaderName);
  form.addEventListener('change', updateHeaderName);
  form.addEventListener('toggle', (e) => {
    const id = e.target.dataset.cfgOpen;
    if (!id || !!S.config.opens[id] === e.target.open) return;
    S.config.opens[id] = e.target.open;
    if (id.startsWith('adv:')) openSettingsFold(id.slice(4), e.target);
  }, true);
}

// Draws a folded group as it opens, and drops it again as it closes.
function openSettingsFold(id, el) {
  $('.adv-body', el).innerHTML = el.open ? settingRows(settingGroup(id)).map(settingHTML).join('') : '';
  if (el.open && id === 'reach' && !S.config.identities) loadClientIdentities();
  configMarks();
}

document.addEventListener('input', (e) => {
  if (e.target.id !== 'settings-q') return;
  S.config.q = e.target.value;
  S.config.hit = null;
  patch('settings-list', settingsListHTML);
  configMarks();
});

document.addEventListener('keydown', (e) => {
  if ($('#config-form') && CONFIG_PAGES.includes(S.route) && (e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's') { e.preventDefault(); saveConfig(); }
});

document.addEventListener('click', (e) => {
  const button = e.target.closest('[data-config-act]');
  if (!button || S.config.busy) return;
  const c = S.config;
  const act = button.dataset.configAct;
  const path = button.dataset.path ? JSON.parse(button.dataset.path) : null;
  if (act === 'identity-reload') return loadClientIdentities();
  if (act === 'identity-reset') return resetClientIdentities();
  if (act === 'save') return saveConfig();
  if (act === 'discard') return discardConfig();
  if (act === 'changes') return reviewConfig(undefined, '[data-config-act="changes"]');
  if (act === 'dismiss') return configSay('', '');
  if (act.startsWith('look-')) return lookAction(act, button.dataset.section);
  if (act.startsWith('named-')) return namedAction(act, button.dataset.id, button);
  if (act === 'metadata-add' || act === 'metadata-remove') {
    const entries = { ...(configGet(['model-capabilities']) || {}) };
    if (act === 'metadata-add') {
      const id = $('#metadata-model')?.value;
      if (!id) return;
      Object.defineProperty(entries, id, { value: {}, enumerable: true, configurable: true, writable: true });
    } else delete entries[button.dataset.name];
    configSet(['model-capabilities'], entries);
    S.config.msg = null;
    return render();
  }
  if (act.startsWith('hook-')) return webhookAction(act, button.dataset.index);
  if (act === 'review-save') return confirmReview();
  if (act === 'review-cancel') return closeReview();
  if (act === 'reload') {
    if (configDirty() || rawDirty()) { c.reloadConfirm = true; configUpdateFoot(); return $('[data-config-act="cancel-reload"]')?.focus(); }
    return loadConfig();
  }
  if (act === 'confirm-reload') return loadConfig();
  if (act === 'cancel-reload') { c.reloadConfirm = false; configUpdateFoot(); return $('#config-foot [data-config-act="reload"], [data-config-act="reload"], [data-config-act="save"]')?.focus(); }
  if (act === 'provider') { c.provider = button.dataset.provider; render(); $(`[data-config-act="provider"][data-provider="${c.provider}"]`)?.focus(); return; }
  if (act === 'oauth-provider') { c.oauthProvider = button.dataset.provider; render(); $(`[data-config-act="oauth-provider"][data-provider="${CSS.escape(c.oauthProvider)}"]`)?.focus(); return; }
  if (act === 'choice') {
    configSet(path, JSON.parse(button.dataset.value)); c.msg = null; render();
    $(`[data-config-act="choice"][data-path="${CSS.escape(button.dataset.path)}"][data-value="${CSS.escape(button.dataset.value)}"]`)?.focus();
    return;
  }
  if (act === 'switch') {
    // What the switch shows, which is "on" for a setting that is on unless the file says otherwise.
    const on = button.getAttribute('aria-checked') !== 'true';
    const was = configGet(path, c.saved);
    const row = SETTING_GROUPS.flatMap((g) => g.rows()).find((r) => r.key === path.join('.'));
    const shows = (v) => (row?.value ? row.value(v) : !!v);
    // Back to what is saved, or off for one the file only names when it is on, is not writing it.
    const value = shows(was) === on ? was : !on && isMap(configGet(path.slice(0, -1), c.defaults)) && configGet(path, c.defaults) === undefined ? undefined : on;
    if (value === undefined) { const parent = configGet(path.slice(0, -1)); if (parent) delete parent[path.at(-1)]; } else configSet(path, value);
    c.msg = null; render(); document.getElementById(configId(path))?.focus(); return;
  }
  if (act === 'window-account' || act === 'window-day') {
    const key = act === 'window-account' ? 'accounts' : 'weekdays';
    const value = act === 'window-account' ? button.dataset.id : Number(button.dataset.day);
    const selected = configGet(['window-starter', key]) || [];
    const next = selected.includes(value) ? selected.filter((v) => v !== value) : [...selected, value];
    configSet(['window-starter', key], act === 'window-day' ? next.sort() : next);
    c.msg = null; render();
    const attr = act === 'window-account' ? 'data-id' : 'data-day';
    $(`[data-config-act="${act}"][${attr}="${CSS.escape(String(value))}"]`)?.focus();
    return;
  }
  if (act === 'reveal') {
    const input = document.getElementById(configId(path));
    const visible = input.type === 'password';
    input.type = visible ? 'text' : 'password'; input.value = configGet(path) || '';
    button.textContent = visible ? 'Hide' : 'Show'; button.setAttribute('aria-label', `${visible ? 'Hide' : 'Show'} key`);
    return;
  }
  if (act === 'clear-secret') { configSet(path, ''); c.secrets[JSON.stringify(path)] = true; }
  if (act === 'add-provider') {
    const [provider, , field] = CONFIG_PROVIDERS.find(([p]) => p === c.provider);
    const list = c.values[field];
    c.opens[`${field}:${list.length}`] = true;
    list.push(provider === 'compat' ? { name: '', 'base-url': '', 'api-keys': [], models: [], headers: {}, 'excluded-models': [], disabled: false }
      : { 'api-key': '', label: null, 'base-url': null, 'proxy-url': null, prefix: null, models: [], headers: {}, 'excluded-models': [] });
  }
  if (act === 'add-string' || act === 'add-alias') {
    const list = configGet(path) || [];
    list.push(act === 'add-string' ? '' : button.dataset.oauth ? { name: '', alias: '', fork: false } : { name: '', alias: null });
    configSet(path, list);
  }
  if (act === 'remove') {
    const parent = path.slice(0, -1); const index = path[path.length - 1];
    configGet(parent).splice(index, 1);
    c.secrets = {};
  }
  if (act === 'add-header') {
    const headers = configGet(path) || {};
    let key = 'X-Header'; let n = 2; while (Object.hasOwn(headers, key)) key = `X-Header-${n++}`;
    headers[key] = ''; configSet(path, headers);
  }
  if (act === 'remove-header') delete configGet(path)[button.dataset.key];
  c.msg = null; c.errors = {}; render();
  if (act.startsWith('add-')) {
    const inputs = formInputsForAddedRow(act, path);
    inputs?.focus();
  }
});

function formInputsForAddedRow(act, path) {
  if (act === 'add-provider') return $$('.cfg-provider[open]').at(-1)?.querySelector('input');
  if (path) {
    if (act === 'add-header') return document.querySelectorAll('[data-header-path]')[document.querySelectorAll('[data-header-path]').length - 1];
    const index = (configGet(path)?.length || 1) - 1;
    return document.getElementById(configId([...path, index, ...(act === 'add-alias' ? ['name'] : [])]));
  }
}
