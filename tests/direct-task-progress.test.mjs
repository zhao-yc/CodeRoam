import assert from 'node:assert/strict';
import fs from 'node:fs';
import {stripTypeScriptTypes} from 'node:module';
import test from 'node:test';
import vm from 'node:vm';

// 执行真实手机桥接和展示逻辑，只替换传输、时钟及手机存储。
const source = ['submission-task-state','direct-task-progress','submission-tasks','bridge']
  .map(name => fs.readFileSync('apps/mobile/services/' + name + '.uts','utf8'))
  .join('\n').replace(/^import .*\r?\n/gm,'').replace(/\bexport /g,'');
const script = stripTypeScriptTypes(source,{mode:'transform'});
function fixture(hosts, storage=new Map(), namespace='pair') {
  const writes=[], watches=[];
  const context=vm.createContext({
    reactive:v=>v, setTimeout:()=>1, clearTimeout(){}, setInterval:()=>1,
    watch(get,fn,options) { watches.push(()=>fn(get())); if(options?.immediate) fn(get()); },
    uni:{getStorageSync:k=>storage.get(k)??'',setStorageSync:(k,v)=>storage.set(k,v)},
  });
  vm.runInContext(`
    for(const kind of ['String','Boolean','Number'])Object.defineProperty(Object.prototype,'get'+kind,{value:function(k){return this[k]??null}});
    ${script}
    globalThis.api={bridge,connection,startSubmissionTasks,submissionInstance,submissionVisible,checkDirectReceipt,dismissDirectTask,supportsSubmissionTasks};
  `,context);
  const api=context.api;
  const hostId=hosts.at(-1);
  Object.assign(api.connection,{hostId,cacheNamespace:namespace,connected:true,activeThreadId:'thread',
    snapshot:{threadId:'thread',title:'不持久化的标题'},computers:hosts.map(id=>({id,online:true,instanceGeneration:'first'}))});
  api.bridge.socket={send:({data})=>writes.push(JSON.parse(data))};
  const respond=(request,result,error=null)=>{
    context.raw=JSON.stringify({type:'response',requestId:request.requestId,result,error});
    vm.runInContext('bridge.receive(JSON.parse(raw))',context);
  };
  api.startSubmissionTasks();
  for(const host of hosts) {
    const request=writes.shift();
    assert.equal(request.hostId,host);
    assert.equal(request.method,'tasks.watch');
    respond(request,null,{code:'BAD_TASK_RESPONSE',message:'无队列快照'});
  }
  return {...api,hostId,storage,writes,respond,watches,tasks:()=>api.submissionInstance(hostId).direct,
    send:()=>api.bridge.request('turn.send',{threadId:'thread',text:'不持久化的消息'},true)};
}

for(const hosts of [['ordinary'],['primary','second']]) {
  test('无队列订阅时直发只发送一次并保留五秒结果 '+hosts.length,async()=>{
    const f=fixture(hosts);
    const sent=f.send(), request=f.writes[0];
    assert.equal(request.method,'turn.send');
    assert.equal(request.hostId,f.hostId);
    assert.equal(f.supportsSubmissionTasks(f.hostId),false);
    if(hosts.length>1)assert.equal(f.submissionInstance('primary').direct.length,0);
    const [task]=f.tasks();
    assert.equal(task.state,'running');
    assert.equal(task.id,request.requestId);
    f.respond(request,{ok:true,commandId:task.id,queued:true,queueId:task.id});
    await sent;
    assert.equal(task.state,'succeeded');
    assert.equal(task.stage,'已加入消息队列');
    assert.equal(f.submissionVisible(task,task.completedAt+4999),true);
    assert.equal(f.submissionVisible(task,task.completedAt+5000),false);
    assert.equal(f.writes.length,1);
    assert.doesNotMatch([...f.storage.values()].join(''),/不持久化/);
    assert.equal(fixture(hosts,f.storage).tasks()[0].id,task.id);
    assert.equal(fixture(hosts,f.storage,'other').tasks().length,0);
  });
}

test('断线后刷新只按原编号核对，错误编号不得报成功',async()=>{
  const f=fixture(['host']);
  const sent=f.send(), id=f.tasks()[0].id;
  f.bridge.rejectPending();
  await assert.rejects(sent);
  const g=fixture(['host'],f.storage);
  const [task]=g.tasks();
  assert.equal(task.state,'unknown');
  for(const commandId of ['other',id]) {
    const checked=g.checkDirectReceipt('host',task);
    const request=g.writes.at(-1);
    assert.equal(request.method,'command.status');
    assert.deepEqual(request.params,{commandId:id});
    g.respond(request,{state:'done',result:{ok:true,commandId}});
    if(commandId!==id)await assert.rejects(checked,/勿重复提交/);
    else await checked;
  }
  assert.equal(task.state,'succeeded');
  assert.equal(g.writes.length,2);
});

test('明确失败可收起，错误原文不落盘，换代后不接纳旧回复',async()=>{
  const f=fixture(['one','two']);
  const send=f.send();
  f.respond(f.writes[0],null,{code:'REJECTED',message:'合成错误详情',outcomeUnknown:false});
  await assert.rejects(send);
  const [failed]=f.tasks();
  assert.equal(failed.state,'failed');
  assert.equal(failed.error,'合成错误详情');
  f.dismissDirectTask('two',failed);
  assert.equal(f.submissionVisible(failed,Date.now()),false);
  assert.doesNotMatch([...f.storage.values()].join(''),/合成错误详情/);
  const again=f.send(), request=f.writes.at(-1);
  f.connection.computers[1].instanceGeneration='next';
  f.watches[1]();
  f.respond(request,{ok:true,commandId:request.requestId});
  await again;
  assert.equal(f.tasks()[0].state,'unknown');
  assert.equal(f.tasks()[1].dismissed,true);
});

test('删除回执目标不一致不能显示已完成，关闭提示不解除删除保护',async()=>{
  const f=fixture(['host']);
  const sent=f.bridge.submitDeletion('thread','example-command-id');
  f.respond(f.writes[0],{deleted:true,threadId:'other',deletedThreadIds:['other']});
  await assert.rejects(sent,/核对/);
  const [task]=f.tasks();
  assert.equal(task.state,'unknown');
  f.dismissDirectTask('host',task);
  assert.equal(f.bridge.pendingCommand('host','thread'),task.id);
  assert.equal(f.writes.length,1);
});
