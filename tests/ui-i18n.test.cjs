const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

// The translation layer with the Chinese dictionary, run from their own sources: exact
// strings, scoped entries, patterns, " · " parts and whole sentences.
function load(languages = ['zh-CN'], saved = null) {
  const read = (name) => fs.readFileSync(path.join(__dirname, '../ui', name), 'utf8');
  const context = {
    navigator: { languages },
    localStorage: { getItem: () => saved, setItem() {} },
    location: { reload() {} },
    document: {
      readyState: 'loading',
      addEventListener() {},
      createElement: () => ({}),
      head: { append(script) { vm.runInContext(read(script.src.replace('/ui/', '')), context); script.onload(); } },
    },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(read('i18n.js'), context);
  return context;
}

test('the browser language picks Chinese, and a saved choice wins', () => {
  assert.equal(load().fuseboxLanguage.current, 'zh');
  assert.equal(load(['en-GB']).fuseboxLanguage.current, 'en');
  assert.equal(load(['zh-CN'], 'en').fuseboxLanguage.current, 'en');
  assert.equal(load(['en-GB']).FUSEBOX_I18N, undefined, 'English loads no dictionary');
});

test('exact strings, patterns and dates translate', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Overview'), '概览');
  assert.equal(tr('Past recording issues'), '以往的记录问题');
  assert.equal(tr('4 records dropped · 1 record rejected · 1 write error'), '丢弃了 4 条记录 · 拒绝了 1 条记录 · 1 次写入错误');
  assert.equal(tr('Last affected session started 2026/11/13 17:06:00.'), '最近受影响的记录时段始于 2026/11/13 17:06:00。');
  assert.equal(tr('Some accounts are still being checked; results will appear automatically.'), '部分账号仍在检查中；结果将自动显示。');
  assert.equal(tr('  Accounts '), '  账号 ', 'surrounding space is kept');
  assert.equal(tr('Copy gpt-6-astra'), '复制 gpt-6-astra');
  assert.equal(tr('Remove API key 2'), '移除 API 密钥 2');
  assert.equal(tr('Resets Thu 12:39 · in'), '周四 12:39 重置 · 还有');
  assert.equal(tr('5-hour window resets Wednesday, 14 October 2026 at 07:39:18 CEST'),
    '5 小时窗口将于 2026年10月14日 星期三 07:39:18 CEST 重置');
  assert.equal(tr('Thu Oct 8 – Wed Oct 14'), '10月8日 周四 – 10月14日 周三');
  assert.equal(tr('Fri Oct 9: Unpriced'), '10月9日 周五：未定价');
  assert.equal(tr('Restart Fusebox to apply changes to port, log format.'), '重启 Fusebox 后，对端口、日志格式的修改才会生效。');
});

test('lines of parts and several sentences translate piece by piece', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('12% used · Healthy · even pace 11% used by now').split(' · ')[0], '已用 12%');
  assert.equal(tr('60 a minute · until Dec 31, 2026 · gpt-*'), '每分钟 60 次 · 有效期至 2026年12月31日 · gpt-*');
  assert.equal(tr('First request of this session. It went to the first available account, and the session stays there from now on. It took two tries.'),
    '这是此会话的第一个请求。交给了第一个可用账号，此后会话一直留在那里。尝试了两次。');
  assert.equal(tr('Something nobody wrote down'), 'Something nobody wrote down', 'unknown text stays English');
  assert.equal(tr('work@example.com · Unknown text'), 'work@example.com · Unknown text');
});

test('answers are remembered, up to a bound, so unmatched text is not tried twice', () => {
  const context = load();
  let tries = 0;
  // A pattern that matches nothing and counts how often it is asked.
  context.FUSEBOX_I18N.zh.patterns.unshift([{ test: () => { tries++; return false; } }, '']);
  const { tr } = context.FUSEBOX_I18N;
  assert.equal(tr('Something nobody wrote down'), 'Something nobody wrote down');
  assert.equal(tries, 1);
  assert.equal(tr('  Something nobody wrote down '), '  Something nobody wrote down ', 'the same text with other spacing');
  assert.equal(tries, 1, 'an unmatched line is not tried again');
  assert.equal(tr('Overview'), '概览');
  assert.equal(tr('Overview'), '概览');
  for (let i = 0; i < 5000; i++) tr(`Unknown line ${i}`);
  const before = tries;
  tr('Something nobody wrote down');
  assert.equal(tries, before + 1, 'old answers make room for new ones');
});

test('the dictionary is fetched from a URL the server can version', () => {
  const source = fs.readFileSync(path.join(__dirname, '../ui/i18n.js'), 'utf8');
  assert.match(source, /'\/ui\/i18n-zh\.js'/);
});

test('page refresh gestures and the discard confirmation read in Chinese', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Refresh page'), '刷新页面');
  assert.equal(tr('Pull to refresh'), '下拉刷新');
  assert.equal(tr('Release to refresh'), '松开刷新');
  assert.equal(tr('Refreshing…'), '正在刷新…');
  assert.equal(tr('Reload and discard changes?'), '重新加载并放弃更改？');
  assert.equal(tr('Refreshing the page will discard your unsaved settings.'), '刷新页面将放弃尚未保存的配置更改。');
});

test('quota attribution and the usage database read in Chinese', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Used by'), '使用方');
  assert.equal(tr('Each rise in the window’s reported use is split over the requests that finished since the previous rise, by their API list price. About 54% of it was split by tokens, as a model has no list price.'),
    '窗口报告用量的每次上升，都按 API 标价分摊给上一次上升以来完成的请求。其中约 54% 因模型没有标价而按 token 分摊。');
  assert.equal(tr('Estimated from quota readings · partly by tokens'), '根据额度读数估算 · 部分按 token 分摊');
  assert.equal(tr('3 more clients'), '另外 3 个客户端');
  assert.equal(tr('86% used · renewed Sat Oct 17'), '已用 86% · 10月17日 周六 已重置');
  assert.equal(tr('12% of 5h · 4% of week · <1% of week opus'), '5 小时窗口的 12% · 每周窗口的 4% · 每周 opus窗口的 <1%');
  assert.equal(tr('Opus weekly window'), 'Opus 每周窗口');
  assert.equal(tr('Weekly limit runs out early at this pace'), '每周额度按当前速度会提前用完');
  assert.equal(tr('It would run out before it renews. The laptop used 61% of it.'), '按当前速度，它会在重置前用完。The laptop 用掉了其中的 61%。');
  assert.equal(tr('Disk almost full'), '磁盘空间即将用完');
  assert.equal(tr('It is 900 MB and grows about 12 MB a day. Lower usage.retention-days, or raise usage.warn-database-mb.'),
    '数据库已有 900 MB，每天约增长 12 MB。请调低 usage.retention-days，或调高 usage.warn-database-mb。');
  assert.equal(tr("It is 4382 MB; at today's traffic, 90 days of records level off near 7635 MB. Set usage.max-database-mb, lower usage.retention-days (costs and tokens stay, kept as totals), or raise usage.warn-database-mb."),
    '数据库已有 4382 MB；按当前流量，90 天记录约稳定在 7635 MB。请设置 usage.max-database-mb、调低 usage.retention-days（费用和 token 会作为汇总保留），或调高 usage.warn-database-mb。');
  assert.equal(tr('It is 4420 MB live (4500 MB on disk); keeping the last 14 days of records exceeds the 4096 MB cap. Lower usage.min-retention-days, or raise usage.max-database-mb.'),
    '数据库有效数据已有 4420 MB（磁盘占用 4500 MB）；保留最近 14 天记录已超过 4096 MB 上限。请调低 usage.min-retention-days，或调高 usage.max-database-mb。');
  assert.equal(tr('It is 4420 MB live (4500 MB on disk); keeping the last 1 day of records exceeds the 4096 MB cap. Lower usage.retention-days, or raise usage.max-database-mb.'),
    '数据库有效数据已有 4420 MB（磁盘占用 4500 MB）；保留最近 1 天记录已超过 4096 MB 上限。请调低 usage.retention-days，或调高 usage.max-database-mb。');
  assert.equal(tr('It is 4800 MB on disk (3500 MB live); growth has stopped, but free space cannot be returned without a one-time vacuum. Free disk space or run fusebox usage compact.'),
    '磁盘占用 4800 MB（有效数据 3500 MB）；增长已停止，但需要执行一次完整 vacuum 才能回收空间。请释放磁盘空间或运行 fusebox usage compact。');
  assert.equal(tr('Cap (keeps 14–90 days)'), '上限（保留 14–90 天）');
  assert.equal(tr('Cap (keeps 1 day)'), '上限（保留 1 天）');
  assert.equal(tr('Trimming older records to stay under cap…'), '正在将较早的记录转为汇总以控制在上限内…');
  assert.equal(tr('4.6M in · 870.0k out · 2.13B cached'), '输入 4.6M · 输出 870.0k · 缓存 2.13B');
  assert.equal(tr('Top clients'), '主要客户端');
  assert.equal(tr('$12.00 · 4 calls · 40% of this client'), '$12.00 · 4 次调用 · 占此客户端的 40%');
  assert.equal(tr('1,000 input, 200 output, 9,000 read from the cache, 300 written to the cache'), '输入 1,000，输出 200，缓存读取 9,000，缓存写入 300');
  assert.equal(tr('75% · 10.5k tokens'), '75% · 10.5k token');
});

test('quota meters and plans read in Chinese', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('3 accounts'), '3 个账号');
  assert.equal(tr('pace 32%'), '均匀 32%');
  assert.equal(tr('pace <1%'), '均匀 <1%');
  assert.equal(tr('10 points under pace'), '低于均匀用量 10 个百分点');
  assert.equal(tr('1 point over pace'), '高于均匀用量 1 个百分点');
  // A model's own week, such as Fable's, under each account's.
  assert.equal(tr('Fable weekly window quota used'), 'Fable 每周窗口额度已用');
  assert.equal(tr('Fable weekly window resets Wednesday, 11 November 2026 at 17:00:00 CET'),
    'Fable 每周窗口将于 2026年11月11日 星期三 17:00:00 CET 重置');
  assert.equal(tr('22% used · Healthy · even pace 32% used by now').split(' · ')[2], '均匀用量此刻应为 32%');
  assert.equal(tr('No limit'), '无限制');
  assert.equal(tr('Claude · Ultra · no 5h limit'), 'Claude · Ultra · 无 5 小时限制');
  assert.equal(tr('Meta · Max Usage · subscription inactive'), 'Meta · Max Usage · 订阅未生效');
  assert.equal(tr('This account has no five-hour limit; only the weekly limits apply.'), '此账号没有五小时限制，只适用每周限制。');
  assert.equal(tr('This account has no five-hour limit, so there is no window to start'), '此账号没有五小时限制，无需启动窗口');
});

test('model setup and scoped quota explanations translate without changing model identifiers', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Context limit unknown'),'上下文上限未知');
  assert.equal(tr('128,000 context tokens · Image input supported'),'128,000 个上下文 token · 支持图片输入');
  assert.equal(tr('Individual spending limit'),'个人支出上限');
  assert.equal(tr('Applies to all models'),'适用于所有模型');
  assert.equal(tr('Model: team/coding'),'模型：team/coding');
  assert.equal(tr('Model metadata overrides'),'模型元数据覆盖');
  assert.equal(tr('Download file'),'下载文件');
  assert.equal(tr('Antigravity history'), 'Antigravity 历史');
});

test('blocked client budget explanations translate cleanly into Chinese', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Budget blocked · 1 unpriced request this month'), '预算已拦截 · 本月有 1 个未定价请求');
  assert.equal(tr('Budget blocked · 2 requests with unknown tokens today'), '预算已拦截 · 今日有 2 个请求缺少 token 数据');
  assert.equal(tr('Budget blocked · 1 request with unknown tokens today · 3 unpriced requests this month'),
    '预算已拦截 · 今日有 1 个请求缺少 token 数据 · 本月有 3 个未定价请求');
  assert.equal(tr('Budget blocked · Usage accounting is disabled'), '预算已拦截 · 用量统计已禁用');
  assert.equal(tr('Budget blocked · Usage database is unavailable'), '预算已拦截 · 用量数据库不可用');
  assert.equal(tr('Budget blocked · Usage totals are stale'), '预算已拦截 · 用量汇总已过期');
  assert.equal(tr('Budget blocked · Refreshing usage totals'), '预算已拦截 · 正在刷新用量汇总');
  assert.equal(tr('Budget blocked · Daily token limit reached'), '预算已拦截 · 已达到每日 token 上限');
  assert.equal(tr('Budget blocked · Monthly budget reached'), '预算已拦截 · 已达到每月预算上限');
  assert.equal(tr('≥$12.50 of $100 this month'), '本月 ≥$12.50 / $100');
  assert.equal(tr('Inspect in Usage'), '在用量中查看');
  assert.equal(tr('Inspect in Usage for Laptop'), '在用量中查看 Laptop');
  assert.equal(tr('View in Usage for ••••••'), '查看 •••••• 的用量');
  assert.equal(tr('Check Collection'), '检查采集状态');
  assert.equal(tr('Limit $100 this month · Monthly budget in Codex on'), '本月限额 $100 · 已开启 Codex 每月预算');
  assert.equal(tr('Limit 5000 tokens today'), '今日限额 5000 token');
  assert.equal(tr('Monthly budget in Codex'), '在 Codex 中显示每月预算');
  assert.equal(tr('Enabled Codex monthly budget for Laptop.'), '已为 Laptop 开启 Codex 每月预算显示。');
  assert.equal(tr('Disabled Codex monthly budget for ••••••.'), '已为 •••••• 关闭 Codex 每月预算显示。');
  assert.equal(
    tr('Export FUSEBOX_KEY with this client’s key. Merge top-level settings before provider tables, then restart Codex. Complete Codex metadata is not available for this model; Codex uses its built-in defaults. Codex 0.178+ reads only this client’s monthly budget from /v1/usage/me via FUSEBOX_KEY, never the dashboard key. Dollars are API list-price estimates for the server’s local monthly period.'),
    '将此客户端的密钥导出为 FUSEBOX_KEY 环境变量。将顶层设置合并到提供商表之前，然后重启 Codex。此模型没有完整的 Codex 元数据，Codex 将使用内置默认值。Codex 0.178+ 仅通过 FUSEBOX_KEY 从 /v1/usage/me 读取此客户端自身的每月预算，绝不使用面板管理密钥。美元金额为按 API 标价估算的值，周期以服务器本地月份为准。',
  );
  assert.equal(
    tr('Codex rejects plain HTTP usage_url on non-loopback addresses, so usage_url was omitted. Open Fusebox over HTTPS or loopback HTTP to show monthly budget status in Codex 0.178+.'),
    'Codex 拒绝非回环地址的明文 HTTP usage_url，因此已省略 usage_url。请通过 HTTPS 或回环 HTTP 访问 Fusebox，以便在 Codex 0.178+ 中显示每月预算状态。',
  );
});

test('Home, limits and forecasts read as Chinese', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Running, but 7 things need you'), '正在运行，但有 7 件事需要你处理');
  assert.equal(tr('ops@example.com will likely be the first to run out, about Mon 14:00.'), 'ops@example.com 可能最先用完，大约在 周一 14:00。');
  assert.equal(tr('$15.63 today, likely $23 by midnight'), '今天 $15.63，到午夜可能达到 $23');
  assert.equal(tr('Likely 17% left by then'), '届时可能剩余 17%');
  assert.equal(tr('Runs out about Mon 14:00'), '大约 周一 14:00 用完');
  assert.equal(tr('resets Wed 00:50'), '周三 00:50 重置');
  assert.equal(tr('A usual weekend day is $17, so today is busier.'), '平常的周末是 $17，所以今天更忙。');
  assert.equal(tr('ci@example.com was signed out of ChatGPT'), 'ci@example.com 已从 ChatGPT 退出登录');
});

test('Activity reads in Chinese: the figure, its forecast, the bars and why a request went where it did', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('Likely about $24 by midnight, between $20 and $28.'), '到午夜大约 $24，介于 $20 和 $28 之间。');
  assert.equal(tr('December is likely to end at about $874.'), '12月底大约会达到 $874。');
  assert.equal(tr('50% of $800.00.'), '占 $800.00 的 50%。');
  assert.equal(tr('8 of 100 calls have no known price and aren’t counted.'), '100 次调用中有 8 次没有已知价格，未计入。');
  assert.equal(tr('Cost by day. Highest: Sat 26 Dec, $16.50. The arrow keys read out each bar.'), '按天显示的费用。最高：12月26日 周六，$16.50。用方向键可逐条读出。');
  assert.equal(tr('December 2026'), '2026年12月');
  assert.equal(tr('Dec 2026: $3.00 · 2 priced calls'), '2026年12月：$3.00 · 2 次已定价调用');
  assert.equal(tr('Dec 26'), '12月26日');
  assert.equal(tr('99.6% of calls priced · 3 missing usage · 5 without a model rate'), '99.6% 的调用已定价 · 3 次缺少用量 · 5 次没有模型价格');
  assert.equal(tr('A new conversation. It went to the account with the most left. It stays there from now on. It took two tries.'), '一个新对话。交给了剩余最多的账号。此后一直留在那里。尝试了两次。');
  assert.equal(tr('Another conversation started this one, so it went to the same account.'), '它由另一个对话发起，所以交给了同一个账号。');
});

test('a day a week away is that day in Chinese too, never the hour beside it', () => {
  const { tr } = load().FUSEBOX_I18N;
  assert.equal(tr('resets Sun 3 Jan 16:14'), '1月3日 周日 16:14 重置');
  assert.equal(tr('Runs out about Sun 3 Jan 16:14'), '大约 1月3日 周日 16:14 用完');
  assert.equal(tr('runs out Sun 3 Jan'), '大约 1月3日 周日 用完');
  assert.equal(tr('Paused until Sun 3 Jan 16:14'), '暂停至 1月3日 周日 16:14');
  assert.equal(tr('about Sun 3 Jan'), '约 1月3日 周日');
  assert.equal(tr('back Mon 02:00'), '周一 02:00 恢复');
  assert.equal(tr('resets Thu'), '周四 重置');
  assert.equal(tr('is paused until Sun 3 Jan 16:14'), '暂停至 1月3日 周日 16:14');
  assert.equal(tr('Sun 3 Jan, 16:14'), '1月3日 周日 16:14');
  assert.equal(tr('in 6 days'), '6 天后');
  assert.equal(tr('Added claude-opus-6'), '已添加 claude-opus-6');
  assert.equal(tr('Removed claude-opus-6'), '已移除 claude-opus-6');
});
