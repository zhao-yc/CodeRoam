import { randomUUID } from 'node:crypto';
import { BridgeError, validateTurnInput } from '../../packages/protocol/contracts.mjs';
import { MAX_IMAGES, validateImages } from '../../packages/protocol/images.mjs';
import { normalizeConversation } from './conversation.mjs';
import { imageResponse, readAssistantImages, readMessageImages } from './message-images.mjs';
import { recentConversationPage, RECENT_CONVERSATION_OPTIONS } from './conversation-page.mjs';
import { permissionState } from './permissions.mjs';
import { unknown } from './cli-app-server.mjs';

export const threadKey = id => typeof id === 'string' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(id);
export const bad = () => new BridgeError('BAD_PARAMS', 'CLI 请求参数无效');
export const unsupported = () => new BridgeError('METHOD_NOT_ALLOWED', 'CLI 连接暂不支持此操作或附加选项');
const stale = () => new BridgeError('STALE_APPROVAL', '此审批已处理或不属于当前回合');
const validId = id => typeof id === 'string' && id.length > 0 && id.length <= 200;
const only = (value, keys) => Object.keys(value).every(key => keys.includes(key));
const permitted = new Set(['item/commandExecution/requestApproval', 'item/fileChange/requestApproval']);

export function cliSummary(thread) {
  if (!threadKey(thread?.id) || typeof thread.cwd !== 'string') throw bad();
  return {
    id: thread.id, title: String(thread.name || thread.preview || '新聊天').slice(0, 180),
    cwd: thread.cwd, updatedAt: Math.trunc(Number(thread.updatedAt || 0) * 1000),
  };
}

// 复用手机端已有的对话投影，只保留可显示项。工具输出、模型内部状态不进入快照。
function displayItem(item) {
  if (!validId(item?.id)) return null;
  if (item.type === 'userMessage' && Array.isArray(item.content)) {
    const content = [];
    let images = 0;
    for (const part of item.content) {
      if (part?.type === 'text' && typeof part.text === 'string') content.push({type:'text',text:part.text});
      if (part?.type !== 'image' || images >= MAX_IMAGES) continue;
      // 只保留与上传协议相同的内嵌图片。外链和文件路径不能成为手机预览的读取来源。
      try { validateImages([part.url]); } catch { continue; }
      content.push({type:'image',url:part.url});
      images++;
    }
    return { id:item.id, type:item.type, content };
  }
  if (['agentMessage','plan'].includes(item.type)) {
    return { id:item.id, type:item.type, text:typeof item.text==='string'?item.text:'', phase:item.phase };
  }
  return null;
}

function fromTurn(turn) {
  if (!validId(turn?.id) || !Array.isArray(turn.items)) throw bad();
  return { turnId:turn.id, status:turn.status, startedAt:turn.startedAt, completedAt:turn.completedAt,
    items:turn.items.map(displayItem).filter(Boolean).slice(-100) };
}

export class CliConversation {
  constructor(server, result, changed) {
    const { thread } = result;
    this.server = server;
    this.observing = result.observing === true;
    this.changed = changed;
    this.devices = new Set();
    this.supportsImages = result.supportsImages !== false;
    this.pending = new Map();
    this.state = { ...cliSummary(thread), ...result.continuation, turns:(thread.turns ?? []).slice(-60).map(fromTurn),
      latestThreadSettings:{ model:result.model, effort:result.reasoningEffort, serviceTier:result.serviceTier,
        sandboxPolicy:result.sandbox, approvalPolicy:result.approvalPolicy, approvalsReviewer:result.approvalsReviewer,
        activePermissionProfile:result.activePermissionProfile } };
  }

  get current() { return this.state.turns.findLast(turn => turn.status === 'inProgress'); }
  get busy() { return Boolean(this.current || this.starting || this.pending.size); }

  /** CLI 可在只读沙箱中启用自动审查。显示实际沙箱，版本指纹仍包含原审查方式。 */
  permissions() {
    const current = permissionState(this.state);
    const settings = this.state.latestThreadSettings;
    const profile = settings.activePermissionProfile?.id;
    const sandbox = settings.sandboxPolicy;
    if (current.mode === 'custom' && settings.approvalPolicy === 'on-request' &&
        ['auto_review','guardian_subagent'].includes(settings.approvalsReviewer) &&
        sandbox?.type === 'readOnly' && sandbox.networkAccess !== true &&
        (profile == null || profile === ':read-only')) return {...current,mode:'read-only'};
    return current;
  }

  snapshot() {
    const requests = Array.from(this.pending, ([id, entry]) => ({ id, method:entry.method, params:entry.params }));
    const raw = normalizeConversation({ ...this.state, requests }, RECENT_CONVERSATION_OPTIONS);
    const snapshot = recentConversationPage({
      connectionBackend:'cli', threadId:raw.threadId, title:raw.title, cwd:raw.cwd, messages:raw.messages, turns:raw.turns,
      status:raw.status, activeTurnId:raw.activeTurnId, approvals:raw.approvals, questionGroups:[],
      updatedAt:raw.updatedAt, latestTurn:raw.latestTurn, activity:raw.activity,
      executionSettings:raw.executionSettings, permissionSettings:this.permissions(),
      notificationState:raw.notificationState, supportsAttachments:false, supportsImages:this.supportsImages,
    });
    if (this.observing) {
      Object.assign(snapshot,{readOnly:true,liveReadOnly:true,approvals:[],supportsImages:false});
      if (this.paused) Object.assign(snapshot,{syncPaused:true,status:'unknown',activeTurnId:''});
      else if (!this.current && this.state.desktopQueuePending) snapshot.desktopQueuePending = true;
      else if (!this.current && this.state.desktopTurnId) snapshot.desktopTurnId = this.state.desktopTurnId;
    }
    return snapshot;
  }

  /** 调用方已核对实例与订阅，只按消息编号从当前会话解析图片。 */
  preview(params,home) {
    const {messageId,imageIndex} = params;
    const turn = this.state.turns.findLast(t=>t.items.some(i=>i.id===messageId));
    const item = turn?.items.find(i=>i.id===messageId);
    if (item?.type === 'agentMessage' && item.phase !== 'analysis') {
      return imageResponse(readAssistantImages(item.text,home,this.state,imageIndex),params);
    }
    const parts = item?.type === 'userMessage' ? item.content.filter(part=>part.type==='image') : [];
    return imageResponse({imageCount:parts.length,images:readMessageImages(parts,imageIndex)},params);
  }

  upsert(turn, terminal = false) {
    const previous = this.state.turns.find(t => t.turnId === turn.id);
    // 确认回执、开始事件及完成事件可能交错。晚到的开始帧不能覆盖已收到的增量或复活已结束回合。
    if (previous && !terminal) return;
    const row = fromTurn(turn);
    if (previous) {
      // 部分完成帧只含助手回复；按条目编号合并，防止已显示的用户消息在完成瞬间消失。
      const merged = new Map(previous.items.map(item=>[item.id,item]));
      for (const item of row.items) merged.set(item.id,item);
      row.items = [...merged.values()].slice(-100);
      Object.assign(previous, row);
    } else {
      this.state.turns.push(row);
      if (this.state.turns.length > 60) this.state.turns.shift();
    }
    this.state.updatedAt = Date.now();
  }

  notify(method, p) {
    if (p.threadId !== this.state.id) return;
    if (method === 'serverRequest/resolved') {
      for (const [key, req] of this.pending) {
        if (req.rawId !== p.requestId) continue;
        this.pending.delete(key);
        req.finish?.();
        this.changed(true);
        return;
      }
      return;
    }
    if (method === 'thread/name/updated' && typeof p.threadName === 'string') this.state.title = p.threadName.slice(0,180);
    else if (method === 'turn/started') this.upsert(p.turn);
    else if (method === 'turn/completed') {
      this.upsert(p.turn, true);
      for (const [key, req] of this.pending) {
        if (req.params.turnId !== p.turn.id) continue;
        this.pending.delete(key);
        req.finish?.(unknown());
      }
    } else {
      const turn = this.current;
      if (!turn || turn.turnId !== p.turnId) return;
      if (method === 'item/started' || method === 'item/completed') {
        const item = displayItem(p.item);
        if (!item) return;
        const previous = turn.items.find(row => row.id === item.id);
        if (!previous) turn.items.push(item);
        else if (method === 'item/completed') Object.assign(previous, item);
      } else if (method === 'item/agentMessage/delta' && validId(p.itemId) && typeof p.delta === 'string') {
        let item = turn.items.find(row => row.id === p.itemId);
        if (!item) { item = {type:'agentMessage',id:p.itemId,text:''}; turn.items.push(item); }
        if (item.type !== 'agentMessage') return;
        item.text = (item.text + p.delta).slice(-120000);
      } else return;
      if (turn.items.length > 100) turn.items.shift();
    }
    this.changed(method !== 'item/agentMessage/delta');
  }

  /** 以本次连接内的随机编号对外，原始请求 ID 仅在进程内保留，防止重启后复用数字编号。 */
  receiveApproval({ id, method, params }) {
    if (!permitted.has(method) || params?.threadId !== this.state.id || !this.current ||
        params.turnId !== this.current.turnId || !(Number.isSafeInteger(id) || validId(id)) ||
        this.pending.size >= 16 || [...this.pending.values()].some(r => r.rawId === id)) return false;
    // 手机的单次审批无法表达整段会话的目录授权或独立的网络授权，不能把它们展示成普通确认。
    if (params.grantRoot != null || params.networkApprovalContext != null) return false;
    const isCommand = method === 'item/commandExecution/requestApproval';
    const detail = isCommand ? params.command : params.reason;
    if (typeof detail !== 'string' || !detail.trim() || detail.length > 6000) return false;
    const choices = params.availableDecisions;
    if (choices != null && !Array.isArray(choices)) return false;
    const rejectStops = Array.isArray(choices) && !choices.includes('decline') && choices.includes('cancel');
    const description = (rejectStops ? '拒绝此操作将同时停止本次回合。\n' : '') + detail;
    if (description.length > 6000) return false;
    params = {turnId:params.turnId,availableDecisions:choices,cwd:isCommand ? params.cwd : this.state.cwd,
      [isCommand ? 'command' : 'reason']:description};
    this.pending.set(randomUUID(), { rawId:id, method, params, rejectStops });
    this.changed(true);
    return true;
  }

  async approve(p) {
    const req = this.pending.get(p.approvalId);
    if (!only(p,['threadId','turnId','approvalId','decision']) || !req || req.finish ||
        this.current?.turnId !== p.turnId || req.params.turnId !== p.turnId) throw stale();
    const allowed = req.params.availableDecisions;
    // 有的命令只提供取消整个回合，不能发送未提供的 decline，更不能改为持久授权。
    const decision = p.decision === 'decline' && req.rejectStops ? 'cancel' : p.decision;
    if (!['accept','decline','cancel'].includes(decision) ||
        (Array.isArray(allowed) && !allowed.includes(decision))) throw new BridgeError('BAD_DECISION','CLI 不允许此审批选项');
    // 写入管道无法证明审批已被处理，只有同一请求的解决通知可以确认。
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(unknown()), 8000);
      req.finish = error => { clearTimeout(timer); if (error) reject(error); else resolve(); };
      try { this.server.write({ id:req.rawId, result:{ decision } }); }
      catch { req.finish(unknown()); }
    });
  }

  async operate(method, p, commandId, guard) {
    if (p.threadId !== this.state.id) throw bad();
    if (method === 'approval.reply') await this.approve(p);
    else if (method === 'turn.stop') {
      if (!only(p,['threadId','expectedTurnId']) || !this.current || this.current.turnId !== p.expectedTurnId)
        throw new BridgeError('STALE_TURN','当前回合已经变化，请刷新');
      await this.server.call('turn/interrupt', { threadId:p.threadId, turnId:p.expectedTurnId }, true);
    } else if (method === 'turn.send') {
      if (!only(p,['threadId','text','images','attachments']) ||
          p.attachments !== undefined && (!Array.isArray(p.attachments) || p.attachments.length)) throw unsupported();
      validateTurnInput(p);
      const images = validateImages(p.images);
      if (typeof p.text !== 'string' || (!p.text.trim() && !images.length) || p.text.length > 32000) throw bad();
      if (images.length && !this.supportsImages) throw new BridgeError('BAD_IMAGES','当前 CLI 模型不支持图片，输入已保留');
      if (this.busy) throw new BridgeError('TURN_ACTIVE','请等待当前回合结束后再发送');
      const permission = this.permissions();
      if (!['default','auto-review','read-only'].includes(permission.mode))
        throw new BridgeError('PERMISSIONS_UNAVAILABLE','无法核实 CLI 的受限权限，已保留输入');
      if (this.needsGuard && guard === undefined) throw new BridgeError('PERMISSIONS_CHANGED','请先核对首条消息的权限');
      if (guard !== undefined) {
        if (!guard || typeof guard.confirmedFullAccess !== 'boolean' || !only(guard,['permissionRevision','confirmedFullAccess'])) throw bad();
        // 只比对当前权限，不把手机显示档位重新应用到 CLI，以免改变原审查人或沙箱。
        if (guard.permissionRevision !== permission.revision)
          throw new BridgeError('PERMISSIONS_CHANGED','电脑权限已变化，请重新确认后发送');
      }
      this.starting = true;
      try {
        const input = p.text.trim() ? [{type:'text',text:p.text}] : [];
        for (const url of images) input.push({type:'image',url});
        const { turn } = await this.server.call('turn/start', {
          threadId:p.threadId, clientUserMessageId:commandId, input,
        }, true);
        if (!validId(turn?.id) || !Array.isArray(turn.items)) throw unknown();
        this.needsGuard = false;
        this.upsert(turn);
      } finally { this.starting = false; this.changed(true); }
    } else throw unsupported();
    return {ok:true, commandId};
  }

  close() {
    for (const req of this.pending.values()) req.finish?.(unknown());
    clearTimeout(this.observerTimer);
    this.pending.clear();
    this.devices.clear();
  }
}
