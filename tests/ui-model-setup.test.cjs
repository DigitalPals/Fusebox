const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../ui/app.js'), 'utf8');
function piece(start) {
  const at = source.indexOf(start);
  assert.ok(at >= 0, start);
  const end = start.startsWith('function') ? source.indexOf('\n}\n', at) + 2 : source.indexOf(';\n', at) + 1;
  assert.ok(end > at, `app.js no longer ends ${start}`);
  return source.slice(at, end);
}
const known = { id: 'team/coding', capabilities: { context_window: 128000, max_output_tokens: 16000, input_modalities: ['text', 'image'], tool_calling: true }, codex_catalog: true };
const unknown = { id: 'budget/plain' };
const client = { id: 'laptop', key: 'fbx_laptop_key', models: ['team/*'] };
function load(models = [known, unknown], hidden = false, origin = 'https://fusebox.test') {
  const context = { S: { models, key: 'mgmt-secret-key', overview: { client_keys: ['never-a-shared-key'], named_clients: 1 }, private: hidden,
    config: { values: { 'management-key': 'mgmt-secret-key', 'named-clients': [JSON.parse(JSON.stringify(client))] } }, snippet: 'opencode', setupModels: Object.create(null), setupContexts: Object.create(null) },
    location: { origin }, ICON: { copy: '' }, URL, setTimeout, Date };
  vm.createContext(context);
  vm.runInContext([piece('const esc ='), piece('const HIDDEN ='), piece('const secret ='), piece('const GATEWAY_KEY ='),
    piece('const SNIPPET_TABS ='), piece('const SNIPPET_MORE ='),
    ...['setupModelsFor', 'setupModel', 'modelCapabilitiesText', 'codexUsageOriginSafe', 'snippet', 'setupHTML'].map((s) => piece(`function ${s}(`))].join('\n'), context);
  const run = (code) => vm.runInContext(code, context);
  return { run, state: context.S, snippet: (kind, key = null, selected = null) => run(`snippet(${JSON.stringify(kind)}, ${JSON.stringify(key)}, ${JSON.stringify(selected)})`) };
}

test('OpenCode exports carry the selected public alias, model limits, images and only that client key', () => {
  const page = load();
  const sn = page.snippet('opencode', client.key, known.id);
  const cfg = JSON.parse(sn.text);
  assert.equal(cfg.model, 'fusebox/team/coding');
  assert.deepEqual(cfg.provider.fusebox.models['team/coding'].limit, { context: 128000, output: 16000 });
  assert.deepEqual(cfg.provider.fusebox.models['team/coding'].modalities.input, ['text', 'image']);
  assert.equal(cfg.provider.fusebox.options.apiKey, client.key);
  assert.ok(!sn.text.includes('never-a-shared-key'));
  assert.equal(sn.filename, 'opencode.json');
});

test('named clients cannot select or export disallowed models, including wildcard punctuation', () => {
  const page = load();
  assert.deepEqual(JSON.parse(page.run(`JSON.stringify(setupModelsFor(${JSON.stringify(client.key)}).map(m=>m.id))`)), [known.id]);
  const sn = page.snippet('opencode', client.key, unknown.id);
  assert.equal(JSON.parse(sn.text).model, 'fusebox/team/coding');
  page.state.config.values['named-clients'][0].models = ['budget/*'];
  assert.equal(JSON.parse(page.snippet('opencode',client.key,known.id).text).model,'fusebox/budget/plain');
});

test('unknown limits stay unknown and Zed requires an explicit context before export', () => {
  const page = load([unknown]);
  const opencode = JSON.parse(page.snippet('opencode', null, unknown.id).text);
  assert.deepEqual(opencode.provider.fusebox.models[unknown.id], {});
  assert.equal(page.snippet('zed').filename, null);
  assert.match(page.run(`modelCapabilitiesText(S.models[0])`), /Context limit unknown.*Image support unknown/);
  page.state.setupContexts[unknown.id] = 64000;
  const zed = JSON.parse(page.snippet('zed').text);
  const model = zed.language_models.openai_compatible.Fusebox.available_models[0];
  assert.equal(model.max_tokens,64000);
  assert.equal(model.max_output_tokens,undefined);
  assert.equal(model.capabilities,undefined);
});

test('Zed and Continue receive reported limits and correctly named image/tool settings', () => {
  const page = load();
  const zed = JSON.parse(page.snippet('zed', client.key, known.id).text);
  assert.deepEqual(zed.language_models.openai_compatible.Fusebox.available_models[0], {
    name: known.id, max_tokens:128000,max_output_tokens:16000,
    capabilities:{tools:true,images:true,parallel_tool_calls:false,prompt_cache_key:false},
  });
  const cont = page.snippet('continue',client.key,known.id);
  assert.match(cont.text,/contextLength: 128000/);
  assert.match(cont.text,/maxTokens: 16000/);
  assert.match(cont.text,/capabilities: \["tool_use","image_input"\]/);
});

test('Codex uses full remote metadata only when it exists, and puts provider settings in their table', () => {
  const page = load();
  const sn = page.snippet('codex',client.key,known.id);
  assert.match(sn.text,/^model_context_window = 128000$/m);
  assert.match(sn.text,/\[model_providers.fusebox\][\s\S]*model_catalog_url = "https:\/\/fusebox.test\/v1\/codex\/models.json\?model=team%2Fcoding"/);
  assert.match(sn.text,/env_key = "FUSEBOX_KEY"/);
  assert.ok(!sn.text.includes(client.key));
  const other = page.snippet('codex',null,unknown.id);
  assert.doesNotMatch(other.text,/model_catalog_url|model_context_window/);
  assert.match(other.note,/built-in defaults/);
});

test('setup retains a chosen model and privacy masks the visible key without breaking copied configuration', () => {
  const page = load([known, { ...unknown, id:'team/plain' }],true);
  page.state.setupModels['laptop:opencode']='team/plain';
  const html = page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`);
  assert.match(html,/<option value="team\/plain" selected>/);
  assert.match(html,/Download file/);
  const sn = page.snippet('opencode',client.key,known.id);
  assert.ok(sn.text.includes(client.key));
  assert.ok(!sn.html.includes(client.key));
  page.state.config.values['named-clients'][0].models = ['nothing'];
  const empty = page.run(`setupHTML(${JSON.stringify(client.key)})`);
  assert.match(empty,/No models available for this client/);
  assert.doesNotMatch(empty,/data-act="download-setup"/);
});

test('quotes and shell metacharacters in model aliases remain data in JSON, TOML and shell examples', () => {
  const id = 'team/$(touch BAD)\'"<script>';
  const page = load([{ id }]);
  assert.equal(JSON.parse(page.snippet('opencode').text).provider.fusebox.models[id] != null,true);
  assert.match(page.snippet('codex').text,/model = "team\/\$\(touch BAD\)'\\"<script>"/);
  assert.match(page.snippet('claude').text,/ANTHROPIC_MODEL='team\/\$\(touch BAD\)'"'"'"<script>'/);
  assert.ok(!page.snippet('opencode').html.includes('<script>'));
});

test('Claude Code can get its key in the form it reads as a gateway\u2019s, and only on request', () => {
  const page = load();
  const prefix = page.run('GATEWAY_KEY');
  const [header, payload, rest] = prefix.split('.');
  assert.deepEqual(JSON.parse(Buffer.from(header, 'base64url')), { alg: 'none', typ: 'JWT' });
  assert.deepEqual(JSON.parse(Buffer.from(payload, 'base64url')), { aud: 'claude-gateway' });
  assert.equal(rest, '');

  const plain = page.snippet('claude', client.key, known.id);
  assert.equal(plain.gateway, false);
  assert.match(plain.text, /^export ANTHROPIC_AUTH_TOKEN=fbx_laptop_key$/m);
  page.state.snippet = 'claude';
  assert.match(page.run(`setupHTML(${JSON.stringify(client.key)})`), /data-act="setup-gateway" role="switch" aria-checked="false"/);

  page.state.gatewayKey = true;
  const sent = page.snippet('claude', client.key, known.id);
  assert.equal(sent.gateway, true);
  assert.ok(sent.text.includes(`export ANTHROPIC_AUTH_TOKEN=${prefix}fbx_laptop_key\n`));
  // What Claude Code checks: three parts, and the claim in the second.
  assert.equal(sent.text.match(/ANTHROPIC_AUTH_TOKEN=(\S+)/)[1].split('.').length, 3);
  assert.match(sent.note, /gateway/);
  assert.match(page.run(`setupHTML(${JSON.stringify(client.key)})`), /data-act="setup-gateway" role="switch" aria-checked="true"/);

  // Only Claude Code gets the switch and the form.
  assert.equal(page.snippet('curl', client.key, known.id).gateway, undefined);
  assert.ok(!page.snippet('curl', client.key, known.id).text.includes(prefix));
  page.state.snippet = 'codex';
  assert.doesNotMatch(page.run(`setupHTML(${JSON.stringify(client.key)})`), /setup-gateway/);

  // A key with a dot would make a token of four parts, so it is not offered.
  page.state.snippet = 'claude';
  page.state.config.values['named-clients'][0].key = 'dotted.key';
  const dotted = page.snippet('claude', 'dotted.key', known.id);
  assert.equal(dotted.gateway, null);
  assert.match(dotted.text, /^export ANTHROPIC_AUTH_TOKEN=dotted\.key$/m);
  assert.doesNotMatch(page.run('setupHTML("dotted.key")'), /setup-gateway/);
});

test('a hidden key stays hidden in the gateway form', () => {
  const page = load([known, unknown], true);
  page.state.gatewayKey = true;
  const sn = page.snippet('claude', client.key, known.id);
  assert.ok(!sn.html.includes('fbx_laptop_key'));
  assert.ok(sn.text.includes('fbx_laptop_key'), 'the copied text is the real one');
});

test('Codex usage_url origin guard allows HTTPS and loopback HTTP only, rejecting LAN HTTP', () => {
  const page = load();
  const safe = (origin) => page.run(`codexUsageOriginSafe(${JSON.stringify(origin)})`);
  for (const ok of [
    'https://fusebox.example.com',
    'https://10.10.0.6:8317',
    'https://localhost:8317',
    'http://localhost',
    'http://localhost:8317',
    'http://127.0.0.1:33817',
    'http://127.0.1.1:8317',
    'http://[::1]:8317',
    'http://[0:0:0:0:0:0:0:1]:8317',
  ]) assert.equal(safe(ok), true, ok);

  for (const bad of [
    'http://10.10.0.6:8317',
    'http://192.168.1.50:8317',
    'http://172.16.0.5:8317',
    'http://100.64.0.5:8317',
    'http://0.0.0.0:8317',
    'http://fusebox.local:8317',
    'http://fusebox.example.com:8317',
    'http://localhost.evil.com:8317',
    'http://127.0.0.1.evil.com:8317',
    'http://[::ffff:127.0.0.1]:8317',
    'http://localhost@10.10.0.6:8317',
    'file:///tmp/index.html',
    'null',
    '',
  ]) assert.equal(safe(bad), false, bad);
});

test('Codex setup emits usage_url only for opted-in named clients with monthly cap over safe origins and never exposes management key', () => {
  // Opted-in named client with monthly dollar cap over HTTPS.
  let page = load([known, unknown], false, 'https://fusebox.test');
  page.state.snippet = 'codex';
  page.state.config.values['named-clients'][0]['usd-per-month'] = 100;

  // Unopted by default: toggle is offered OFF, no usage_url in snippet/copy/download.
  let sn = page.snippet('codex', client.key, known.id);
  assert.doesNotMatch(sn.text, /usage_url/);
  assert.equal(sn.codexUsage.enabled, false);
  let html = page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`);
  assert.match(html, /data-config-act="named-codex-usage" data-id="laptop" role="switch" aria-checked="false"/);
  assert.doesNotMatch(html, /usage_url =/);

  // Opted in over HTTPS: usage_url appears in snippet, copy data-text, and download data-text.
  page.state.config.values['named-clients'][0]['codex-usage'] = true;
  sn = page.snippet('codex', client.key, known.id);
  assert.match(sn.text, /\[model_providers\.fusebox\][\s\S]*usage_url = "https:\/\/fusebox\.test\/v1\/usage\/me"/);
  assert.match(sn.note, /Codex 0\.178\+/);
  assert.match(sn.note, /API list-price estimates/);
  assert.match(sn.note, /server’s local monthly period/);
  assert.match(sn.note, /FUSEBOX_KEY, never the dashboard key/);
  assert.ok(!sn.text.includes('mgmt-secret-key') && !sn.html.includes('mgmt-secret-key'));
  assert.ok(!sn.text.includes(client.key), 'client key stays in FUSEBOX_KEY env var');
  html = page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`);
  assert.match(html, /data-config-act="named-codex-usage" data-id="laptop" role="switch" aria-checked="true"/);
  const copyMatch = html.match(/data-act="copy" data-text="([^"]+)"/);
  const dlMatch = html.match(/data-act="download-setup" data-filename="config\.toml" data-text="([^"]+)"/);
  assert.ok(copyMatch && copyMatch[1].includes('usage_url = &quot;https://fusebox.test/v1/usage/me&quot;'));
  assert.ok(dlMatch && dlMatch[1].includes('usage_url = &quot;https://fusebox.test/v1/usage/me&quot;'));

  // Opted in over loopback HTTP: usage_url is included.
  page = load([known, unknown], false, 'http://127.0.0.1:33817');
  page.state.config.values['named-clients'][0]['usd-per-month'] = 100;
  page.state.config.values['named-clients'][0]['codex-usage'] = true;
  sn = page.snippet('codex', client.key, known.id);
  assert.match(sn.text, /usage_url = "http:\/\/127\.0\.0\.1:33817\/v1\/usage\/me"/);
  assert.equal(sn.warning, '');

  // Opted in over LAN plain HTTP: usage_url is omitted everywhere and a clear warning explains why.
  page = load([known, unknown], false, 'http://10.10.0.6:8317');
  page.state.snippet = 'codex';
  page.state.config.values['named-clients'][0]['usd-per-month'] = 100;
  page.state.config.values['named-clients'][0]['codex-usage'] = true;
  sn = page.snippet('codex', client.key, known.id);
  assert.doesNotMatch(sn.text, /usage_url/);
  assert.match(sn.warning, /rejects plain HTTP/);
  html = page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`);
  assert.doesNotMatch(html, /usage_url =/);
  const lanCopy = html.match(/data-act="copy" data-text="([^"]+)"/);
  const lanDl = html.match(/data-act="download-setup" data-filename="config\.toml" data-text="([^"]+)"/);
  assert.ok(lanCopy && !lanCopy[1].includes('usage_url'));
  assert.ok(lanDl && !lanDl[1].includes('usage_url'));
  assert.match(html, /class="note warn setup-warn"/);
  assert.ok(!html.includes('mgmt-secret-key'));

  // Excluded for shared keys, open mode, and named clients without a monthly dollar limit.
  page = load([known, unknown], false, 'https://fusebox.test');
  page.state.snippet = 'codex';
  page.state.config.values['named-clients'][0]['codex-usage'] = true; // no usd-per-month
  assert.doesNotMatch(page.snippet('codex', client.key, known.id).text, /usage_url/);
  assert.equal(page.snippet('codex', client.key, known.id).codexUsage, null);
  assert.doesNotMatch(page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`), /named-codex-usage/);

  // Shared key and open mode (no key) never get usage_url or toggle even when a named client is opted in.
  page.state.config.values['named-clients'][0]['usd-per-month'] = 100;
  assert.doesNotMatch(page.snippet('codex', 'never-a-shared-key', known.id).text, /usage_url/);
  assert.equal(page.snippet('codex', 'never-a-shared-key', known.id).codexUsage, null);
  assert.doesNotMatch(page.snippet('codex', null, known.id).text, /usage_url/);
  assert.equal(page.snippet('codex', null, known.id).codexUsage, null);
  assert.doesNotMatch(page.run('setupHTML(null)'), /named-codex-usage/);
  page.state.overview = { client_keys: [], named_clients: 0 };
  assert.doesNotMatch(page.snippet('codex', null, known.id).text, /usage_url/);

  // Privacy mode on opted-in Codex setup keeps client name, key and management key out of visible text and aria-labels.
  page = load([known, unknown], true, 'https://fusebox.test');
  page.state.snippet = 'codex';
  page.state.config.values['named-clients'][0] = { ...client, label: 'Private Laptop', 'usd-per-month': 100, 'codex-usage': true };
  html = page.run(`setupHTML(${JSON.stringify(client.key)}, '-row')`);
  const visible = `${html.replace(/<[^>]*>/g, ' ')} ${[...html.matchAll(/(?:aria-label|title)="([^"]*)"/g)].map((m) => m[1]).join(' ')}`;
  assert.ok(!visible.includes('Private Laptop') && !visible.includes(client.key) && !visible.includes('mgmt-secret-key'));
  assert.match(html, /usage_url = &quot;https:\/\/fusebox\.test\/v1\/usage\/me&quot;/);
});
