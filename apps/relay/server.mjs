import http from 'node:http';
import { randomUUID, randomBytes } from 'node:crypto';
import { WebSocket, WebSocketServer } from 'ws';
import { MAX_MESSAGE_BYTES, isMutatingRequest, validateRequest, validateDraftId, validDraftRevision, validConversationPreviewEvent, validTaskSnapshot, matchesToken, errorPayload, BridgeError } from '../../packages/protocol/contracts.mjs';
import { HostProfiles } from './host-profiles.mjs';
import { HostInstances } from './host-instances.mjs';
import { HostRemovals } from './host-removals.mjs';
import { ConversationCacheRoutes } from './conversation-cache-routes.mjs';
import { REQUEST_DIAGNOSTICS_VERSION } from '../../packages/protocol/request-diagnostics.mjs';

/** 只中转已配对设备的白名单请求；模型凭据始终留在电脑端。 */
export function createRelay({ identities, requestTimeoutMs = 15000, heartbeatMs = 15000, allowedOrigins = [], profiles = new HostProfiles(), instances = new HostInstances(), removals = new HostRemovals(), diagnostics = null }) {
  if (!Array.isArray(identities) || identities.length === 0) throw new Error('中转服务缺少设备鉴权配置');
  const hosts = new Map();
  const mobiles = new Set();
  const pending = new Map();
  const tickets = new Map();
  const presenceRevisions = new Map();
  const presenceSnapshots = new Map();
  const authenticate = request => {
    const bearer=/^Bearer ([A-Za-z0-9_-]{32,256})$/.exec(request.headers.authorization??'')?.[1];
    return bearer?identities.find(entry=>matchesToken(bearer,entry.tokenSha256)):null;
  };
  const server = http.createServer((request, response) => {
    const origin=request.headers.origin;
    if(origin&&!allowedOrigins.includes(origin)){response.writeHead(403).end();return;}
    if(origin){response.setHeader('Access-Control-Allow-Origin',origin);response.setHeader('Vary','Origin');}
    if(request.url==='/session'&&request.method==='OPTIONS'){response.writeHead(204,{'Access-Control-Allow-Methods':'POST','Access-Control-Allow-Headers':'Authorization,Content-Type'}).end();return;}
    if(request.url==='/session'&&request.method==='POST'){
      const identity=authenticate(request);
      if(!identity||identity.role!=='mobile'){response.writeHead(401).end();return;}
      for(const [key,value]of tickets)if(value.expiresAt<Date.now())tickets.delete(key);
      if(tickets.size>=1024){response.writeHead(429).end();return;}
      const ticket=randomBytes(32).toString('base64url');tickets.set(ticket,{identity,expiresAt:Date.now()+30000});
      response.writeHead(200,{'content-type':'application/json','cache-control':'no-store'}).end(JSON.stringify({ticket}));return;
    }
    if (request.url !== '/healthz') { response.writeHead(404).end(); return; }
    response.writeHead(200, { 'content-type': 'application/json', 'cache-control': 'no-store' });
    response.end(JSON.stringify({ status: 'ok', protocolVersion: 1, requestDiagnosticsVersion: diagnostics ? REQUEST_DIAGNOSTICS_VERSION : 0 }));
  });
  const sockets = new WebSocketServer({ noServer: true, maxPayload: MAX_MESSAGE_BYTES, perMessageDeflate: false });
  const send = (socket, message) => {
    if (socket.readyState !== WebSocket.OPEN) return false;
    if (socket.bufferedAmount > 4 * MAX_MESSAGE_BYTES) { socket.close(1013, '接收速度不足，请重新同步'); return false; }
    socket.send(JSON.stringify(message));
    return true;
  };
  const fail = (socket, requestId, error) => send(socket, { v: 1, type: 'response', requestId, error: errorPayload(error) });
  const hostOnline = id => {
    const row = instances.row(id), parent = row?.parentId ?? id;
    return hosts.has(id) && (!instances.managed.has(parent) || row?.online === true);
  };
  // 先按授权取清单，再分离隐藏项，避免手机把删除列表项误判成撤销聊天访问权限。
  const hostList = identity => {
    const hosts = [], removedHosts = [];
    for (const hostId of instances.ids(identity.hostIds)) {
      const row = instances.row(hostId), online = hostOnline(hostId);
      const computer = { ...profiles.computer(hostId, online), ...(row ? { parentHostId: row.parentId, instanceGeneration: row.generation ?? '', ...(!online && row.reason ? { unavailableReason: row.reason } : {}) } : {}) };
      if (!online && removals.has(identity.id, hostId)) removedHosts.push({ ...computer, listIndex: hosts.length + removedHosts.length });
      else hosts.push(computer);
    }
    return { hosts, removedHosts };
  };
  const notifyHosts = deviceId => {
    removals.restoreOnline(hostOnline);
    for (const mobile of mobiles) {
      if (deviceId === undefined || deviceId === mobile.identity.id) send(mobile, { v: 1, type: 'hosts', ...hostList(mobile.identity) });
    }
  };
  const complete = transportId => {
    const entry = pending.get(transportId);
    if (!entry) return null;
    clearTimeout(entry.timer);
    pending.delete(transportId);
    return entry;
  };
  /** 紧凑回执和实时事件必须属于同一台电脑、会话和实例代次。 */
  const sameThreadWatch = (entry, host, hostId, event) => entry?.method === 'thread.watch' && entry.host === host && entry.hostId === hostId && entry.threadId === event.threadId && entry.generation === event.generation;
  /** 只统计在途请求；日志上下文由脱敏器生成，绝不输出完整协议消息。 */
  const counts = (mobile, host) => ({ pendingTotal: pending.size,
    pendingMobile: [...pending.values()].filter(entry => entry.mobile === mobile).length,
    pendingHost: [...pending.values()].filter(entry => entry.host === host).length });
  const recordEnd = (event, entry, fields = {}) => diagnostics?.record(event, entry.diagnostic,
    { ...counts(entry.mobile, entry.host), elapsedMs: diagnostics.elapsed(entry.diagnostic), ...fields });

  const draftKey = (hostId, draftId) => JSON.stringify([hostId, draftId]);
  const draftRead = method => method === 'thread.draft.open' || method === 'thread.draft.read';
  const generationOf = hostId => instances.managed.has(instances.row(hostId)?.parentId ?? hostId) ? instances.row(hostId)?.generation : undefined;
  /** 在线数只发给所属电脑，按授权范围统计真实连接，不泄露手机编号，也不依赖会话订阅。 */
  const notifyPresence = (target = null, force = false) => {
    for (const [hostId, host] of hosts) {
      if (target && host !== target || host.readyState !== WebSocket.OPEN || !hostOnline(hostId)) continue;
      const generation = generationOf(hostId);
      const onlineCount = [...mobiles].filter(mobile => mobile.readyState === WebSocket.OPEN && instances.authorized(mobile.identity.hostIds, hostId)).length;
      const previous = presenceSnapshots.get(hostId);
      if (!force && previous?.host === host && previous.generation === generation && previous.onlineCount === onlineCount) continue;
      const revision = (presenceRevisions.get(hostId) ?? 0) + 1;
      presenceRevisions.set(hostId, revision);
      presenceSnapshots.set(hostId, { host, generation, onlineCount });
      send(host, { v: 1, type: 'clients.presence', hostId, ...(generation ? { generation } : {}), onlineCount, revision });
    }
  };
  /** 定向事件必须匹配实际注册连接及实例代次，不能借父电脑连接伪造其他电脑的来源。 */
  const hostSource = (socket, hostId, generation) => hosts.get(hostId) === socket && hostOnline(hostId) &&
    (instances.managed.has(socket.identity.hostId) ? instances.owns(socket.identity.hostId, hostId, generation) : hostId === socket.identity.hostId && generation === undefined);
  const cacheRoutes = new ConversationCacheRoutes({ send, source: hostSource, authorized: (parents, hostId) => instances.authorized(parents, hostId) });
  const draftSnapshot = snapshot => {
    try {
      validateDraftId(snapshot?.draftId);
      return typeof snapshot.projectId === 'string' && snapshot.projectId.length > 0 && snapshot.projectId.length <= 200 && validDraftRevision(snapshot.revision) && ['ready', 'detached', 'promoted'].includes(snapshot.status);
    } catch { return false; }
  };
  const draftViewer = (deviceId, key, watch) => [...mobiles].some(mobile => mobile.identity.id === deviceId && mobile.draftWatches.get(key)?.host === watch.host && mobile.draftWatches.get(key)?.generation === watch.generation);
  /** 只释放仍属原连接、原代次的观察，不把旧草稿退订发送到新实例，更不删除电脑草稿。 */
  const releaseDraft = (deviceId, watch) => {
    if (draftViewer(deviceId, draftKey(watch.hostId, watch.draftId), watch) || !hostSource(watch.host, watch.hostId, watch.generation)) return;
    send(watch.host, { v: 1, type: 'request', requestId: randomUUID(), transportId: randomUUID(), deviceId, hostId: watch.hostId, ...(watch.generation ? { generation: watch.generation } : {}), method: 'thread.draft.unwatch', params: { draftId: watch.draftId } });
  };
  /** 换代与重连均撤销草稿订阅；仅相同 generation 的新连接也不能继承旧连接的订阅。 */
  const invalidateDrafts = predicate => {
    for (const mobile of mobiles) {
      for (const [key, watch] of mobile.draftWatches) if (predicate(watch)) mobile.draftWatches.delete(key);
      for (const [key, watch] of mobile.draftReleases) if (predicate(watch)) mobile.draftReleases.delete(key);
    }
  };
  /** 任务观察绑定到原连接及代次；换代不继承旧订阅。 */
  const invalidateTaskWatches = predicate => {
    for (const mobile of mobiles) for (const [hostId,watch] of mobile.taskWatches) if (predicate(watch)) mobile.taskWatches.delete(hostId);
  };
  /** 最后一个观看者释放后才撤销服务端观察；超时和失败也不能遗留订阅。 */
  const releaseTaskWatch = (deviceId,watch) => {
    if (!watch || [...mobiles].some(mobile => mobile.identity.id === deviceId && mobile.taskWatches.get(watch.hostId)?.host === watch.host && mobile.taskWatches.get(watch.hostId)?.generation === watch.generation) || !hostSource(watch.host,watch.hostId,watch.generation)) return;
    send(watch.host,{v:1,type:'request',requestId:randomUUID(),transportId:randomUUID(),deviceId,hostId:watch.hostId,...(watch.generation?{generation:watch.generation}:{}),method:'tasks.unwatch',params:{}});
  };

  server.on('upgrade', (request, socket, head) => {
    const url = new URL(request.url, 'http://localhost');
    let identity=authenticate(request);
    let ticketAuthenticated=false;
    const ticket=(request.headers['sec-websocket-protocol']??'').split(',').map(value=>value.trim()).find(value=>value.startsWith('ticket.'))?.slice(7);
    if(!identity&&ticket){const entry=tickets.get(ticket);tickets.delete(ticket);if(entry&&entry.expiresAt>=Date.now()){identity=entry.identity;ticketAuthenticated=true;}}
    const origin = request.headers.origin;
    // uni-app x Android SDK 默认携带这个来源，仅在手机的一次性票据验证通过后兼容。
    // HTTP 票据接口和其他网页来源继续使用原白名单，来源本身不代表设备身份。
    const nativeTicketOrigin=origin==='http://localhost'&&ticketAuthenticated&&identity?.role==='mobile';
    if (url.pathname !== '/ws' || url.search || !identity || (origin && !allowedOrigins.includes(origin)&&!nativeTicketOrigin)) {
      socket.end('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n'); return;
    }
    sockets.handleUpgrade(request, socket, head, client => {
      client.identity = identity;
      client.diagnosticId = randomUUID();
      client.alive = true;
      client.watches = new Set();
      client.previewWatches = new Map();
      client.listWatches = new Set();
      client.cacheWatches = new Map();
      client.draftWatches = new Map();
      client.draftReleases = new Map();
      client.draftSequence = 0;
      client.taskWatches = new Map();
      client.taskSequence = 0;
      client.on('pong', () => { client.alive = true; });
      sockets.emit('connection', client);
    });
  });

  sockets.on('connection', socket => {
    const identity = socket.identity;
    diagnostics?.record('connection.open', null, { connection: socket.diagnosticId, role: identity.role, pendingTotal: pending.size });
    if (identity.role === 'host') {
      const previous = hosts.get(identity.hostId);
      if (previous) invalidateDrafts(watch => watch.host === previous);
      if (previous) invalidateTaskWatches(watch => watch.host === previous);
      if (previous) for (const [id, connection] of hosts) if (connection === previous) hosts.delete(id);
      instances.disconnect(identity.hostId);
      cacheRoutes.prune();
      hosts.set(identity.hostId, socket);
      previous?.close(4001, '电脑连接已更新');
      send(socket, { v: 1, type: 'welcome', role: 'host', hostId: identity.hostId, capabilities: { hostInstances: true, clientPresence: true } });
      notifyPresence(socket, true);
      notifyHosts();
    } else if (identity.role === 'mobile') {
      mobiles.add(socket);
      send(socket, { v: 1, type: 'welcome', role: 'mobile', deviceId: identity.id, ...hostList(identity), capabilities: { hostProfiles: true, hostRemoval: true, hostInstances: true, conversationCache: true, conversationPreview: true } });
      notifyPresence();
    } else { socket.close(1008, '设备角色不受支持'); return; }
    socket.on('error', () => {});
    socket.on('message', data => {
      let message;
      try { message = JSON.parse(data.toString()); } catch { socket.close(1007, '消息不是有效 JSON'); return; }
      if (identity.role === 'host') {
        if (hosts.get(identity.hostId) !== socket) return;
        if (message.type === 'host.ready') {
          try { profiles.observe(identity.hostId, message); notifyHosts(); notifyPresence(socket, true); }
          catch { socket.close(1011, '连接信息暂时无法保存'); }
          return;
        }
        if (message.type === 'host.instances') {
          try {
            if (Array.isArray(message.instances) && message.instances.some(row => identities.some(other => other.role === 'host' && other.hostId !== identity.hostId && other.hostId === row?.id))) throw new BridgeError('BAD_INSTANCES', '实例编号与其他电脑冲突');
            const rows = instances.update(identity.hostId, message.instances);
            for (const row of rows) {
              if (row.id !== identity.hostId) { if (row.online) hosts.set(row.id, socket); else if (hosts.get(row.id) === socket) hosts.delete(row.id); }
              if (row.generation) profiles.observe(row.id, { label: row.label, hostname: profiles.get(identity.hostId).hostname, connectionType: 'codex-desktop' });
            }
            // 同一连接中的一个实例换代，只结束该实例的在途请求；写请求保持结果待核对。
            for (const [id, entry] of pending) if (entry.host === socket && (!hostOnline(entry.hostId) || entry.generation && instances.row(entry.hostId)?.generation !== entry.generation)) {
              complete(id); recordEnd('request.cancelled', entry, { errorCode: 'INSTANCE_CHANGED', outcomeUnknown: isMutatingRequest(entry.method) }); fail(entry.mobile, entry.requestId, new BridgeError(isMutatingRequest(entry.method) ? 'OUTCOME_UNKNOWN' : 'INSTANCE_CHANGED', '实例连接已变化，请先核对原操作', isMutatingRequest(entry.method)));
            }
            invalidateDrafts(watch => watch.host === socket && !hostSource(socket, watch.hostId, watch.generation));
            invalidateTaskWatches(watch => watch.host === socket && !hostSource(socket,watch.hostId,watch.generation));
            cacheRoutes.prune();
            notifyHosts();
            notifyPresence(socket, true);
          } catch { socket.close(1008, '实例清单或归属无效'); }
          return;
        }
        if (message.type === 'response') {
          const entry = pending.get(message.transportId);
          if (!entry) { diagnostics?.record('response.late', diagnostics.context(message), { connection: socket.diagnosticId, pendingTotal: pending.size }); return; }
          if (entry.host !== socket || entry.generation && (message.hostId !== entry.hostId || message.generation !== entry.generation || !instances.owns(identity.hostId, entry.hostId, entry.generation)) || (entry.cacheRoute || entry.method.startsWith('thread.draft.') || entry.method.startsWith('tasks.')) && !hostSource(socket, entry.hostId, entry.generation)) {
            recordEnd('response.ignored', entry, { errorCode: 'INSTANCE_CHANGED' }); return;
          }
          complete(message.transportId);
          if (entry.method.startsWith('tasks.')) {
            const authorized = instances.authorized(entry.mobile.identity.hostIds,entry.hostId);
            const isSnapshot = ['tasks.list','tasks.watch'].includes(entry.method);
            const valid = !isSnapshot || validTaskSnapshot(message.result);
            if (message.error || !authorized || !valid) {
              if (entry.method === 'tasks.watch' && entry.mobile.taskWatches.get(entry.hostId)?.sequence === entry.taskSequence) {
                const watch = entry.mobile.taskWatches.get(entry.hostId);entry.mobile.taskWatches.delete(entry.hostId);releaseTaskWatch(entry.mobile.identity.id,watch);
              }
              if (!authorized || !valid) {
                const error = new BridgeError(!authorized ? 'HOST_FORBIDDEN' : 'BAD_TASK_RESPONSE',!authorized ? '这台电脑已不在当前手机的授权范围内' : '电脑返回的任务状态无效，请更新连接服务');
                recordEnd('request.completed',entry,{failed:true,errorCode:error.code});fail(entry.mobile,entry.requestId,error);return;
              }
            }
          }
          if (entry.cacheRoute) {
            const authorized = instances.authorized(entry.mobile.identity.hostIds, entry.hostId);
            const current = entry.mobile.cacheWatches.get(entry.hostId) === entry.cacheRoute;
            const error = !authorized ? new BridgeError('HOST_FORBIDDEN', '这台电脑已不在当前手机的授权范围内')
              : !current ? new BridgeError('SUBSCRIPTION_CANCELED', '聊天缓存订阅已替换')
              : !message.error && message.result?.ok !== true ? new BridgeError('BAD_CACHE_RESPONSE', '电脑返回的聊天缓存订阅回执无效') : null;
            if (error || message.error) cacheRoutes.release(entry.cacheRoute);
            if (error) { recordEnd('request.completed', entry, { failed: true, errorCode: error.code }); fail(entry.mobile, entry.requestId, error); return; }
          }
          if (!message.error && draftRead(entry.method) && (!draftSnapshot(message.result) || (entry.method === 'thread.draft.read' ? message.result.draftId !== entry.draftId : message.result.projectId !== entry.projectId))) {
            recordEnd('request.completed', entry, { failed: true, errorCode: 'BAD_DRAFT_RESPONSE' }); fail(entry.mobile, entry.requestId, new BridgeError('BAD_DRAFT_RESPONSE', '电脑返回的草稿与原请求不匹配，请重新核对')); return;
          }
          if (entry.method.startsWith('thread.draft.') && !instances.authorized(entry.mobile.identity.hostIds, entry.hostId)) {
            if (!message.error && draftRead(entry.method)) releaseDraft(entry.mobile.identity.id, { host: socket, hostId: entry.hostId, generation: entry.generation, draftId: message.result.draftId });
            recordEnd('request.completed', entry, { failed: true, errorCode: 'HOST_FORBIDDEN' }); fail(entry.mobile, entry.requestId, new BridgeError('HOST_FORBIDDEN', '这台电脑已不在当前手机的授权范围内')); return;
          }
          if (message.error && entry.method === 'threads.watch') entry.mobile.listWatches.delete(entry.hostId);
          if (message.error && entry.method === 'thread.watch') entry.mobile.watches.delete(`${entry.hostId}:${entry.threadId}`);
          if (!message.error && draftRead(entry.method) && draftSnapshot(message.result)) {
            const snapshot = message.result, key = draftKey(entry.hostId, snapshot.draftId);
            const matches = entry.method === 'thread.draft.read' ? snapshot.draftId === entry.draftId : snapshot.projectId === entry.projectId;
            if (matches) {
              const watch = { host: socket, hostId: entry.hostId, generation: entry.generation, draftId: snapshot.draftId, projectId: snapshot.projectId, sequence: entry.draftSequence };
              const released = entry.mobile.draftReleases.get(key);
              if (mobiles.has(entry.mobile) && entry.mobile.readyState === WebSocket.OPEN && instances.authorized(entry.mobile.identity.hostIds, entry.hostId) && !(released?.host === socket && released.generation === entry.generation && released.sequence > entry.draftSequence)) {
                const existing = entry.mobile.draftWatches.get(key);
                if (!existing || existing.sequence < watch.sequence) entry.mobile.draftWatches.set(key, watch);
              } else releaseDraft(entry.mobile.identity.id, watch);
            }
          }
          if (!message.error && entry.method === 'thread.draft.unwatch' && message.result?.ok === true) {
            const key = draftKey(entry.hostId, entry.draftId), current = entry.mobile.draftWatches.get(key);
            if (!current || current.sequence <= entry.draftSequence) entry.mobile.draftWatches.delete(key);
            entry.mobile.draftReleases.set(key, { host: socket, hostId: entry.hostId, generation: entry.generation, sequence: entry.draftSequence });
          }
          const result = entry.cacheRoute && !message.error ? { ok: true } : message.result;
          const delivered = send(entry.mobile, { v: 1, type: 'response', requestId: entry.requestId, result, error: message.error });
          recordEnd('request.completed', entry, { failed: !!message.error, errorCode: message.error?.code, outcomeUnknown: message.error?.outcomeUnknown === true, delivered });
        } else if (message.type === 'tasks.changed') {
          const hostId = message.hostId ?? identity.hostId;
          if (message.v !== 1 || typeof message.deviceId !== 'string' || !validTaskSnapshot(message.snapshot) || !hostSource(socket,hostId,message.generation)) return;
          // 同一配对的其他标签必须自己订阅，其他手机始终收不到这份历史或进度。
          for (const mobile of mobiles) {
            const watch = mobile.taskWatches.get(hostId);
            if (mobile.identity.id === message.deviceId && instances.authorized(mobile.identity.hostIds,hostId) && watch?.host === socket && watch.generation === message.generation) {
              send(mobile,{v:1,type:'tasks.changed',hostId,...(message.generation ? {generation:message.generation} : {}),snapshot:message.snapshot});
            }
          }
        } else if (message.type === 'thread.draft.changed') {
          if (message.v !== 1 || typeof message.deviceId !== 'string' || !draftSnapshot(message.snapshot)) return;
          const hostId = message.hostId ?? identity.hostId;
          if (!hostSource(socket, hostId, message.generation)) return;
          const key = draftKey(hostId, message.snapshot.draftId);
          for (const mobile of mobiles) {
            const watch = mobile.draftWatches.get(key);
            if (mobile.identity.id === message.deviceId && instances.authorized(mobile.identity.hostIds, hostId) && watch?.host === socket && watch.generation === message.generation && watch.projectId === message.snapshot.projectId) {
              send(mobile, { v: 1, type: 'thread.draft.changed', deviceId: message.deviceId, hostId, ...(message.generation ? { generation: message.generation } : {}), snapshot: message.snapshot });
            }
          }
        } else if (message.type === 'thread.removed') {
          const hostId = message.hostId ?? identity.hostId;
          if (message.v !== 1 || typeof message.threadId !== 'string' || !message.threadId.length || message.threadId.length > 200 || !hostSource(socket, hostId, message.generation)) return;
          const key = `${hostId}:${message.threadId}`;
          for (const mobile of mobiles) {
            if (!instances.authorized(mobile.identity.hostIds, hostId) || !mobile.watches.has(key)) continue;
            mobile.watches.delete(key); mobile.previewWatches.delete(key);
            send(mobile, { v: 1, type: 'thread.removed', threadId: message.threadId, hostId, ...(message.generation ? { generation: message.generation } : {}) });
          }
        } else if (message.type === 'thread.preview') {
          const entry = pending.get(message.transportId);
          const hostId = message.hostId ?? identity.hostId;
          if (!validConversationPreviewEvent(message) || !sameThreadWatch(entry, socket, hostId, message) || !hostSource(socket, hostId, message.generation) ||
              entry.previewId !== message.previewId || entry.previewSent || entry.mobile.identity.id !== message.deviceId ||
              !instances.authorized(entry.mobile.identity.hostIds, hostId) || !entry.mobile.watches.has(`${hostId}:${entry.threadId}`) ||
              entry.mobile.previewWatches.get(`${hostId}:${entry.threadId}`) !== message.transportId) return;
          // 一次请求只接收一份只读首帧，记录该版本以省略后续重复广播。
          entry.previewSent = true;
          entry.contentRevision = message.contentRevision;
          send(entry.mobile, { v: 1, type: 'thread.preview', previewId: message.previewId, threadId: message.threadId, hostId,
            ...(message.generation ? { generation: message.generation } : {}), snapshot: message.snapshot, contentRevision: message.contentRevision });
        } else if (message.type === 'thread.cache.event') {
          cacheRoutes.forward(socket, message.hostId ?? identity.hostId, message);
        } else if (message.type === 'threads.event' && Array.isArray(message.threads)) {
          const hostId = instances.managed.has(identity.hostId) ? message.hostId : identity.hostId;
          if (instances.managed.has(identity.hostId) && !instances.owns(identity.hostId, hostId, message.generation)) return;
          for (const mobile of mobiles) if (instances.authorized(mobile.identity.hostIds, hostId) && mobile.listWatches.has(hostId)) send(mobile, { ...message, hostId });
        } else if (message.type === 'event' && typeof message.threadId === 'string') {
          const hostId = instances.managed.has(identity.hostId) ? message.hostId : identity.hostId;
          if (instances.managed.has(identity.hostId) && !instances.owns(identity.hostId, hostId, message.generation)) return;
          // 压缩回执只替代发起该请求的连接，其余观察者仍需要完整的事件序列。
          const { excludeTransportId, ...event } = message;
          const request = pending.get(excludeTransportId);
          const excluded = request?.contentRevision !== undefined && sameThreadWatch(request, socket, hostId, event) ? request.mobile : null;
          const awaiting = event.kind === 'snapshot' && typeof event.contentRevision === 'string' ? new Map() : null;
          if (awaiting) {
            // 桌面可能先异步广播同版本首帧。只为仍在等待的最新请求跳过这份重复正文。
            for (const entry of pending.values()) if (sameThreadWatch(entry, socket, hostId, event)) awaiting.set(entry.mobile, entry.contentRevision);
          }
          for (const mobile of mobiles) {
            if (mobile === excluded || awaiting && awaiting.get(mobile) === event.contentRevision) continue;
            if (instances.authorized(mobile.identity.hostIds, hostId) && mobile.watches.has(`${hostId}:${event.threadId}`)) send(mobile, { ...event, hostId });
          }
        }
        return;
      }
      let diagnostic;
      try {
        // 手机无权提供在线控制帧，防止伪造无人状态影响电脑的采集模式。
        if (message.type === 'clients.presence') { socket.close(1008, '手机不能发送在线状态控制消息'); return; }
        validateRequest(message);
        diagnostic = diagnostics?.context({ ...message, deviceId: identity.id });
        if (message.method === 'ping') { send(socket, { v: 1, type: 'response', requestId: message.requestId, result: { now: Date.now() } }); return; }
        if (!instances.authorized(identity.hostIds, message.hostId)) throw new BridgeError('HOST_FORBIDDEN', '这台电脑不在当前手机的授权范围内');
        // 配对来自已认证连接。检查和保存之间不让出事件循环，避免误删刚上线的电脑。
        if (message.method === 'host.list.remove') {
          if (hostOnline(message.hostId)) throw new BridgeError('HOST_ONLINE', '电脑已上线，不能删除');
          removals.remove(identity.id, message.hostId);
          notifyHosts(identity.id);
          send(socket, { v: 1, type: 'response', requestId: message.requestId, result: { ok: true } });
          return;
        }
        // 外观设置只在中转处理，允许电脑离线，不进入桌面指令和会话操作账本。
        if (message.method === 'host.profile.update') {
          profiles.update(message.hostId, message.params);
          notifyHosts();
          send(socket, { v: 1, type: 'response', requestId: message.requestId, result: { computer: profiles.computer(message.hostId, hostOnline(message.hostId)) } });
          return;
        }
        if (message.method === 'threads.cache.unwatch') {
          cacheRoutes.unwatch(socket, message.hostId, message.params.subscriptionId);
          send(socket, { v: 1, type: 'response', requestId: message.requestId, result: { ok: true } });
          return;
        }
        const host = hosts.get(message.hostId);
        if (!host || !hostOnline(message.hostId)) throw new BridgeError('HOST_OFFLINE', instances.row(message.hostId)?.reason || '电脑或实例尚未连接，请确认已启动连接服务');
        const mobileEntries = [...pending.values()].filter(entry => entry.mobile === socket);
        if (pending.size >= 1024 || mobileEntries.length >= 16) {
          diagnostics?.record('request.busy', diagnostic, { ...counts(socket, host), connection: socket.diagnosticId,
            globalLimit: pending.size >= 1024, mobileLimit: mobileEntries.length >= 16 }, { mobile: mobileEntries, global: pending.values() });
          throw new BridgeError('BUSY', '待处理请求过多，请稍后重试');
        }
        const transportId = randomUUID();
        diagnostic = diagnostics?.context({ ...message, transportId, deviceId: identity.id });
        const generation = generationOf(message.hostId);
        const draftSequence = message.method.startsWith('thread.draft.') ? ++socket.draftSequence : undefined;
        const taskSequence = ['tasks.watch','tasks.unwatch'].includes(message.method) ? ++socket.taskSequence : undefined;
        if (message.method === 'tasks.watch') socket.taskWatches.set(message.hostId,{host,hostId:message.hostId,generation,sequence:taskSequence});
        if (message.method === 'tasks.unwatch') {
          socket.taskWatches.delete(message.hostId);
          const shared = [...mobiles].some(other => other !== socket && other.identity.id === identity.id && other.taskWatches.get(message.hostId)?.host === host && other.taskWatches.get(message.hostId)?.generation === generation);
          if (shared) {send(socket,{v:1,type:'response',requestId:message.requestId,result:{ok:true}});return;}
        }
        // 同配对多标签页仅释放当前观看者，最后一个观看者才通知电脑停止轮询。
        if (message.method === 'thread.draft.unwatch') {
          const key = draftKey(message.hostId, message.params.draftId), watch = { host, hostId: message.hostId, generation, draftId: message.params.draftId };
          const shared = [...mobiles].some(other => other !== socket && other.identity.id === identity.id && other.draftWatches.get(key)?.host === host && other.draftWatches.get(key)?.generation === generation);
          if (shared) {
            socket.draftWatches.delete(key); socket.draftReleases.set(key, { ...watch, sequence: draftSequence });
            send(socket, { v: 1, type: 'response', requestId: message.requestId, result: { ok: true } }); return;
          }
        }
        const key = `${message.hostId}:${message.params.threadId}`;
        if (message.method === 'threads.watch') socket.listWatches.add(message.hostId);
        if (message.method === 'threads.unwatch') socket.listWatches.delete(message.hostId);
        if (message.method === 'thread.watch') { socket.watches.add(key); socket.previewWatches.set(key, transportId); }
        if (message.method === 'thread.unwatch') { socket.watches.delete(key); socket.previewWatches.delete(key); }
        // 同一配对可同时打开多个标签页。显式退出与断线一样，只有最后一个观看者才释放电脑订阅。
        const sharedWatch=message.method==='thread.unwatch'&&[...mobiles].some(other=>other!==socket&&other.identity.id===identity.id&&other.watches.has(key));
        const sharedList=message.method==='threads.unwatch'&&[...mobiles].some(other=>other!==socket&&other.identity.id===identity.id&&other.listWatches.has(message.hostId));
        if(sharedWatch||sharedList){send(socket,{v:1,type:'response',requestId:message.requestId,result:{ok:true}});return;}
        const cacheRoute = message.method === 'threads.cache.watch' ? cacheRoutes.watch(socket, host, message.hostId, generation, message.params) : null;
        const timer = setTimeout(() => {
          const entry = complete(transportId);
          if (entry?.cacheRoute) cacheRoutes.release(entry.cacheRoute);
          if (entry?.method === 'tasks.watch' && socket.taskWatches.get(entry.hostId)?.sequence === entry.taskSequence) {
            const watch = socket.taskWatches.get(entry.hostId);socket.taskWatches.delete(entry.hostId);releaseTaskWatch(identity.id,watch);
          }
          if (entry) { recordEnd('request.timeout', entry, { errorCode: 'REQUEST_TIMEOUT', outcomeUnknown: isMutatingRequest(message.method) }); fail(socket, message.requestId, new BridgeError(isMutatingRequest(message.method) ? 'OUTCOME_UNKNOWN' : 'REQUEST_TIMEOUT', isMutatingRequest(message.method) ? '请求已发出，执行结果需要核对，请勿重复发送' : '电脑响应超时', isMutatingRequest(message.method))); }
        }, message.method === 'thread.delete' ? Math.max(60000, requestTimeoutMs) : message.method === 'thread.goal.update' ? Math.max(30000, requestTimeoutMs) : requestTimeoutMs);
        const contentRevision = message.method === 'thread.watch' ? message.params.contentRevision : undefined;
        pending.set(transportId, { host, hostId: message.hostId, generation, mobile: socket, requestId: message.requestId, method: message.method, threadId: message.params.threadId, draftId: message.params.draftId, projectId: message.params.projectId, draftSequence, taskSequence, cacheRoute, contentRevision, previewId: message.params.previewId, timer, diagnostic });
        const params = cacheRoute ? { ...message.params, subscriptionId: cacheRoute.upstreamId } : message.params;
        const delivered = send(host, { ...message, params, deviceId: identity.id, transportId, ...(generation ? { generation } : {}) });
        diagnostics?.record('request.forwarded', diagnostic, { ...counts(socket, host), connection: socket.diagnosticId, delivered, bufferedBytes: host.bufferedAmount });
      } catch (error) { diagnostics?.record('request.rejected', diagnostic, { connection: socket.diagnosticId, errorCode: error.code, pendingTotal: pending.size }); fail(socket, message.requestId, error); }
    });
    socket.on('close', closeCode => {
      diagnostics?.record('connection.close', null, { connection: socket.diagnosticId, role: identity.role, closeCode, ...counts(socket, socket) });
      mobiles.delete(socket);
      if (identity.role === 'mobile') notifyPresence();
      if (identity.role === 'mobile') for (const route of socket.cacheWatches.values()) cacheRoutes.release(route);
      if (identity.role === 'mobile') for (const watch of socket.draftWatches.values()) releaseDraft(identity.id, watch);
      // 释放已离线手机的只读订阅；同一身份的其他在线连接仍在观看时保留。
      if(identity.role==='mobile')for(const key of socket.watches){
        if([...mobiles].some(other=>other.identity.id===identity.id&&other.watches.has(key)))continue;
        const split=key.indexOf(':'),hostId=key.slice(0,split),threadId=key.slice(split+1),host=hosts.get(hostId);
        if(host)send(host,{v:1,type:'request',requestId:randomUUID(),transportId:randomUUID(),deviceId:identity.id,hostId,generation:instances.row(hostId)?.generation,method:'thread.unwatch',params:{threadId}});
      }
      if(identity.role==='mobile')for(const hostId of socket.listWatches){
        if([...mobiles].some(other=>other.identity.id===identity.id&&other.listWatches.has(hostId)))continue;
        const host=hosts.get(hostId);
        if(host)send(host,{v:1,type:'request',requestId:randomUUID(),transportId:randomUUID(),deviceId:identity.id,hostId,generation:instances.row(hostId)?.generation,method:'threads.unwatch',params:{}});
      }
      if(identity.role==='mobile')for(const [hostId,watch] of socket.taskWatches){
        releaseTaskWatch(identity.id,watch);
      }
      if (identity.role === 'host' && hosts.get(identity.hostId) === socket) { invalidateDrafts(watch => watch.host === socket); invalidateTaskWatches(watch=>watch.host===socket); for (const [id, connection] of hosts) if (connection === socket) hosts.delete(id); instances.disconnect(identity.hostId); cacheRoutes.prune(); notifyHosts(); }
      for (const [id, entry] of pending) if (entry.host === socket || entry.mobile === socket) {
        // 打开回执可能晚于手机断线，保留 transport 到原超时，以便拿到编号后只转发 unwatch。
        if (entry.mobile === socket && entry.host !== socket && draftRead(entry.method)) {
          if (entry.draftId) releaseDraft(identity.id, { host: entry.host, hostId: entry.hostId, generation: entry.generation, draftId: entry.draftId });
          continue;
        }
        complete(id);
        recordEnd('request.cancelled', entry, { errorCode: 'HOST_OFFLINE', outcomeUnknown: isMutatingRequest(entry.method) });
        if (entry.mobile !== socket) fail(entry.mobile, entry.requestId, new BridgeError(isMutatingRequest(entry.method) ? 'OUTCOME_UNKNOWN' : 'HOST_OFFLINE', '电脑连接已断开，请先核对会话状态', isMutatingRequest(entry.method)));
      }
    });
  });

  const heartbeat = setInterval(() => {
    cacheRoutes.prune();
    if (removals.dirty) removals.restoreOnline(hostOnline);
    // 授权登记由现有策略维护；周期重算可同时反映授权范围撤销。
    notifyPresence();
    for (const socket of sockets.clients) {
      if (!socket.alive) { socket.terminate(); continue; }
      socket.alive = false;
      socket.ping();
    }
  }, heartbeatMs);
  heartbeat.unref();

  return {
    server,
    listen: (port = 0, host = '127.0.0.1') => new Promise((resolve, reject) => { server.once('error', reject); server.listen(port, host, () => { server.off('error', reject); resolve(server.address()); }); }),
    async close() { clearInterval(heartbeat); for (const entry of pending.values()) { clearTimeout(entry.timer); recordEnd('request.cancelled', entry, { errorCode: 'HOST_OFFLINE', outcomeUnknown: isMutatingRequest(entry.method) }); } pending.clear(); for (const socket of sockets.clients) socket.terminate(); await new Promise(resolve => sockets.close(resolve)); if (server.listening) await new Promise(resolve => server.close(resolve)); },
  };
}
