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
import { checkHandoff, checkObserver } from './cli-observer-check.mjs';

// 只让真实 CLI 连接临时回环模型，既不使用本机账号，也不向公网发送会话。
const executable = process.argv[2] || process.env.CODEX_CLI_PATH;
const backend = path.resolve(process.env.CODEROAM_WORKER_EXE || ('apps/desktop-manager/src-tauri/target/release/coderoam-worker' + (process.platform === 'win32' ? '.exe' : '')));
assert.ok(fs.statSync(backend).isFile(), '请先编译 Rust 后台程序');
const root = fs.mkdtempSync(path.join(os.tmpdir(),'coderoam-cli-'));
const home = path.join(root,'home'), cwd = path.join(root,'workspace');
fs.mkdirSync(home); fs.mkdirSync(cwd);
const secondHome = path.join(root,'other');
let calls = 0, scenario = '', finishHeld;
// 将每种写操作限定在本次新建的合成会话里，两种启动方式复用相同的断言。
async function checkFeatures(projectId,host={}) {
  const call=(method,p={},extra={})=>request(method,p,{...host,...extra});
  await checkCliPermissions(projectId,call,host);
  const {threadId}=await call('thread.create',{projectId,title:'独立操作测试'});
  const run=(method,p={},extra={})=>call(method,{threadId,...p},extra);
  const wait=(match,label)=>event(s=>s.threadId===threadId&&match(s),label);
  const projects=await call('projects.list');
  assert.equal(projects.newConversationMode,'cliDirect');
  assert.equal(projects.connectionBackend,'cli');
  const initial=(await run('thread.watch')).snapshot;
  for (const flag of ['supportsTurnRetry','supportsMessageQueue','supportsHistoryPages','supportsExecutionSettings']) assert.equal(initial[flag],true,flag);
  const guard={firstMessageGuard:{permissionRevision:initial.permissionSettings.revision,confirmedFullAccess:false}};
  await assert.rejects(run('thread.settings.update',{changes:{sandbox:'danger-full-access'}}),/BAD/);
  const settings=await run('thread.settings.update',{changes:{mode:'plan'}});
  assert.equal(settings.settings.mode,'plan');
  assert.equal((await run('thread.plugins.read')).supportsPluginSelection,true);
  await assert.rejects(run('turn.send',{text:'失效插件',pluginIds:['not-installed-example']},guard),/PLUGIN_UNAVAILABLE/);
  const refs=await call('threads.mentions',{excludeThreadId:threadId,limit:10});
  const selected=refs.threads.find(t=>t.id!==threadId);
  assert.ok(selected);
  await assert.rejects(run('turn.send',{text:'不可自引',threadMentionIds:[threadId]},guard),/THREAD_MENTION_SELF/);
  const uploadId=randomUUID();
  const data=Buffer.from('sample').toString('base64');
  await assert.rejects(run('attachment.begin',{uploadId,name:'../escape.txt',size:6}),/BAD_/);
  await run('attachment.begin',{uploadId,name:'sample.txt',size:6});
  await assert.rejects(run('attachment.chunk',{uploadId,data,index:1}),/BAD_/);
  await run('attachment.chunk',{uploadId,data,index:0});
  await run('attachment.finish',{uploadId});
  scenario='question';
  await run('turn.send',{text:'计划测试',threadMentionIds:[selected.id],attachments:[uploadId]},guard);
  const group=(await wait(s=>s.questionGroups.length,'原生提问')).snapshot.questionGroups[0];
  assert.ok(modelSawReference&&modelSawFile);
  const files=fs.readdirSync(path.join(cwd,'.codex-attachments'),{recursive:true}).filter(name=>name.endsWith('sample.txt'));
  assert.ok(files.length);
  assert.equal(fs.readFileSync(path.join(cwd,'.codex-attachments',files.at(-1)),'utf8'),'sample');
  assert.equal(group.kind,'native');
  const answer={questionGroupId:group.id,turnId:group.turnId,answers:[{questionId:'choice',text:'甲'}]};
  await assert.rejects(run('question.reply',{...answer,turnId:'old'}),/STALE_QUESTION/);
  await run('question.reply',answer);
  await wait(s=>!s.activeTurnId&&!s.questionGroups.length&&s.messages.some(m=>m.text==='合成回复'),'问题解决');
  await run('thread.settings.update',{changes:{mode:'default'}});
  frames.length=0;
  scenario='hold';
  await run('turn.send',{text:'开始验证队列',choices:{mode:'default'}});
  const expectedTurnId=(await wait(s=>s.activeTurnId,'忙时操作')).snapshot.activeTurnId;
  await assert.rejects(run('turn.steer',{text:'错误回合',expectedTurnId:'old'}),/STALE_TURN/);
  await checkHandoff({executable,home:host.hostId?secondHome:home,cwd,projectId,call,event,next});
  assert.equal((await run('thread.watch')).snapshot.activeTurnId,expectedTurnId,'交接另一聊天不能中断在途任务');
  const options = await run('thread.settings.read');
  const available = options.models.find(m=>m.id===options.settings.model)?.efforts ?? [];
  if (available.length) await run('thread.settings.update',{changes:{effort:available[0]}});
  else await assert.rejects(run('thread.settings.update',{changes:{effort:'invalid'}}),/BAD_PARAMS/);
  const enqueue=text=>run('turn.send',{text,queueAction:'enqueue'});
  const before = await stopImpact(1,0);
  const first=await enqueue('先取回');
  assert.equal(first.queued,true);
  // 用户读提示期间新增的消息不能被旧确认一起丢弃。取消确认后仍可编辑和继续执行。
  await stopImpact(1,1,before.revision);
  const edit=await run('turn.send',{queueAction:'edit',queueId:first.queueId});
  assert.equal(edit.draft.text,'先取回');
  await stopImpact(1,1);
  await run('turn.send',{queueAction:'cancel',queueId:first.queueId});
  await stopImpact(1,0);
  await enqueue('自动开始');
  await run('turn.steer',{text:'同轮追加',expectedTurnId});
  await wait(s=>s.queuedMessages.length===1,'显示等待消息');
  assert.ok(finishHeld);
  finishHeld();
  await wait(s=>!s.activeTurnId&&!s.queuedMessages.length&&s.messages.some(m=>m.text==='自动开始'),'自动开始后完成');
  frames.length=0;
  scenario='failure';
  await run('turn.send',{text:'测试失败重试'});
  const failed=(await wait(s=>s.latestTurn?.status==='failed','失败回合')).snapshot.latestTurn.turnId;
  await assert.rejects(run('turn.retry',{expectedTurnId:'old'}),/STALE_TURN/);
  await run('turn.retry',{expectedTurnId:failed});
  await wait(s=>s.latestTurn?.status==='completed'&&s.latestTurn.turnId!==failed,'重试成功');
  const page=await run('thread.history',{page:true,before:'',beforeMessageId:''});
  assert.ok(page.messages.some(m=>m.text==='自动开始'));
  assert.equal((await run('thread.read')).read,true);
  const g=await run('thread.goal.read');
  assert.equal(g.goalRevision,'none');
  const created=await run('thread.goal.update',{action:'create',objective:'合成测试',expectedRevision:g.goalRevision});
  await assert.rejects(run('thread.goal.update',{action:'clear',expectedRevision:'none'}),/GOAL_CHANGED/);
  await run('thread.goal.update',{action:'clear',expectedRevision:created.goalRevision});
  assert.equal((await run('thread.goal.read')).goal,null);
  console.log('通过：'+(host.hostId?'双实例':'普通启动')+'，计划、原生问题、追加、排队与撤回、重试、历史、已读、目标版本检查');
  const method=host.hostId?'thread.delete':'thread.archive';
  // 目标激活会触发新回合，清除目标后也须等到该回合真正完成。
  for(let i=0;i<40;i++){
    await delay(200);
    if ((await run('thread.watch')).snapshot.status==='idle') break;
  }
  const receipt=await run(method);
  assert.equal(receipt.threadId,threadId);
  if (host.hostId) assert.deepEqual(receipt.deletedThreadIds,[threadId]);
  else assert.equal(receipt.archived,true);
  assert.ok(!(await call('threads.list')).threads.some(t=>t.id===threadId));
  console.log('通过：合成聊天'+(host.hostId?'删除':'归档'));
}

// 真实 CLI 仅连接合成模型。完全访问只在无任务的临时会话中切换并回读，发送前恢复受限档位。
async function checkCliPermissions(projectId,call,host) {
  const project=await call('thread.create.permissions',{projectId});
  assert.equal((await call('projects.list')).supportsPermissionSettings,true);
  for(const mode of ['default','auto-review','full-access']) assert.ok(project.options.some(o=>o.id===mode&&o.enabled),mode);
  const {threadId}=await call('thread.create',{projectId,title:'权限切换测试'});
  const run=(method,p={},extra={})=>call(method,{threadId,...p},extra);
  const watch=async()=>(await run('thread.watch')).snapshot;
  const read=()=>run('thread.permissions.read');
  const change=(mode,expectedRevision,confirmedFullAccess=false)=>run('thread.permissions.update',{mode,expectedRevision,confirmedFullAccess});
  assert.equal((await watch()).supportsPermissionSettings,true);
  const initial=await read();
  assert.equal(initial.mode,'read-only');
  await assert.rejects(change('full-access',initial.revision),/BAD_PERMISSIONS|PERMISSION_CONFIRMATION_REQUIRED/);
  await assert.rejects(change('default','0'.repeat(64)),/PERMISSIONS_CHANGED/);
  const full=await change('full-access',initial.revision,true);
  assert.equal(full.ok,true);
  assert.equal((await read()).mode,'full-access');
  await assert.rejects(run('turn.send',{text:'未确认不可发送'},{firstMessageGuard:{permissionRevision:full.revision,confirmedFullAccess:false}}),/PERMISSION_CONFIRMATION_REQUIRED/);
  const normal=await change('default',full.revision);
  assert.equal((await read()).mode,'default');
  const guard={firstMessageGuard:{permissionRevision:normal.revision,confirmedFullAccess:false}};
  await run('turn.send',{text:'受限首条消息'},guard);
  const wait=(match,label)=>event(s=>s.threadId===threadId&&match(s),label);
  await wait(s=>!s.activeTurnId&&s.messages.some(m=>m.role==='assistant'),'受限首条消息完成');
  // 等待执行进程释放锁，重新打开权限菜单仍须能选择并在下一次写入时核对。
  await delay(950);
  const reopened=await read();
  assert.equal(reopened.mode,'default','重新取得写入权后仍应保留会话权限');
  const choices={permissionMode:'auto-review',permissionRevision:reopened.revision,confirmedFullAccess:false};
  await assert.rejects(run('turn.send',{text:'过期选择',choices:{...choices,permissionRevision:'0'.repeat(64)}}),/PERMISSIONS_CHANGED/);
  await delay(950);
  finishHeld=undefined;
  scenario='hold';
  await run('turn.send',{text:'随消息切换',choices});
  await wait(s=>s.activeTurnId&&s.permissionSettings?.mode==='auto-review','随消息切换自动审批');
  const auto=await read();
  assert.equal(auto.mode,'auto-review');
  const queued=await run('turn.send',{text:'权限变化后暂停',queueAction:'enqueue'});
  const active=await change('default',auto.revision);
  assert.equal(active.mode,'default');
  assert.notEqual(active.reviewerDeferred,true);
  assert.equal((await read()).mode,'default');
  for(let n=0;n<100&&!finishHeld;n++)await delay(30);
  assert.ok(finishHeld);
  finishHeld();finishHeld=undefined;
  // 完成和队列暂停可合并在同一帧，不能把同一帧消费两次。
  await wait(s=>!s.activeTurnId&&s.messages.some(m=>m.text==='随消息切换')&&
    s.queuedMessages?.some(q=>q.id===queued.queueId&&q.state==='paused'),'权限变化暂停旧队列');
  await stopImpact(0,1);
  await run('turn.send',{queueAction:'cancel',queueId:queued.queueId});
  await run('thread.unwatch');
  await assert.rejects(read(),/THREAD_NOT_FOUND/);
  console.log('通过：'+(host.hostId?'多实例':'普通启动')+'，项目权限、完全访问确认、旧版本拦截、首条发送、随消息切换和运行中审批同步');
}

// 三张不同的合成色块。检查模型实际收到的最后一条用户输入，避免只看手机回显而漏掉丢图。
const pictures = [
  'iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAEElEQVR4nGNgGAWjYBTAAAADEAABPywr7AAAAABJRU5ErkJggg==',
  'iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFElEQVR4nGP4TyJgGNUwqmH4agAAr639H708R/EAAAAASUVORK5CYII=',
  'iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFElEQVR4nGOoJxEwjGoY1TB8NQAAjTl9EJLDg8QAAAAASUVORK5CYII=',
].map(body=>'data:image/png;base64,'+body);
let received,modelSawReference=false,modelSawFile=false;
// 在真实 CLI 的合成回复中嵌入三列本地图片，覆盖流式快照、历史重开和第二实例。
const assistantTable = '\n\n|甲|乙|丙|\n|---|---|---|\n|' + pictures.map((url,index)=>{
  const file = path.join(cwd,'sample-'+index+'.png');
  fs.writeFileSync(file,Buffer.from(url.split(',')[1],'base64'));
  return '![图'+index+']('+file.replaceAll('\\','/')+')';
}).join('|')+'|';
let externalReply;
async function observeExternal(directory,host) {
  let pending = Promise.withResolvers();
  externalReply = res=>pending.resolve(res);
  const modelResponse = async ()=>{
    const timer = setTimeout(()=>pending.reject(new Error('回环模型未收到外部请求')),16000);
    try { return await pending.promise; }
    finally { clearTimeout(timer); pending = Promise.withResolvers(); }
  };
  try {
    await checkObserver({executable,home:directory,cwd,request,event,next,host,modelResponse});
  } finally {
    externalReply = null;
  }
}
const model = http.createServer(async (req,res) => {
  if (req.method !== 'POST' || !req.url.endsWith('/responses')) {res.writeHead(404).end(); return;}
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const body=JSON.parse(Buffer.concat(chunks));
  if(scenario==='question'){
    const input=JSON.stringify(body.input);
    modelSawReference=input.includes('saved_chat') && input.includes('thread://');
    modelSawFile=input.includes('sample.txt');
  }
  const last = body.input.findLast(i=>i.role==='user');
  received = last?.content.filter(i=>i.type==='input_image').map(i=>i.image_url);
  if (externalReply) { externalReply(res); return; }
  const action=scenario;scenario='';
  if(action==='failure'){res.writeHead(400,{'Content-Type':'application/json'});res.end(JSON.stringify({error:{message:'合成测试失败',type:'invalid_request_error'}}));return;}
  const n = ++calls, id = 'resp_' + n;
  res.writeHead(200,{'Content-Type':'text/event-stream'});
  const emit = (type,fields) => res.write('event: '+type+'\ndata: '+JSON.stringify({type,...fields})+'\n\n');
  emit('response.created',{response:{id,status:'in_progress'}});
  if (n===2) return;
  // 只测试拒绝。若 CLI 未要求确认，这条合成指令也仅打印固定文本。
  if(action==='hold') await new Promise(resolve=>{finishHeld=resolve;});
  const item = action==='question' ? {type:'function_call',id:'fc_q',call_id:'question_demo',name:'request_user_input',
    arguments:JSON.stringify({questions:[{header:'选项',id:'choice',question:'请选择合成样例',options:[{label:'甲',description:'第一项'},{label:'乙',description:'第二项'}]}]})} : n===3 ? {type:'function_call',id:'fc_3',call_id:'safe_call',name:'exec_command',
    arguments:JSON.stringify({cmd:'echo coderoam-check',sandbox_permissions:'require_escalated',justification:'是否进行合成输出测试？'})} :
    {type:'message',role:'assistant',id:'msg_'+n,content:[],phase:'final_answer'};
  emit('response.output_item.added',{item,output_index:0});
  if (item.type === 'message') {
    const table = n === 1 || last?.content.some(part=>part.text==='第二实例') ? assistantTable : '';
    for (const delta of ['合成','回复'+table]) {
      emit('response.output_text.delta',{item_id:item.id,output_index:0,content_index:0,delta});
      await delay(200);
    }
    item.content = [{type:'output_text',text:'合成回复'+table}];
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
let worker, phone, generation, control;
async function stopImpact(running,queued,confirmed=null) {
  const impact=await control({type:'prepare_stop',confirmed});
  assert.deepEqual(impact,{revision:impact?.revision,running,queued,writes:0});
  assert.ok(Number.isSafeInteger(impact.revision));
  return impact;
}

// 验证确认确实封闭本次守护下的全部实例，使用独立的回环会话，不触碰真实聊天。
async function checkForceStop(threadId,host={}) {
  const run=(method,p={})=>request(method,{threadId,...p},host);
  await run('thread.watch');
  scenario='hold';
  await run('turn.send',{text:'合成强制停止测试'});
  await run('turn.send',{text:'合成待发消息',queueAction:'enqueue'});
  const {revision}=await stopImpact(1,1);
  assert.equal(await control({type:'prepare_stop',confirmed:revision}),null);
  await assert.rejects(request('threads.list',{},host),/SERVICE_DRAINING/);
  if (host.hostId) await assert.rejects(request('threads.list'),/SERVICE_DRAINING/);
  await disconnect();
  finishHeld?.();
  scenario='';
}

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
  const requestId = extra.requestId ?? randomUUID();
  phone.send(JSON.stringify({v:1,type:'request',requestId,hostId,method,params,expectedGeneration:generation,...extra}));
  const result = await next(m=>m.type==='response' && m.requestId===requestId,method);
  if (result.error) throw new Error(method+' '+result.error.code);
  return result.result;
}
const event = (match,label) => next(m=>m.type==='event' && match(m.snapshot),label);

// 在合成用户目录核验真实 CLI 的工作目录、首发守卫和同一命令去重，不向真实账号创建聊天。
async function checkProjectless(host = {}) {
  const call = (method,params={},extra={}) => request(method,params,{...host,...extra});
  const {projectless,selectedProjectId} = await call('projects.list');
  const {id:projectId} = projectless;
  assert.equal(selectedProjectId,host.hostId ? 'saved-project' : '');
  const base = path.join(root,'Documents','Codex');
  assert.equal(projectless.cwd,base);
  const directories = () => fs.existsSync(base) ? fs.readdirSync(base) : [];
  const before = directories();
  assert.equal((await call('thread.create.settings',{projectId})).settings.effort,'medium');
  assert.ok((await call('thread.create.permissions',{projectId})).options.length);
  assert.equal((await call('thread.create.plugins',{projectId})).supportsPluginSelection,true);
  assert.deepEqual(directories(),before);
  const requestId = randomUUID();
  const created = await call('thread.create',{projectId},{requestId});
  assert.deepEqual(await call('thread.create',{projectId},{requestId}),created);
  const {threadId} = created;
  const {snapshot} = await call('thread.watch',{threadId});
  const added = directories().filter(name=>!before.includes(name));
  assert.deepEqual(added,['chat-'+created.directoryId]);
  assert.equal(snapshot.cwd,path.join(projectless.cwd,added[0]));
  assert.equal(fs.realpathSync(snapshot.cwd),fs.realpathSync(path.join(base,added[0])));
  assert.notEqual(fs.realpathSync(snapshot.cwd),fs.realpathSync(cwd));
  const guard = {permissionRevision:snapshot.permissionSettings.revision,confirmedFullAccess:false};
  await call('turn.send',{threadId,text:'独立聊天测试'},{firstMessageGuard:guard});
  await event(s=>s.threadId===threadId && !s.activeTurnId && s.messages.some(m=>m.text==='合成回复'),'独立聊天首发');
  await call('thread.unwatch',{threadId});
  return threadId;
}

async function checkReplyImages(snapshot,extra={}) {
  const row = snapshot.messages.find(m=>m.role==='assistant' && m.imageCount===3);
  assert.ok(row,'助手本地图片应出现在快照中');
  assert.deepEqual(row.text.split('\n').at(-1).split('|').slice(1,-1),pictures.map((_,i)=>'![图'+i+'](coderoam-image:'+i+')'));
  assert.doesNotMatch(JSON.stringify(snapshot),/sample-\d\.png|data:image/);
  for (const [imageIndex,data] of pictures.entries()) {
    const part = await request('thread.images',{threadId:snapshot.threadId,messageId:row.id,imageIndex,chunkIndex:0},extra);
    assert.deepEqual(part,{imageCount:3,chunkCount:1,data});
  }
  return row.id;
}

async function checkImages(snapshot,text,images,extra={}) {
  const row = snapshot.messages.find(m=>m.role==='user' && m.text===text && m.imageCount===images.length);
  assert.ok(row,'消息缺少图片数量或正文不符');
  assert.ok(!JSON.stringify(snapshot).includes('data:image/'),'快照不得携带图片正文');
  for (const [imageIndex,source] of images.entries()) {
    const result = await request('thread.images',{threadId:snapshot.threadId,messageId:row.id,imageIndex,chunkIndex:0},extra);
    assert.deepEqual(result,{imageCount:images.length,chunkCount:1,data:source});
  }
  return row.id;
}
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
  const second = secondHome;
  fs.mkdirSync(second);
  fs.copyFileSync(path.join(home,'config.toml'),path.join(second,'config.toml'));
  const connect = async (multiInstance=false,restricted=true) => {
    const config = {hostId,token:hostToken,relayUrl,codexHome:home,cliWorkspaces:restricted?[cwd]:undefined,multiInstance,
      dataPath:root,cliHomes:[second],codexCliPath:executable,connectionBackend:'cli'};
    const file = path.join(root,'bridge.json');
    fs.writeFileSync(file,JSON.stringify(config),{mode:0o600});
    const env = {CODEX_HOME:home};
    for (const k of ['PATH','SystemRoot','TEMP','TMP','LOCALAPPDATA','USERPROFILE','HOME','ProgramFiles','APPDATA']) if (process.env[k]) env[k] = process.env[k];
    env.USERPROFILE = env.HOME = root;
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
    control = async message => {
      const answer = once(output,'line',{signal:AbortSignal.timeout(6000)});
      worker.stdin.write(JSON.stringify(message)+'\n');
      const reply = JSON.parse((await answer)[0]);
      if (message.type==='prepare_stop') {
        assert.equal(reply.type,'prepared');
        return reply.impact;
      }
      assert.equal(reply.type,'health');
      return reply.value.backgroundSyncEnabled;
    };
    assert.equal(await control({type:'health'}), !multiInstance);
    assert.equal(await control({type:'set_background_sync',enabled:multiInstance}),multiInstance);
    assert.equal(JSON.parse(fs.readFileSync(path.join(root,'background-sync.json'),'utf8')).enabled,multiInstance);
    return hosts.find(h=>h.id!==hostId);
  };
  await connect();
  const {projects,projectless} = await request('projects.list'), projectId = projects[0].id;
  assert.equal(projectless,undefined);
  await assert.rejects(request('thread.create',{projectId:'coderoam:projectless'}),/PROJECT_NOT_FOUND/);
  const defaults = await request('thread.create.settings',{projectId});
  assert.equal(defaults.settings.effort,'medium');
  assert.equal(defaults.models.find(m=>m.id===defaults.settings.model)?.supportsImages,true);
  const {threadId} = await request('thread.create',{projectId,title:'合成聊天'});
  const watched = await request('thread.watch',{threadId,activate:true});
  assert.equal(watched.cliActivated,true);
  assert.equal(watched.snapshot.supportsImages,true);
  assert.equal(watched.snapshot.supportsAttachments,true);
  assert.equal((await request('thread.settings.read',{threadId})).models[0].supportsImages,true);
  const permissions = await request('thread.permissions.read',{threadId});
  assert.equal(permissions.mode,'read-only');
  const send = (text,images=[])=>request('turn.send',{threadId,text,images,attachments:[]},
    {firstMessageGuard:{permissionRevision:permissions.revision,confirmedFullAccess:false}});
  await assert.rejects(send('无效图片',['https://example.com/a.png']),/BAD_IMAGES/);
  await send('测试流式回复',pictures);
  await event(s=>s.messages.some(m=>m.text==='合成'),'增量');
  const first = await event(s=>!s.activeTurnId && s.messages.some(m=>m.text.startsWith('合成回复')),'完整回复');
  assert.deepEqual(received,pictures);
  await checkImages(first.snapshot,'测试流式回复',pictures);
  await checkReplyImages(first.snapshot);
  assert.equal(calls,1);
  console.log('通过：普通启动、真实 CLI、首条图文、三图顺序、预览、权限、回环中转与增量');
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
  // 普通启动也在列表订阅期间开启后台同步，随后恢复关闭以验证跨重启保留。
  assert.equal(await control({type:'set_background_sync',enabled:true}),true);
  await checkFeatures(projectId);
  await observeExternal(home);
  assert.equal(await control({type:'set_background_sync',enabled:false}),false);
  await disconnect();
  const other = await connect(true);
  const isolated = await request('threads.list',{},{hostId:other.id,expectedGeneration:other.instanceGeneration});
  assert.equal(isolated.threads.length,0);
  await assert.rejects(request('thread.watch',{threadId},{hostId:other.id,expectedGeneration:other.instanceGeneration}),/THREAD_NOT_FOUND/);
  await observeExternal(second,{hostId:other.id,expectedGeneration:other.instanceGeneration});
  console.log('通过：父进程断开收尾、双目录实例隔离、拒绝跨实例恢复');
  const list = await request('threads.watch');
  assert.ok(list.threads.some(t=>t.id===threadId),'重启后列表缺少原聊天');
  const read = await request('thread.history',{threadId});
  assert.ok(read.snapshot.messages.some(m=>m.text.startsWith('合成回复') && m.imageCount===3));
  const restored = await request('thread.watch',{threadId,activate:true});
  assert.equal(restored.snapshot.threadId,threadId);
  const replyId = await checkReplyImages(restored.snapshot);
  const messageId = await checkImages(restored.snapshot,'测试流式回复',pictures);
  const secondHost = {hostId:other.id,expectedGeneration:other.instanceGeneration};
  const readReply = {threadId,messageId:replyId,imageIndex:0,chunkIndex:0};
  await assert.rejects(request('thread.images',readReply,secondHost),/THREAD_NOT_FOUND/);
  await assert.rejects(request('thread.images',{threadId,messageId,imageIndex:0,chunkIndex:0},secondHost),/THREAD_NOT_FOUND/);
  frames.length = 0;
  const one = pictures.slice(1,2);
  await send('',one);
  const continued = await event(s=>!s.activeTurnId && s.messages.some(m=>m.imageCount===1),'纯图片续聊完成');
  assert.deepEqual(received,one);
  await checkImages(continued.snapshot,'',one);
  await request('thread.unwatch',{threadId});
  await assert.rejects(request('thread.images',readReply),/THREAD_NOT_FOUND/);
  await assert.rejects(request('thread.images',{threadId,messageId,imageIndex:0,chunkIndex:0}),/THREAD_NOT_FOUND/);
  frames.length = 0;
  const otherId = (await request('thread.create',{projectId},secondHost)).threadId;
  const otherView = await request('thread.watch',{threadId:otherId},secondHost);
  const guard = {permissionRevision:otherView.snapshot.permissionSettings.revision,confirmedFullAccess:false};
  await request('turn.send',{threadId:otherId,text:'第二实例',images:one},{...secondHost,firstMessageGuard:guard});
  const otherReply = await event(s=>s.threadId===otherId && !s.activeTurnId && s.messages.some(m=>m.role==='assistant'),'第二实例图文');
  assert.deepEqual(received,one);
  await checkImages(otherReply.snapshot,'第二实例',one,secondHost);
  await checkReplyImages(otherReply.snapshot,secondHost);
  console.log('通过：普通启动、多实例恢复与第二实例助手表格三图，拒绝跨实例及退订读取');
  await checkFeatures(projectId,secondHost);
  console.log('通过：多实例重启读回、纯图片续聊、第二实例新建图文，拒绝跨实例及取消订阅后读取');
  await disconnect();
  await connect(false,false);
  const independent = await checkProjectless();
  await checkForceStop(independent);
  fs.writeFileSync(path.join(second,'.codex-global-state.json'),JSON.stringify({
    'local-projects':{saved:{id:'saved-project',name:'合成项目',rootPaths:[cwd]}},
  }));
  const another = await connect(true,false);
  const target = {hostId:another.id,expectedGeneration:another.instanceGeneration};
  await assert.rejects(request('thread.watch',{threadId:independent},target),/THREAD_NOT_FOUND/);
  await checkForceStop(await checkProjectless(target),target);
  console.log('通过：普通启动与多实例下任务、暂停和编辑中队列计数，拒绝过期确认，确认后停止接单并退出');
  console.log('通过：普通启动无项目首发、多实例保留原项目默认值、独立目录与跨实例隔离');
} finally {
  phone?.terminate();
  await disconnect();
  await relay.close();
  model.closeAllConnections();
  model.close();
  // Windows 上最后一个实例的 CLI 后台任务可能稍晚释放临时工作目录。
  await fs.promises.rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:250});
}
