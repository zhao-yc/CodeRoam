import fs from 'node:fs';
import path from 'node:path';
import {spawn, spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';

const root=fileURLToPath(new URL('../',import.meta.url));
const manager=path.join(root,'apps/desktop-manager');
const target=path.join(manager,'src-tauri/target');
const [action,...args]=process.argv.slice(2);
if (!['build','start','cli',process.platform].includes(action)) throw Error('请在对应系统构建桌面程序');
const run=(program,options,cwd=root)=>{
  const child=spawnSync(program,options,{cwd,stdio:'inherit',windowsHide:true});
  if (child.error) throw Error('无法启动构建工具，请核对 Rust 工具链和管理界面依赖',{cause:child.error});
  if (child.status!==0) process.exit(child.status??1);
};

// 只在开发和编译时使用 Node。发行目录只含 Tauri、Rust 守护及平台加载库。
const ext=process.platform==='win32'?'.exe':'';
const output=path.join(target,'release');
const desktop='coderoam-desktop'+ext, worker='coderoam-worker'+ext;
const binary=process.env.CODEROAM_DESKTOP_EXE;
const launching=action==='start'||action==='cli';
if (!launching||!binary) {
  run(process.execPath,['node_modules/vite/bin/vite.js','build'],manager);
  for (const [manifest,name] of [['apps/bridge-rs','coderoam-worker'],['apps/desktop-manager/src-tauri','coderoam-desktop']]) {
    run('cargo',['build','--release','--locked','--manifest-path',manifest+'/Cargo.toml','--target-dir',target,'--bin',name]);
  }
}
if (launching) {
  const exe=binary||path.join(output,desktop);
  if (!path.isAbsolute(exe)||!fs.statSync(exe).isFile()||!fs.statSync(path.join(path.dirname(exe),worker)).isFile()) throw Error('请核对 Tauri 和 Rust 守护所在目录');
  const env={...process.env};
  if(action==='cli')env.CODEROAM_BACKEND='cli';
  const tray=spawn(exe,args,{cwd:root,env,windowsHide:true,stdio:'ignore',detached:true});
  tray.once('error',()=>{console.error('Tauri 管理客户端启动失败');process.exitCode=1;});
  tray.unref();
} else if (action!=='build') {
  const dir=path.join(manager,'out','tauri-'+process.platform+'-'+process.arch);
  fs.mkdirSync(dir,{recursive:true});
  const files=[desktop,worker];
  if(process.platform==='win32'&&fs.existsSync(path.join(output,'WebView2Loader.dll')))files.push('WebView2Loader.dll');
  for(const file of files)fs.copyFileSync(path.join(output,file),path.join(dir,file));
  console.log('已生成 Tauri 运行目录',dir);
}
