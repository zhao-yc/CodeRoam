import {componentContext, componentScope} from './helpers/component-context.mjs';
import test from 'node:test';import assert from 'node:assert/strict';import fs from 'node:fs';import vm from 'node:vm';import {stripTypeScriptTypes} from 'node:module';
import {executionSettings} from '../apps/bridge/model-settings.mjs';import {normalizeConversation} from '../apps/bridge/conversation.mjs';import {conversationUpdate,applyConversationUpdate} from '../apps/bridge/updates.mjs';
const tick=()=>new Promise(resolve=>setImmediate(resolve)),setting=mode=>({model:'model',effort:'high',serviceTier:'',mode});
const mode=value=>({mode:value,settings:{model:'model',reasoning_effort:'high'}});

test('模式与桌面输入框一致，实时协作模式优先于旧保存值，缺失时回退旧版本',()=>{
 const state={id:'thread',turns:[],latestCollaborationMode:mode('plan'),latestThreadSettings:{collaborationMode:mode('default')}};
 assert.equal(executionSettings(state).mode,'plan');assert.equal(executionSettings({...state,latestCollaborationMode:undefined}).mode,'default');
 const before=normalizeConversation(state),next=normalizeConversation({...state,latestCollaborationMode:mode('default')});const event=conversationUpdate({snapshot:before,seq:1},next),result=applyConversationUpdate({snapshot:before,epoch:'e',seq:1},{...event,epoch:'e',seq:2});assert.equal(result.snapshot.executionSettings.mode,'default');
});

/** 执行真实页面的模式派生、读写方法和快照监听，不模拟计划状态机。 */
function page(){
 const source=fs.readFileSync('apps/mobile/components/chat-detail/chat-detail.uvue','utf8'),pending=[],calls=[],settled=[],watchers=[],notices=[];
 const context=componentContext({messageSendingPreferences:{behavior:'queue'},operationError:{value:''},computed:read=>({get value(){return read();}}),settingsRequest:0,settingsSnapshotRevision:0,checking:{value:false},settings:{value:setting('plan')},models:{value:[{id:'model',defaultEffort:'high',efforts:['low','high'],speeds:[{id:''}]}]},settingsLoading:{value:false},settingsBusy:{value:false},settingChoice:{value:''},settingsError:{value:''},busy:{value:false},pendingAction:{value:''},composerMenu:{value:''},readOnly:{value:false},draft:{value:'正文'},draftPlugins:{value:[]},draftMentions:{value:[]},draftImages:{value:[]},draftFiles:{value:[]},canWrite:{value:true},imageBusy:{value:false},filesReady:{value:true},modelSupportsImages:{value:true},activeTurnId:{value:''},pageHostId:{value:'pc'},pageThreadId:{value:'thread'},connection:{hostId:'pc',activeThreadId:'thread',snapshot:{threadId:'thread',supportsMessageQueue:true,supportsExecutionSettings:true,supportsPlanReset:false},connected:true,pendingCommandId:'command',error:''},uni:{showToast(){},getStorageSync(){throw Error('不应读取旧计划缓存');},setStorageSync(){throw Error('不应写入计划缓存');}},watch:(read,changed)=>watchers.push({read,changed}),closeComposerMenu(){},closeThreadMentions(){},updateMenuHeight(){},refresh(){},resumeFollowing(){},notify:message=>notices.push(message),rememberSubmission(){},settleSubmission:(...args)=>settled.push(args)});
 context.isCurrentPage=()=>context.connection.hostId===context.pageHostId.value&&context.connection.activeThreadId===context.pageThreadId.value;
 Object.assign(context,{composerBlurTimer:0,inputFocused:{value:true},predictionFocus:{value:true}});
 context.uni.hideKeyboard=()=>{};
 context.bridge={pendingCommand:()=>context.connection.pendingCommandId,request:(method,params,write)=>{calls.push({method,params,write});return new Promise((resolve,reject)=>pending.push({resolve,reject}));}};
 const derived=source.split(/\r?\n/).filter(line=>['const settingsRunning =','const messageChoices =','const composerSettings =','const planEnabled ='].some(prefix=>line.startsWith(prefix))).join('\n');
 const read=source.slice(source.indexOf('function loadSettings()'),source.indexOf('\nfunction openComposerMenu('));
 const write=source.slice(source.indexOf('function selectSetting('),source.indexOf('// 附件变更始终写回'));
 const send=source.slice(source.indexOf('function send() {'),source.indexOf('\nfunction stop('));
 const watchStart=source.indexOf('watch((): string => JSON.stringify(connection.snapshot?.executionSettings');
 const watch=source.slice(watchStart,source.indexOf('\nfunction onDraftLineChange',watchStart));
 Object.assign(context,{pageVisible:{value:true},focusComposerInput(){},settingsRetryTimer:0,settingsRetryCount:0,setTimeout:()=>1,clearTimeout(){}});
 const helpers=fs.readFileSync('apps/mobile/services/execution-settings.uts','utf8').replace(/\bexport /g,'');
 vm.runInContext(stripTypeScriptTypes([helpers,derived,read,write,send,watch].join('\n'),{mode:'transform'})+'\nglobalThis.f={planEnabled,loadSettings,selectSetting,send,steerQueuedMessage,cancelQueuedMessage};',context);
 return {context,pending,calls,settled,notices,...context.f,desktop(value){context.connection.snapshot={...context.connection.snapshot,executionSettings:setting(value)};watchers[0].changed();}};
}

test('外部续聊使用已结束的末轮编号，拒绝静默丢弃附件，不创建普通队列命令',()=>{
 const {context,calls,notices}=page();
 context.canWrite.value=false;
 context.canSendDesktop={value:true};
 context.liveConversation={value:{desktopTurnId:'finished'}};
 context.draftFiles.value=[{id:'file'}];
 context.send();
 assert.equal(calls.length,0);
 assert.match(notices[0],/仅支持文字/);
 context.draftFiles.value=[];
 context.send();
 assert.deepEqual(JSON.parse(JSON.stringify(calls)),[{method:'turn.send',params:{threadId:'thread',text:'正文',images:[],attachments:[],expectedTurnId:'finished'},write:true}]);
});

test('旧消费缓存不参与显示，默认排队不修改模式，任务完成后仍以桌面为准',async()=>{
 const f=page();assert.equal(f.planEnabled.value,true);
 for(const turn of ['', 'active']){f.context.activeTurnId.value=turn;f.send();const call=f.calls.at(-1);assert.equal(call.method,'turn.send');assert.equal(call.params.queueAction,'enqueue');assert.equal(call.params.planMode,undefined);assert.equal(call.params.resetPlanAfterSend,undefined);assert.equal(f.planEnabled.value,true);f.pending.shift().resolve({});await tick();assert.equal(f.planEnabled.value,true);}
 f.context.connection.snapshot.status='idle';assert.equal(f.planEnabled.value,true);f.desktop('default');assert.equal(f.planEnabled.value,false);f.desktop('plan');assert.equal(f.planEnabled.value,true);
 assert.equal(f.settled.length,2);assert.equal(f.calls.some(c=>c.method==='thread.settings.update'),false);
});

test('发送明确失败或未知不改变模式和草稿，不主动恢复普通模式',async()=>{
 const f=page();f.send();f.pending.shift().reject(Error('结果待确认'));await tick();assert.equal(f.planEnabled.value,true);assert.equal(f.context.draft.value,'正文');assert.equal(f.settled.length,0);assert.equal(f.calls.length,1);
});

test('发送成功提示只依据电脑实际回执，空闲直发和忙时入队不被手机旧状态误导',async()=>{
 for(const active of [false,true])for(const queued of [false,true]){
  const f=page();f.context.activeTurnId.value=active?'active':'';f.context.connection.snapshot.status=active?'active':'idle';f.send();
  f.pending.shift().resolve({ok:true,queued});await tick();assert.equal(f.notices.at(-1),queued?'已加入消息队列':'指令已发送');
 }
});

test('运行中旧桥接不回退为追加，手动追加仅提交队列编号及当前轮次',async()=>{
 const f=page();f.context.activeTurnId.value='running';f.context.connection.snapshot.supportsMessageQueue=false;f.send();
 assert.equal(f.calls.length,0);assert.match(f.context.operationError.value,/更新电脑连接服务/);assert.equal(f.context.draft.value,'正文');assert.equal(f.context.busy.value,false);
 f.context.connection.snapshot.supportsMessageQueue=true;f.steerQueuedMessage('queued-message');
 assert.equal(f.calls[0].method,'turn.send');assert.equal(f.calls[0].params.queueAction,'steer');assert.equal(f.calls[0].params.queueId,'queued-message');assert.equal(f.calls[0].params.expectedTurnId,'running');assert.equal(f.calls[0].params.text,undefined);
 f.pending.shift().resolve({});await tick();assert.equal(f.context.busy.value,false);
 f.cancelQueuedMessage('queued-message');assert.equal(f.calls[1].params.queueAction,'cancel');assert.equal(f.calls[1].params.queueId,'queued-message');
 f.pending.shift().resolve({});await tick();assert.equal(f.context.draft.value,'正文');
});

test('选择追加指令后运行中直接追加，空闲时开始新一轮，均不创建队列消息',async()=>{
 const f=page();f.context.messageSendingPreferences.behavior='steer';f.context.activeTurnId.value='active';f.send();
 assert.equal(f.calls[0].method,'turn.steer');assert.equal(f.calls[0].params.expectedTurnId,'active');assert.equal(f.calls[0].params.queueAction,undefined);assert.equal(f.calls[0].params.text,'正文');
 f.pending.shift().resolve({});await tick();
 f.context.activeTurnId.value='';f.context.connection.snapshot.status='idle';f.send();assert.equal(f.calls[1].method,'turn.send');assert.equal(f.calls[1].params.queueAction,undefined);assert.equal(f.calls[1].params.expectedTurnId,undefined);
 f.pending.shift().resolve({});await tick();assert.equal(f.planEnabled.value,true);
});

test('追加模式缺少当前轮次时不猜测、不回退排队，拒绝或未知结果保留草稿',async()=>{
 const f=page();f.context.messageSendingPreferences.behavior='steer';f.context.connection.snapshot.status='active';f.send();
 assert.equal(f.calls.length,0);assert.match(f.context.operationError.value,/状态正在同步/);assert.equal(f.context.busy.value,false);
 f.context.activeTurnId.value='active';f.send();f.pending.shift().reject(Error('结果未知'));await tick();assert.equal(f.context.draft.value,'正文');assert.equal(f.settled.length,0);assert.equal(f.calls.length,1);
});

test('桌面变化后旧读取不能覆盖新模式，即使模式已经往返变化',async()=>{
 const f=page();f.loadSettings();f.desktop('default');f.desktop('plan');f.pending.shift().resolve({settings:setting('default'),models:[{id:'model'}]});await tick();assert.equal(f.planEnabled.value,true);assert.equal(f.context.settingsLoading.value,false);assert.equal(f.context.models.value.length,1);
});

test('空闲模式选择随消息提交，桌面读取和快照不能覆盖本地选择',async()=>{
 const f=page();f.selectSetting('mode','default');assert.equal(f.calls.length,0);assert.equal(f.planEnabled.value,false);
 f.desktop('plan');assert.equal(f.planEnabled.value,false);
 f.loadSettings();f.pending.shift().resolve({settings:setting('plan'),models:[{id:'model'}]});await tick();assert.equal(f.planEnabled.value,false);
 f.context.connection.snapshot.supportsMessageChoices=true;f.context.connection.snapshot.supportsDirectMessageChoices=true;f.send();assert.equal(f.calls.at(-1).params.choices.mode,'default');assert.equal(f.calls.at(-1).method,'turn.send');
 f.pending.shift().resolve({ok:true});await tick();
});

test('旧桥接没有实时设置时使用读取结果，换会话后的迟到读取不污染其他会话',async()=>{
 const f=page();f.loadSettings();f.pending.shift().resolve({settings:setting('default'),models:[{id:'model'}]});await tick();assert.equal(f.planEnabled.value,false);
 f.loadSettings();f.context.connection.hostId='other';f.pending.shift().resolve({settings:setting('plan'),models:[]});await tick();assert.equal(f.planEnabled.value,false);
});

test('空闲连续选择汇总到单条消息，旧连接服务拒绝降级并保留选项',async()=>{
 const f=page();f.context.settings.value.mode='default';
 f.selectSetting('effort','low');f.selectSetting('mode','plan');
 assert.equal(f.calls.length,0);assert.equal(f.planEnabled.value,true);
 f.send();assert.equal(f.calls.length,0);assert.match(f.context.operationError.value,/更新电脑连接服务/);
 assert.equal(f.context.readMessageChoices('pc','thread').effort,'low');
 f.context.connection.snapshot.supportsMessageChoices=true;f.context.connection.snapshot.supportsDirectMessageChoices=true;f.send();
 assert.equal(f.calls.length,1);assert.equal(f.calls[0].method,'turn.send');assert.equal(f.calls[0].params.choices.effort,'low');assert.equal(f.calls[0].params.choices.mode,'plan');
 f.pending.shift().resolve({queued:true});await tick();
});
