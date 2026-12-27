// Runs the whole dashboard's code without a browser: every script index.html names, in its
// order, over a page of stand-in elements. `run(code)` evaluates in it; `now` fixes the clock.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const UI = path.join(__dirname, '../ui');
const scripts = [...fs.readFileSync(path.join(UI, 'index.html'), 'utf8').matchAll(/<script defer src="\/ui\/([\w.-]+)"/g)].map((m) => m[1]).filter((f) => !f.startsWith('i18n'));

function element() {
  const el = {
    innerHTML: '', outerHTML: '<svg></svg>', textContent: '', value: '', hidden: false, disabled: false, className: '', dataset: {}, children: [], attributes: {},
    style: { setProperty() {} }, classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    setAttribute(k, v) { el.attributes[k] = v; }, removeAttribute(k) { delete el.attributes[k]; }, getAttribute: (k) => el.attributes[k] ?? null, hasAttribute: (k) => k in el.attributes,
    toggleAttribute(k, on) { if (on ?? !(k in el.attributes)) el.attributes[k] = ''; else delete el.attributes[k]; },
    addEventListener() {}, removeEventListener() {}, append() {}, appendChild() {}, remove() {}, replaceWith() {}, focus() {}, click() {}, scrollIntoView() {}, close() {}, showModal() {},
    contains: () => false, closest: () => null, matches: () => false, querySelector: () => null, querySelectorAll: () => [], getBoundingClientRect: () => ({ left: 0, top: 0, bottom: 0, right: 0, width: 0, height: 0 }),
    content: { firstElementChild: null },
  };
  return el;
}

function dashboard({ now = null, saved = {}, api = {}, phone = false } = {}) {
  const kept = { ...saved };
  const calls = [];
  const byId = {};
  const clock = now == null ? null : { now: typeof now === 'string' ? Date.parse(now) : now };
  const FixedDate = clock ? class extends Date { constructor(...a) { if (a.length) super(...a); else super(clock.now); } static now() { return clock.now; } } : Date;
  const context = {
    console, URL, URLSearchParams, Intl, AbortController, Blob, TextDecoder, TextEncoder, structuredClone, Date: FixedDate,
    setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0, clearInterval() {}, requestAnimationFrame: () => 0, queueMicrotask,
    crypto: globalThis.crypto, CSS: { escape: (s) => String(s).replace(/["\\:.]/g, '\\$&') },
    localStorage: { getItem: (k) => (k in kept ? kept[k] : null), setItem: (k, v) => { kept[k] = String(v); }, removeItem: (k) => { delete kept[k]; } },
    location: { origin: 'http://127.0.0.1:8317', host: '127.0.0.1:8317', hostname: '127.0.0.1', protocol: 'http:', hash: '', href: 'http://127.0.0.1:8317/', reload() {} },
    history: { pushState(_, __, hash) { context.location.hash = hash; }, replaceState(_, __, hash) { context.location.hash = hash; } },
    navigator: { platform: 'Linux', userAgent: 'test', languages: ['en-GB'], maxTouchPoints: 0, clipboard: { writeText: async () => {} } },
    matchMedia: (q) => ({ matches: phone && /max-width/.test(q), addEventListener() {} }),
    getSelection: () => '', getComputedStyle: () => ({}), innerWidth: phone ? 390 : 1280, scrollTo() {},
    Notification: { permission: 'denied' }, WebSocket: class { close() {} }, addEventListener() {}, removeEventListener() {},
    fetch: async (url, options = {}) => {
      calls.push([options.method || 'GET', url, options.body ?? null]);
      const key = Object.keys(api).find((k) => url.startsWith(k));
      if (!key) return new Promise(() => {}); // an answer nobody waits for
      const body = typeof api[key] === 'function' ? api[key](url, options) : api[key];
      return { ok: true, status: 200, headers: { get: () => 'application/json' }, json: async () => body, text: async () => JSON.stringify(body) };
    },
  };
  context.document = Object.assign(element(), {
    documentElement: element(), body: element(), activeElement: null, hidden: false, visibilityState: 'visible', readyState: 'complete',
    createElement: element, getElementById: (id) => byId[id] || null, querySelector: () => element(), querySelectorAll: () => [],
  });
  context.window = context;
  context.self = context;
  context.globalThis = context;
  vm.createContext(context);
  for (const file of scripts) vm.runInContext(fs.readFileSync(path.join(UI, file), 'utf8'), context, { filename: `ui/${file}` });
  const raw = (code) => vm.runInContext(code, context);
  // Values cross back through JSON, so they compare like this realm's own.
  const run = (code) => { const v = raw(code); return v !== null && typeof v === 'object' ? JSON.parse(JSON.stringify(v)) : v; };
  return {
    context, calls, kept, run, raw,
    call: (fn, ...args) => run(`${fn}(${args.map((a) => JSON.stringify(a)).join(',')})`),
    set: (values) => { context.__v = JSON.parse(JSON.stringify(values)); raw('Object.assign(S, __v)'); },
    // Stands in for the element with this id, so partial repaints can be read back.
    element: (id) => (byId[id] ||= element()),
    at: (time) => { clock.now = typeof time === 'string' ? Date.parse(time) : time; },
  };
}

const text = (html) => String(html).replace(/<[^>]*>/g, ' ').replace(/&amp;/g, '&').replace(/&#39;/g, "'").replace(/&quot;/g, '"').replace(/\s+/g, ' ').trim();

module.exports = { dashboard, text };
