use crate::{
    DesktopState,
    manager_config::{self, Worker},
    require_manager, reveal, worker_executable,
};
use coderoam_bridge::worker::{OwnedWorker, RuntimeHealth, StopImpact};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    env,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager, WebviewWindow, ipc::Channel};
use tokio::sync::oneshot;

const STATE_ERROR: &str = "桌面管理状态不可用";
const NO_SELECTION: &str = "请先选择现有的托管配置";
const STOP_ERROR: &str = "无法核对守护的退出状态";
#[cfg(not(windows))]
const UNSUPPORTED: &str = "此系统的托管迁移尚未通过验证";

pub struct Running {
    worker: OwnedWorker,
    revision: String,
    health: RuntimeHealth,
    ever_connected: bool,
}

impl Running {
    pub fn new(worker: OwnedWorker, revision: String) -> Self {
        Self {
            worker,
            revision,
            health: RuntimeHealth::default(),
            ever_connected: false,
        }
    }
}

#[derive(Default)]
pub struct Observation {
    error: Option<&'static str>,
    startup: Option<bool>,
    tray_label: &'static str,
    logs: VecDeque<Log>,
}

#[derive(Clone, Serialize)]
struct Log {
    time: u64,
    level: &'static str,
    message: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    configured: bool,
    worker_config_path: String,
    version: String,
    platform: &'static str,
}

struct Flag<'a>(&'a AtomicBool);

impl<'a> Flag<'a> {
    fn begin(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for Flag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn selection(state: &DesktopState) -> Result<Option<Worker>, &'static str> {
    state
        .selection
        .lock()
        .map(|value| value.clone())
        .map_err(|_| STATE_ERROR)
}

pub fn context(app: &AppHandle) -> Result<Context, &'static str> {
    let state = app.state::<DesktopState>();
    let selected = selection(&state)?;
    if selected.is_none() {
        if let Some(error) = state.observation.lock().map_err(|_| STATE_ERROR)?.error {
            return Err(error);
        }
    }
    Ok(Context {
        configured: selected.is_some(),
        worker_config_path: selected
            .map(|worker| worker.file.to_string_lossy().into_owned())
            .unwrap_or_default(),
        version: app.package_info().version.to_string(),
        platform: match env::consts::OS {
            "windows" => "win32",
            "macos" => "darwin",
            other => other,
        },
    })
}

fn note(state: &DesktopState, message: &'static str, error: bool) {
    if let Ok(mut observed) = state.observation.lock() {
        if error {
            observed.error = Some(message);
        }
        if observed.logs.len() >= 100 {
            observed.logs.pop_back();
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        observed.logs.push_front(Log {
            time,
            level: if error { "error" } else { "info" },
            message,
        });
    }
}

fn update_tray(state: &DesktopState, label: &'static str) {
    let Ok(mut observed) = state.observation.lock() else {
        return;
    };
    if observed.tray_label == label {
        return;
    }
    observed.tray_label = label;
    drop(observed);
    if let Some(tray) = state.tray.lock().ok().and_then(|value| value.clone()) {
        let _ = tray.set_tooltip(Some(format!("CodeRoam · {label}")));
    }
    if let Some(item) = state
        .tray_status
        .lock()
        .ok()
        .and_then(|value| value.clone())
    {
        let _ = item.set_text(label);
    }
}

pub async fn initial_setup(app: AppHandle, tray_only: bool) {
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    let loaded = match manager_config::initial() {
        Ok(None) => discover_worker().await,
        result => result,
    };
    match loaded {
        Ok(worker) => {
            if let Ok(mut value) = state.selection.lock() {
                *value = worker;
            }
        }
        Err(error) => note(&state, error, true),
    }
    let configured = selection(&state).ok().flatten().is_some();
    if !tray_only || !configured {
        reveal(&app);
    }
    if configured {
        let _ = start_service(&app).await;
    }
}

async fn discover_worker() -> Result<Option<Worker>, &'static str> {
    #[cfg(windows)]
    if env::var_os("CODEX_MOBILE_MANAGER_USER_DATA").is_none() {
        if let Some(legacy) = crate::windows_migration::probe().await? {
            return Worker::read(&legacy.worker).map(Some);
        }
    }
    Ok(None)
}

#[cfg(windows)]
async fn activate(state: &DesktopState, worker: &Worker) -> Result<Running, &'static str> {
    use crate::windows_migration::{login, migrate, probe};
    let executable = worker_executable()?;
    let revision = worker.validate_takeover()?;
    let legacy = probe().await?;
    let use_login = env::var_os("CODEX_MOBILE_MANAGER_USER_DATA").is_none();
    if use_login {
        login(None).await?;
    }
    if state.exiting.load(Ordering::SeqCst) {
        return Err("桌面程序正在退出");
    }
    let handover = migrate(worker, legacy, use_login).await?;
    let result = async {
        // 排空后再次核对文件修订号，避免切换到未核验的配对。
        if Worker::read(&worker.file)?.revision != worker.revision
            || worker.validate_takeover()? != revision
        {
            return Err("迁移期间原配置发生变化，请重新选择托管配置");
        }
        if state.exiting.load(Ordering::SeqCst) {
            return Err("桌面程序正在退出");
        }
        let mut owned = OwnedWorker::spawn_paired(
            &executable,
            worker.paths.bridge_config.clone(),
            worker.paths.project_root.clone(),
        )
        .await
        .map_err(|_| "Rust 守护未完成启动握手")?;
        let ready = async {
            let mut health = owned
                .health()
                .await
                .map_err(|_| "Rust 桥接未能加载原配对，请核对数据目录和运行锁")?;
            if handover
                .previous
                .as_ref()
                .is_some_and(|tray| tray.connected)
            {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
                while !health.connected
                    && tokio::time::Instant::now() < deadline
                    && !state.exiting.load(Ordering::SeqCst)
                {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    health = owned
                        .health()
                        .await
                        .map_err(|_| "Rust 桥接在中转握手期间退出")?;
                }
                if !health.connected {
                    return Err("新守护未确认连上原中转");
                }
            }
            if let Some(old) = &handover.previous {
                old.close().await?;
            }
            if use_login {
                let item = login(Some((handover.auto, true))).await?;
                if let Ok(mut observed) = state.observation.lock() {
                    observed.startup = Some(item.active());
                }
            }
            Ok(health)
        }
        .await;
        match ready {
            Ok(health) => {
                let ever_connected = health.connected;
                Ok(Running {
                    worker: owned,
                    revision,
                    health,
                    ever_connected,
                })
            }
            Err(error) => {
                let _ = owned.stop().await;
                Err(error)
            }
        }
    }
    .await;
    if result.is_err() {
        if let Some(old) = &handover.previous {
            if let Err(error) = old.restore(worker).await {
                note(state, error, true);
            }
        }
    }
    result
}

#[cfg(not(windows))]
async fn activate(state: &DesktopState, worker: &Worker) -> Result<Running, &'static str> {
    let revision = worker.validate_takeover()?;
    let (config, _) = worker.pairing()?;
    let backend = env::var("CODEROAM_BACKEND").ok();
    if backend
        .as_deref()
        .or_else(|| config["connectionBackend"].as_str())
        != Some("cli")
    {
        return Err(UNSUPPORTED);
    }
    if state.exiting.load(Ordering::SeqCst) {
        return Err("桌面程序正在退出");
    }
    let owned = OwnedWorker::spawn_paired(
        &worker_executable()?,
        worker.paths.bridge_config.clone(),
        worker.paths.project_root.clone(),
    )
    .await
    .map_err(|_| "Rust 守护未完成启动握手")?;
    Ok(Running::new(owned, revision))
}

/// 启动、换配置和退出共用一把操作锁，托盘创建成功后才允许启动后台。
async fn start_service(app: &AppHandle) -> Result<(), &'static str> {
    let state = app.state::<DesktopState>();
    if state.exiting.load(Ordering::SeqCst) || state.tray.lock().map_err(|_| STATE_ERROR)?.is_none()
    {
        return Err("CodeRoam 托盘尚未就绪");
    }
    let worker = selection(&state)?.ok_or(NO_SELECTION)?;
    if state.worker.lock().await.is_some() {
        return Ok(());
    }
    let _starting = Flag::begin(&state.starting);
    state.observation.lock().map_err(|_| STATE_ERROR)?.error = None;
    update_tray(&state, "正在连接");
    match activate(&state, &worker).await {
        Ok(running) => {
            *state.worker.lock().await = Some(running);
            note(&state, "CodeRoam 托盘已接管 Rust 守护", false);
            Ok(())
        }
        Err(error) => {
            note(&state, error, true);
            update_tray(&state, "服务已停止");
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StopAction {
    Stop,
    Restart,
    #[cfg(windows)]
    Switch,
    Exit,
}

#[derive(Clone, Serialize)]
pub struct StopPrompt {
    id: String,
    action: StopAction,
    impact: StopImpact,
    changed: bool,
}

#[derive(Default)]
pub struct StopDialog {
    channel: Option<Channel<Option<StopPrompt>>>,
    pending: Option<(StopPrompt, oneshot::Sender<bool>)>,
}

impl StopDialog {
    /// 每次只认可当前弹窗的一次回答，旧窗口的迟到点击不能确认新任务。
    fn answer(&mut self, id: &str, confirmed: bool) {
        if self.pending.as_ref().is_some_and(|(p, _)| p.id == id) {
            self.finish(confirmed);
        }
    }

    fn finish(&mut self, confirmed: bool) {
        if let Some((_, reply)) = self.pending.take() {
            if let Some(channel) = &self.channel {
                let _ = channel.send(None);
            }
            let _ = reply.send(confirmed);
        }
    }
}

pub fn awaiting_confirmation(state: &DesktopState) -> bool {
    state
        .stop_dialog
        .lock()
        .is_ok_and(|dialog| dialog.pending.is_some())
}

pub fn cancel_confirmation(state: &DesktopState) {
    if let Ok(mut dialog) = state.stop_dialog.lock() {
        dialog.finish(false);
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    #[test]
    fn stale_or_repeated_answers_cannot_stop_the_next_service() {
        let mut dialog = StopDialog::default();
        for (i, action) in [StopAction::Stop, StopAction::Restart, StopAction::Exit]
            .into_iter()
            .enumerate()
        {
            let (tx, mut rx) = oneshot::channel();
            let id = i.to_string();
            let prompt = StopPrompt {
                id: id.clone(),
                action,
                impact: StopImpact::default(),
                changed: false,
            };
            dialog.pending = Some((prompt, tx));
            dialog.answer("old", true);
            assert!(matches!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let confirmed = i == 0;
            dialog.answer(&id, confirmed);
            dialog.answer(&id, true);
            assert_eq!(rx.try_recv(), Ok(confirmed));
            assert!(dialog.pending.is_none());
        }
    }
}

/// 仅托盘启动时可能尚无管理窗口，新窗口订阅后补发当前确认。
#[tauri::command]
pub fn manager_observe_stop(
    app: AppHandle,
    window: WebviewWindow,
    channel: Channel<Option<StopPrompt>>,
) -> Result<(), &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let mut dialog = state.stop_dialog.lock().map_err(|_| STATE_ERROR)?;
    if let Some((prompt, _)) = &dialog.pending {
        channel
            .send(Some(prompt.clone()))
            .map_err(|_| STATE_ERROR)?;
    }
    dialog.channel = Some(channel);
    Ok(())
}

#[tauri::command]
pub fn manager_answer_stop(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
    confirmed: bool,
) -> Result<(), &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    state
        .stop_dialog
        .lock()
        .map_err(|_| STATE_ERROR)?
        .answer(&id, confirmed);
    Ok(())
}

/// 与服务切换锁分开接收回答，关窗或超时一律保留原服务。前端不能直接传入强制停止参数。
async fn confirm_stop(
    app: &AppHandle,
    action: StopAction,
    impact: StopImpact,
    changed: bool,
) -> Result<bool, &'static str> {
    let state = app.state::<DesktopState>();
    let (reply, answer) = oneshot::channel();
    let prompt = StopPrompt {
        id: uuid::Uuid::new_v4().to_string(),
        action,
        impact,
        changed,
    };
    {
        let mut dialog = state.stop_dialog.lock().map_err(|_| STATE_ERROR)?;
        if let Some(channel) = &dialog.channel {
            channel
                .send(Some(prompt.clone()))
                .map_err(|_| STATE_ERROR)?;
        }
        dialog.pending = Some((prompt, reply));
    }
    reveal(app);
    let result = tokio::time::timeout(Duration::from_secs(180), answer).await;
    cancel_confirmation(&state);
    Ok(matches!(result, Ok(Ok(true))))
}

/// 只有桥接确认停止接单后才能回收进程。取消时同样阻止后续重启、切换或退出。
pub async fn stop_service(app: &AppHandle, action: StopAction) -> Result<bool, &'static str> {
    let state = app.state::<DesktopState>();
    let mut active = state.worker.lock().await;
    let Some(running) = active.as_mut() else {
        return Ok(true);
    };
    if !running.worker.exited().map_err(|_| STOP_ERROR)? {
        let mut confirmed = None;
        while let Some(impact) = running
            .worker
            .prepare_stop(confirmed)
            .await
            .map_err(|_| STOP_ERROR)?
        {
            if !confirm_stop(app, action, impact, confirmed.is_some()).await? {
                return Ok(false);
            }
            confirmed = Some(impact.revision);
        }
    }
    let _stopping = Flag::begin(&state.stopping);
    let Some(running) = active.take() else {
        return Ok(true);
    };
    running.worker.stop().await.map_err(|_| STOP_ERROR)?;
    update_tray(&state, "服务已停止");
    note(&state, "连接服务已停止", false);
    Ok(true)
}

pub async fn monitor(app: AppHandle) {
    let state = app.state::<DesktopState>();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Ok(_operation) = state.transition.try_lock() else {
            continue;
        };
        if state.exiting.load(Ordering::SeqCst) {
            continue;
        }
        let mut active = state.worker.lock().await;
        let Some(running) = active.as_mut() else {
            continue;
        };
        let label = match running.worker.health().await {
            Ok(health) => {
                running.ever_connected |= health.connected;
                running.health = health;
                if running.health.connected {
                    "已连接"
                } else if running.ever_connected {
                    "已断开"
                } else {
                    "正在连接"
                }
            }
            Err(_) => {
                if let Some(running) = active.take() {
                    let _ = running.worker.stop().await;
                }
                note(&state, "Rust 桥接与托盘的管理通道已断开", true);
                "服务已停止"
            }
        };
        update_tray(&state, label);
    }
}

#[tauri::command]
pub async fn manager_status(app: AppHandle, window: WebviewWindow) -> Result<Value, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let selected = selection(&state)?.ok_or(NO_SELECTION)?;
    let (_, saved) = selected.pairing()?;
    let active = state.worker.lock().await;
    let process = active
        .as_ref()
        .map(|running| running.worker.initial_state());
    let revision = active
        .as_ref()
        .map(|running| running.revision.as_str())
        .unwrap_or("");
    let health = active
        .as_ref()
        .map(|running| running.health.clone())
        .unwrap_or_default();
    let observed = state.observation.lock().map_err(|_| STATE_ERROR)?;
    let service_state = if state.stopping.load(Ordering::SeqCst) {
        "stopping"
    } else if state.starting.load(Ordering::SeqCst) {
        "starting"
    } else if process.is_some() {
        "running"
    } else {
        "stopped"
    };
    Ok(json!({
        "running":process.is_some(), "connected":health.connected,
        "backgroundSyncEnabled":health.background_sync_enabled,
        "pid":process.and_then(|value| value.bridge_pid), "supervisorPid":process.map(|value| value.pid),
        "version":app.package_info().version.to_string(), "savedRevision":saved, "activeRevision":revision,
        "restartRequired":process.is_some() && revision!=saved, "maintenance":{"pending":health.pending},
        "instances":health.instances, "configPath":selected.paths.bridge_config, "startupEnabled":observed.startup,
        "startError":observed.error, "serviceState":service_state,
    }))
}

#[tauri::command]
pub async fn manager_start(app: AppHandle, window: WebviewWindow) -> Result<(), &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    start_service(&app).await
}

#[tauri::command]
pub async fn manager_stop(app: AppHandle, window: WebviewWindow) -> Result<bool, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    stop_service(&app, StopAction::Stop).await
}

#[tauri::command]
pub async fn manager_restart(app: AppHandle, window: WebviewWindow) -> Result<bool, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    selection(&state)?
        .ok_or(NO_SELECTION)?
        .validate_takeover()?;
    if !stop_service(&app, StopAction::Restart).await? {
        return Ok(false);
    }
    start_service(&app).await?;
    Ok(true)
}

#[tauri::command]
pub async fn manager_choose_worker(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Context, &'static str> {
    require_manager(&window)?;
    #[cfg(windows)]
    {
        let state = app.state::<DesktopState>();
        let _operation = state.transition.lock().await;
        if let Some(path) = crate::windows_migration::choose().await? {
            let worker = Worker::read(&path)?;
            worker.validate_takeover()?;
            worker_executable()?;
            if !stop_service(&app, StopAction::Switch).await? {
                return context(&app);
            }
            manager_config::remember(&manager_config::preference_path()?, &worker)?;
            *state.selection.lock().map_err(|_| STATE_ERROR)? = Some(worker);
            let _ = start_service(&app).await;
        }
        context(&app)
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Err(UNSUPPORTED)
    }
}

#[tauri::command]
pub fn manager_read_config(app: AppHandle, window: WebviewWindow) -> Result<Value, &'static str> {
    require_manager(&window)?;
    let selected = selection(&app.state::<DesktopState>())?.ok_or(NO_SELECTION)?;
    config_view(selected.pairing()?)
}

#[tauri::command]
pub async fn manager_save_config(
    app: AppHandle,
    window: WebviewWindow,
    input: manager_config::SaveInput,
) -> Result<Value, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    let selected = selection(&state)?.ok_or(NO_SELECTION)?;
    config_view(selected.save(input)?)
}

fn config_view((config, revision): (Value, String)) -> Result<Value, &'static str> {
    // 只向页面提供明确列出的配置显示项，凭据和其他配对字段留在本机后台。
    let relay = config["relayUrl"]
        .as_str()
        .and_then(|value| tauri::Url::parse(value).ok())
        .filter(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map(|url| url.to_string())
        .unwrap_or_default();
    Ok(
        json!({ "revision":revision, "tokenConfigured":true, "values":{
            "label":config["label"].as_str().unwrap_or("电脑"), "relayUrl":relay,
            "multiInstance":config["multiInstance"].as_bool().unwrap_or(true),
            "newConversationSettingsCache":{
                "ttlMs":config["newConversationSettingsCache"]["ttlMs"].as_u64().unwrap_or(2 * 60 * 60 * 1000),
                "maxEntries":config["newConversationSettingsCache"]["maxEntries"].as_u64().unwrap_or(64),
            },
        }}),
    )
}

#[derive(Deserialize)]
pub struct LogInput {
    limit: Option<usize>,
}

#[tauri::command]
pub fn manager_read_logs(
    app: AppHandle,
    window: WebviewWindow,
    input: Option<LogInput>,
) -> Result<Value, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let observed = state.observation.lock().map_err(|_| STATE_ERROR)?;
    let limit = input.and_then(|value| value.limit).unwrap_or(50).min(100);
    Ok(json!({"entries":observed.logs.iter().take(limit).collect::<Vec<_>>()}))
}

#[derive(Deserialize)]
pub struct StartupInput {
    enabled: bool,
}

#[tauri::command]
pub async fn manager_set_background_sync(
    app: AppHandle,
    window: WebviewWindow,
    input: StartupInput,
) -> Result<Value, &'static str> {
    require_manager(&window)?;
    let state = app.state::<DesktopState>();
    let _operation = state.transition.lock().await;
    let mut active = state.worker.lock().await;
    let running = active.as_mut().ok_or("连接服务未运行")?;
    running.health = running
        .worker
        .set_background_sync(input.enabled)
        .await
        .map_err(|_| "未能保存后台数据同步设置")?;
    Ok(json!({"backgroundSyncEnabled":running.health.background_sync_enabled}))
}

#[tauri::command]
pub async fn manager_set_startup(
    app: AppHandle,
    window: WebviewWindow,
    input: StartupInput,
) -> Result<Value, &'static str> {
    require_manager(&window)?;
    #[cfg(windows)]
    {
        let state = app.state::<DesktopState>();
        let _operation = state.transition.lock().await;
        if env::var_os("CODEX_MOBILE_MANAGER_USER_DATA").is_some()
            || state.exiting.load(Ordering::SeqCst)
        {
            return Err("请从固定安装位置设置 Windows 登录启动");
        }
        let item = crate::windows_migration::login(Some((input.enabled, false))).await?;
        state.observation.lock().map_err(|_| STATE_ERROR)?.startup = Some(item.active());
        Ok(json!({"startupEnabled":item.active()}))
    }
    #[cfg(not(windows))]
    {
        let _ = (app, input.enabled);
        Err(UNSUPPORTED)
    }
}
