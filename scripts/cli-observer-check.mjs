import {randomUUID} from 'node:crypto';
import assert from 'node:assert/strict';
import { CliAppServer, resolveCli } from '../apps/bridge/cli-app-server.mjs';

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
    assert.equal(result.snapshot.desktopTurnId,turn.id);
    const send = {threadId,text:'接续已完成任务',expectedTurnId:turn.id,images:[],attachments:[]};
    await assert.rejects(request('turn.send',{...send,expectedTurnId:'stale'},host),/THREAD_IN_USE/);
    const requestId = randomUUID();
    const added = await request('turn.send',send,{...host,requestId});
    assert.equal(added.queued,true);
    assert.deepEqual(await request('turn.send',send,{...host,requestId}),added);
    await assert.rejects(request('turn.send',send,host),/THREAD_IN_USE/);
    const queue = await owner.call('thread/queue/list',{threadId});
    assert.equal(queue.data.length,1);
    assert.equal(queue.data[0].clientUserMessageId,requestId);
    assert.equal(queue.data[0].input[0].text,send.text);
    // 回环测试中由原持有进程模拟桌面取件，手机桥接不能替它启动回合。
    const second = await owner.call('thread/queue/start',{threadId},true);
    assert.notEqual(second.turn.id,turn.id);
    res = await modelResponse();
    id = 'resp_continued';
    output.length = 0;
    res.writeHead(200,{'Content-Type':'text/event-stream'});
    emit('response.created',{response:{id,status:'in_progress'}});
    message('final_answer','续聊完成');
    emit('response.completed',{response:{id,status:'completed',output}});
    res.end();
    const done = await event(s=>s?.threadId===threadId && s.desktopTurnId===second.turn.id,'续聊完成');
    for (const text of ['外部任务完成',send.text,'续聊完成']) assert.equal(done.snapshot.messages.filter(m=>m.text===text).length,1);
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
    await request('threads.unwatch',{},host);
    console.log('通过：'+(host.hostId?'多实例独立目录':'普通启动')+'，未打开详情时的列表运行状态、重新订阅、离开详情后开始和结束');
    console.log('通过：'+(host.hostId?'多实例独立目录':'普通启动')+'，外部持有写入权、只读进度、拒绝干预、离开重开、末轮续聊、去重与原进程取件');
  } finally {
    await owner.close();
  }
}
