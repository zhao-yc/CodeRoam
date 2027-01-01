import assert from 'node:assert/strict';
import {execFileSync, spawn} from 'node:child_process';
import {randomBytes} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {fileURLToPath} from 'node:url';
import {startManagementServer} from '../apps/bridge/management-server.mjs';

const script = fileURLToPath(import.meta.url);
const exited = child => child.exitCode !== null || child.signalCode !== null;

async function waitFor(check, label, seconds = 20) {
  const deadline = Date.now() + seconds * 1000;
  do {
    const value = await check();
    if (value) return value;
    await delay(100);
  } while (Date.now() < deadline);
  throw new Error('等待超时：' + label);
}

function inspectedProcesses() {
  const shell = path.join(process.env.SystemRoot, 'System32/WindowsPowerShell/v1.0/powershell.exe');
  const command = "$ErrorActionPreference='Stop'; @(Get-CimInstance Win32_Process -Filter \"Name='coderoam-worker.exe'\" | Select-Object ProcessId,ParentProcessId,ExecutablePath) | ConvertTo-Json -Compress";
  const output = execFileSync(shell, ['-NoProfile', '-NonInteractive', '-Command', command], {windowsHide:true, encoding:'utf8', timeout:6000});
  if (!output.trim()) return [];
  const rows = JSON.parse(output);
  return Array.isArray(rows) ? rows : [rows];
}

function inspectWindow(pid) {
  assert.ok(Number.isSafeInteger(pid) && pid > 0);
  const shell = path.join(process.env.SystemRoot, 'System32/WindowsPowerShell/v1.0/powershell.exe');
  return execFileSync(shell, ['-NoProfile', '-NonInteractive', '-Command', `(Get-Process -Id ${pid}).MainWindowTitle`], {
    windowsHide:true, encoding:'utf8', timeout:6000,
  }).trim();
}

async function legacyFixture(file, mode) {
  const worker = JSON.parse(await fs.readFile(file, 'utf8'));
  let prepared = false;
  const service = await startManagementServer({
    worker, workerConfigPath:file,
    status:() => ({supervisorPid:process.pid, pid:null}),
    prepareQuit:async () => {
      process.send('收到排空请求');
      if (mode === 'busy') {
        throw Object.assign(new Error('仍有合成手机操作'), {code:'MANAGEMENT_IN_FLIGHT'});
      }
      prepared = true;
      return {pid:process.pid, wasRunning:true};
    },
    confirmQuit:() => {
      assert.ok(prepared);
      return {accepted:true};
    },
    onQuit:() => { service.close(); process.exit(0); },
  });
  process.on('disconnect', () => { service.close(); process.exit(0); });
  process.send('旧端点就绪');
}

async function run(exe, mode) {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'coderoam-tauri-migration-'));
  const configPath = path.join(directory, 'pairing.json');
  const workerPath = path.join(directory, 'worker.json');
  const runDirectory = path.join(directory, 'run');
  const sockets = new Set();
  let manager;
  let legacy;
  let duplicate;
  let relayed = 0;
  let checked = false;
  const relay = net.createServer(socket => {
    relayed++;
    // 只确认常规后台发起连接。中止测试握手，避免触及本机的共享 Codex 端点。
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  });
  try {
    await fs.mkdir(runDirectory);
    await fs.mkdir(path.join(directory, 'data'));
    relay.listen(0, '127.0.0.1');
    await once(relay, 'listening');
    const original = JSON.stringify({
      relayUrl:`ws://127.0.0.1:${relay.address().port}/ws`,
      token:randomBytes(32).toString('hex'), hostId:'synthetic-tauri', dataPath:'data',
      codexHome:path.join(directory, 'desktop'),
    });
    await fs.writeFile(configPath, original);
    await fs.writeFile(workerPath, JSON.stringify({
      bridgeConfig:configPath, projectRoot:directory, entry:script, runDirectory,
      statusFile:path.join(directory, 'status.json'), logDirectory:directory,
    }));
    await fs.writeFile(path.join(directory, 'manager.json'), JSON.stringify({workerConfigPath:workerPath}));
    legacy = spawn(process.execPath, [script, '--old-endpoint', workerPath, mode], {
      stdio:['ignore', 'ignore', 'inherit', 'ipc'], windowsHide:true,
    });
    legacy.on('message', message => { if (message === '收到排空请求') checked = true; });
    const [ready] = await once(legacy, 'message');
    assert.equal(ready, '旧端点就绪');
    const env = {...process.env, CODEX_MOBILE_MANAGER_USER_DATA:directory};
    delete env.CODEX_MOBILE_WORKER_CONFIG;
    manager = spawn(exe, [], {cwd:path.dirname(exe), env, stdio:'ignore'});
    await waitFor(() => checked || exited(manager), 'Tauri 请求旧服务排空');
    assert.ok(checked && !exited(manager));
    if (mode === 'busy') {
      await delay(1500);
      assert.equal(relayed, 0);
      assert.equal(exited(legacy), false);
      assert.ok(!inspectedProcesses().some(row => row.ParentProcessId === manager.pid));
      return;
    }
    await waitFor(() => exited(legacy) && relayed > 0, '旧端点退出，同一配对发起新连接');
    assert.equal(legacy.exitCode, 0);
    await waitFor(() => inspectWindow(manager.pid).includes('CodeRoam'), '常规入口显示管理窗口');
    const active = await waitFor(() => {
      const all = inspectedProcesses();
      const supervisor = all.find(row => row.ParentProcessId === manager.pid);
      const bridge = supervisor && all.find(row => row.ParentProcessId === supervisor.ProcessId);
      return bridge && [supervisor.ProcessId, bridge.ProcessId];
    }, '托盘拥有唯一的守护及桥接');
    assert.equal(await fs.readFile(configPath, 'utf8'), original);
    duplicate = spawn(exe, ['--tray'], {cwd:path.dirname(exe), env, stdio:'ignore'});
    await waitFor(() => exited(duplicate), '重复启动退出');
    const rows = inspectedProcesses();
    assert.deepEqual(rows.filter(row => row.ParentProcessId === manager.pid).map(row => row.ProcessId), [active[0]]);
    assert.deepEqual(rows.filter(row => row.ParentProcessId === active[0]).map(row => row.ProcessId), [active[1]]);
    manager.kill();
    await waitFor(() => inspectedProcesses().every(row => !active.includes(row.ProcessId)), '强制关闭后回收守护和桥接');
  } finally {
    for (const child of [duplicate, manager, legacy]) {
      if (child && !exited(child)) {
        child.kill();
        await waitFor(() => exited(child), '回收隔离测试进程');
      }
    }
    for (const socket of sockets) socket.destroy();
    relay.close();
    await fs.rm(directory, {recursive:true, force:true, maxRetries:8, retryDelay:200});
  }
}

if (process.argv[2] === '--old-endpoint') {
  await legacyFixture(process.argv[3], process.argv[4]);
} else {
  assert.equal(process.platform, 'win32');
  assert.ok(process.argv[2], '需要提供隔离版 Tauri 可执行文件');
  const exe = path.resolve(process.argv[2]);
  await run(exe, 'busy');
  await run(exe, 'ready');
  console.log('通过：Windows 常规入口、旧端点排空、同一配对接管、在途拒绝、重复启动及父进程回收');
}
