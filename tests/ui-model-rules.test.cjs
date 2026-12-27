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

test('a correction someone else made first is shown, with the choice between the two', async () => {
  const id = 'claude-opus-5-6';
  const file = settingsFile({ 'model-capabilities': { [id]: { context_window: 1000 } } });
  const d = open(file);
  const fields = { context_window: '2000', max_output_tokens: '', images: '', tools: '' };
  file.change((v) => { v['model-capabilities'][id] = { context_window: 5000, tool_calling: true }; });
  await d.raw(`saveModelFix(${JSON.stringify(id)}, ${JSON.stringify(fields)}, { context_window: 1000 })`);
  assert.equal(file.saves.length, 0);
  assert.match(text(d.call('fixConflictHTML', id)), /changed somewhere else in the meantime.*5,000 tokens of room , uses tools|5,000 tokens of room, uses tools/);
  await d.act('fix-mine');
  assert.deepEqual(file.values['model-capabilities'][id], { context_window: 2000 });
  assert.equal(d.call('fixConflictHTML', id), '');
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
