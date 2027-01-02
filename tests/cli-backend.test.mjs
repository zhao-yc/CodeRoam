import assert from 'node:assert/strict';
import test from 'node:test';
import fs from 'node:fs';
import os from 'node:os';
import { DatabaseSync } from 'node:sqlite';
import path from 'node:path';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { randomUUID } from 'node:crypto';
import { CliAppServer, storeCli } from '../apps/bridge/cli-app-server.mjs';
import { createCliHub } from '../apps/bridge/cli-runtime.mjs';
import { BridgeError } from '../packages/protocol/contracts.mjs';

function fixture(t,options={}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(),'coderoam-cli-test-'));
  const config = {hostId:'test-host',codexHome:root,cliWorkspaces:[root],...options};
  const instances = [], frames = [];
  const hub = createCliHub({config,dataPath:root,createServer(home) {
    const server = new EventEmitter();
    instances.push(server);
    server.initialize = async ()=>({codexHome:home});
    server.close = async ()=>{
      if (!server.closed) { server.closed = true; server.emit('lost'); }
    };
    server.thread = {id:randomUUID(),cwd:root,name:'合成聊天',turns:[]};
    server.calls = [];
    server.writes = [];
    server.write = frame=>server.writes.push(frame);
    server.call = async (method,params)=>{
      server.calls.push({method,params});
      if (method==='config/read') return {config:{model:'example',model_reasoning_effort:'medium'}};
      if (method==='model/list') return {data:[{model:'example',inputModalities:server.modes ?? ['text','image']}]};
      if (method==='thread/queue/list') return {data:server.queue ?? [],nextCursor:null};
      if (method==='thread/queue/add') {
        const queuedSubmission = {...params,id:randomUUID()};
        server.queue = [queuedSubmission];
        return {queuedSubmission};
      }
      if (method==='thread/list') return {data:[server.thread]};
      if (method==='thread/turns/list') return {data:[...server.thread.turns].reverse()};
      if (method==='thread/name/set' && server.noName) throw new Error('敏感错误');
      if (method==='thread/resume' && server.busy) throw new BridgeError('THREAD_IN_USE','已占用');
      if (method==='thread/start' || method==='thread/resume' || method==='thread/read') {
        return {thread:server.thread,approvalPolicy:'on-request',approvalsReviewer:'user',sandbox:{type:'readOnly'},...server.permissions};
      }
      if (method==='turn/start') {
        if (server.disconnect) { await server.close(); throw new BridgeError('OUTCOME_UNKNOWN','结果未确认',true); }
        return {turn:{id:'turn-1',items:[],status:'inProgress'}};
      }
      return {};
    };
    return server;
  }});
  hub.send = frame=>frames.push(frame);
  const request = async (method,params={},extra={})=>{
    const response = await hub.request({v:1,type:'request',method,params,hostId:config.hostId,
      deviceId:'phone-1',generation:hub.manifest()[0].generation,requestId:randomUUID(),...extra});
    if (response.error) throw response.error;
    return response.result;
  };
  t.after(async()=>{await hub.close();fs.rmSync(root,{recursive:true,force:true,maxRetries:3});});
  return hub.refresh().then(()=>({hub,request,root,instances,frames,server:instances[0],threadId:instances[0].thread.id}));
}

test('CLI 助手表格保留三列，按订阅取图，拒绝读取其他聊天的可视化目录',async t=>{
  const {root,server,threadId,request}=await fixture(t);
  const files=[threadId,randomUUID(),threadId].map((id,i)=>{
    const folder=path.join(root,'visualizations','2026','01','01',id);
    fs.mkdirSync(folder,{recursive:true});
    const file=path.join(folder,'图 ('+i+').png');
    fs.copyFileSync('apps/mobile/static/icons/check-dark.png',file);
    return file;
  });
  const text='|一|二|三|\n|---|---|---|\n|'+files.map((file,i)=>'![图'+i+'](<'+file+'>)').join('|')+'|';
  server.thread.turns=[{id:'turn',status:'completed',items:[{type:'agentMessage',id:'reply',phase:'final_answer',text}]}];
  const {snapshot}=await request('thread.watch',{threadId});
  const row=snapshot.messages[0];
  assert.equal(row.imageCount,3);
  assert.equal(row.text.split('\n')[2],'|![图0](coderoam-image:0)|![图1](coderoam-image:1)|![图2](coderoam-image:2)|');
  assert.doesNotMatch(JSON.stringify(snapshot),/visualizations|data:image/);
  const q={threadId,messageId:row.id,imageIndex:0,chunkIndex:0};
  assert.equal((await request('thread.images',q)).data,'data:image/png;base64,'+fs.readFileSync(files[0],'base64'));
  await assert.rejects(request('thread.images',{...q,imageIndex:1}),{code:'IMAGE_UNAVAILABLE'});
  assert.equal((await request('thread.images',{...q,imageIndex:2})).imageCount,3);
  await request('thread.unwatch',{threadId});
  await assert.rejects(request('thread.images',q),{code:'THREAD_NOT_FOUND'});
});

test('CLI 预取只读，已占用时跟随原聊天，拒绝错误归属和写操作',async t=>{
  const {request,server,threadId} = await fixture(t);
  const read = await request('thread.history',{threadId,view:'prefetch'});
  assert.equal(read.snapshot.readOnly,true);
  assert.deepEqual(server.calls.map(c=>c.method),['thread/list','thread/turns/list','thread/read']);
  await assert.rejects(request('thread.watch',{threadId:randomUUID()}),{code:'THREAD_NOT_FOUND'});
  server.busy = true;
  server.thread.turns = [{id:'task',status:'interrupted',startedAt:1,completedAt:null,items:[]}];
  const {snapshot,cliActivated} = await request('thread.watch',{threadId,activate:true});
  assert.ok(snapshot.liveReadOnly && snapshot.readOnly && !cliActivated);
  assert.equal(snapshot.activeTurnId,'task');
  await assert.rejects(request('turn.stop',{threadId,expectedTurnId:'task'}),{code:'THREAD_IN_USE'});
  await assert.rejects(request('turn.send',{threadId,text:'不能发送'}),{code:'THREAD_IN_USE'});
  await assert.rejects(request('approval.reply',{threadId,turnId:'task',approvalId:'test',decision:'decline'}),{code:'THREAD_IN_USE'});
  await request('thread.unwatch',{threadId});
  assert.ok(!server.calls.some(c=>['turn/interrupt','turn/start','thread/unsubscribe'].includes(c.method)));
  server.thread.turns = [];
  assert.equal(server.calls.filter(c=>c.method==='thread/start').length,0);
  server.busy = false;
  const results = await Promise.all([1,2].map(()=>request('thread.watch',{threadId,activate:true})));
  assert.ok(results.every(r=>r.cliActivated && !r.desktopActivated && r.snapshot.connectionBackend==='cli'));
  assert.equal(server.calls.filter(c=>c.method==='thread/resume').length,2);
});

test('外部续聊绑定末轮、受限权限和空队列，重放不重复入队',async t=>{
  const {root,server,request,threadId} = await fixture(t);
  const file = path.join(root,'state_5.sqlite');
  const policy = {type:'managed',network:'restricted',file_system:{type:'restricted'}};
  const configure = network=>{
    const db = new DatabaseSync(file);
    try {
      db.exec('CREATE TABLE IF NOT EXISTS threads (id TEXT PRIMARY KEY, cwd TEXT, archived INT, approval_mode TEXT, sandbox_policy TEXT)');
      db.prepare("INSERT OR REPLACE INTO threads VALUES (?,?,0,'on-request',?)").run(threadId,root,JSON.stringify({...policy,network}));
    } finally { db.close(); }
  };
  server.busy = true;
  const turn = {id:'done',status:'completed',completedAt:2,items:[]};
  Object.assign(server.thread,{status:{type:'notLoaded'},turns:[turn]});
  configure('restricted');
  const {snapshot} = await request('thread.watch',{threadId});
  assert.equal(snapshot.desktopTurnId,turn.id);
  assert.equal((await request('thread.history',{threadId})).snapshot.desktopTurnId,undefined);
  const params = {threadId,text:'接着说',expectedTurnId:turn.id};
  const reject = change=>assert.rejects(request('turn.send',{...params,...change}),{code:'THREAD_IN_USE'});
  await reject({expectedTurnId:'stale'});
  await reject({attachments:['file']});
  configure('enabled');
  await reject();
  configure('restricted');
  server.queue = [{id:'existing'}];
  await reject();
  server.queue = [];
  server.thread.turns = [{...turn,id:'another'}];
  await reject();
  server.thread.turns = [turn];
  const extra = {requestId:randomUUID()};
  const result = await request('turn.send',params,extra);
  assert.equal(result.queued,true);
  assert.deepEqual(await request('turn.send',params,extra),result);
  await reject();
  assert.equal(server.calls.filter(c=>c.method==='thread/queue/add').length,1);
  assert.ok(!server.calls.some(c=>['turn/start','thread/queue/start','thread/unsubscribe'].includes(c.method)));
  assert.equal((await request('thread.watch',{threadId})).snapshot.desktopQueuePending,true);
});

test('CLI 活动会话无需恢复，更新可见进度，外部停止后消除运行态，离开后停止读取',async t=>{
  const {request,server,threadId,frames} = await fixture(t);
  const turn = {id:'task',status:'inProgress',startedAt:1,items:[]};
  Object.assign(server.thread,{status:{type:'active'},turns:[turn]});
  const {snapshot} = await request('thread.watch',{threadId,activate:true});
  assert.equal(snapshot.activeTurnId,'task');
  assert.equal(snapshot.readOnly,true);
  assert.equal((await request('thread.history',{threadId})).snapshot.liveReadOnly,false);
  const changed = async match => {
    for(let n=0;n<70;n++) {
      const latest = frames.find(e=>e.snapshot && match(e.snapshot));
      if (latest) return latest.snapshot;
      await new Promise(resolve=>setTimeout(resolve,60));
    }
    assert.fail('没有收到只读进度变化');
  };
  turn.items.push({type:'agentMessage',id:'p',phase:'commentary',text:'测试进度'},
    {type:'commandExecution',id:'tool',command:'私有参数'});
  const next = await changed(s=>s.messages.some(m=>m.text==='测试进度'));
  assert.ok(next.readOnly && next.liveReadOnly && !JSON.stringify(next).includes('私有参数'));
  Object.assign(turn,{status:'interrupted',completedAt:3});
  await changed(s=>!s.activeTurnId && s.turns.at(-1)?.status==='interrupted');
  assert.ok(!server.calls.some(c=>c.method==='thread/resume'));
  await request('thread.unwatch',{threadId});
  const calls = server.calls.length;
  await new Promise(resolve=>setTimeout(resolve,1100));
  assert.equal(server.calls.length,calls);
});

test('CLI 首条发送核对权限、订阅和实例，重复编号去重，拒绝越权参数和在途重发',async t=>{
  const {request,server,threadId,hub} = await fixture(t);
  const {projects} = await request('projects.list');
  const projectId = projects[0].id;
  await assert.rejects(request('thread.create',{projectId,cwd:'任意'}),{code:'BAD_PARAMS'});
  await assert.rejects(request('thread.create',{projectId:'unknown'}),{code:'PROJECT_NOT_FOUND'});
  const id = randomUUID();
  for (let n=0;n<2;n++) assert.equal((await request('thread.create',{projectId},{requestId:id})).threadId,threadId);
  assert.equal(server.calls.filter(c=>c.method==='thread/start').length,1);
  const p = {threadId,text:'合成输入',attachments:[],images:[]};
  await request('thread.watch',{threadId});
  const permission = await request('thread.permissions.read',{threadId});
  const guard = {permissionRevision:permission.revision,confirmedFullAccess:false};
  const extra = {requestId:randomUUID(),firstMessageGuard:guard};
  await assert.rejects(request('turn.send',p,{expectedGeneration:randomUUID()}),{code:'INSTANCE_CHANGED'});
  await assert.rejects(request('turn.send',p,{deviceId:'phone-2'}),{code:'THREAD_NOT_FOUND'});
  await assert.rejects(request('turn.send',p,{firstMessageGuard:{...guard,permissionRevision:'0'.repeat(64)}}),{code:'PERMISSIONS_CHANGED'});
  await assert.rejects(request('turn.send',{...p,choices:{}}),{code:'BAD_SETTINGS'});
  await assert.rejects(request('turn.send',{...p,threadMentionIds:['chat']}),{code:'METHOD_NOT_ALLOWED'});
  await assert.rejects(request('turn.send',{...p,text:'   '}),{code:'BAD_PARAMS'});
  await assert.rejects(request('turn.send',p),{code:'PERMISSIONS_CHANGED'});
  assert.deepEqual(await request('turn.send',p,extra),await request('turn.send',p,extra));
  await assert.rejects(request('turn.send',{...p,text:'新内容'},extra),{code:'REQUEST_ID_REUSED'});
  await assert.rejects(request('turn.send',p),{code:'TURN_ACTIVE'});
  assert.equal(server.calls.filter(c=>c.method==='turn/start').length,1);
  assert.equal(hub.runtimes.get('test-host').managementIdle(),false);
  await assert.rejects(request('turn.stop',{threadId,expectedTurnId:'其他'}),{code:'STALE_TURN'});
  await request('turn.stop',{threadId,expectedTurnId:'turn-1'});
  assert.deepEqual(server.calls.at(-1),{method:'turn/interrupt',params:{threadId,turnId:'turn-1'}});
});

test('CLI 首条纯图、历史与预览共用订阅边界，快照不包含图片正文',async t=>{
  const {request,server,threadId} = await fixture(t);
  server.permissions = {model:'example',reasoningEffort:'medium'};
  const {selectedProjectId:projectId} = await request('projects.list');
  assert.equal((await request('thread.create.settings',{projectId})).models[0].supportsImages,true);
  await request('thread.create',{projectId});
  const {snapshot} = await request('thread.watch',{threadId});
  assert.equal(snapshot.supportsImages,true);
  assert.equal(snapshot.supportsAttachments,false);
  assert.equal((await request('thread.settings.read',{threadId})).models[0].supportsImages,true);
  const firstMessageGuard = {permissionRevision:snapshot.permissionSettings.revision,confirmedFullAccess:false};
  const url = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAEElEQVR4nGNgGAWjYBTAAAADEAABPywr7AAAAABJRU5ErkJggg==';
  const extra = {firstMessageGuard,requestId:randomUUID()};
  const p = {threadId,text:'',images:[url],attachments:[]};
  await assert.rejects(request('turn.send',{...p,images:[url,url,url,url]},{firstMessageGuard}),{code:'BAD_PARAMS'});
  for (const images of [['https://example.com/a.png'],[{type:'localImage',path:'a.png'}],['data:image/jpeg;base64,AA==']])
    await assert.rejects(request('turn.send',{...p,images},{firstMessageGuard}),{code:'BAD_IMAGES'});
  await assert.rejects(request('turn.send',{...p,attachments:['file']},{firstMessageGuard}),{code:'METHOD_NOT_ALLOWED'});
  await assert.rejects(request('turn.send',p),{code:'PERMISSIONS_CHANGED'});
  await request('turn.send',p,extra);
  await request('turn.send',p,extra);
  const sent = server.calls.filter(c=>c.method==='turn/start');
  assert.equal(sent.length,1);
  assert.deepEqual(sent[0].params.input,[{type:'image',url}]);
  server.emit('notification','item/completed',{threadId,turnId:'turn-1',item:{
    type:'userMessage',id:'photo',content:[...sent[0].params.input,{type:'localImage',path:'private.png'}]}});
  server.emit('notification','turn/completed',{threadId,turn:{id:'turn-1',items:[],status:'completed'}});
  const history = (await request('thread.history',{threadId})).snapshot;
  assert.equal(history.messages[0].imageCount,1);
  assert.equal(history.messages[0].text,'');
  assert.doesNotMatch(JSON.stringify(history),/data:image|private\.png/);
  const read = {threadId,messageId:'photo',imageIndex:0,chunkIndex:0};
  assert.deepEqual(await request('thread.images',read),{data:url,imageCount:1,chunkCount:1});
  await assert.rejects(request('thread.images',{...read,chunkIndex:1}),{code:'BAD_PARAMS'});
  await assert.rejects(request('thread.images',read,{deviceId:'phone-2'}),{code:'THREAD_NOT_FOUND'});
  await request('thread.unwatch',{threadId});
  await assert.rejects(request('thread.images',read),{code:'THREAD_NOT_FOUND'});
});

test('CLI 明确声明纯文字模型时拒绝图片，仍允许发送文字',async t=>{
  const {request,server,threadId} = await fixture(t);
  server.permissions = {model:'example'};
  server.modes = ['text'];
  const {snapshot} = await request('thread.watch',{threadId});
  assert.equal(snapshot.supportsImages,false);
  await assert.rejects(request('turn.send',{threadId,text:'保留',images:['data:image/jpeg;base64,/9j/4A==']}),{code:'BAD_IMAGES'});
  await request('turn.send',{threadId,text:'测试'});
  assert.deepEqual(server.calls.at(-1).params.input,[{type:'text',text:'测试'}]);
});

test('CLI 只读与自动审查组合沿用原权限，不能降级审查或误认定制沙箱',async t=>{
  const {request,server,threadId,hub} = await fixture(t);
  server.permissions = {approvalsReviewer:'auto_review',sandbox:{type:'readOnly',networkAccess:false}};
  const {snapshot} = await request('thread.watch',{threadId});
  const actual = await request('thread.permissions.read',{threadId});
  assert.equal(actual.mode,'read-only');
  assert.deepEqual(snapshot.permissionSettings,actual);
  const settings = hub.runtimes.get('test-host').sessions.get(threadId).state.latestThreadSettings;
  const extra = {firstMessageGuard:{permissionRevision:actual.revision,confirmedFullAccess:false}};
  const params = {threadId,text:'只读验证'};
  settings.approvalsReviewer = 'user';
  await assert.rejects(request('turn.send',params,extra),{code:'PERMISSIONS_CHANGED'});
  settings.approvalsReviewer = 'auto_review';
  settings.activePermissionProfile = {id:'custom'};
  await assert.rejects(request('turn.send',params,extra),{code:'PERMISSIONS_UNAVAILABLE'});
  settings.activePermissionProfile = null;
  await request('turn.send',params,extra);
  assert.deepEqual(Object.keys(server.calls.at(-1).params).sort(),['clientUserMessageId','input','threadId']);
});

test('CLI 创建后命名失败保留已创建编号，不把内部错误暴露给手机',async t=>{
  const {request,server,threadId} = await fixture(t);
  const projectId = (await request('projects.list')).projects[0].id;
  const requestId = randomUUID();
  server.noName = true;
  for (let i=0;i<2;i++) await assert.rejects(request('thread.create',{projectId,title:'合成'},{requestId}),{code:'OUTCOME_UNKNOWN'});
  const status = await request('command.status',{commandId:requestId});
  assert.equal(status.result.threadId,threadId);
  assert.equal(status.state,'unknown');
  assert.equal(server.calls.filter(c=>c.method==='thread/start').length,1);
  assert.doesNotMatch(JSON.stringify(status),/敏感错误/);
});

test('CLI 仅处理本回合的临时审批，服务端确认前不得二次授权',async t=>{
  const {request,server,threadId,frames} = await fixture(t);
  await request('thread.watch',{threadId});
  await request('turn.send',{threadId,text:'合成'});
  const params = {threadId,turnId:'turn-1',command:'echo ok',availableDecisions:['accept','cancel']};
  const frame = {id:0,method:'item/commandExecution/requestApproval',params};
  server.emit('request',{...frame,id:99,method:'item/permissions/requestApproval'});
  assert.equal(server.writes.at(-1).error.code,-32601);
  server.emit('request',{...frame,id:98,method:'item/fileChange/requestApproval',params:{...params,grantRoot:'/synthetic',reason:'整段会话'}});
  assert.equal(server.writes.at(-1).id,98);
  assert.equal(server.writes.at(-1).error.code,-32601);
  server.emit('request',frame);
  const approval = frames.at(-1).snapshot.approvals[0];
  assert.notEqual(approval.id,'0');
  assert.match(approval.detail,/停止本次回合/);
  const reply = {threadId,turnId:'turn-1',approvalId:approval.id,decision:'accept'};
  await assert.rejects(request('approval.reply',{...reply,decision:'acceptForSession'}),{code:'BAD_DECISION'});
  await assert.rejects(request('approval.reply',{...reply,turnId:'其他'}),{code:'STALE_APPROVAL'});
  const result = request('approval.reply',reply);
  assert.deepEqual(server.writes.at(-1),{id:0,result:{decision:'accept'}});
  await assert.rejects(request('approval.reply',reply),{code:'STALE_APPROVAL'});
  server.emit('notification','serverRequest/resolved',{threadId,requestId:0});
  assert.equal((await result).ok,true);
  server.emit('request',{...frame,id:1});
  await assert.rejects(request('approval.reply',reply),{code:'STALE_APPROVAL'});
  const decline = request('approval.reply',{...reply,decision:'decline',approvalId:frames.at(-1).snapshot.approvals[0].id});
  assert.deepEqual(server.writes.at(-1),{id:1,result:{decision:'cancel'}});
  server.emit('notification','serverRequest/resolved',{threadId,requestId:1});
  await decline;
  server.emit('request',{id:2,method:'item/fileChange/requestApproval',params:{threadId,turnId:'turn-1',reason:'修改合成文件'}});
  const file = frames.at(-1).snapshot.approvals[0];
  assert.equal(file.kind,'file');
  const rejectFile = request('approval.reply',{...reply,decision:'decline',approvalId:file.id});
  assert.deepEqual(server.writes.at(-1),{id:2,result:{decision:'decline'}});
  server.emit('notification','serverRequest/resolved',{threadId,requestId:2});
  await rejectFile;
});

test('CLI 完成帧仅返回助手回复时保留用户消息，断线后保留未知操作且不重放',async t=>{
  const {hub,request,server,instances,threadId,frames} = await fixture(t);
  await request('thread.watch',{threadId});
  await request('turn.send',{threadId,text:'合成'});
  server.emit('notification','item/completed',{threadId,turnId:'turn-1',item:{type:'userMessage',id:'user-1',content:[{type:'text',text:'合成'}]}});
  server.emit('notification','turn/completed',{threadId,turn:{id:'turn-1',status:'completed',items:[{id:'model-1',type:'agentMessage',text:'结果'}]}});
  assert.deepEqual(frames.at(-1).snapshot.messages.map(m=>m.text),['合成','结果']);
  const generation = hub.manifest()[0].generation;
  server.disconnect = true;
  const requestId = randomUUID();
  await assert.rejects(request('turn.send',{threadId,text:'继续'},{requestId}),{code:'OUTCOME_UNKNOWN'});
  assert.equal(hub.manifest()[0].online,false);
  await hub.refresh();
  assert.notEqual(hub.manifest()[0].generation,generation);
  await assert.rejects(request('turn.send',{threadId,text:'继续'},{requestId}),{code:'OUTCOME_UNKNOWN'});
  assert.equal(instances[1].calls.length,0);
  assert.equal((await request('command.status',{commandId:requestId})).state,'unknown');
});

test('CLI 拒绝重复目录，排空期间拒绝写入且不创建会话',async t=>{
  const {request,hub,root,server} = await fixture(t);
  const config = {hostId:'test-host',codexHome:root,cliHomes:[root]};
  assert.throws(()=>createCliHub({config,dataPath:root}),/共用配置目录/);
  hub.runtimes.get('test-host').setManagementDraining(true);
  await assert.rejects(request('thread.create',{projectId:'x'}),{code:'SERVICE_DRAINING'});
  assert.equal(server.calls.length,0);
});

test('CLI 自动发现只接受官方 Store 包内的真实位置',()=>{
  const root = 'C:\\Program Files\\WindowsApps';
  const dir = root+'\\OpenAI.Codex_1.0.0_x64__2p2nqsd0c76g0\\app\\resources';
  assert.equal(storeCli(dir,root,file=>file),dir+'\\codex.exe');
  assert.equal(storeCli(dir.replace('C:','D:'),root,file=>file),undefined);
  assert.equal(storeCli(dir.replace('2p2nqsd0c76g0','other'),root,file=>file),undefined);
  assert.equal(storeCli(dir,root,()=>root+'\\other.exe'),undefined);
});

test('CLI 双向请求编号允许相同，字节拆分不损坏中文，管道关闭标记未确认写入',async()=>{
  const child = Object.assign(new EventEmitter(),{stdin:new PassThrough(),stdout:new PassThrough()});
  const client = new CliAppServer({launch:()=>child,home:os.tmpdir()});
  const received = [];
  client.on('request',frame=>received.push(frame.id));
  const init = client.initialize();
  const bytes = Buffer.from('{"id":1,"method":"server","params":{}}\n{"id":1,"result":{"userAgent":"合成"}}\n');
  for (const byte of bytes) child.stdout.write(Buffer.from([byte]));
  assert.equal((await init).userAgent,'合成');
  assert.deepEqual(received,[1]);
  const pending = client.call('turn/start',{},true);
  child.emit('exit',1);
  await assert.rejects(pending,{code:'OUTCOME_UNKNOWN'});
  assert.equal(client.closed,true);
});
