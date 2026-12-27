const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard, text } = require('./ui-load.cjs');

// Hiding what needs you, on Home: each of the server's messages can be hidden until it is
// solved, which hides it at once and tells the server, and hidden ones can be shown again.
const faults = [
  { key: 'signin:c', kind: 'signin', level: 'err', account_id: 'c', title: 'Sign-in expired', provider_name: 'Claude', label: 'c' },
  { key: 'error:b', kind: 'error', level: 'err', account_id: 'b', title: 'Account error', provider_name: 'Claude', label: 'b' },
];
function home() {
  const d = dashboard({ api: { '/api/faults': { ok: true } } });
  d.set({ accounts: [], overview: { totals: { requests: 1 }, series: [], active: 0, client_keys: [] }, served: true, route: 'none', forecast: { ready: false, clients: {}, limits: {} } });
  const live = (list, dismissed) => { d.context.__l = list; d.context.__d = dismissed; d.raw('onFaults(__l, __d)'); };
  return { ...d, live, list: () => d.run('needsHTML()') };
}

test('everything that needs you can be hidden, and shown again', async () => {
  const d = home();
  d.live(faults, []);
  assert.equal((d.list().match(/data-act="fault-dismiss"/g) || []).length, 2);
  assert.match(d.list(), /data-id="error:b" aria-label="Hide “Account error · Claude · b” until it is solved"/);
  assert.doesNotMatch(d.list(), /faults-restore/, 'nothing hidden, nothing to show again');

  await d.raw("dismissFault('error:b')");
  assert.deepEqual(d.calls.at(-1), ['POST', '/api/faults/dismiss', '{"key":"error:b"}']);
  assert.doesNotMatch(d.list(), /Account error/, 'gone before the server answers');
  assert.match(text(d.list()), /1 message hidden until solved\. Show again/);

  // The live list confirms it.
  d.live([faults[0]], [faults[1]]);
  assert.match(text(d.list()), /1 message hidden/);
  d.live([], faults);
  assert.match(text(d.list()), /^2 messages hidden until solved\./);

  await d.raw('restoreFaults()');
  assert.deepEqual(d.calls.at(-1), ['POST', '/api/faults/restore', '{}']);
  assert.equal(d.list(), '');
});
