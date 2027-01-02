import {randomUUID} from 'node:crypto';
import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { CliAppServer, resolveCli } from '../apps/bridge/cli-app-server.mjs';

// 另一条手机任务仍在运行时，已完成的聊天必须单独交还给同目录的另一个官方进程。
export async function checkHandoff({executable,home,cwd,projectId,call,event,next}) {
  const {threadId}=await call('thread.create',{projectId,title:'合成交接'});
  const watch=async()=> (await call('thread.watch',{threadId,activate:true})).snapshot;
  const first=await watch();
  const firstMessageGuard={permissionRevision:first.permissionSettings.revision,confirmedFullAccess:false};
  await call('turn.send',{threadId,text:'手机创建并完成'},{firstMessageGuard});
  await event(s=>s.threadId===threadId && s.latestTurn?.status==='completed','等待交接');
  // 保持手机详情可见，再离开并立即重开，覆盖原来的取消订阅延迟窗口。
  await delay(1800);
  assert.ok(!(await watch()).readOnly);
  await call('thread.unwatch',{threadId});
  assert.ok(!(await watch()).readOnly);
  let occupied;
  const desktop=new CliAppServer({executable:await resolveCli(executable),home,cwd});
  try {
    await desktop.initialize();
    const {thread}=await desktop.call('thread/resume',{threadId});
    assert.equal(thread.id,threadId);
    occupied=await event(s=>s.threadId===threadId && s.liveReadOnly,'桌面接手');
    await assert.rejects(call('turn.send',{threadId,text:'不得抢写'}),/THREAD_IN_USE/);
    assert.equal((await desktop.call('thread/queue/list',{threadId})).data.length,0);
  } finally {
    await desktop.close();
  }
  await next(e=>e.type==='event' && e.seq>occupied.seq && e.snapshot?.threadId===threadId && !e.snapshot.readOnly,'桌面释放后恢复输入');
  await call('turn.send',{threadId,text:'交接后续聊'});
  const done=await event(s=>s.threadId===threadId && s.latestTurn?.status==='completed'
    && s.messages.some(m=>m.text==='交接后续聊'),'交接后完成');
  for (const text of ['手机创建并完成','交接后续聊']) assert.equal(done.snapshot.messages.filter(m=>m.text===text).length,1);
  await call('thread.unwatch',{threadId});
  console.log('通过：并发任务期间手机完成、反复打开、另一官方进程接手、释放后原编号续聊一次');
}

// 模型分两段放行，确保手机确实在执行中收到进度，不能用最终历史代替实时验收。
export async function checkObserver({executable,home,cwd,request,event,next,host={},modelResponse}) {
  const owner = new CliAppServer({executable:await resolveCli(executable),home,cwd});
  try {
    await owner.initialize();
    const first = await request('threads.watch',{},host);
    const {thread:{id:threadId}} = await owner.call('thread/start',{cwd});
    const row = result => result.threads.find(t=>t.id===threadId);
    const listEvent = (after,match,label)=>next(e=>e.type==='threads.event' &&
      (!host.hostId || e.hostId===host.hostId) && e.revision>after && row(e) && match(row(e)),label);
    const {turn} = await owner.call('turn/start',{threadId,input:[{type:'text',text:'合成的外部执行任务'}]},true);
    let res = await modelResponse();
    let id = 'resp_observed';
    res.writeHead(200,{'Content-Type':'text/event-stream'});
    const emit = (type,fields) => res.write('event: '+type+'\ndata: '+JSON.stringify({type,...fields})+'\n\n');
    const output = [];
    const message = (phase,text) => {
      const index = output.length;
      const item = {type:'message',role:'assistant',id:'msg_'+id+'_'+index,content:[],phase};
      emit('response.output_item.added',{item,output_index:index});
      emit('response.output_text.delta',{item_id:item.id,output_index:index,content_index:0,delta:text});
      item.content = [{type:'output_text',text}];
      emit('response.output_item.done',{item,output_index:index});
      output.push(item);
    };
    emit('response.created',{response:{id,status:'in_progress'}});
    // 没有订阅详情，列表也必须独立发现桌面发起的新任务。首次读取和推送都要有状态。
    const active = r => r.status==='active' && r.activeTurnId===turn.id;
    await listEvent(first.revision,active,'未打开详情的列表开始推送');
    assert.ok(active(row(await request('threads.list',{},host))));
    assert.ok(active(row(await request('threads.watch',{},host))));
    if (host.hostId) assert.equal(row(await request('threads.list')),undefined);
    const watched = await request('thread.watch',{threadId,activate:true},host);
    assert.ok(watched.snapshot.liveReadOnly && watched.snapshot.readOnly && !watched.cliActivated);
    assert.equal(watched.snapshot.activeTurnId,turn.id);
    await assert.rejects(request('turn.stop',{threadId,expectedTurnId:turn.id},host),/THREAD_IN_USE/);
    await assert.rejects(request('turn.send',{threadId,text:'不得干预'},host),/THREAD_IN_USE/);
    await assert.rejects(request('approval.reply',{threadId,turnId:turn.id,approvalId:'external',decision:'decline'},host),/THREAD_IN_USE/);
    if (host.hostId) await assert.rejects(request('thread.watch',{threadId}),/THREAD_NOT_FOUND/);
    message('commentary','外部进度已写入');
    const update = await event(s=>s.threadId===threadId && s.messages.some(m=>m.text==='外部进度已写入'),'外部进度');
    assert.equal(update.snapshot.activeTurnId,turn.id);
    assert.ok(update.snapshot.liveReadOnly && update.snapshot.readOnly);
    assert.equal((await owner.call('thread/read',{threadId})).thread.status.type,'active');
    await request('thread.unwatch',{threadId},host);
    assert.ok(active(row(await request('threads.list',{},host))));
    const reopened = await request('thread.watch',{threadId},host);
    assert.ok(reopened.snapshot.liveReadOnly && reopened.snapshot.messages.some(m=>m.text==='外部进度已写入'));
    message('final_answer','外部任务完成');
    emit('response.completed',{response:{id,status:'completed',output}});
    res.end();
    const result = await next(e=>e.type==='event' && e.snapshot?.threadId===threadId && !e.snapshot.activeTurnId &&
      e.snapshot.latestTurn?.status==='completed' && e.snapshot.messages.some(m=>m.text==='外部任务完成'),'外部完成');
    assert.ok(result.snapshot.readOnly && result.snapshot.liveReadOnly);
    assert.equal(result.snapshot.desktopTurnId,undefined);
    await assert.rejects(request('turn.send',{threadId,text:'不能代发',expectedTurnId:turn.id},host),/THREAD_IN_USE/);
    assert.equal((await owner.call('thread/queue/list',{threadId})).data.length,0);
    await request('thread.unwatch',{threadId},host);
    // 离开详情后同一聊天再次启动并正常结束，不能靠详情快照或旧轮次清掉转圈。
    const idle = await request('threads.list',{},host);
    assert.ok(!row(idle).activeTurnId && row(idle).status!=='active');
    const third = await owner.call('turn/start',{threadId,input:[{type:'text',text:'只看列表'}]},true);
    res = await modelResponse();
    id = 'resp_list';
    output.length = 0;
    res.writeHead(200,{'Content-Type':'text/event-stream'});
    emit('response.created',{response:{id,status:'in_progress'}});
    const started = await listEvent(idle.revision,r=>r.activeTurnId===third.turn.id,'列表再次开始');
    message('final_answer','列表任务完成');
    emit('response.completed',{response:{id,status:'completed',output}});
    res.end();
    await listEvent(started.revision,r=>!r.activeTurnId && r.status!=='active','列表独立结束');
    assert.equal((await request('thread.watch',{threadId},host)).snapshot.readOnly,true);
    await owner.close();
    await event(s=>s.threadId===threadId && !s.readOnly && s.messages.some(m=>m.text==='列表任务完成'),'释放后恢复原会话');
    await request('turn.send',{threadId,text:'恢复原会话'},host);
    res = await modelResponse();
    id = 'resp_continued';
    output.length = 0;
    res.writeHead(200,{'Content-Type':'text/event-stream'});
    emit('response.created',{response:{id,status:'in_progress'}});
    message('final_answer','续聊完成');
    emit('response.completed',{response:{id,status:'completed',output}});
    res.end();
    const done = await event(s=>s.threadId===threadId && !s.activeTurnId && s.messages.some(m=>m.text==='续聊完成'),'本进程续聊');
    for (const text of ['外部任务完成','恢复原会话','续聊完成']) assert.equal(done.snapshot.messages.filter(m=>m.text===text).length,1);
    await request('thread.unwatch',{threadId},host);
    await request('threads.unwatch',{},host);
    console.log('通过：'+(host.hostId?'多实例独立目录':'普通启动')+'，未打开详情时的列表运行状态、重新订阅、离开详情后开始和结束');
    console.log('通过：'+(host.hostId?'多实例独立目录':'普通启动')+'，外部持有写入权、只读进度、拒绝干预、离开重开、空闲不代发、原进程释放后恢复原聊天');
  } finally {
    await owner.close();
  }
}
