import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { randomBytes, randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { WebSocket } from 'ws';
import { createRelay } from '../apps/relay/server.mjs';
import { tokenHash } from '../packages/protocol/contracts.mjs';
import { createInterface } from 'node:readline';

// 只让真实 CLI 连接临时回环模型，既不使用本机账号，也不向公网发送会话。
const executable = process.argv[2] || process.env.CODEX_CLI_PATH;
const backend = path.resolve(process.env.CODEROAM_WORKER_EXE || ('apps/desktop-manager/src-tauri/target/release/coderoam-worker' + (process.platform === 'win32' ? '.exe' : '')));
assert.ok(fs.statSync(backend).isFile(), '请先编译 Rust 后台程序');
const root = fs.mkdtempSync(path.join(os.tmpdir(),'coderoam-cli-'));
const home = path.join(root,'home'), cwd = path.join(root,'workspace');
fs.mkdirSync(home); fs.mkdirSync(cwd);
let calls = 0;
const model = http.createServer(async (req,res) => {
  if (req.method !== 'POST' || !req.url.endsWith('/responses')) {res.writeHead(404).end(); return;}
  for await (const _ of req) { /* 不记录模型请求或工具输出。 */ }
  const n = ++calls, id = 'resp_' + n;
  res.writeHead(200,{'Content-Type':'text/event-stream'});
  const emit = (type,fields) => res.write('event: '+type+'\ndata: '+JSON.stringify({type,...fields})+'\n\n');
  emit('response.created',{response:{id,status:'in_progress'}});
  if (n===2) return;
  // 只测试拒绝。若 CLI 未要求确认，这条合成指令也仅打印固定文本。
  const item = n===3 ? {type:'function_call',id:'fc_3',call_id:'safe_call',name:'exec_command',
    arguments:JSON.stringify({cmd:'echo coderoam-check',sandbox_permissions:'require_escalated',justification:'是否进行合成输出测试？'})} :
    {type:'message',role:'assistant',id:'msg_'+n,content:[],phase:'final_answer'};
  emit('response.output_item.added',{item,output_index:0});
  if (item.type === 'message') {
    for (const delta of ['合成','回复']) {
      emit('response.output_text.delta',{item_id:item.id,output_index:0,content_index:0,delta});
      await delay(200);
    }
    item.content = [{type:'output_text',text:'合成回复'}];
  }
  emit('response.output_item.done',{item,output_index:0});
  emit('response.completed',{response:{id,status:'completed',output:[item]}});
  res.end();
});

const hostId = randomUUID(), hostToken = randomBytes(32).toString('base64url'), phoneToken = randomBytes(32).toString('base64url');
const relay = createRelay({identities:[
  {id:hostId,hostId,role:'host',tokenSha256:tokenHash(hostToken)},
  {id:'cli-test',role:'mobile',hostIds:[hostId],tokenSha256:tokenHash(phoneToken)},
]});
let worker, phone, generation;
async function disconnect() {
  if (!worker || worker.exitCode !== null) return;
  const exit = once(worker,'exit');
  worker.stdin.end();
  const deadline = setTimeout(()=>worker.kill(),6000);
  try { assert.equal((await exit)[0],0,'桥接必须随父进程断开正常退出'); }
  finally { clearTimeout(deadline); }
}
const frames = [];
async function next(match,label) {
  const until = Date.now()+16000;
  while (Date.now()<until) {
    const index = frames.findIndex(match);
    if (index>=0) return frames.splice(index,1)[0];
    await delay(20);
  }
  throw new Error(label+' 超时，回环请求次数 '+calls);
}
async function request(method,params={},extra={}) {
  const requestId = randomUUID();
  phone.send(JSON.stringify({v:1,type:'request',requestId,hostId,method,params,expectedGeneration:generation,...extra}));
  const result = await next(m=>m.type==='response' && m.requestId===requestId,method);
  if (result.error) throw new Error(method+' '+result.error.code);
  return result.result;
}
const event = (match,label) => next(m=>m.type==='event' && match(m.snapshot),label);
try {
  await new Promise(resolve=>model.listen(0,'127.0.0.1',resolve));
  fs.writeFileSync(path.join(home,'config.toml'),[
    'model_provider="loopback"','model="gpt-5"','model_reasoning_effort="medium"',
    'approval_policy="on-request"','sandbox_mode="read-only"','[model_providers.loopback]','name="test"',
    'base_url="http://127.0.0.1:'+model.address().port+'/v1"','wire_api="responses"','',
  ].join('\n'));
  const {port} = await relay.listen(0,'127.0.0.1');
  const relayUrl = 'ws://127.0.0.1:'+port+'/ws';
  phone = new WebSocket(relayUrl,{headers:{Authorization:'Bearer '+phoneToken}});
  phone.on('message',bytes=>frames.push(JSON.parse(bytes.toString())));
  const second = path.join(root,'other');
  fs.mkdirSync(second);
  fs.copyFileSync(path.join(home,'config.toml'),path.join(second,'config.toml'));
  const connect = async (multiInstance=false) => {
    const config = {hostId,token:hostToken,relayUrl,codexHome:home,cliWorkspaces:[cwd],multiInstance,
      dataPath:root,cliHomes:[second],codexCliPath:executable,connectionBackend:'cli'};
    const file = path.join(root,'bridge.json');
    fs.writeFileSync(file,JSON.stringify(config),{mode:0o600});
    const env = {CODEX_HOME:home};
    for (const k of ['PATH','SystemRoot','TEMP','TMP','LOCALAPPDATA','USERPROFILE','HOME','ProgramFiles','APPDATA']) if (process.env[k]) env[k] = process.env[k];
    // 模拟桌面父管道，实际运行 Rust 守护和桥接。结束测试时只关闭管道。
    worker = spawn(backend,['--coderoam-worker','supervisor'],{cwd,env,windowsHide:true,stdio:['pipe','pipe','ignore']});
    const output=createInterface({input:worker.stdout});
    const first=once(output,'line');
    worker.stdin.write(JSON.stringify({type:'hello',version:1,role:'supervisor',paired:{configuration:file,projectRoot:root}})+'\n');
    const [line]=await Promise.race([first,once(worker,'exit').then(()=>{throw Error('Rust 守护在握手前已退出')})]);
    assert.equal(JSON.parse(line).type,'ready');
    const online = m=>m.hosts?.filter(h=>h.online && h.instanceGeneration && h.instanceGeneration!==generation);
    const hosts = online(await next(m=>online(m)?.length===(multiInstance?2:1),'实例上线'));
    generation = hosts.find(h=>h.id===hostId).instanceGeneration;
    // 本机开关跨守护重启保留。暂停期间继续验收显式订阅、发送和审批。
    const control = async message => {
      const answer = once(output,'line',{signal:AbortSignal.timeout(6000)});
      worker.stdin.write(JSON.stringify(message)+'\n');
      const reply = JSON.parse((await answer)[0]);
      assert.equal(reply.type,'health');
      return reply.value.backgroundSyncEnabled;
    };
    assert.equal(await control({type:'health'}), !multiInstance);
    assert.equal(await control({type:'set_background_sync',enabled:multiInstance}),multiInstance);
    assert.equal(JSON.parse(fs.readFileSync(path.join(root,'background-sync.json'),'utf8')).enabled,multiInstance);
    return hosts.find(h=>h.id!==hostId);
  };
  await connect();
  const {projects} = await request('projects.list'), projectId = projects[0].id;
  assert.equal((await request('thread.create.settings',{projectId})).settings.effort,'medium');
  const {threadId} = await request('thread.create',{projectId,title:'合成聊天'});
  const watched = await request('thread.watch',{threadId,activate:true});
  assert.equal(watched.cliActivated,true);
  const permissions = await request('thread.permissions.read',{threadId});
  assert.equal(permissions.mode,'read-only');
  const send = text=>request('turn.send',{threadId,text,images:[],attachments:[]},
    {firstMessageGuard:{permissionRevision:permissions.revision,confirmedFullAccess:false}});
  await send('测试流式回复');
  await event(s=>s.messages.some(m=>m.text==='合成'),'增量');
  await event(s=>!s.activeTurnId && s.messages.some(m=>m.text==='合成回复'),'完整回复');
  assert.equal(calls,1);
  console.log('通过：真实 CLI、新建、权限、回环中转、增量与完成事件');
  frames.length = 0;
  await send('测试停止');
  const active = await event(s=>s.activeTurnId,'回合开始');
  for (let i=0;i<100 && calls<2;i++) await delay(30);
  assert.equal(calls,2);
  await request('turn.stop',{threadId,expectedTurnId:active.snapshot.activeTurnId});
  await event(s=>!s.activeTurnId && s.turns.some(t=>t.status==='interrupted'),'停止');
  console.log('通过：停止当前回合');
  frames.length = 0;
  await send('测试审批拒绝');
  const approval = (await event(s=>s.approvals.length===1,'原生审批')).snapshot.approvals[0];
  assert.match(approval.detail,/coderoam-check/);
  await assert.rejects(request('approval.reply',{threadId,turnId:approval.turnId,approvalId:'stale',decision:'decline'}),/STALE_APPROVAL/);
  await request('approval.reply',{threadId,turnId:approval.turnId,approvalId:approval.id,decision:'decline'});
  await event(s=>!s.activeTurnId && !s.approvals.length,'审批后完成');
  console.log('通过：真实 CLI 审批、手机协议拒绝与解决回执');
  await disconnect();
  const other = await connect(true);
  const isolated = await request('threads.list',{},{hostId:other.id,expectedGeneration:other.instanceGeneration});
  assert.equal(isolated.threads.length,0);
  await assert.rejects(request('thread.watch',{threadId},{hostId:other.id,expectedGeneration:other.instanceGeneration}),/THREAD_NOT_FOUND/);
  console.log('通过：父进程断开收尾、双目录实例隔离、拒绝跨实例恢复');
  const list = await request('threads.watch');
  assert.ok(list.threads.some(t=>t.id===threadId),'重启后列表缺少原聊天');
  const read = await request('thread.history',{threadId});
  assert.ok(read.snapshot.messages.some(m=>m.text==='合成回复'));
  const restored = await request('thread.watch',{threadId,activate:true});
  assert.equal(restored.snapshot.threadId,threadId);
  assert.ok(restored.snapshot.messages.some(m=>m.text==='合成回复'));
  frames.length = 0;
  await send('继续原聊天');
  await event(s=>!s.activeTurnId && s.messages.some(m=>m.text==='继续原聊天'),'续聊完成');
  console.log('通过：重启后列出、只读历史、恢复同一聊天并续发');
} finally {
  phone?.terminate();
  await disconnect();
  await relay.close();
  model.closeAllConnections();
  model.close();
  fs.rmSync(root,{recursive:true,force:true,maxRetries:4});
}
