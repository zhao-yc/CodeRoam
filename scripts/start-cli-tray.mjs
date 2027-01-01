import { spawn } from 'node:child_process';

// 只切换本次托盘进程继承的后端，不覆写配对配置和日常桌面启动偏好。
const tray = spawn(process.execPath,[process.env.npm_execpath,'run','desktop:start'],{
  stdio:'inherit',env:{...process.env,CODEROAM_BACKEND:'cli'},
});
tray.once('exit',code=>{process.exitCode=code ?? 1;});
