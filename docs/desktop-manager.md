# CodeRoam · 电脑连接管理客户端

桌面端使用 Tauri 2 和 Vue 3。主进程先创建托盘，再启动 Rust 守护和桥接。关闭管理窗口后连接保留。托盘退出时，守护停止接收操作，并回收桥接和本次启动的 CLI 子进程。Windows 检测到在途操作时会先请求确认。

## 开发与构建

安装 Rust 稳定工具链、Tauri 2 的本机编译依赖和 Node.js 24。Node.js 用于构建管理界面、运行测试及独立中转。桌面程序运行时不需要 Electron 或 Node.js。旧版源码保留用于兼容性比对。

```powershell
npm install
npm install --prefix apps/desktop-manager
npm run desktop:build

# 使用现有配对指定的连接方式，未指定时保留原桌面连接
npm run desktop:start

# 本次使用独立的官方 CLI 连接
npm run desktop:cli

# 在相应平台生成本机运行目录
npm run desktop:pack:win
npm run desktop:pack:mac
```

编译后，桌面程序和守护位于 `apps/desktop-manager/src-tauri/target/release`。打包命令将它们和需要的加载库一起放进 `apps/desktop-manager/out/tauri-平台-架构`。这是本机运行目录，尚未提供签名安装包。可以直接打开其中的 `coderoam-desktop`。把 `coderoam-worker` 放在同一目录，不能单独运行它来替代托盘。

开发时通过环境变量 `CODEROAM_DESKTOP_EXE` 指向本机已编译的程序，可跳过重复构建。Windows 开发脚本也支持在私有的 `.local/development.json` 中设置 `tauriDesktop`。项目入口不再启动 Electron 客户端。

## 关联托管配置

初次配对按仓库说明运行初始化，在仓库根目录执行 `npm run bridge -- --bridge-config .local/bridge.json`。可以另传 `--bridge-working-directory` 和 `--run-directory` 复用原工作与运行目录。程序会校验现有的托管描述，缺少时生成邻近的 `bridge.worker.json`，其中只写入路径。已有托管配置也可用 `--worker-config` 指定。

Windows 可从管理界面选择现有托管文件。接管旧服务前会核对身份、在途操作和配对配置，无法确认时停止切换。Windows 停用旧系统服务时可能需要管理员确认。macOS 首轮使用已有配置路径，旧登录项迁移和菜单栏操作仍需单独验收。

## 连接与配置

要使用手机独立收发，在本机桥接配置中设置 `"connectionBackend": "cli"`，退出托盘后重新打开。普通实例和独立用户目录的设置见 [CLI 连接说明](cli-backend.md)。已在运行的托盘会保留原连接方式，重复启动不会切换后台。

管理窗口可查看运行状态、可用实例、配置摘要和本次生命周期日志。Tauri 暂不支持在窗口内保存连接配置或切换后台同步。需要调整时，在本机修改私有桥接配置并重新打开，令牌不得放入命令行或日志。Windows 的登录启动开关读取本机登记状态。
