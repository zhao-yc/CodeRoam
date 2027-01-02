import { isDeepStrictEqual } from 'node:util';
import fs from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import os from 'node:os';
import path from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { EventEmitter } from 'node:events';
import { BridgeError, validateRequest, WRITE_METHODS } from '../../packages/protocol/contracts.mjs';
import { InstanceHub } from './instance-hub.mjs';
import { Journal } from './journal.mjs';
import { NewThreadService } from './new-thread-service.mjs';
import { executionSettings } from './model-settings.mjs';
import { CliAppServer, resolveCli, unknown } from './cli-app-server.mjs';
import { CliConversation, cliSummary, threadKey, bad, unsupported } from './cli-conversation.mjs';

const changed = () => new BridgeError('INSTANCE_CHANGED', 'CLI 连接已变化，请重新连接并核对原操作');
const missing = () => new BridgeError('THREAD_NOT_FOUND', '当前 CLI 账号没有这条聊天');
const limit = () => new BridgeError('CLI_BUSY', '打开的聊天过多，请关闭其他聊天后再试');
const userThreads = { sourceKinds:['cli','vscode','appServer','unknown'], currentAccountOnly:true, modelProviders:[], sortKey:'updated_at' };
const canonical = dir => {
  try {
    if (typeof dir === 'string' && path.isAbsolute(dir) && fs.statSync(dir).isDirectory()) return fs.realpathSync.native(dir);
  } catch { /* 失效路径不能写进手机可查的操作回执。 */ }
  throw new BridgeError('CLI_DIRECTORY_UNAVAILABLE','请检查本机 CLI 目录配置');
};
const key = dir => process.platform === 'win32' ? dir.toLowerCase() : dir;

// 只暴露实际使用的模型供手机核对首条图片，目录中没有的自定义模型由 CLI 判断。
function imageSettings(settings,supportsImages) {
  const id = settings?.model;
  return {settings,models:id ? [{id,label:id,defaultEffort:settings.effort ?? '',efforts:[],speeds:[],supportsImages}] : []};
}

class CliProjects extends NewThreadService {
  constructor(home, workspaces, server) {
    // 目录和并发中的读取只属于当前 CLI 进程，断开后随实例释放。
    let catalog;
    const model = async id => {
      catalog ??= server.call('model/list',{}).then(r=>Array.isArray(r.data) ? r.data : []).catch(error=>{
        catalog = undefined;
        if (['CLI_METHOD_UNAVAILABLE','CLI_REJECTED'].includes(error.code)) return [];
        throw error;
      });
      return (await catalog).find(m=>id ? m.model===id || m.id===id : m.isDefault);
    };
    super({ codexHome:home, creation:{ async readConfig(cwd) {
      const { config } = await server.call('config/read', { cwd, includeLayers:false });
      return {config, defaultModel:await model(config?.model)};
    }} });
    this.model = model;
    this.workspaces = workspaces;
  }
  async supportsImages(id) {
    const modes = (await this.model(id))?.inputModalities;
    return !Array.isArray(modes) || modes.includes('image');
  }
  async settings(projectId) {
    const {settings} = await super.settings(projectId);
    return imageSettings(settings,await this.supportsImages(settings.model));
  }
  projects() {
    if (this.workspaces === undefined) return super.projects();
    if (!Array.isArray(this.workspaces) || !this.workspaces.length) throw bad();
    const projects = this.workspaces.map(root => {
      const cwd = canonical(root);
      return {id:createHash('sha256').update(key(cwd)).digest('hex'), label:path.basename(cwd), cwd};
    });
    return {projects, selectedProjectId:projects[0].id, supportsThreadCreation:true};
  }
}

/** 沿用原配对与实例路由。CLI 的归属只取自电脑端配置，绝不抢占桌面 IPC 管道。 */
export function createCliHub({ config, dataPath, diagnostics, createServer }) {
  const home = canonical(config.codexHome ?? path.join(os.homedir(), '.codex'));
  const additional = config.multiInstance === false ? [] : config.cliHomes ?? [];
  if (!Array.isArray(additional) || additional.length > 15) throw bad();
  const homes = [home, ...additional.map(canonical)];
  if (new Set(homes.map(key)).size !== homes.length) throw new Error('CLI 实例不能共用配置目录');
  const hub = new InstanceHub({
    config, dataPath, diagnostics,
    discover:() => homes.map(codexHome => ({platform:'cli',codexHome})),
    bindOwners:async () => {},
    createRuntime:options => new CliRuntime({...options,createServer,publish:()=>hub.publish()}),
  });
  return hub;
}

// 只读本实例的索引。账号由 thread/list 另行验证，不继承未知或完全访问权限。
function restricted(home,{id,cwd}) {
  let db;
  try {
    const file = path.join(home,'state_5.sqlite');
    if (!fs.lstatSync(file).isFile()) return false;
    db = new DatabaseSync(file,{readOnly:true,timeout:1500});
    db.exec('PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;');
    const row = db.prepare("SELECT cwd,sandbox_policy FROM threads WHERE id=? AND archived=0 AND approval_mode='on-request'").get(id);
    if (!row || key(canonical(row.cwd)) !== key(canonical(cwd))) return false;
    const policy = JSON.parse(row.sandbox_policy);
    return policy?.type === 'managed' && policy.file_system?.type === 'restricted' && policy.network === 'restricted';
  } catch { return false; }
  finally { db?.close(); }
}

export class CliRuntime extends EventEmitter {
  constructor({ instance, config, dataPath, send, publish, createServer }) {
    super();
    Object.assign(this,{instance,config,send,publish,createServer});
    this.agent = this;
    this.instance.label += ' · CLI';
    this.journal = new Journal(path.join(dataPath, 'journal.sqlite'));
    this.sessions = new Map();
    this.opening = new Map();
    this.viewers = new Set();
    this.running = new Set();
    this.revision = 0;
    this.background = config.backgroundSyncEnabled !== false;
  }
  async ready() {
    if (this.server && !this.server.closed) { this.instance.ready = true; return; }
    if (this.server) {
      await this.server.close();
      await Promise.allSettled([...this.running]);
      this.instance.generation = randomUUID();
    }
    if (!this.instance.alive || this.draining) return;
    const home = this.instance.codexHome;
    const executable = this.createServer ? null : await resolveCli(this.config.codexCliPath);
    if (!this.instance.alive || this.draining) return;
    const server = this.server = this.createServer ? this.createServer(home) :
      new CliAppServer({executable,home,cwd:home});
    server.once('lost', () => {
      this.instance.ready = false;
      this.reset();
      this.publish();
      this.emit('maintenance');
    });
    server.on('notification', (method,p) => {
      const session = this.sessions.get(p.threadId);
      if (session && !session.observing) session.notify(method,p);
    });
    server.on('request', frame => {
      const session = this.sessions.get(frame.params?.threadId);
      if (session?.observing || !session?.receiveApproval(frame)) server.write({id:frame.id,error:{code:-32601,message:'不支持此 CLI 请求'}});
    });
    try {
      const result = await server.initialize();
      if (server.closed || !this.instance.alive || key(canonical(result.codexHome)) !== key(home)) throw changed();
      this.projects = new CliProjects(home, this.config.cliWorkspaces, server);
      this.instance.ready = true;
      this.emit('maintenance');
    } catch (error) { await server.close(); throw error; }
  }

  reset() {
    clearTimeout(this.listTimer);
    this.listTimer = null;
    this.viewers.clear();
    for (const session of this.sessions.values()) {
      clearTimeout(session.updateTimer);
      clearTimeout(session.releaseTimer);
      session.close();
    }
    this.sessions.clear();
  }
  relayDisconnected() {
    this.viewers.clear();
    for (const session of this.sessions.values()) { session.devices.clear(); this.releaseIdle(session); }
  }
  managementIdle() { return !this.running.size && ![...this.sessions.values()].some(s=>!s.observing && s.busy); }
  setManagementDraining(value) { this.draining = value; }
  setBackgroundSyncEnabled(value) { this.background = value; }
  async close() {
    this.instance.alive = false;
    this.instance.ready = false;
    this.draining = true;
    await this.server?.close();
    await Promise.allSettled([...this.running, ...this.opening.values()]);
    this.reset();
    this.journal.close();
  }

  push(message) {
    if (this.instance.ready) this.send({...message,v:1,hostId:this.instance.id,generation:this.instance.generation});
  }
  async list({limit=50,offset=0,archived=false,search}={}) {
    const server = this.server, items = new Map();
    let cursor;
    const seen = new Set();
    if (!archived && !search) for (const {state} of this.sessions.values()) items.set(state.id,cliSummaryFromState(state));
    do {
      const page = await server.call('thread/list',{...userThreads,limit:100,archived,searchTerm:search||undefined,cursor});
      for (const thread of page.data) {
        if (threadKey(thread.id) && !items.has(thread.id)) items.set(thread.id,cliSummary(thread));
      }
      if (!page.nextCursor || seen.has(page.nextCursor) || !page.data.length || seen.size >= 100) break;
      cursor = page.nextCursor;
      seen.add(cursor);
    } while (items.size < limit + offset);
    if (server.closed) throw changed();
    const threads = [...items.values()].sort((a,b)=>b.updatedAt-a.updatedAt).slice(offset,offset+limit);
    for (const row of threads) {
      const session = this.sessions.get(row.id);
      if (!session) continue;
      const {status,activeTurnId,notificationState} = session.snapshot();
      Object.assign(row,{status,activeTurnId,notificationState,approvalCount:session.pending.size});
    }
    return {threads,revision:++this.revision,catchup:true,...(archived ? {archived:true} : {})};
  }
  updateList() {
    if (this.listTimer || !this.background || !this.viewers.size) return;
    this.listTimer = setTimeout(async () => {
      this.listTimer = null;
      try {
        const result = await this.list({});
        if (this.viewers.size) this.push({type:'threads.event',...result});
      } catch { /* 后续主动刷新会重新读取列表。 */ }
    },250);
    this.listTimer.unref();
  }
  update(session, immediate) {
    if (this.sessions.get(session.state.id) !== session) return;
    const flush = () => {
      session.updateTimer = null;
      if (session.devices.size && this.instance.ready) {
        const snapshot = session.snapshot();
        this.push(this.journal.append(session.state.id,{kind:'snapshot',snapshot}));
      }
    };
    if (immediate) {
      clearTimeout(session.updateTimer);
      flush();
      this.updateList();
      this.releaseIdle(session);
    } else if (!session.updateTimer) session.updateTimer = setTimeout(flush,60);
  }

  /** 手机离开后允许进行中的任务和审批继续，空闲时释放 CLI 持有的写入权。 */
  releaseIdle(session) {
    if (session.observing) {
      if (!session.devices.size && this.sessions.get(session.state.id) === session) {
        this.sessions.delete(session.state.id);
        session.close();
      }
      return;
    }
    if (session.busy || session.devices.size || session.releaseTimer) return;
    const id = session.state.id;
    session.releaseTimer = setTimeout(() => {
      session.releaseTimer = null;
      if (this.sessions.get(id) !== session || session.busy || session.devices.size) return;
      this.sessions.delete(id);
      session.close();
      const server = session.server;
      const release = server.call('thread/unsubscribe',{threadId:id}).catch(()=>server.close()).finally(()=>this.opening.delete(id));
      this.opening.set(id,release);
    },30000);
    session.releaseTimer.unref();
  }
  register(result) {
    const session = new CliConversation(this.server,result,immediate=>this.update(session,immediate));
    const id = session.state.id;
    if (this.sessions.has(id) || this.server.closed) throw changed();
    this.sessions.set(id,session);
    this.releaseIdle(session);
    return session;
  }

  // 只读跟随不使用 resume 续租。刷新必须重新验证账号、会话与工作区，不跨实例重试。
  follow(session) {
    const {server,state:{id,cwd}} = session;
    const subscribed = () => this.sessions.get(id) === session && session.devices.size && !server.closed;
    if (!subscribed() || session.observerTimer) return;
    session.observerTimer = setTimeout(async () => {
      const revision = session.queueRevision;
      try {
        const {data} = await server.call('thread/list',{...userThreads,useStateDbOnly:true,includedThreadIds:[id],limit:1});
        if (data?.length !== 1 || data[0]?.id !== id || data[0].cwd !== cwd) throw changed();
        const result = await this.readProgress(server,data[0]);
        if (!subscribed() || session.starting || revision !== session.queueRevision) return;
        const fresh = new CliConversation(server,result,()=>{});
        if (session.paused || !isDeepStrictEqual(fresh.state,session.state)) {
          session.state = fresh.state;
          session.paused = false;
          this.update(session,true);
        }
      } catch (e) {
        if (subscribed()) {
          const invalid = e?.code === 'INSTANCE_CHANGED' || e?.code === 'THREAD_NOT_FOUND';
          const notify = !session.paused || (invalid && session.state.turns.length);
          if (invalid) { session.state.turns = []; session.state.title = ''; }
          session.paused = true;
          if (notify) this.update(session,true);
        }
      } finally {
        session.observerTimer = null;
        this.follow(session);
      }
    },(session.current || session.state.desktopQueuePending) && !session.paused ? 1000 : 3000);
    session.observerTimer.unref();
  }

  async readProgress(server,row,turns) {
    const threadId = row.id;
    if (turns === undefined) {
      try {
        const page = await server.call('thread/turns/list',{threadId,itemsView:'full',sortDirection:'desc',limit:30});
        if (!Array.isArray(page.data)) throw bad();
        turns = page.data.slice().reverse();
      } catch (e) { if (!['CLI_METHOD_UNAVAILABLE','THREAD_IN_USE'].includes(e?.code)) throw e; }
    }
    if (!turns) {
      const {thread} = await server.call('thread/read',{threadId,includeTurns:true});
      if (thread?.id !== threadId || thread.cwd !== row.cwd) throw changed();
      if (!Array.isArray(thread.turns)) throw bad();
      turns = thread.turns.slice();
    }
    // 只修正外部进程仍在执行、CLI 以未结束的 interrupted 返回的末轮。
    const last = turns.at(-1);
    if (last?.status === 'interrupted' && Number.isFinite(last.startedAt) && last.completedAt === null &&
        last.durationMs == null && last.error == null) turns[turns.length-1] = {...last,status:'inProgress'};
    const continuation = await this.continuation(server,row,turns.at(-1));
    return {thread:{...row,turns},observing:true,supportsImages:false,continuation};
  }

  // 队列不可用时保留进度跟随。快照只暴露能否续聊，不传其他排队消息的内容。
  async continuation(server,row,last) {
    if (!['notLoaded','idle'].includes(row.status?.type) || !['completed','failed','interrupted'].includes(last?.status) ||
        !Number.isFinite(last.completedAt) || typeof last.id !== 'string' || !last.id || last.id.length > 200 ||
        !restricted(this.instance.codexHome,row)) return;
    try {
      const page = await server.call('thread/queue/list',{threadId:row.id,limit:1});
      if (!Array.isArray(page?.data)) return;
      if (page.data.length) return {desktopQueuePending:true};
      if (page.nextCursor == null) return {desktopTurnId:last.id};
    } catch (error) { if (server.closed) throw error; }
  }

  // 同一订阅每次只允许提交一条。重新核实后仅调用一次入队，原桌面负责取件和审批。
  async enqueueContinuation(session,{deviceId,requestId,method,params:p,firstMessageGuard}) {
    const {server,state:{id,cwd}} = session;
    const busy = () => new BridgeError('THREAD_IN_USE','电脑端状态已变化，请同步后再试');
    if (method !== 'turn.send' || firstMessageGuard !== undefined || session.busy || session.paused ||
        !session.state.desktopTurnId || session.state.desktopTurnId !== p.expectedTurnId ||
        Object.keys(p).some(k=>!['threadId','expectedTurnId','text','images','attachments'].includes(k)) ||
        p.images?.length || p.attachments?.length || typeof p.text !== 'string' || !p.text.trim() || p.text.length > 32000) throw busy();
    session.starting = true;
    try {
      const {data} = await server.call('thread/list',{...userThreads,useStateDbOnly:true,includedThreadIds:[id],limit:1});
      if (data?.length !== 1 || data[0]?.id !== id || data[0].cwd !== cwd) throw changed();
      const fresh = new CliConversation(server,await this.readProgress(server,data[0]),()=>{});
      if (this.sessions.get(id) !== session || !session.devices.has(deviceId) || session.paused || fresh.current ||
          fresh.state.desktopTurnId !== p.expectedTurnId) throw busy();
      const input = [{type:'text',text:p.text}];
      const reply = await server.call('thread/queue/add',{threadId:id,clientUserMessageId:requestId,input},true);
      session.queueRevision = requestId;
      delete session.state.desktopTurnId;
      session.state.desktopQueuePending = true;
      this.update(session,true);
      const item = reply?.queuedSubmission;
      if (typeof item?.id !== 'string' || !item.id || item.clientUserMessageId !== requestId ||
          !Array.isArray(item.input) || item.input.length !== 1 || item.input[0]?.type !== 'text' ||
          item.input[0].text !== p.text) throw unknown();
      return {ok:true,queued:true,commandId:requestId};
    } finally { session.starting = false; }
  }

  async open(id, readOnly) {
    if (!threadKey(id)) throw bad();
    // 预取、释放和正式恢复可能连续到达，等待后重新检查，避免并发申请两次写入权。
    while (this.opening.has(id)) await this.opening.get(id);
    if (this.sessions.has(id)) return this.sessions.get(id);
    if (this.sessions.size + this.opening.size >= 32) throw limit();
    const server = this.server;
    const load = async () => {
      const {data} = await server.call('thread/list',{...userThreads,useStateDbOnly:true,includedThreadIds:[id],limit:1});
      if (data.length !== 1 || data[0].id !== id || typeof data[0].cwd !== 'string') throw missing();
      // 长聊天先取最近一页，避免把完整的执行记录、图片等一次送入管道。
      // 只有明确不支持分页的 CLI 才使用旧的读取方式，写入权申请始终只做一次。
      let turns;
      try {
        const page = await server.call('thread/turns/list',{threadId:id,itemsView:'full',sortDirection:'desc',limit:30});
        if (!Array.isArray(page.data)) throw bad();
        turns = page.data.reverse();
      } catch (error) { if (!['CLI_METHOD_UNAVAILABLE','THREAD_IN_USE'].includes(error?.code)) throw error; turns = null; }
      // 正式打开遇到写入者时保留原编号，预取仍只读一次。
      let result;
      if (readOnly) result = await server.call('thread/read',{threadId:id,includeTurns:!turns});
      else if (data[0].status?.type === 'active') result = await this.readProgress(server,data[0],turns);
      else {
        try { result = await server.call('thread/resume',{threadId:id,...(turns ? {excludeTurns:true} : {})},true); }
        catch (e) {
          if (e?.code !== 'THREAD_IN_USE') throw e;
          result = await this.readProgress(server,data[0],turns);
        }
      }
      if (server.closed || result?.thread?.id !== id || key(result.thread.cwd) !== key(data[0].cwd)) throw changed();
      if (turns && !result.thread.turns?.length) result.thread.turns = turns;
      if (readOnly) return new CliConversation(server,result,()=>{});
      if (result.observing) {
        const session = new CliConversation(server,result,()=>{});
        this.sessions.set(id,session);
        return session;
      }
      result.supportsImages = await this.projects.supportsImages(result.model);
      return this.register(result);
    };
    const loading = load();
    this.opening.set(id,loading);
    try { return await loading; }
    finally { this.opening.delete(id); }
  }

  async create({deviceId,requestId,params}) {
    if (this.sessions.size + this.opening.size >= 32) throw limit();
    const {cwd} = this.projects.project(params.projectId);
    const result = await this.server.call('thread/start',{cwd},true);
    const threadId = result?.thread?.id;
    if (!threadKey(threadId)) throw unknown();
    this.journal.checkpoint(deviceId,requestId,{threadId});
    if (this.server.closed || key(result.thread.cwd) !== key(cwd)) throw unknown();
    result.supportsImages = await this.projects.supportsImages(result.model).catch(()=>{throw unknown();});
    const session = this.register(result);
    session.needsGuard = true;
    if (params.title) {
      try {
        await session.server.call('thread/name/set',{threadId,name:params.title},true);
        session.state.title = params.title;
      } catch { throw unknown(); }
    }
    this.updateList();
    return {threadId};
  }

  async dispatch(message) {
    const {method,params:p,deviceId,requestId,firstMessageGuard} = message;
    if (method === 'ping') return {ok:true};
    if (method === 'command.status') return this.journal.status(deviceId,p.commandId);
    if (method === 'threads.unwatch') { this.viewers.delete(deviceId); return {ok:true}; }
    if (method === 'threads.list' || method === 'threads.watch') {
      if (method === 'threads.watch') this.viewers.add(deviceId);
      return this.list(method === 'threads.list' ? p : {});
    }
    // desktopIpc 表示手机端已有的分步创建协议，运行后端和激活结果另行明确标识。
    if (method === 'projects.list') return {...this.projects.projects(),newConversationMode:'desktopIpc',connectionBackend:'cli',supportsDirectMessageChoices:false};
    if (method === 'thread.create.settings') return this.projects.settings(p.projectId);
    if (method === 'thread.history' || method === 'thread.watch') {
      if (p.executionMessageId || p.view && p.view !== 'prefetch' || p.page) throw unsupported();
      const session = await this.open(p.threadId,method === 'thread.history');
      if (method === 'thread.watch') {
        session.devices.add(deviceId);
        if (session.observing) this.follow(session);
      }
      const snapshot = session.snapshot();
      if (method === 'thread.history') { snapshot.readOnly = true; snapshot.liveReadOnly = false; snapshot.approvals = []; delete snapshot.desktopTurnId; delete snapshot.desktopQueuePending; }
      return {snapshot,epoch:this.journal.epoch,seq:this.journal.latestSeq(),...(p.activate && !session.observing && method === 'thread.watch' ? {cliActivated:true} : {})};
    }
    const session = this.sessions.get(p.threadId);
    if (method === 'thread.unwatch') {
      if (session) { session.devices.delete(deviceId); this.releaseIdle(session); }
      return {ok:true};
    }
    if (method === 'thread.permissions.read' || method === 'thread.settings.read' || method === 'thread.images') {
      if (!session?.devices.has(deviceId)) throw missing();
      if (method === 'thread.images') return session.preview(p,this.instance.codexHome);
      if (method === 'thread.permissions.read') return session.permissions();
      return imageSettings(executionSettings(session.state),session.supportsImages);
    }
    if (!['thread.create','turn.send','turn.stop','approval.reply'].includes(method)) throw unsupported();
    const params = firstMessageGuard === undefined ? p : {...p,firstMessageGuard};
    return this.journal.execute(deviceId,requestId,method,params,async () => {
      if (method === 'thread.create') return this.create(message);
      if (!session?.devices.has(deviceId)) throw missing();
      if (session.observing) return this.enqueueContinuation(session,message);
      return session.operate(method,p,requestId,firstMessageGuard);
    });
  }

  async request(message) {
    validateRequest(message);
    if (message.firstMessageGuard !== undefined && message.method !== 'turn.send') throw bad();
    const {instance} = this;
    if (typeof message.deviceId !== 'string' || !message.deviceId) throw bad();
    if (message.hostId !== instance.id || !instance.alive || !instance.ready || message.generation !== instance.generation ||
        message.expectedGeneration !== undefined && message.expectedGeneration !== instance.generation) throw changed();
    if (this.draining && WRITE_METHODS.has(message.method)) throw new BridgeError('SERVICE_DRAINING','服务正在退出，已停止接收新操作');
    const task = this.dispatch(message);
    this.running.add(task);
    try {
      const result = await task;
      if (instance.generation !== message.generation || !instance.ready) throw changed();
      return {v:1,type:'response',transportId:message.transportId,result};
    } catch (error) {
      if (error instanceof BridgeError) throw error;
      throw new BridgeError('CLI_ERROR','无法核对本机 CLI 响应');
    } finally { this.running.delete(task); }
  }
}

function cliSummaryFromState({id,title,cwd,updatedAt}) { return {id,title,cwd,updatedAt}; }
