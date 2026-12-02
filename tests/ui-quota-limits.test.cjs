const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname,'../ui/app.js'),'utf8');
function piece(start) {
  const at = source.indexOf(start);
  assert.ok(at >= 0, `app.js no longer has ${start}`);
  const end = start.startsWith('function') ? source.indexOf('\n}\n',at)+2 : source.indexOf(';\n',at)+1;
  assert.ok(end > at, `app.js no longer ends ${start}`);
  return source.slice(at, end);
}
function load() {
  const ctx = { S:{quotaDisplay:'remaining'}, when:()=> 'tomorrow', meterHTML:(q)=>`<meter>${q.remaining}</meter>` };
  vm.createContext(ctx);
  vm.runInContext(['const esc =','function quotaOf(','function quotaPercent(','function quotaLimitsHTML(','const windowTitle =','const windowLabel =','function windowSeconds('].map(piece).join('\n'),ctx);
  return (limits,compact=false) => vm.runInContext(`quotaLimitsHTML(${JSON.stringify({quota:{limits}})},${compact})`,ctx);
}

test('spending limits show provider amounts and scope without inventing dollars or a duration', () => {
  const html = load()([{name:'Individual spending limit',scope:{kind:'account'},used:0,limit:20,used_percent:0,unit:'credits'}]);
  assert.match(html,/0 \/ 20 credits/);
  assert.match(html,/100%/);
  assert.match(html,/Applies to all models/);
  assert.match(html,/No reset time reported/);
  assert.doesNotMatch(html,/\$|5-hour|Weekly/);
});

test('zero credits, unknown balances, feature scopes, and optional overages stay distinct', () => {
  const render = load();
  assert.match(render([{name:'Credits',scope:{kind:'credits'},remaining:0}]),/0 left/);
  const unknown = render([{name:'Credits',scope:{kind:'credits'},remaining:null,unlimited:false}]);
  assert.match(unknown,/Not reported/);
  assert.doesNotMatch(unknown,/Unlimited|0 left/);
  assert.match(render([{name:'Code review',scope:{kind:'feature',value:'review'},used_percent:100}]),/Separate feature allowance/);
  assert.match(render([{name:'Extra usage',scope:{kind:'overage'},enabled:false}]),/Disabled.*Optional paid usage/s);
  assert.match(render([{name:'<script>',scope:{kind:'model',value:'<img>'}}]),/&lt;script&gt;.*Model: &lt;img&gt;/s);
});

test('expired financial limits await refresh rather than appearing exhausted', () => {
  const html = load()([{name:'Spending',scope:{kind:'account'},used_percent:100,resets_at:'2000-01-01T00:00:00Z'}]);
  assert.match(html,/Renewal passed; awaiting update/);
  assert.doesNotMatch(html,/<meter>|0%/);
});

test('an undated spending cap reports an unknown reset instead of a made-up countdown', () => {
  const ctx = { liveLeft:()=> '5m' };
  vm.createContext(ctx);
  vm.runInContext(piece('const SIGNIN_ERR =')+'\n'+piece('function acctState('),ctx);
  const state = vm.runInContext(`acctState({cooldowns:{'*':'2099-01-01T00:00:00Z'},cooldown_kinds:{'*':'quota'},quota_reset_unknown:true})`,ctx);
  assert.equal(state.resetUnknown,true);
  assert.equal(state.word,'Quota used up');
  assert.equal(state.html,undefined);
});

test('quotaWindowsHTML escapes titles once without double-escaping aria-label, and mobile overview renders limits-only accounts', () => {
  const ctx = {
    S: { quotaDisplay: 'used' },
    when: () => 'tomorrow',
    liveLeft: () => '1h',
    windowSpent: () => false,
    usedByHTML: () => '',
    noShortLimit: () => false,
    cap: (s) => s,
  };
  vm.createContext(ctx);
  vm.runInContext([
    'const esc =', 'function quotaOf(', 'function quotaPercent(', 'const plainTitle =', 'const windowTitle =',
    'const windowLabel =', 'function windowSeconds(', 'const scopedTitle =',
    'function windowBlockHTML(', 'function quotaWindowsHTML(',
  ].map(piece).join('\n') + '\nfunction segsHTML(_w, label) { return `<div aria-label="${esc(label)}"></div>`; }', ctx);
  const html = vm.runInContext(
    `quotaWindowsHTML({ quota: { windows: [{ name: '5h', model: 'Claude & GPT', used: 25, resets_at: '2099-01-01T00:00:00Z' }] } })`,
    ctx,
  );
  assert.match(html, /<span>Claude &amp; GPT 5-hour window<\/span>/);
  assert.match(html, /aria-label="Claude &amp; GPT 5-hour window"/);
  assert.doesNotMatch(html, /&amp;amp;/, 'title must not be double-escaped in aria-label');

  // Mobile overview renders quotaLimitsHTML(a, true) for limits-only accounts (no windows).
  const limitsOnly = {
    id: 'ag-1',
    provider: 'antigravity',
    counters: { requests: 3 },
    quota: { windows: [], limits: [{ id: 'antigravity:gemini', name: 'Gemini', used_percent: 40 }] },
  };
  let limitsCompactCalled = false;
  const mobCtx = {
    S: { accounts: [limitsOnly], quotaDisplay: 'used' },
    mob: () => true,
    ovAccounts: () => [limitsOnly],
    metered: () => true,
    scopedWindows: () => [],
    acctState: () => ({ cls: 'ok' }),
    acctLogo: () => '',
    acctLabel: () => 'Watch Acct',
    provName: () => 'Antigravity',
    planName: () => 'Free',
    authName: () => 'Watch',
    noShortNote: () => '',
    statusHTML: () => '',
    quotaLimitsHTML: (_a, compact) => { limitsCompactCalled = compact === true; return '<div class="rendered-limits">Gemini 40%</div>'; },
    meterRowsHTML: () => '<div class="meter-rows-unused"></div>',
    scopedRowsHTML: () => '',
    bankedLineHTML: () => '',
    renewalLineHTML: () => '',
    fmt: String,
    nowHTML: () => '',
    subsMeta: () => '1 subscription',
    quotaControlsHTML: () => '',
    logo: () => '',
  };
  vm.createContext(mobCtx);
  vm.runInContext(['const esc =', 'function ovSubsHTML('].map(piece).join('\n'), mobCtx);
  const mobileHtml = vm.runInContext('ovSubsHTML()', mobCtx);
  assert.equal(limitsCompactCalled, true, 'mobile overview must invoke quotaLimitsHTML(a, true) for limits-only accounts');
  assert.ok(mobileHtml.includes('rendered-limits'));
  assert.ok(!mobileHtml.includes('meter-rows-unused'));
});
