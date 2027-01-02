import fs from 'node:fs';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import { BridgeError } from '../../packages/protocol/contracts.mjs';

/** 只记录配对身份和被移除的电脑编号，不改动授权或实例登记。 */
export class HostRemovals {
  constructor(file = null) {
    this.file = file;
    this.entries = new Map();
    this.dirty = false;
    if (!file || !fs.existsSync(file)) return;
    try {
      const saved = JSON.parse(fs.readFileSync(file, 'utf8'));
      if (saved.version !== 1 || !Array.isArray(saved.removals)) throw new Error();
      for (const { deviceId, hostId } of saved.removals) {
        if (typeof deviceId !== 'string' || !deviceId || typeof hostId !== 'string' || !hostId) throw new Error();
        this.entries.set(JSON.stringify([deviceId, hostId]), { deviceId, hostId });
      }
    } catch { throw new Error('电脑列表移除记录无效，请检查中转数据目录'); }
  }

  has(deviceId, hostId) { return this.entries.has(JSON.stringify([deviceId, hostId])); }

  /** 同步原子写入，失败时不能向其他手机广播未保存的删除。 */
  persist(entries) {
    if (!this.file) return;
    const temporary = this.file + '.' + randomUUID() + '.tmp';
    try {
      fs.mkdirSync(path.dirname(this.file), { recursive: true });
      fs.writeFileSync(temporary, JSON.stringify({ version: 1, removals: [...entries.values()] }), { flag: 'wx', mode: 0o600, flush: true });
      fs.renameSync(temporary, this.file);
      this.dirty = false;
    } catch {
      try { fs.unlinkSync(temporary); } catch {}
      throw new BridgeError('REMOVAL_STORAGE_FAILED', '电脑列表保存失败，请稍后重试');
    }
  }

  remove(deviceId, hostId) {
    if (this.has(deviceId, hostId)) return;
    const next = new Map(this.entries).set(JSON.stringify([deviceId, hostId]), { deviceId, hostId });
    this.persist(next);
    this.entries = next;
  }

  /** 无手机在线时也恢复对应实例。磁盘暂不可写时仍以实时上线为准，心跳重试落盘。 */
  restoreOnline(online) {
    for (const [key, entry] of this.entries) {
      if (online(entry.hostId)) { this.entries.delete(key); this.dirty = true; }
    }
    if (!this.dirty || !this.file) return;
    try { this.persist(this.entries); }
    catch { console.warn('电脑上线后的列表恢复记录保存失败，将自动重试'); }
  }
}
