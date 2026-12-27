const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// Saving from the Models page while another window, or a tool, changes the same file.
const copy = (v) => JSON.parse(JSON.stringify(v));
const settle = async () => { for (let i = 0; i < 30; i++) await new Promise(setImmediate); };

// One settings file, as src/mgmt.rs serves it: a save names the revision it started from.
function settingsFile(values) {
  const file = {
    revision: 1, saves: [], hold: null,
    values: { 'named-clients': [], 'model-groups': {}, 'model-capabilities': {}, 'oauth-excluded-models': {}, 'extra-models': {}, 'background-model': null, ...values },
    change(edit) { edit(file.values); file.revision++; },
    async answer(url, options = {}) {
      if (url.startsWith('/api/models/added')) {
        const { provider, model } = JSON.parse(options.body);
        const all = file.values['extra-models'];
        file.change(() => { all[provider] = options.method === 'DELETE' ? (all[provider] || []).filter((m) => m !== model) : [...(all[provider] || []), model]; });
        return [200, { ok: true }];
      }
      if (!url.startsWith('/api/config/settings')) return null;
      if (options.method === 'PATCH') {
        const ask = JSON.parse(options.body);
        if (ask.revision !== file.revision) return [409, { error: 'The config changed since you opened it. Reload it before saving.' }];
        file.saves.push(ask.changes);
        file.change((v) => Object.assign(v, copy(ask.changes)));
      } else if (file.hold) await file.hold;
      return [200, { values: copy(file.values), defaults: {}, revision: file.revision, path: 'config.yaml', ignored: [], restart_fields: [] }];
    },
  };
  return file;
}

const route = (account) => [{ account, upstream: 'claude-opus-5-6', state: 'ready', next: true }];
function open(file, { route: page = 'models', loaded = true } = {}) {
  const d = dashboard();
  const said = [];
  d.context.fetch = async (url, options) => {
    const answer = await file.answer(url, options);
    if (!answer) return new Promise(() => {});
    const [status, body] = answer;
    return { ok: status < 400, status, statusText: '', headers: { get: () => '' }, json: async () => copy(body) };
  };
  d.context.said = said;
  d.raw('toast = (t) => said.push(t); render = () => { drawn = (globalThis.drawn || 0) + 1; }; scheduleRefresh = loadRequests = loadModelUse = () => {};');
  const models = ['claude-opus-5-6', 'claude-sonnet-5-6', 'claude-haiku-5-5', 'gpt-6.2-sol'].map((id) => ({ id, provider: id.startsWith('gpt') ? 'codex' : 'claude' }));
  const accounts = [{ id: 'max', provider: 'claude', kind: 'oauth', label: 'maya@quietloop.dev' }, { id: 'plus', provider: 'codex', kind: 'oauth', label: 'ops@quietloop.dev' }];
  d.set({ route: page, accounts, models, overview: { series: [], client_keys: [], named_clients: 0 }, routes: { groups: copy(file.values['model-groups']), models: { 'claude-opus-5-6': route('max') } } });
  if (loaded) {
    d.context.__f = { values: copy(file.values), defaults: {}, revision: file.revision, path: '' };
    d.raw('acceptConfig(__f)');
  }
  // A click and a word typed, as the page's own listeners take them.
  d.act = async (act, id = '', value = '') => { d.raw(`MODEL_ACTS[${JSON.stringify(act)}](${JSON.stringify(id)}, { dataset: { value: ${JSON.stringify(value)} } })`); await settle(); };
  d.said = said;
  d.form = () => text(d.run('fallbackFormHTML()'));
  return d;
}
const addTo = async (d, group, model) => { d.call('openFallback', group); d.raw(`S.fallback.add = ${JSON.stringify(model)}`); d.raw('saveFallback()'); await settle(); };

test('two windows add a model to one fallback: the second is asked, and the first save stays', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const one = open(file), two = open(file);
  two.call('openFallback', 'best');
  await addTo(one, 'best', 'claude-sonnet-5-6');
  assert.deepEqual(file.values['model-groups'].best, ['claude-opus-5-6', 'claude-sonnet-5-6']);

  two.raw('S.fallback.add = "claude-haiku-5-5"; saveFallback()');
  await settle();
  assert.deepEqual(file.values['model-groups'].best, ['claude-opus-5-6', 'claude-sonnet-5-6'], 'the newer save is not written over');
  assert.equal(file.saves.length, 1);
  assert.deepEqual(two.said, [], 'and nothing says it was saved');
  assert.match(two.form(), /This fallback was changed somewhere else in the meantime\. Nothing was saved\. Your changes are still below\. Now it tries in order: claude-opus-5-6 then claude-sonnet-5-6/);
  assert.deepEqual(two.run('S.fallback.models'), ['claude-opus-5-6', 'claude-haiku-5-5'], 'the draft is kept');

  // Over it, now that it was seen; unless it changed yet again.
  file.change((v) => { v['model-groups'].best = ['gpt-6.2-sol']; });
  await two.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'].best, ['gpt-6.2-sol']);
  assert.match(two.form(), /Now it tries in order: gpt-6\.2-sol/);
  await two.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'].best, ['claude-opus-5-6', 'claude-haiku-5-5']);
  assert.deepEqual(two.said, ['Saved best']);
  assert.equal(two.run('S.side'), null, 'the panel closes once it is saved');
});

test('taking the newer version fills the form with it, and a next save goes on top of it', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].best = { models: ['gpt-6.2-sol'], balance: true }; });
  d.raw('S.fallback.add = "claude-haiku-5-5"; saveFallback()');
  await settle();
  assert.match(d.form(), /Now it spreads conversations over: gpt-6\.2-sol/);
  await d.act('fallback-theirs');
  assert.deepEqual(d.run('[S.fallback.models, S.fallback.balance, S.fallback.conflict]'), [['gpt-6.2-sol'], true, null]);
  d.raw('S.fallback.add = "claude-haiku-5-5"; saveFallback()');
  await settle();
  assert.deepEqual(file.values['model-groups'].best, { models: ['gpt-6.2-sol', 'claude-haiku-5-5'], balance: true });
});

test('a name someone else took in the meantime is not taken over', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].fast = ['claude-haiku-5-5']; });
  d.raw('S.fallback.name = "fast"; saveFallback()');
  await settle();
  assert.deepEqual(file.values['model-groups'], { best: ['claude-opus-5-6'], fast: ['claude-haiku-5-5'] });
  assert.match(d.form(), /Another fallback got this name in the meantime.*claude-haiku-5-5.*Replace it with mine/);
  await d.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'], { fast: ['claude-opus-5-6'] });
});

test('removing a fallback that changed asks first; one that is gone keeps the changes made to it', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'], other: ['gpt-6.2-sol'] } });
  const d = open(file);
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].best = ['claude-sonnet-5-6']; });
  await d.act('fallback-remove');
  assert.deepEqual(file.values['model-groups'].best, ['claude-sonnet-5-6']);
  assert.match(d.form(), /Remove it anyway Keep it/);
  await d.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'], { other: ['gpt-6.2-sol'] });

  // The live update says another window removed it.
  d.call('openFallback', 'other');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); S.routes.groups = {};');
  assert.equal(d.run('SIDES.fallback.gone("other")'), false, 'the panel stays while it holds changes');
  d.run('SIDES.fallback.keep("other")');
  assert.match(d.form(), /This fallback was removed somewhere else/);
});

test('an open fallback without changes follows the other window', () => {
  const d = open(settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } }));
  d.call('openFallback', 'best');
  d.raw('S.routes.groups = { best: { models: ["gpt-6.2-sol"], balance: false } }');
  d.run('SIDES.fallback.keep("best")');
  assert.deepEqual(d.run('[S.fallback.models, S.fallback.conflict]'), [['gpt-6.2-sol'], null]);
  d.raw('S.routes.groups = {}');
  assert.equal(d.run('SIDES.fallback.gone("best")'), true);
});

test('a change to something else in the file doesn’t get in the way, and is kept', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'], other: ['a'] } });
  const d = open(file);
  d.raw('S.config.values["background-model"] = "typed, not saved"');
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].other = ['b']; v['named-clients'] = [{ id: 'ci' }]; });
  d.raw('S.fallback.add = "claude-haiku-5-5"; saveFallback()');
  await settle();
  assert.deepEqual(file.values['model-groups'], { best: ['claude-opus-5-6', 'claude-haiku-5-5'], other: ['b'] });
  assert.deepEqual(file.values['named-clients'], [{ id: 'ci' }]);
  assert.equal(file.values['background-model'], null);
  assert.equal(d.run('S.config.values["background-model"]'), 'typed, not saved');
  assert.deepEqual(d.run('Object.keys(configChanges())'), ['background-model']);
});

test('unsaved settings keep the version they were made to, so saving them can’t undo the other window', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] }, 'background-model': 'before' });
  const d = open(file);
  d.raw('S.config.values["background-model"] = "mine"');
  file.change((v) => { v['background-model'] = 'theirs'; });
  await addTo(d, 'best', 'claude-haiku-5-5');
  assert.deepEqual(file.values['model-groups'].best, ['claude-opus-5-6', 'claude-haiku-5-5'], 'the fallback itself is saved');
  await d.raw('commitConfig(Object.keys(configChanges()))');
  assert.match(text(d.raw('configFootHTML()')), /“Claude Code’s background work” was changed somewhere else too/, 'the save bar says so first');
  assert.equal(file.values['background-model'], 'theirs');
  assert.equal(d.run('S.config.values["background-model"]'), 'mine');
  // And what is shown elsewhere on the page is the newest.
  assert.deepEqual(d.run('savedRules()["background-model"]'), 'theirs');
});

test('hiding a model that was hidden in part somewhere else shows how it is instead of guessing', async () => {
  const file = settingsFile({ 'gemini-api-key': [] });
  const d = open(file);
  d.raw('S.side = { kind: "model", id: "claude-opus-5-6" }; renderSide = () => {}');
  // Nobody touched it: another change in the file doesn't matter.
  file.change((v) => { v['background-model'] = 'x'; });
  await d.act('offer-model', 'claude-opus-5-6', '');
  assert.deepEqual(file.values['oauth-excluded-models'], { claude: ['claude-opus-5-6'] });
  assert.deepEqual(d.said, ['claude-opus-5-6 is hidden']);

  // Offered here again, while another window hid it for one more provider.
  file.change((v) => { v['oauth-excluded-models'].devin = ['claude-opus-5-6']; });
  await d.act('offer-model', 'claude-opus-5-6', '1');
  assert.deepEqual(file.values['oauth-excluded-models'], { claude: ['claude-opus-5-6'], devin: ['claude-opus-5-6'] });
  assert.match(text(d.call('modelOfferHTML', 'claude-opus-5-6')), /changed somewhere else in the meantime, so nothing was saved/);
  await d.act('offer-model', 'claude-opus-5-6', '1');
  assert.deepEqual(file.values['oauth-excluded-models'], {}, 'having seen it, it goes through');
});

// The correction's form as it is on screen.
function fixFormOf(d, id, values) {
  const form = { dataset: { id, was: '' }, values, reportValidity: () => form.valid !== false };
  form.elements = Object.fromEntries(Object.keys(EMPTY).map((key) => [key, { defaultValue: '', get value() { return form.values[key]; }, set value(v) { form.values[key] = v; } }]));
  d.raw(`S.side = { kind: 'model', id: ${JSON.stringify(id)} }`);
  d.context.FormData = class { constructor(f) { return Object.entries(f.values); } };
  d.context.document.querySelector = (sel) => (sel === '#md-fix form' ? form : null);
  return form;
}
const EMPTY = { context_window: '', max_output_tokens: '', images: '', tools: '' };

test('“Save mine over it” saves the correction as the form shows it by then, and a third change asks again', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({ 'model-capabilities': { [id]: { context_window: 1000 } } });
  const d = open(file);
  const form = fixFormOf(d, id, { ...EMPTY, context_window: '222222' });
  file.change((v) => { v['model-capabilities'][id] = { context_window: 111111, tool_calling: true }; });
  await d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify(form.values)}, { context_window: 1000 })`);
  assert.equal(file.saves.length, 0);
  assert.match(text(d.call('fixConflictHTML', id)), /changed somewhere else in the meantime.*111,111 tokens of room ?, uses tools/);

  form.values = { ...EMPTY, context_window: '333333' };
  form.valid = false;
  await d.act('fix-mine');
  assert.equal(file.saves.length, 0, 'a form that isn’t right is not saved');
  form.valid = true;
  file.change((v) => { v['model-capabilities'][id] = { context_window: 444444 }; });
  await d.act('fix-mine');
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 444444 }, 'not over what nobody here saw');
  assert.match(text(d.call('fixConflictHTML', id)), /444,444 tokens of room/);
  await d.act('fix-mine');
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 333333 });
  assert.equal(d.call('fixConflictHTML', id), '');
});

test('taking a correction away that someone else changed takes it away once that was seen', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({ 'model-capabilities': { [id]: { context_window: 1000 } } });
  const d = open(file);
  fixFormOf(d, id, { ...EMPTY, context_window: '1000' });
  file.change((v) => { v['model-capabilities'][id] = { context_window: 2000 }; });
  await d.raw(`saveModelFix(${JSON.stringify(id)}, null, { context_window: 1000 })`);
  assert.match(text(d.call('fixConflictHTML', id)), /Nothing was saved\. Now it says: 2,000.*Use what the provider says/);
  await d.act('fix-mine');
  assert.deepEqual(file.values['model-capabilities'], {});
});

test('what is filled in while a correction is being saved stays, on top of the one saved', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({});
  const d = open(file);
  const form = fixFormOf(d, id, { ...EMPTY, context_window: '1000' });
  const drawn = d.element('md-fix');
  const saving = d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify(form.values)}, null)`);
  form.values = { ...EMPTY, context_window: '1500' };
  await saving;
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 1000 });
  assert.equal(drawn.innerHTML, '', 'the form is left as it is');
  assert.deepEqual(JSON.parse(form.dataset.was), { context_window: 1000 });
  await d.raw(`saveModelFix(${JSON.stringify(id)}, fixFields(fixForm(${JSON.stringify(id)})), JSON.parse(fixForm(${JSON.stringify(id)}).dataset.was))`);
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 1500 }, 'and saves next, without a conflict');
});

test('“Save mine over it” saves the fallback as the form shows it by then', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].best = ['gpt-6.2-sol']; });
  d.raw('S.fallback.add = "claude-haiku-5-5"; saveFallback()');
  await settle();
  assert.match(d.form(), /Save mine over it/);
  // Changed on: another model, spread out, one more typed but not added yet. First with a mistake.
  d.raw('S.fallback.models = ["claude-sonnet-5-6"]; S.fallback.balance = true; S.fallback.add = "claude-opus-5-6"; S.fallback.name = "two words"');
  await d.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'], { best: ['gpt-6.2-sol'] });
  assert.match(d.form(), /Give it a name without spaces/);
  d.raw('S.fallback.name = "best"');
  await d.act('fallback-mine');
  assert.deepEqual(file.values['model-groups'], { best: { models: ['claude-sonnet-5-6', 'claude-opus-5-6'], balance: true } });
});

test('the form of a fallback is locked while it is being saved', () => {
  const d = open(settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } }));
  d.call('openFallback', 'best');
  assert.doesNotMatch(d.run('fallbackFormHTML()'), /<fieldset[^>]*disabled/);
  d.raw('S.fallback.busy = true');
  assert.match(d.run('fallbackFormHTML()'), /<fieldset[^>]*disabled/);
});

test('the background model is never drawn again under someone typing in it, and follows once they leave', () => {
  const file = settingsFile({ 'background-model': 'claude-haiku-5-5' });
  const d = open(file);
  const id = d.run('configId(["background-model"])');
  const row = d.element('models-background'), field = d.element(id);
  field.id = id;
  d.context.document.activeElement = field;
  row.innerHTML = 'as it is';
  d.raw('S.config.values["background-model"] = "gemini-4-ne"; modelRulesChanged(); patchModels()');
  assert.equal(row.innerHTML, 'as it is');
  d.context.document.activeElement = null;
  d.raw('modelRulesChanged()');
  assert.match(row.innerHTML, /value="gemini-4-ne"/, 'what was typed, not what is saved');
});

test('drawing the page again, as a save does, gives the cursor back where it was', () => {
  const d = open(settingsFile({}));
  const old = { id: 'field', selectionStart: 3, selectionEnd: 5 };
  d.context.document.activeElement = old;
  d.raw('back = keepCursor()');
  const now = d.element('field');
  const did = [];
  now.focus = () => did.push('focus');
  now.setSelectionRange = (...at) => did.push(at);
  d.context.document.activeElement = null;
  d.raw('back()');
  assert.deepEqual(did, ['focus', [3, 5]]);
  // Someone who moved on is left alone.
  d.context.document.activeElement = old;
  d.raw('back = keepCursor()');
  d.context.document.activeElement = { id: 'other' };
  d.raw('back()');
  assert.equal(did.length, 2);
});

test('adding and removing a model leave the rest of the list, and unsaved rows, alone', async () => {
  const file = settingsFile({ 'extra-models': { claude: ['claude-a'] } });
  const d = open(file);
  d.raw('S.config.values["extra-models"].codex = ["typed"]; S.addModel = { provider: "claude", model: "claude-b" }');
  file.change((v) => { v['extra-models'].claude.push('claude-z'); });
  d.context.document.querySelector = () => null;
  d.raw('submitAddModel({ elements: { model: { value: "claude-b" } }, querySelector: () => ({}) })');
  await settle();
  assert.deepEqual(file.values['extra-models'].claude, ['claude-a', 'claude-z', 'claude-b']);
  assert.deepEqual(d.run('S.config.values["extra-models"]'), { claude: ['claude-a', 'claude-b'], codex: ['typed'] });
  await d.raw('commitConfig(Object.keys(configChanges()))');
  assert.match(text(d.raw('configFootHTML()')), /“Added models” was changed somewhere else too/, 'the unsaved rows can’t drop claude-z');
  assert.deepEqual(file.values['extra-models'].claude, ['claude-a', 'claude-z', 'claude-b']);
});

test('settings asked for on Models arrive on the page people went to', async () => {
  for (const page of ['config', 'clients']) {
    const file = settingsFile({});
    let arrive;
    file.hold = new Promise((done) => { arrive = done; });
    const d = open(file, { loaded: false });
    d.raw('loadModelRules()');
    d.set({ route: page });
    const before = d.run('globalThis.drawn || 0');
    arrive();
    await settle();
    assert.ok(d.run('!!S.config.values'));
    assert.ok(d.run('globalThis.drawn || 0') > before, `${page} is drawn once they are there`);
  }
});

test('a model opened by its address gets its clients when they arrive, and the question stays', async () => {
  const file = settingsFile({ 'named-clients': [{ id: 'studio', label: 'Studio Mac' }, { id: 'ci', label: 'CI runner' }] });
  let arrive;
  file.hold = new Promise((done) => { arrive = done; });
  const d = open(file, { route: 'overview', loaded: false });
  d.raw('newPlay("claude-opus-5-6"); S.play.prompt = "my own words"; S.side = { kind: "model", id: "claude-opus-5-6" }; loadModelRules()');
  assert.doesNotMatch(d.run('playClientHTML()'), /Studio/);
  const field = d.element('play-client-box'), whole = d.element('models-play');
  d.context.document.querySelector = (sel) => (sel === '#drawer' ? { dataset: { side: d.run('sideKey(S.side)') } } : ['#lay-drawer', '#models-play'].includes(sel) ? {} : null);
  arrive();
  await settle();
  assert.match(field.innerHTML, /<select[\s\S]*Studio Mac[\s\S]*CI runner/);
  assert.equal(whole.innerHTML, '', 'nothing around it is drawn again');
  assert.equal(d.run('S.play.prompt'), 'my own words');
});

test('clients and accounts in a model’s panel follow privacy, also while a question is typed', () => {
  const d = open(settingsFile({ 'named-clients': [{ id: 'studio', label: 'Studio Mac' }] }));
  d.raw('newPlay("claude-opus-5-6"); S.play.prompt = "half a questi"; S.play.client = "studio"; S.side = { kind: "model", id: "claude-opus-5-6" }');
  d.raw('S.play.inspectError = "there is no named client `studio` for maya@quietloop.dev"');
  const fails = [{ model: 'claude-opus-5-6', status: 401, ts: new Date().toISOString(), error: 'key sk-or-…9f2c of maya@quietloop.dev' }];
  d.set({ requests: fails });
  const parts = () => ['play-client-box', 'play-result', 'md-next', 'md-fails'].map((id) => d.element(id).innerHTML).join('\n');
  parts();
  d.context.document.querySelector = (sel) => (sel === '#drawer' ? { dataset: { side: d.run('sideKey(S.side)') } } : ['#lay-drawer', '#models-play'].includes(sel) ? {} : null);
  d.run('patchModelSide("claude-opus-5-6")');
  assert.match(parts(), /Studio Mac[\s\S]*maya@quietloop\.dev/);
  d.raw('S.private = true; patchModelSide("claude-opus-5-6")');
  assert.doesNotMatch(parts().replace(/value="studio"/, ''), /studio|maya|9f2c/i);
  assert.match(parts(), /value="studio" selected>Client 1</, 'the choice made stays');
  assert.equal(d.run('S.play.prompt'), 'half a questi');
});

test('a model’s failures open as exactly those', () => {
  const d = open(settingsFile({}));
  d.raw('openRequests = (f) => { asked = f; }');
  d.raw('MODEL_ACTS["view-model"]("team/claude-opus-5-6")');
  assert.deepEqual(d.run('asked'), { show: 'errors', model: 'team/claude-opus-5-6' });
});

test('what people typed or pasted goes out of sight with privacy, is kept, and comes back', async () => {
  const d = open(settingsFile({ 'named-clients': [{ id: 'studio', label: 'Studio Mac' }] }));
  const search = d.element('models-search'), play = d.element('models-play');
  d.raw('newPlay("claude-opus-5-6"); S.side = { kind: "model", id: "claude-opus-5-6" }; S.modelFilter = "maya@quietloop.dev"');
  d.raw('Object.assign(S.play, { headers: "authorization: Bearer fbx_v90p6xqz3q4uoij9", request: JSON.stringify({ model: "m", user: "theo@quietloop.dev" }), prompt: "Write to maya@quietloop.dev from Studio Mac", model: "claude-opus-5-6(high)" })');
  d.context.document.querySelector = (sel) => (sel === '#models-search' ? search : null);
  const shown = () => `${search.innerHTML}\n${play.innerHTML}`;
  d.raw('S.private = true; modelsPrivacy()');
  assert.doesNotMatch(shown(), /quietloop|fbx_v90|Studio|<textarea/);
  assert.equal(d.run('S.modelFilter'), '', 'and the list isn’t filtered by it');
  assert.equal(text(shown()).match(/Hidden while names are hidden/g).length, 3, 'the question, the request and the headers');
  assert.match(search.innerHTML, /placeholder="Hidden while names are hidden"/);
  assert.match(play.innerHTML, /claude-opus-5-6\(high\)/, 'a model’s name is no secret');

  // Checking it still works on what is kept; the request itself, as text, stays hidden.
  const asked = [];
  d.context.fetch = async (url, options) => { asked.push(JSON.parse(options.body)); return { ok: true, json: async () => ({ request: { url: 'https://x', headers: [], body: { user: 'theo@quietloop.dev' }, bytes: 1 } }) }; };
  await d.raw('runInspect(true)');
  assert.equal(asked[0].body.user, 'theo@quietloop.dev');
  assert.doesNotMatch(d.run('playResultHTML()'), /quietloop/);

  d.raw('S.private = false; modelsPrivacy()');
  assert.match(search.innerHTML, /value="maya@quietloop\.dev"/);
  assert.match(play.innerHTML, /theo@quietloop[\s\S]*fbx_v90/);
  assert.match(play.innerHTML, /Write to maya@quietloop\.dev from Studio Mac<\/textarea>/);
});

test('a plain question and an untouched request stay while names are hidden, and a new search counts', () => {
  const d = open(settingsFile({}));
  const play = d.element('models-play');
  d.context.document.querySelector = () => null;
  d.raw('newPlay("claude-opus-5-6"); S.play.prompt = "half a questi"; S.modelFilter = "opus"; S.private = true; modelsPrivacy()');
  assert.match(play.innerHTML, />half a questi<\/textarea>/);
  assert.match(play.innerHTML, /id="play-request"/);
  d.raw('S.modelFilter = "sonnet"; S.private = false; modelsPrivacy()');
  assert.equal(d.run('S.modelFilter'), 'sonnet');
});

test('an answer that names an account or client doesn’t while names are hidden', () => {
  const d = open(settingsFile({ 'named-clients': [{ id: 'studio', label: 'Studio Mac' }] }));
  d.raw('newPlay("claude-opus-5-6"); Object.assign(S.play, { out: "Dear maya@quietloop.dev at Studio Mac, sk-ant-api03-abcdefgh", busy: "send" }); S.private = true');
  assert.doesNotMatch(d.run('playResultHTML()'), /quietloop|Studio|abcdefgh/);
});

test('a correction that is saved leaves the panel of another model alone', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({});
  const d = open(file);
  const form = fixFormOf(d, id, { ...EMPTY, context_window: '211111' });
  const drawn = d.element('md-fix');
  const saving = d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify(form.values)}, null)`);
  fixFormOf(d, 'claude-sonnet-5-6', { ...EMPTY, context_window: '345678' });
  await saving;
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 211111 });
  assert.equal(drawn.innerHTML, '');
  // One that isn't saved is said in passing: its form is gone.
  fixFormOf(d, id, { ...EMPTY, context_window: '1' });
  file.change((v) => { v['model-capabilities'][id] = { context_window: 5 }; });
  const refused = d.raw(`saveModelFix(${JSON.stringify(id)}, { context_window: '1' }, { context_window: 211111 })`);
  fixFormOf(d, 'claude-sonnet-5-6', EMPTY);
  await refused;
  assert.match(d.said.at(-1), /^claude-opus-5-6 was changed somewhere else, so your correction was not saved\.$/);
  assert.equal(d.call('fixConflictHTML', id), '');
});

test('a model opened again while its correction is being saved keeps what is typed, over what is saved now', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({});
  const d = open(file);
  const first = fixFormOf(d, id, { ...EMPTY, context_window: '211111' });
  const drawn = d.element('md-fix');
  const saving = d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify(first.values)}, null)`);
  const second = fixFormOf(d, id, { ...EMPTY, max_output_tokens: '345678' });
  await saving;
  assert.equal(drawn.innerHTML, '', 'nothing is drawn again, so what is selected in it stays selected');
  assert.equal(second.values.context_window, '211111', 'the untouched field shows what was saved');
  assert.deepEqual(JSON.parse(second.dataset.was), { context_window: 211111 }, 'so the next save is no conflict');
  assert.equal(second.values.max_output_tokens, '345678');
});

test('the field someone is in waits for what was saved until they leave it or save', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({});
  const d = open(file);
  const saving = d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify({ ...EMPTY, context_window: '211111' })}, null)`);
  const again = fixFormOf(d, id, { ...EMPTY });
  d.context.document.activeElement = again.elements.context_window;
  await saving;
  assert.equal(again.values.context_window, '', 'not under their hands');
  assert.equal(again.fixWaits, true);
  d.context.document.activeElement = null;
  d.raw(`fixSaved(${JSON.stringify(id)})`);
  assert.equal(again.values.context_window, '211111');
  assert.equal(again.fixWaits, false);
});

test('a model added under another panel is done, and its form is gone', async () => {
  const d = open(settingsFile({}));
  d.raw('api = (at) => (at === "/models/added" ? new Promise((done, fail) => { answers = { done, fail }; }) : new Promise(() => {}))');
  const add = () => { d.raw("S.addModel = { provider: 'claude', picked: true, model: '' }; S.sideBack = [{ kind: 'add-model', id: '' }]; S.side = { kind: 'account', id: 'max' }; renderSide = () => {}"); d.context.__f = { elements: { model: { value: 'claude-first' } } }; return d.raw('submitAddModel(__f)'); };
  let answer = add();
  d.raw('answers.done({})');
  await answer;
  assert.equal(d.run('S.addModel'), null);
  assert.equal(d.run('S.sideBack.length'), 0);
  answer = add();
  d.raw("answers.fail(new Error('No such model'))");
  await answer;
  assert.equal(d.run('S.addModel.busy'), false, 'it can be tried again');
  assert.equal(d.said.at(-1), 'No such model');
});

test('what is typed while a correction is being taken away stays', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({ 'model-capabilities': { [id]: { context_window: 1000 } } });
  const d = open(file);
  const form = fixFormOf(d, id, { ...EMPTY, context_window: '1000' });
  form.elements.context_window.defaultValue = '1000';
  const drawn = d.element('md-fix');
  const saving = d.raw(`saveModelFix(${JSON.stringify(id)}, null, { context_window: 1000 })`);
  form.values = { ...EMPTY, context_window: '237891' };
  await saving;
  assert.deepEqual(file.values['model-capabilities'], {});
  assert.equal(form.values.context_window, '237891');
  assert.equal(drawn.innerHTML, '');
});

test('adding a model locks its form, and only closes that form', async () => {
  const d = open(settingsFile({}));
  let answer;
  d.raw('api = (at) => (at === "/models/added" ? new Promise((done, fail) => { answers = { done, fail }; }) : new Promise(() => {}))');
  d.raw("S.side = { kind: 'add-model', id: '' }; S.sideBack = []; S.addModel = { provider: 'claude', picked: true, model: '' }; closed = 0; closeSide = () => { closed++; }");
  d.context.__f = { elements: { model: { value: 'claude-first' } } };
  answer = d.raw('submitAddModel(__f)');
  assert.ok((d.run('addModelHTML()').match(/ disabled/g) || []).length >= 4, 'name, providers and buttons');
  assert.ok(d.run('addModelHTML()').includes('value="claude-first"'));
  // Closed and opened again meanwhile: another form.
  d.raw("S.addModel = { provider: null, picked: false, model: 'claude-second' }; answers.done({})");
  await answer;
  assert.equal(d.run('closed'), 0);
  assert.equal(d.run('S.addModel.model'), 'claude-second');
});

test('a half-made fallback is still there when its panel is opened again, until Save or Cancel', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.call('openFallback', '');
  Object.assign(d.raw('S.fallback'), { name: 'coder', models: ['claude-opus-5-6', 'gpt-6.2-sol'] });
  assert.equal(d.run('modelEditsWaiting()'), true, 'loading the page again asks first');
  d.raw('closeSide()');
  assert.equal(d.run('S.fallback'), null);
  assert.equal(d.run('modelEditsWaiting()'), true);
  assert.match(d.run('newFallbackMark()'), /Not saved/);
  d.call('openFallback', '');
  assert.deepEqual(d.run('[S.fallback.name, S.fallback.models]'), ['coder', ['claude-opus-5-6', 'gpt-6.2-sol']]);
  await d.act('fallback-cancel');
  assert.equal(d.run('modelEditsWaiting()'), false);
  d.call('openFallback', '');
  assert.equal(d.run('S.fallback.name'), '', 'Cancel ends it');
  d.raw('closeSide()');
  assert.equal(d.run('modelEditsWaiting()'), false, 'one nobody touched isn’t kept');

  // One that is there already is marked in the list, and saving ends it too.
  d.call('openFallback', 'best');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); closeSide()');
  assert.match(d.run('groupsCardHTML()'), /Not saved/);
  d.call('openFallback', 'best');
  d.raw('saveFallback()');
  await settle();
  assert.deepEqual(file.values['model-groups'].best, ['claude-opus-5-6', 'claude-haiku-5-5']);
  assert.equal(d.run('modelEditsWaiting()'), false);
});

test('a fallback saved after its panel was closed is done, and one that fails is kept and said', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.call('openFallback', 'best');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); saveFallback(); closeSide()');
  assert.equal(d.run('modelEditsWaiting()'), true);
  await settle();
  assert.equal(d.run('modelEditsWaiting()'), false);
  d.call('openFallback', 'best');
  file.change((v) => { v['model-groups'].best = ['gpt-6.2-sol']; });
  d.raw('S.fallback.models.push("claude-sonnet-5-6"); saveFallback(); closeSide()');
  await settle();
  assert.equal(d.said.at(-1), 'best was not saved. Open it to see why.');
  d.call('openFallback', 'best');
  assert.match(d.form(), /changed somewhere else in the meantime.*Now it tries in order: gpt-6\.2-sol/);
});

test('a correction typed and not saved is still there when the model is opened again', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({});
  const d = open(file);
  fixFormOf(d, id, { ...EMPTY, context_window: '4242' });
  d.raw(`document.querySelector('#md-fix form').elements[Symbol.iterator] = function* () { for (const key of Object.keys(this)) yield Object.assign(this[key], { name: key }); }`);
  d.raw(`document.querySelector('#md-fix form').dataset.was = 'null'; keepFix(${JSON.stringify(id)})`);
  assert.deepEqual(d.run('fixDrafts'), { [id]: { values: { context_window: '4242' }, was: 'null' } });
  const again = fixFormOf(d, id, { ...EMPTY });
  d.raw(`restoreFix(${JSON.stringify(id)})`);
  assert.equal(again.values.context_window, '4242');
  assert.deepEqual(d.run('fixDrafts'), {});
});

test('a model isn’t changed while the settings file has edits of its own', async () => {
  const file = settingsFile({ 'model-groups': { best: ['claude-opus-5-6'] } });
  const d = open(file);
  d.raw("Object.assign(S.config.raw, { text: 'port: 1', saved: 'port: 2' })");
  d.call('openFallback', 'best');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); saveFallback()');
  await settle();
  assert.equal(file.saves.length, 0);
  assert.match(d.form(), /You changed the settings file and didn’t save it yet/);
});

test('going to another fallback through the search keeps what was changed in the first', () => {
  const d = open(settingsFile({ 'model-groups': { aa: ['claude-opus-5-6'], bb: ['gpt-6.2-sol'] } }));
  d.call('openFallback', 'aa');
  d.raw('S.fallback.models.push("claude-haiku-5-5")');
  d.raw("openSide('model', 'bb'); openFallback('bb')");
  assert.equal(d.run('S.fallback.id'), 'bb');
  assert.equal(d.run('modelEditsWaiting()'), true);
  d.raw('backSide(); backSide()');
  assert.deepEqual(d.run('[S.fallback.id, S.fallback.models]'), ['aa', ['claude-opus-5-6', 'claude-haiku-5-5']]);
});

test('a fallback changed here and removed somewhere else stays in the list to decide about', () => {
  const d = open(settingsFile({ 'model-groups': { aa: ['claude-opus-5-6'] } }));
  d.call('openFallback', 'aa');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); closeSide(); S.routes.groups = {}');
  assert.match(text(d.run('groupsCardHTML()')), /^aa Removed somewhere else Not saved Edit$/);
  assert.equal(d.run("!!SIDES.fallback.gone('aa')"), false, 'and it opens');
});

test('a correction for a model nobody offers now stays, is said, and can be let go', async () => {
  const d = open(settingsFile({}));
  d.raw("fixDrafts['old-model'] = { values: { context_window: '1' }, was: 'null' }; fixDrafts['claude-opus-5-6'] = { values: { context_window: '2' }, was: 'null' }");
  assert.match(text(d.run('lostFixesHTML()')), /^old-model It isn’t offered now, so your correction isn’t saved yet\. Discard it$/);
  d.raw("S.models = [...S.models, { id: 'old-model', provider: 'claude' }]");
  assert.equal(d.run('lostFixesHTML()'), '', 'back again: its panel has it');
  d.raw('S.models = S.models.slice(0, -1)');
  await d.act('drop-fix', 'old-model');
  assert.deepEqual(d.run('Object.keys(fixDrafts)'), ['claude-opus-5-6']);
});

test('a fallback removed while another one was open over it leaves no empty change behind', () => {
  const d = open(settingsFile({ 'model-groups': { aa: ['claude-opus-5-6'], bb: ['gpt-6.2-sol'] } }));
  d.call('openFallback', 'aa');
  d.raw("openSide('model', 'bb'); openFallback('bb'); delete S.routes.groups.aa; backSide(); backSide()");
  assert.equal(d.run('S.side'), null, 'there is nothing to go back to');
  assert.equal(d.run('modelEditsWaiting()'), false);
});

test('a changed fallback that was removed says so as it opens', () => {
  const d = open(settingsFile({ 'model-groups': { aa: ['claude-opus-5-6'] } }));
  d.call('openFallback', 'aa');
  d.raw('S.fallback.models.push("claude-haiku-5-5"); closeSide(); S.routes.groups = {}');
  d.call('openFallback', 'aa');
  assert.match(d.form(), /This fallback was removed somewhere else in the meantime/);
});

test('going back after a fallback got another name doesn’t open the old one', async () => {
  const file = settingsFile({ 'model-groups': { aa: ['claude-opus-5-6'], bb: ['gpt-6.2-sol'] } });
  const d = open(file);
  d.call('openFallback', 'aa');
  d.raw("S.fallback.name = 'cc'; saveFallback(); openSide('model', 'bb'); openFallback('bb')");
  await settle();
  assert.deepEqual(Object.keys(file.values['model-groups']).sort(), ['bb', 'cc']);
  assert.ok(!d.run('S.sideBack').some((s) => s.kind === 'fallback' && s.id === 'aa'));
  assert.equal(d.run('modelEditsWaiting()'), false);
});

test('hiding names keeps a typed correction with what it was made over', () => {
  const id = 'claude-opus-5-6';
  const d = open(settingsFile({}));
  const order = [];
  d.context.__order = order;
  d.raw(`S.side = { kind: 'model', id: '${id}' }; const el = $('#x'); SIDES.model.cover = () => __order.push('kept'); keepTyped = () => __order.push('drawn'); SIDES.model.drawn = () => __order.push('put back'); patchModelSide = () => {}`);
  const slot = d.element('lay-drawer');
  d.context.document.querySelector = (sel) => (sel === '#drawer' ? { dataset: { side: `model:${id}` } } : slot);
  d.raw('renderSide({ force: true })');
  assert.deepEqual(order, ['kept', 'drawn', 'put back']);
});
