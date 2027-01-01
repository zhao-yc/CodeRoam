import { execFile, spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { promisify } from 'node:util';
import { EventEmitter, once } from 'node:events';
import { StringDecoder } from 'node:string_decoder';
import { BridgeError } from '../../packages/protocol/contracts.mjs';
import { desktopCodexPath } from './thread-creation.mjs';

const MAX_FRAME = 32 * 1024 * 1024;
const unavailable = () => new BridgeError('CLI_DISCONNECTED', 'Codex CLI 已断开，请重新连接');
export const unknown = () => new BridgeError('OUTCOME_UNKNOWN', '原操作结果尚未确认，请勿重复发送', true);

/** WindowsApps 根目录经常无法枚举。只接受官方 Store 包内的确切位置，不运行任意 PATH 命中的同名程序。 */
export function storeCli(directory, root, realpath = fs.realpathSync.native) {
  if (!directory || !path.win32.isAbsolute(directory)) return;
  const candidate = path.win32.join(directory,'codex.exe');
  const relative = path.win32.relative(root,candidate);
  if (!/^OpenAI\.Codex_[^\\]+__2p2nqsd0c76g0\\app\\resources\\codex\.exe$/i.test(relative)) return;
  try { if (realpath(candidate).toLowerCase() === candidate.toLowerCase()) return candidate; }
  catch { /* 已卸载的旧版本不影响其他已登记位置。 */ }
}

export async function resolveCli(configured) {
  const explicit = configured ?? process.env.CODEX_CLI_PATH;
  if (explicit !== undefined) {
    if (typeof explicit !== 'string' || !path.isAbsolute(explicit) || !fs.statSync(explicit).isFile())
      throw new BridgeError('CLI_NOT_FOUND','请核对本机指定的 CLI 程序路径');
    return explicit;
  }
  if (process.platform === 'win32') {
    const root = path.join(process.env.ProgramFiles,'WindowsApps');
    for (const directory of (process.env.PATH ?? '').split(';')) {
      const candidate = storeCli(directory,root);
      if (candidate) return candidate;
    }
    try {
      const powershell = path.join(process.env.SystemRoot,'System32','WindowsPowerShell','v1.0','powershell.exe');
      const {stdout} = await promisify(execFile)(powershell,['-NoProfile','-NonInteractive','-Command',
        '(Get-AppxPackage -Name OpenAI.Codex).InstallLocation'],{timeout:4000,windowsHide:true,maxBuffer:8192});
      const candidate = storeCli(path.join(stdout.trim(),'app','resources'),root);
      if (candidate) return candidate;
    } catch { /* 无权读取应用登记时继续检查桌面安装自带的 CLI。 */ }
  }
  return desktopCodexPath();
}

function failure(error) {
  if (error?.code === -32601) return new BridgeError('CLI_METHOD_UNAVAILABLE','CLI 未提供此接口');
  if (/active writer|already (?:in use|locked)|exclusive lock|another (?:client|process).*writing/i.test(error?.message)) {
    return new BridgeError('THREAD_IN_USE', '聊天仍被其他 Codex 会话占用，未接管或另建聊天');
  }
  if (/thread.*not found|no rollout found/i.test(error?.message)) {
    return new BridgeError('THREAD_NOT_FOUND', '当前 CLI 实例没有这条聊天');
  }
  return new BridgeError('CLI_REJECTED', 'Codex CLI 拒绝了此次操作，请核对聊天状态和权限');
}

/** 一份用户目录只建一条私有 stdio 连接。手机不能传入程序路径、CLI 参数或原始 RPC。 */
export class CliAppServer extends EventEmitter {
  constructor({ executable, home, cwd, launch = spawn, timeoutMs = 12000 }) {
    super();
    this.pending = new Map();
    this.nextId = 1;
    this.timeoutMs = timeoutMs;
    const env = { ...process.env, CODEX_HOME: home };
    // 不让本次独立会话继承上层会话身份或 CodeRoam 的托管、配对信息。
    for (const name of Object.keys(env)) {
      if (/^(CODEROAM_|CODEX_MOBILE_|CODEX_BRIDGE_|CODEX_THREAD_ID$|CODEX_SESSION_ID$)/i.test(name)) delete env[name];
    }
    this.child = launch(executable, ['app-server', '--listen', 'stdio://'], {
      cwd, windowsHide: true, shell: false, stdio: ['pipe', 'pipe', 'ignore'],
      env,
    });
    const lost = () => this.close();
    this.child.once('error', lost);
    this.child.once('exit', lost);
    this.child.stdin.on('error', lost);
    this.child.stdout.on('error', lost);
    this.child.stdout.once('end', lost);
    const decoder = new StringDecoder('utf8');
    let buffer = '';
    this.child.stdout.on('data', chunk => {
      if (this.closed) return;
      buffer += decoder.write(chunk);
      let split;
      try {
        while ((split = buffer.indexOf('\n')) >= 0) {
          if (split > MAX_FRAME) throw new Error();
          const line = buffer.slice(0, split);
          buffer = buffer.slice(split + 1);
          if (line.trim()) this.receive(JSON.parse(line));
          if (this.closed) return;
        }
        if (buffer.length > MAX_FRAME) throw new Error();
      } catch { lost(); }
    });
  }

  async initialize() {
    const result = await this.call('initialize', { capabilities: { experimentalApi:true }, clientInfo: { name: 'coderoam_cli', title: 'CodeRoam CLI', version: '0.1.0' } });
    if (typeof result?.userAgent !== 'string') throw unavailable();
    this.write({ method: 'initialized', params: {} });
    return result;
  }

  write(frame) {
    if (this.closed || !this.child.stdin.writable || this.child.stdin.writableLength > 1024 * 1024) throw unavailable();
    this.child.stdin.write(JSON.stringify(frame) + '\n');
  }

  call(method, params, writing = false) {
    if (this.closed || this.pending.size >= 64) return Promise.reject(unavailable());
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(writing ? unknown() : new BridgeError('CLI_NOT_READY', 'CLI 暂未响应，请稍后刷新'));
        // 有副作用的请求若超时，不能再用这条连接上的旧状态授权下一次操作。
        if (writing) this.close();
      }, this.timeoutMs);
      this.pending.set(id, { resolve, reject, timer, writing });
      try { this.write({ id, method, params }); }
      catch { clearTimeout(timer); this.pending.delete(id); reject(unavailable()); }
    });
  }

  receive(frame) {
    if (typeof frame?.method === 'string') {
      // 双向 JSON-RPC 的请求编号可重合，先区分服务端发起的请求。
      if (frame.id != null) this.emit('request', frame);
      else this.emit('notification', frame.method, frame.params ?? {});
      return;
    }
    const item = this.pending.get(frame?.id);
    if (!item) return;
    clearTimeout(item.timer);
    this.pending.delete(frame.id);
    if (frame.error) item.reject(failure(frame.error));
    else if (!Object.hasOwn(frame, 'result')) item.reject(item.writing ? unknown() : unavailable());
    else item.resolve(frame.result);
  }

  /** 不使用 shell 或外部端口。先关输入，超过收尾期限只终止本次启动的进程。 */
  close() {
    if (this.closed) return this.closing;
    this.closed = true;
    const child = this.child;
    this.closing = (async () => {
      if (!child.pid || child.exitCode != null || child.signalCode != null) return;
      const exit = once(child, 'exit').catch(() => {});
      child.stdin.end();
      const timer = setTimeout(() => child.kill(), 1000);
      await exit;
      clearTimeout(timer);
    })();
    for (const item of this.pending.values()) {
      clearTimeout(item.timer);
      item.reject(item.writing ? unknown() : unavailable());
    }
    this.pending.clear();
    this.emit('lost');
    return this.closing;
  }
}
