const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../ui/models.js'), 'utf8');
function between(start, end) {
  const at = source.indexOf(start), to = source.indexOf(end, at);
  assert.ok(at >= 0 && to > at, `models.js no longer has ${start} .. ${end}`);
  return source.slice(at, to);
}

test('model check messages distinguish pending checks, completed results and recent checks', async () => {
  const checkCode = between('async function checkModels(', 'async function removeModel(');
  const pending = 'Some accounts are still being checked; results will appear automatically.';
  for (const [reply, expected] of [
    [{ asked: 0, in_progress: 2, new: [] }, pending],
    [{ asked: 2, in_progress: 1, new: [] }, `Asked 2 accounts; nothing new. ${pending}`],
    [{ asked: 0, in_progress: 1, new: ['new-model'] }, `New: new-model. ${pending}`],
    [{ asked: 0, in_progress: 0, new: ['new-model'] }, 'New: new-model.'],
    [{ asked: 0, in_progress: 0, new: [] }, 'Every account was checked in the last 10 minutes.'],
    [{ asked: 1, new: [] }, 'Asked 1 account; nothing new.'],
  ]) {
    let refreshes = 0, patches = 0;
    const context = { S: { addModel: {} }, api: async () => reply, $: () => null,
      plural: (n, label) => `${n} ${label}${n === 1 ? '' : 's'}`,
      refreshAccounts: () => refreshes++, patchModelsPanel: () => patches++ };
    vm.createContext(context);
    vm.runInContext(checkCode, context);
    await vm.runInContext('checkModels({})', context);
    assert.equal(context.S.addModel.msg, expected);
    assert.equal(context.S.addModel.err, false);
    assert.equal(refreshes, 1);
    assert.equal(patches, 1);
  }
});

// models.js on its own, with the helpers it takes from the other files stubbed.
function page({ models = [], routes = {}, accounts = [], requests = [], config = null } = {}) {
  let routeReads = 0;
  const reading = new Proxy(routes, { get(target, key) { routeReads++; return target[key]; } });
  const context = {
    SIDES: {}, document: { addEventListener() {} }, URLSearchParams,
    S: { models, routes: { models: reading, groups: {} }, accounts, requests, modelUse: null, modelFilter: '', config: { values: config, saved: config, errors: {} } },
    accountById: (id) => accounts.find((a) => a.id === id),
    acctState: (a) => a.st || { cls: 'ready' }, canSignIn: () => true, dayTime: (t) => t,
    quotaOf: (w) => (w ? { remaining: w.left, cls: '' } : null), quotaPercent: (n) => `${n}%`, windowTitle: (w) => w.name, scopedTitle: (w) => `${w.model} ${w.name}`,
    covers: (w, id) => w.covers.some((p) => id.startsWith(p)), isErr: (r) => r.status >= 400 && r.status !== 499,
    CONFIG_PROVIDERS: [['gemini', 'Gemini', 'gemini-api-key'], ['compat', 'Compatible', 'openai-compatibility']],
  };
  vm.createContext(context);
  vm.runInContext(source, context);
  const run = (expr) => { const json = vm.runInContext(`JSON.stringify(${expr})`, context); return json === undefined ? undefined : JSON.parse(json); };
  return { run, context, reads: () => routeReads };
}
const text = (step, account) => { const { step: s, a, ...t } = page({ routes: { m: [step] }, accounts: [account] }).run('modelRoute("m")')[0]; return t.t; };

test('an account that is passed over says why, and is not counted among those that answer', () => {
  const a = { id: 'a' };
  const of = (step, extra = {}) => { const t = text({ account: 'a', upstream: 'm', ...step }, { ...a, ...extra }); return [t.text, t.cls, t.skip]; };
  assert.deepEqual(of({ state: 'signin' }), ['Signed out', 'err', true], 'held out until a sign-in, even when the account shows no error');
  assert.deepEqual(of({ state: 'disabled' }), ['Switched off', 'dim', true]);
  assert.deepEqual(of({ state: 'account_on_hold' }), ['On hold by Anthropic', 'err', true]);
  assert.deepEqual(of({ state: 'cooling', until: 'Sun 14:05' }), ['Paused until Sun 14:05', 'warn', true]);
  assert.deepEqual(of({ state: 'ready' }), ['Ready', '', false]);
  assert.deepEqual(of({ state: 'ready', fallback: true }), ['Only if the others can’t', '', false]);
  // Google's hold on an Antigravity account, by its kind.
  assert.deepEqual(of({ state: 'held' }), ['Suspended by Google', 'err', true]);
  assert.equal(of({ state: 'held' }, { st: { cls: 'error', hold: { kind: 'verify' } } })[0], 'Google asks to verify it');
  assert.deepEqual(of({ state: 'disabled' }, { watch: {} }), ['Only watched', 'dim', true]);
  // A pause for another model leaves this one alone; a failed request does too.
  assert.equal(of({ state: 'ready' }, { st: { cls: 'cooling', model: 'other' } })[2], false);
  assert.deepEqual(of({ state: 'ready' }, { st: { cls: 'error' } }), ['Its last request failed', 'warn', false]);
});

test('what is left is that of the limit that stops this model first', () => {
  const quota = { windows: [{ name: '5-hour', left: 40 }, { name: 'Weekly', left: 60 }, { name: 'weekly', model: 'fable', left: 5 }, { name: 'week', model: 'Claude & GPT', covers: ['gpt-'], left: 1 }] };
  const of = (upstream) => { const t = text({ account: 'a', upstream, state: 'ready' }, { id: 'a', quota }); return [t.text, t.sub]; };
  assert.deepEqual(of('claude-opus-5-6'), ['40% left', '5-hour']);
  assert.deepEqual(of('claude-fable-5-2'), ['5% left', 'fable weekly']);
  assert.deepEqual(of('gpt-6-sol'), ['1% left', 'Claude & GPT week']);
});

test('a model says who answers next, or the one thing that stops it', () => {
  const accounts = [{ id: 'one' }, { id: 'two' }, { id: 'off', disabled: true }];
  const p = page({ accounts, routes: {
    fine: [{ account: 'one', state: 'cooling', until: '2026-01-01T10:00Z' }, { account: 'two', state: 'ready', next: true }],
    paused: [{ account: 'one', state: 'cooling', until: '2026-01-01T12:00Z' }, { account: 'two', state: 'cooling', until: '2026-01-01T10:00Z' }],
    signin: [{ account: 'one', state: 'signin' }, { account: 'two', state: 'cooling', until: '2026-01-01T10:00Z' }],
    off: [{ account: 'off', state: 'disabled' }],
    gone: [{ account: 'missing', state: 'ready', next: true }],
  } });
  assert.equal(p.run('modelNow("fine").next.id'), 'two');
  assert.equal(p.run('modelNow("paused").short'), 'Paused until 2026-01-01T10:00Z', 'the first account back');
  assert.equal(p.run('modelNow("signin").signin.id'), 'one', 'a sign-in is something to do, so it comes before waiting');
  assert.equal(p.run('modelNow("off").short'), 'Its accounts are switched off');
  assert.equal(p.run('modelNow("gone").short'), 'No account has it', 'accounts that are gone don’t count');
});

test('versions are read from names of every maker', () => {
  const v = (id) => { const r = page().run(`modelVersion(${JSON.stringify(id)})`); return [r.line, r.version]; };
  assert.deepEqual(v('claude-opus-5-6'), ['claude-opus', 5.6]);
  assert.deepEqual(v('claude-haiku-4-5-20251001'), ['claude-haiku', 4.5]);
  assert.deepEqual(v('gpt-6.2-sol'), ['gpt-sol', 6.2]);
  assert.deepEqual(v('gemini-3.1-pro-preview'), ['gemini-pro', 3.1]);
  assert.deepEqual(v('grok-4.20-0309-reasoning'), ['grok-reasoning', 4.2]);
  assert.deepEqual(v('team/kimi-k3'), ['kimi-k', 3]);
});

test('models in use and the newest of each line come first; the rest waits behind a button', () => {
  const ids = ['claude-opus-5-5', 'claude-opus-5-6', 'claude-opus-4-8', 'claude-sonnet-5-6', 'claude-sonnet-4-6', 'claude-haiku-5-5', 'claude-haiku-4-5-20251001'];
  const split = (use, always = []) => page().run(`splitModels(${JSON.stringify(ids)}, { used: new Map(${JSON.stringify(use)}), always: (id) => ${JSON.stringify(always)}.includes(id) })`);
  assert.deepEqual(split([]).first, ['claude-opus-5-6', 'claude-sonnet-5-6', 'claude-haiku-5-5']);
  const used = split([['claude-opus-4-8', { calls: 9 }]], ['claude-sonnet-4-6']);
  assert.deepEqual(used.first, ['claude-opus-4-8', 'claude-opus-5-6', 'claude-sonnet-5-6', 'claude-haiku-5-5', 'claude-sonnet-4-6']);
  assert.deepEqual([...used.first, ...used.more].sort(), [...ids].sort(), 'every model is in one of the two');
});

test('a big catalogue reads each model’s route a fixed number of times', () => {
  const models = Array.from({ length: 400 }, (_, i) => ({ id: i < 200 ? `gpt-${i}.1-m` : `team/gpt-${i - 200}.1-m`, provider: 'codex', ...(i < 200 ? {} : { prefix: 'team' }) }));
  const accounts = Array.from({ length: 40 }, (_, i) => ({ id: `a${i}` }));
  const routes = Object.fromEntries(models.map((m) => [m.id, accounts.map((a, j) => ({ account: a.id, upstream: m.id, state: 'ready', next: j === 0 }))]));
  const p = page({ models, accounts, routes });
  const view = p.run('makerView(modelFamilies()[0], {}, "")');
  assert.equal(view.total, 200, 'the copies with a prefix are on the model itself');
  assert.equal(p.run('makerView(modelFamilies()[0], {}, "team/")').total, 200, 'and searching finds them');
  assert.ok(p.reads() <= models.length * 4, `route reads should scale with models, got ${p.reads()}`);
});

test('hiding a model makes a rule for each provider that has it, and showing it takes them all away', () => {
  const accounts = [{ id: 'max', provider: 'antigravity', kind: 'oauth' }, { id: 'key', provider: 'gemini', kind: 'api-key' }, { id: 'or', provider: 'openai-compat', kind: 'api-key', group: 'openrouter' }];
  const routes = { g: [{ account: 'max', upstream: 'gemini-4-neon' }, { account: 'key', upstream: 'gemini-4-neon' }, { account: 'or', upstream: 'google/gemini-4-neon' }] };
  const p = page({ accounts, routes, models: [{ id: 'g' }] });
  p.context.values = {
    'oauth-excluded-models': { claude: ['claude-opus-4-*'] },
    'gemini-api-key': [{ 'api-key': 'x' }, { 'api-key': 'y', 'excluded-models': ['GEMINI-4-neon'] }],
    'openai-compatibility': [{ name: 'openrouter' }, { name: 'ollama' }],
  };
  const hidden = p.run('(hideModel(values, "g"), hideModel(values, "g"), values)');
  assert.deepEqual(hidden['oauth-excluded-models'], { claude: ['claude-opus-4-*'], antigravity: ['gemini-4-neon'] });
  assert.deepEqual(hidden['gemini-api-key'].map((e) => e['excluded-models']), [['gemini-4-neon'], ['GEMINI-4-neon']], 'every key of the provider, without doubles');
  assert.deepEqual(hidden['openai-compatibility'].map((e) => e['excluded-models']), [['google/gemini-4-neon'], undefined], 'only the compatible provider that has it');
  const shown = p.run('(showModel(values, ["gemini-4-neon", "google/gemini-4-neon"]), values)');
  assert.deepEqual(shown['oauth-excluded-models'], { claude: ['claude-opus-4-*'] }, 'rules with a pattern stay');
  assert.deepEqual(shown['gemini-api-key'].map((e) => e['excluded-models']), [[], []]);
});

test('saving from a panel keeps what is typed elsewhere, and goes again when the file moved on', async () => {
  const p = page({ config: { routing: 'least-used', 'model-groups': {}, 'background-model': null } });
  const config = fs.readFileSync(path.join(__dirname, '../ui/config.js'), 'utf8');
  const cut = (start, end) => { const at = config.indexOf(start); return config.slice(at, config.indexOf(end, at)); };
  const { context } = p;
  let file = { routing: 'round-robin', 'model-groups': { old: ['a'] }, 'background-model': null }, revision = 2;
  const patches = [];
  Object.assign(context, {
    toast() {}, refreshModels() {}, rawDirty: () => false, configSavedText: () => '', renderSide() {},
    acceptConfig(r) { Object.assign(context.S.config, { values: r.values, saved: JSON.parse(JSON.stringify(r.values)), revision: r.revision }); },
    api: async (url, opts) => {
      if (opts) {
        const ask = JSON.parse(opts.body);
        patches.push(ask);
        if (ask.revision !== revision) throw Object.assign(new Error('The file changed'), { status: 409 });
        file = { ...file, ...ask.changes }; revision++;
      }
      return { values: JSON.parse(JSON.stringify(file)), revision };
    },
  });
  vm.runInContext(cut('const configClone', 'const configPath') + cut('function configChanges()', 'function configDirty()'), context);
  const { S } = context;
  Object.assign(S.config, { saved: { ...S.config.values }, revision: 1 });
  S.config.values = { ...S.config.values, 'background-model': 'typed, not saved' };
  assert.equal(await vm.runInContext('saveRule((v) => { v["model-groups"] = { ...v["model-groups"], best: ["b"] }; }, "Saved")', context), true);
  assert.equal(patches.length, 2, 'the first is refused, the second is for the newer file');
  assert.deepEqual(patches[1].changes, { 'model-groups': { old: ['a'], best: ['b'] } }, 'only this change, on top of the newer file');
  assert.equal(S.config.values['background-model'], 'typed, not saved');
  assert.equal(S.config.saved['background-model'], null);
  assert.equal(S.config.values.routing, 'round-robin', 'and the rest is the newer file’s');
});

test('a fallback needs a name of its own and a model', () => {
  const problem = (f) => page().run(`fallbackProblem(${JSON.stringify(f)}, ["fast", "best"])`);
  assert.equal(problem({ id: 'best', name: 'best', models: ['a'] }), '');
  assert.equal(problem({ id: '', name: 'fast', models: ['a'] }), 'Another fallback has that name.');
  assert.equal(problem({ id: '', name: 'my best', models: ['a'] }), 'Give it a name without spaces.');
  assert.equal(problem({ id: '', name: 'new', models: [] }), 'Add at least one model.');
});

test('correcting a model sets what is filled in, clears the rest and keeps what the form doesn’t show', () => {
  const fix = (fields, old) => page().run(`modelFixValue(${JSON.stringify(fields)}, ${JSON.stringify(old || {})})`);
  const none = { context_window: '', max_output_tokens: '', images: '', tools: '' };
  assert.equal(fix(none, { context_window: 5, tool_calling: true }), null, 'nothing filled in is no override');
  assert.deepEqual(fix({ ...none, context_window: '128000', images: 'yes', tools: 'no' }), { context_window: 128000, input_modalities: ['text', 'image'], tool_calling: false });
  assert.deepEqual(fix({ ...none, images: 'file' }, { input_modalities: ['text', 'audio'], reasoning_efforts: ['low'] }), { input_modalities: ['text', 'audio'], reasoning_efforts: ['low'] });
});
