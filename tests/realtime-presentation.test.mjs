import assert from 'node:assert/strict';
import fs from 'node:fs';
import {stripTypeScriptTypes} from 'node:module';
import test from 'node:test';
import vm from 'node:vm';

// 执行详情页实际使用的合并、展示、折叠与复制流程，原始订阅和分页数据都不能被改写。
function fixture(messages, page = null) {
  const snapshot = {
    messages, threadId: 'example', approvals: [], questionGroups: [], activeTurnId: '',
    turns: ['one', 'two'].map(turnId => ({turnId, status: 'completed', durationMs: 12000}))
  };
  const copied = [];
  const context = vm.createContext({
    liveConversation: {value: snapshot}, previewConversation: {value: null}, historyPage: {value: page},
    computed: read => ({get value() { return read(); }}), closeActions() {}, notify() {}, copyText: text => copied.push(text)
  });
  const modules = ['history', 'annotations', 'message-attachments', 'message-presentations', 'executions'].map(name =>
    fs.readFileSync('apps/mobile/services/' + name + '.uts', 'utf8').replace(/^import .*\r?\n/gm, '').replace(/\bexport /g, ''));
  const detail = fs.readFileSync('apps/mobile/components/chat-detail/chat-detail.uvue', 'utf8');
  const methods = detail.match(/^(?:const (?:mergedConversation|displayConversation) = |function copyLatestReply\(\) ).+$/gm);
  vm.runInContext(stripTypeScriptTypes([...modules, ...methods].join('\n'), {mode: 'transform'}) +
    '\nglobalThis.api = {mergedConversation, displayConversation, copyLatestReply, reportTimeline}', context);
  const api = context.api;
  const visible = (expanded = []) => Array.from(api.reportTimeline(api.displayConversation.value, expanded), row => [row.role, row.text]);
  return {api, snapshot, copied, visible, history: context.historyPage};
}

const packet = (input, delta, tail = false) => '<realtime_delegation>\n' +
  (tail ? '  <source>transcript_tail_flush</source>\n' : '') +
  '  <input>' + input + '</input>\n  <transcript_delta>' + delta + '</transcript_delta>\n</realtime_delegation>';
const user = (id, text, turnId = 'one') => ({id, role: 'user', kind: 'userMessage', turnId, text, status: 'completed'});
const answer = (id, text, phase = 'final_answer') => ({id, role: 'assistant', kind: 'agentMessage', turnId: 'one', phase, text, status: 'completed'});
const request = user('ask', packet('看看花开了没有', 'user: 看看花开了没有'));
const progress = answer('status', '[STATUS] 正在查看。', 'commentary');
const result = answer('result', '[COMPLETE] 花开了。');
const tail = user('tail', packet('合成结束指令', 'assistant: 我看看。\nuser: 看看花开了没有\nassistant: 开了 **两朵**。\n还有一个花苞。', true), 'two');
const spoken = '我看看。\n\n开了 **两朵**。\n还有一个花苞。';
const expected = [['user', '看看花开了没有'], ['assistant', spoken]];

test('语音先显示可用摘要，回传后原位合并播报，展开过程和复制均不带协议', () => {
  const messages = [request, progress, result];
  const f = fixture(messages);
  assert.deepEqual(f.visible(), [expected[0], ['process', ''], ['assistant', '花开了。']]);
  messages.push(tail);
  const original = structuredClone(messages);
  assert.deepEqual(f.visible(), [expected[0], ['process', ''], expected[1]]);
  const report = f.api.reportTimeline(f.api.displayConversation.value, [])[1];
  assert.equal(report.durationLabel, '用时 12秒');
  assert.equal(report.id, 'process:one:result');
  assert.deepEqual(f.visible([report.id]), [expected[0], ['process', ''], ['assistant', '正在查看。'], expected[1]]);
  f.api.copyLatestReply();
  assert.deepEqual(f.copied, [spoken]);
  assert.deepEqual(messages, original);
});

test('页首先到结束包或只剩摘要时仍还原同一问答，向前翻页沿用原消息编号', () => {
  for (const messages of [[tail], [result, tail], [progress, result, tail]]) {
    const f = fixture(messages);
    assert.deepEqual(f.visible().filter(([role]) => role !== 'process'), expected);
    assert.equal(f.api.mergedConversation.value.messages[0].id, messages[0].id);
    f.history.value = {messages: [request, progress, result], turns: []};
    assert.deepEqual(f.visible(), [expected[0], ['process', ''], expected[1]]);
    assert.deepEqual(Array.from(f.api.mergedConversation.value.messages, m => m.id), ['ask', 'status', 'result', 'tail']);
  }
});

test('连续交接只消除回声，重复提问、额外问答和不同说话人的换行都保留', () => {
  const next = user('second', packet('看看花开了没有', 'assistant: 好。\nuser: 看看花开了没有\nassistant: 两朵。\nuser: 哪种花？\nassistant: 兰花。\nuser: 看看花开了没有\nassistant: 再看一次。'), 'two');
  const f = fixture([request, result, next]);
  assert.deepEqual(f.visible(), [
    [ 'user', '看看花开了没有' ], ['assistant', '好。\n\n两朵。'], ['user', '哪种花？'],
    ['assistant', '兰花。'], ['user', '看看花开了没有'], ['assistant', '再看一次。']
  ]);
  const ids = f.api.displayConversation.value.messages.map(m => m.id);
  assert.equal(new Set(ids).size, ids.length);
});

test('仅有助手的结束包不生成空气泡，跨行代码内的角色名照原文显示', () => {
  const code = '说明\n```text\nuser: 示例\n```';
  const end = delta => user('end', packet('合成结束指令', delta, true), 'two');
  assert.deepEqual(fixture([request, result, end('assistant: ' + code)]).visible(), [expected[0], ['assistant', code]]);
  assert.deepEqual(fixture([request, result, end('')]).visible(), [expected[0], ['assistant', '花开了。']]);
});

test('语音中途的图片保留编号和数量，切回普通输入后不再解释状态词', () => {
  const image = {...user('image', ''), imageCount: 1};
  const ordinary = user('text', '普通提问');
  const final = answer('ordinary', '[COMPLETE] 示例');
  const f = fixture([request, image, result, ordinary, final]);
  const rows = f.api.displayConversation.value.messages;
  assert.equal(rows[1], image);
  assert.equal(rows[2].text, '花开了。');
  assert.equal(rows.at(-1), final);
});

test('普通消息、未知结构、损坏或引用的包装、工具正文与其他轮次均保持原样', () => {
  const raw = request.text;
  const examples = [raw.slice(0, -1), '解释一下\n' + raw, '    ' + raw, '```xml\n' + raw + '\n```',
    raw.replace('user:', 'unknown:'), raw + raw, raw.replace('<input>', '<extra/><input>')];
  const regular = fixture([user('a', '普通文字'), result]);
  assert.equal(regular.api.displayConversation.value, regular.snapshot);
  const messages = [...examples.map((text, i) => user('u' + i, text)), answer('sample', raw), request,
    {...result, id: 'other', turnId: 'other'}, {...result, id: 'tool', role: 'tool'}];
  const rows = fixture(messages).api.displayConversation.value.messages;
  messages.forEach((item, i) => { if (item !== request) assert.equal(rows[i], item); });
});
