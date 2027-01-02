#![cfg_attr(windows, windows_subsystem = "windows")]

mod management;
mod manager_config;
#[cfg(windows)]
mod windows_migration;

use coderoam_bridge::worker::{OwnedWorker, Role};
use management::{StopAction, context, initial_setup, monitor, stop_service};
use manager_config::Worker;
use std::{
    env,
    path::PathBuf,
    process::ExitCode,
    sync::{
        Mutex as SyncMutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{
    AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent},
};
use tokio::sync::Mutex;

const TRAY_ID: &str = "coderoam";
const MAIN_WINDOW: &str = "manager";
const TRAY_ICON: &[u8] = include_bytes!("../../electron/tray.png");

#[derive(Default)]
struct DesktopState {
    tray: SyncMutex<Option<TrayIcon<tauri::Wry>>>,
    tray_status: SyncMutex<Option<MenuItem<tauri::Wry>>>,
    worker: Mutex<Option<management::Running>>,
    transition: Mutex<()>,
    stop_dialog: SyncMutex<management::StopDialog>,
    selection: SyncMutex<Option<Worker>>,
    observation: SyncMutex<management::Observation>,
    starting: AtomicBool,
    stopping: AtomicBool,
    opening_window: AtomicBool,
    exiting: AtomicBool,
    exit_confirmed: AtomicBool,
}

#[tauri::command]
fn manager_context(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<management::Context, &'static str> {
    require_manager(&window)?;
    context(&app)
}

fn require_manager(window: &WebviewWindow) -> Result<(), &'static str> {
    if window.label() != MAIN_WINDOW || !window.url().is_ok_and(|url| is_managed_page(&url)) {
        return Err("该窗口不能访问本机管理服务");
    }
    Ok(())
}

/// WebView 只加载发行包内的管理界面，外部页面不能进入这个窗口的管理通道。
fn is_managed_page(url: &tauri::Url) -> bool {
    matches!(
        (url.scheme(), url.host_str()),
        ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost"))
    ) && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
}

fn reveal(app: &AppHandle) {
    let state = app.state::<DesktopState>();
    if state.exiting.load(Ordering::SeqCst) && !management::awaiting_confirmation(&state) {
        return;
    }
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    } else if !state.opening_window.swap(true, Ordering::SeqCst) {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app.state::<DesktopState>();
            if (!state.exiting.load(Ordering::SeqCst) || management::awaiting_confirmation(&state))
                && create_window(&app).is_err()
            {
                management::cancel_confirmation(&state);
                eprintln!("管理窗口未能打开");
            }
            state.opening_window.store(false, Ordering::SeqCst);
        });
    }
}

fn create_tray(app: &AppHandle) -> tauri::Result<TrayIcon<tauri::Wry>> {
    let status = MenuItem::with_id(app, "status", "服务已停止", false, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "打开管理界面", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "exit", "退出并停止连接服务", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&status, &open, &exit])?;
    if let Ok(mut item) = app.state::<DesktopState>().tray_status.lock() {
        *item = Some(status);
    }
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::from_bytes(TRAY_ICON)?)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("CodeRoam · 服务已停止")
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => reveal(app),
            "exit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                reveal(tray.app_handle());
            }
        })
        .build(app)
}

fn create_window(app: &AppHandle) -> tauri::Result<()> {
    let window = WebviewWindowBuilder::new(app, MAIN_WINDOW, WebviewUrl::App("index.html".into()))
        .title("CodeRoam · 电脑连接管理")
        .icon(Image::from_bytes(TRAY_ICON)?)?
        .inner_size(1080.0, 780.0)
        .min_inner_size(860.0, 640.0)
        .on_navigation(is_managed_page)
        .build()?;
    let window_to_hide = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            management::cancel_confirmation(&window_to_hide.state::<DesktopState>());
            let _ = window_to_hide.hide();
        }
    });
    Ok(())
}

/// 界面已具备受托进程的启动和收尾路径，当前隔离验收只启动进程链，不接管用户配对或工作配置。
async fn verify_worker_chain(app: AppHandle) {
    let state = app.state::<DesktopState>();
    let mut active = state.worker.lock().await;
    let tray = state.tray.lock().ok().and_then(|tray| tray.clone());
    let Some(tray) = tray else {
        eprintln!("桌面托盘尚未就绪");
        return;
    };
    if state.exiting.load(Ordering::SeqCst) || active.is_some() {
        return;
    }
    let Ok(executable) = worker_executable() else {
        eprintln!("未找到隔离验证所需的 Rust 守护程序");
        return;
    };
    let Ok(worker) = OwnedWorker::spawn(&executable, Role::Supervisor).await else {
        eprintln!("Rust 守护未完成启动握手");
        return;
    };
    *active = Some(management::Running::new(worker, String::new()));
    let _ = tray.set_tooltip(Some("CodeRoam · 已断开"));
}

fn worker_executable() -> Result<PathBuf, &'static str> {
    let executable = env::current_exe()
        .map_err(|_| "无法核对桌面程序路径")?
        .with_file_name(format!("coderoam-worker{}", env::consts::EXE_SUFFIX));
    let file = executable
        .symlink_metadata()
        .map_err(|_| "缺少同目录的 CodeRoam 守护程序")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if file.file_attributes() & 0x400 != 0 {
            return Err("守护程序路径不能是链接");
        }
    }
    if !file.is_file() {
        return Err("无法核对 CodeRoam 守护程序");
    }
    Ok(executable)
}

fn handle_exit(app: &AppHandle, event: RunEvent) {
    let RunEvent::ExitRequested { api, .. } = event else {
        return;
    };
    let state = app.state::<DesktopState>();
    if state.exit_confirmed.load(Ordering::SeqCst) {
        return;
    }
    api.prevent_exit();
    if state.exiting.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<DesktopState>();
        let _operation = state.transition.lock().await;
        if !matches!(stop_service(&app, StopAction::Exit).await, Ok(true)) {
            state.exiting.store(false, Ordering::SeqCst);
            return;
        }
        state.exit_confirmed.store(true, Ordering::SeqCst);
        app.exit(0);
    });
}

fn main() -> ExitCode {
    let quit_only = env::args_os().any(|arg| arg == "--quit");
    let tray_only = env::args_os().any(|arg| arg == "--tray");
    let isolated_worker_check = env::args_os().any(|arg| arg == "--verify-worker-lifecycle");
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|arg| arg == "--quit") {
                // 开发命令不能误退同一账号下的日常托盘。
                if let Some(dir) = env::var_os("CODEX_MOBILE_MANAGER_USER_DATA") {
                    if args.windows(2).any(|v| {
                        v[0] == "--manager-directory" && std::ffi::OsStr::new(&v[1]) == dir
                    }) {
                        app.exit(0);
                    }
                }
            } else if !args.iter().any(|arg| arg == "--tray") {
                reveal(app);
            }
        }))
        .manage(DesktopState::default())
        .invoke_handler(tauri::generate_handler![
            manager_context,
            management::manager_status,
            management::manager_start,
            management::manager_stop,
            management::manager_observe_stop,
            management::manager_answer_stop,
            management::manager_restart,
            management::manager_choose_worker,
            management::manager_read_config,
            management::manager_save_config,
            management::manager_set_background_sync,
            management::manager_read_logs,
            management::manager_set_startup,
        ])
        .setup(move |app| {
            if quit_only {
                app.state::<DesktopState>()
                    .exit_confirmed
                    .store(true, Ordering::SeqCst);
                app.handle().exit(0);
                return Ok(());
            }
            let tray = create_tray(app.handle())?;
            // 主进程持有托盘。登录模式只创建托盘，用户打开时再加载管理窗口。
            *app.state::<DesktopState>()
                .tray
                .lock()
                .map_err(|_| std::io::Error::other("托盘状态不可用"))? = Some(tray);
            if isolated_worker_check {
                if !tray_only {
                    reveal(app.handle());
                }
                tauri::async_runtime::spawn(verify_worker_chain(app.handle().clone()));
            } else {
                tauri::async_runtime::spawn(initial_setup(app.handle().clone(), tray_only));
                tauri::async_runtime::spawn(monitor(app.handle().clone()));
            }
            Ok(())
        })
        .build(tauri::generate_context!());
    match result {
        Ok(app) => {
            app.run(handle_exit);
            ExitCode::SUCCESS
        }
        Err(_) => {
            eprintln!("无法打开 CodeRoam 管理客户端");
            ExitCode::FAILURE
        }
    }
}
