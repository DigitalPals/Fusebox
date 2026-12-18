const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const app = fs.readFileSync(path.join(__dirname, '../ui/app.js'), 'utf8');
const at = app.indexOf('const MANAGE = {'), to = app.indexOf('// The renewal row, with a way', at);
assert.ok(at >= 0 && to > at);
const context = { esc: (v) => String(v), ICON: { external: '<svg></svg>' } };
vm.createContext(context);
vm.runInContext(`${app.slice(at, to)}\nthis.manageOf = manageOf; this.manageRowHTML = manageRowHTML;`, context);
const { manageOf, manageRowHTML } = context;

test('each account links to where its provider manages the plan or billing', () => {
  assert.equal(manageOf({ provider: 'claude', kind: 'oauth' })[0], 'https://claude.ai/settings/billing');
  assert.equal(manageOf({ provider: 'claude', kind: 'api-key' })[0], 'https://platform.claude.com/settings/billing');
  assert.equal(manageOf({ provider: 'codex', kind: 'oauth' })[0], 'https://chatgpt.com/#settings/Account');
  assert.equal(manageOf({ provider: 'codex', kind: 'api-key' })[0], 'https://platform.openai.com/settings/organization/billing/overview');
  assert.equal(manageOf({ provider: 'antigravity', kind: 'oauth' })[0], 'https://one.google.com/settings');
  assert.equal(manageOf({ provider: 'vertex', kind: 'service-account' })[0], 'https://console.cloud.google.com/billing');
});

test('API keys never get a subscription page, and unknown providers get no link', () => {
  assert.equal(manageOf({ provider: 'kimi', kind: 'api-key' }), null);
  assert.equal(manageOf({ provider: 'openai-compat', kind: 'api-key', group: 'openrouter' }), null);
  assert.equal(manageRowHTML({ provider: 'openai-compat', kind: 'api-key' }), '');
});

test('the row says Subscription for sign-ins and Billing for keys, and opens a new tab', () => {
  const sub = manageRowHTML({ provider: 'claude', kind: 'oauth' });
  assert.match(sub, /<span>Subscription<\/span>/);
  assert.match(sub, /target="_blank" rel="noopener noreferrer"/);
  assert.match(sub, />Manage on claude\.ai</);
  const key = manageRowHTML({ provider: 'codex', kind: 'api-key' });
  assert.match(key, /<span>Billing<\/span>/);
  assert.match(key, />platform\.openai\.com</);
});
