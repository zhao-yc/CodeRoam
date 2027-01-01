import assert from 'node:assert/strict';
import { CliAppServer, resolveCli } from '../apps/bridge/cli-app-server.mjs';

// 模型分两段放行，确保手机确实在执行中收到进度，不能用最终历史代替实时验收。
export async function checkObserver({executable,home,cwd,request,event,next,host={},modelResponse}) {
  const owner = new CliAppServer({executable:await resolveCli(executable),home,cwd});
  try {
    await owner.initialize();
    const {thread:{id:threadId}} = await owner.call('thread/start',{cwd});
    const {turn} = await owner.call('turn/start',{threadId,input:[{type:'text',text:'合成的外部执行任务'}]},true);
    const res = await modelResponse();
    const id = 'resp_observed';
    res.writeHead(200,{'Content-Type':'text/event-stream'});
    const emit = (type,fields) => res.write('event: '+type+'\ndata: '+JSON.stringify({type,...fields})+'\n\n');
    const output = [];
    const message = (phase,text) => {
      const index = output.length;
      const item = {type:'message',role:'assistant',id:'msg_step_'+index,content:[],phase};
      emit('response.output_item.added',{item,output_index:index});
      emit('response.output_text.delta',{item_id:item.id,output_index:index,content_index:0,delta:text});
      item.content = [{type:'output_text',text}];
      emit('response.output_item.done',{item,output_index:index});
      output.push(item);
    };
    emit('response.created',{response:{id,status:'in_progress'}});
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
    const reopened = await request('thread.watch',{threadId},host);
    assert.ok(reopened.snapshot.liveReadOnly && reopened.snapshot.messages.some(m=>m.text==='外部进度已写入'));
    message('final_answer','外部任务完成');
    emit('response.completed',{response:{id,status:'completed',output}});
    res.end();
    const result = await next(e=>e.type==='event' && e.snapshot?.threadId===threadId && !e.snapshot.activeTurnId &&
      e.snapshot.latestTurn?.status==='completed' && e.snapshot.messages.some(m=>m.text==='外部任务完成'),'外部完成');
    assert.ok(result.snapshot.readOnly && result.snapshot.liveReadOnly);
    await request('thread.unwatch',{threadId},host);
    console.log('通过：'+(host.hostId?'多实例独立目录':'普通启动')+'，外部持有写入权、只读进度、拒绝写入、离开重开及最终回复');
  } finally {
    await owner.close();
  }
}
