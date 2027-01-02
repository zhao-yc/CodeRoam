import test from 'node:test';
import assert from 'node:assert/strict';
import {workspaceFixture} from './helpers/workspace-fixture.mjs';

test('首发期间窄屏显示列表但仍保护原草稿，失败返回编辑器，成功才释放订阅', async () => {
  const f = workspaceFixture({props:{windowWidth:390}});
  const refresh = [];
  f.listPane.value.revealSubmission = host => assert.equal(host, 'host');
  f.context.refreshComputerThreads = (...args) => refresh.push(args);
  await f.openNewConversation('host');
  f.context.onNewConversationBusy(true); f.context.showSubmission();
  assert.equal(f.creating.value, true);
  f.closeNewConversation(); assert.equal(f.mode.value, 'new');
  f.context.onNewConversationBusy(false);
  assert.equal(f.mode.value, 'new');
  f.context.onNewConversationBusy(true); f.context.showSubmission();
  f.context.onDirectSubmitted('created');
  assert.deepEqual(refresh, [['host',true]]);
  assert.equal(f.mode.value,'list');
  assert.equal(f.creating.value,false);
  assert.ok(f.calls.some(([kind,id])=>kind==='cancel'&&id==='created'));
});

/** 用真实工作区逻辑验证返回目标，避免列表外观与刷新入口不一致。 */
async function detail(options = {}) {
  const f = workspaceFixture({...options, props:{detailRoute:true, ...options.props}});
  await f.selectConversation(f.target(), false);
  return f;
}

test('窄屏和宽屏直达详情后关闭，均跳到不带聊天参数的列表地址', async () => {
  for(const windowWidth of [390, 1366]) {
    const f = await detail({props:{windowWidth}, pages:[{route:'pages/conversation/index'}]});
    f.closeConversation();
    assert.deepEqual(f.calls.filter(([kind]) => kind === 'back' || kind === 'relaunch'), [['relaunch', '/pages/index/index']]);
    assert.equal(f.mode.value, 'conversation', '退出期间不在详情路由下挂载列表');
  }
});

test('从列表打开详情后返回复用原列表页，屏幕旋转不改变返回目标', async () => {
  for(const windowWidth of [390, 1366]) {
    const f = await detail({props:{windowWidth}});
    f.closeConversation();
    assert.deepEqual(f.calls.filter(([kind]) => kind === 'back' || kind === 'relaunch'), [['back']]);
    assert.equal(f.handleBack(), false, '允许框架完成 navigateBack，不再次拦截');
  }
});

test('上一页不是列表或返回失败时，仍回到列表路由', async () => {
  const other = await detail({pages:[{route:'pages/settings/index'}, {route:'pages/conversation/index'}]});
  other.closeConversation();
  assert.ok(other.calls.some(([kind, url]) => kind === 'relaunch' && url === '/pages/index/index'));
  const failed = await detail({backFails:true});
  failed.closeConversation();
  assert.deepEqual(failed.calls.filter(([kind]) => kind === 'back' || kind === 'relaunch'), [['back'], ['relaunch', '/pages/index/index']]);
});

test('直达详情的返回键先关闭浮层，再返回列表路由', async () => {
  const f = await detail({pages:[{route:'pages/conversation/index'}]});
  f.detailPane.value = {handleBack:() => true};
  assert.equal(f.handleBack(), true);
  assert.equal(f.calls.some(([kind]) => kind === 'relaunch'), false);
  f.detailPane.value = {handleBack:() => false};
  assert.equal(f.handleBack(), true);
  assert.ok(f.calls.some(([kind, url]) => kind === 'relaunch' && url === '/pages/index/index'));
});

test('列表带聊天参数的旧链接退出时清除参数，普通分栏关闭不重建列表', async () => {
  const initialTarget = {hostId:'host', threadId:'linked', title:'合成聊天', projectName:'项目', cacheNamespace:'pair'};
  const linked = await detail({props:{detailRoute:false, initialTarget}});
  linked.closeConversation();
  assert.ok(linked.calls.some(([kind, url]) => kind === 'relaunch' && url === '/pages/index/index'));
  const embedded = await detail({props:{detailRoute:false}});
  embedded.closeConversation();
  assert.equal(embedded.mode.value, 'list');
  assert.equal(embedded.selected.value, null);
  assert.equal(embedded.calls.some(([kind]) => kind === 'back' || kind === 'relaunch'), false);
});

test('详情内归档或删除后由目标列表页显示提示', async () => {
  for(const kind of ['archive', 'delete']) {
    const f = await detail({pages:[{route:'pages/conversation/index'}]});
    f.onConversationRemoved(kind);
    assert.ok(f.calls.some(([call, url]) => call === 'relaunch' && url === '/pages/index/index'));
    assert.equal(f.calls.some(([call]) => call === kind + '-notice'), false);
  }
});


test('新聊天后台提交返回列表后提示进度入口，窄屏和宽屏均只显示一次', async () => {
  for (const windowWidth of [390, 1366]) {
    const f = workspaceFixture({props:{windowWidth}, manualTicks:true});
    f.mode.value = 'new';
    f.context.onConversationQueued();
    assert.equal(f.mode.value, 'list');
    assert.equal(f.calls.some(([kind]) => kind === 'toast'), false);
    await f.flush();
    assert.deepEqual(f.calls.filter(([kind]) => kind === 'toast'), [['toast', '正在提交新聊天，可在执行记录中查看进度']]);
  }
});

test('新聊天从详情路由提交后等待首页切换成功再提示', () => {
  const f = workspaceFixture({props:{detailRoute:true}});
  let navigation;
  f.context.uni.reLaunch = value => { navigation = value; };
  f.context.onConversationQueued();
  assert.equal(navigation.url, '/pages/index/index');
  assert.equal(f.calls.some(([kind]) => kind === 'toast'), false);
  navigation.success();
  assert.deepEqual(f.calls.filter(([kind]) => kind === 'toast'), [['toast', '正在提交新聊天，可在执行记录中查看进度']]);
});
