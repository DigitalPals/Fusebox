const assert = require('node:assert/strict');
const test = require('node:test');
const { dashboard } = require('./ui-load.cjs');

// The lines shown before a save, and webhook destinations.
const load = () => dashboard().run;

test('the review shows added and removed lines with a little context and folds the rest', () => {
  const run = load();
  const before = Array.from({ length: 20 }, (_, i) => `line ${i}`).join('\n');
  const after = before.replace('line 10', 'line ten').replace('line 15\n', '');
  const ops = run(`lineDiff(${JSON.stringify(before)}, ${JSON.stringify(after)})`);
  assert.deepEqual(ops.filter(([t]) => t !== ' '), [['-', 'line 10'], ['+', 'line ten'], ['-', 'line 15']]);
  const html = run(`diffHTML(${JSON.stringify(ops)})`);
  assert.match(html, /⋯ 7 unchanged lines/);
  assert.match(html, /class="dl add"><b aria-hidden="true">\+<\/b>line ten/);
  assert.ok(!html.includes('line 2<'), 'far context is folded away');
  // Identical texts have nothing to show; whole-file rewrites still diff.
  assert.equal(run(`lineDiff('a\\nb', 'a\\nb')`).filter(([t]) => t !== ' ').length, 0);
  assert.deepEqual(run(`lineDiff('', 'x')`).filter(([t]) => t !== ' '), [['-', ''], ['+', 'x']]);
});

test('webhook URLs say where they deliver, by host only', () => {
  const run = load();
  const kind = (url) => run(`webhookKind(${JSON.stringify(url)})`);
  assert.equal(kind('https://discord.com/api/webhooks/1/secret'), 'Discord');
  assert.equal(kind('https://hooks.slack.com/services/T/B/X'), 'Slack');
  assert.equal(kind('https://prod-1.westus.logic.azure.com/workflows/x'), 'Teams');
  assert.equal(kind('https://api.telegram.org/bot1:x/sendMessage?chat_id=2'), 'Telegram');
  assert.equal(kind('https://ntfy.sh/alerts'), 'ntfy');
  assert.equal(kind('https://chat.example.com/hooks/x'), 'Webhook');
  assert.equal(kind('not a url'), null);
  assert.equal(run(`webhookHost('https://discord.com/api/webhooks/1/secret')`), 'discord.com');
});
