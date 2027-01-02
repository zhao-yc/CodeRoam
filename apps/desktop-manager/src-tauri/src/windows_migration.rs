use crate::manager_config::{Worker, decode, file_bytes, same_file};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    env, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::ClientOptions,
    process::Command,
    time::{sleep, timeout},
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
};

const SCRIPT: &str = include_str!("windows-migration.ps1");
const MIGRATION_ERROR: &str = "无法核对旧守护的归属或退出状态，请核对后重试";
const ADMIN_ERROR: &str = "旧 Windows 服务尚未停用，请确认管理员授权后重试";
const PENDING: &str = "旧服务仍有手机操作，请等它处理完再重试";

#[derive(Deserialize, Serialize)]
pub struct LegacyService {
    name: String,
    pub worker: PathBuf,
    image: PathBuf,
    sid: String,
    mode: String,
    state: String,
    pid: u32,
}

impl LegacyService {
    fn retired(&self) -> bool {
        self.mode == "Disabled" && self.state == "Stopped" && self.pid == 0
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Endpoint {
    version: u8,
    address: String,
    token: String,
    pid: u32,
    worker_identity: String,
    worker_config_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    supervisor_pid: u32,
    pid: Option<u32>,
    #[serde(default)]
    connected: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prepared {
    pid: u32,
    was_running: bool,
}

#[derive(Deserialize)]
pub struct LoginItem {
    pub kind: String,
    pub enabled: bool,
}

#[derive(Deserialize)]
struct TrayIdentity {
    executable: PathBuf,
    pid: u32,
}

pub struct PreviousTray {
    identity: TrayIdentity,
    process: Process,
    restart: bool,
    pub connected: bool,
}

pub struct Handover {
    pub auto: bool,
    pub previous: Option<PreviousTray>,
}

impl LoginItem {
    pub fn active(&self) -> bool {
        self.kind == "current" && self.enabled
    }
}

fn shell() -> Result<PathBuf, &'static str> {
    env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .ok_or(MIGRATION_ERROR)
}

fn encoded(content: &str) -> String {
    STANDARD.encode(
        content
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

fn script(value: Value) -> Result<String, &'static str> {
    let input = STANDARD.encode(serde_json::to_vec(&value).map_err(|_| MIGRATION_ERROR)?);
    Ok(encoded(&format!(
        "$request=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{input}')) | ConvertFrom-Json\n{SCRIPT}"
    )))
}

async fn execute(
    code: String,
    ui: bool,
    duration: Duration,
    elevated: Option<String>,
) -> Result<Vec<u8>, &'static str> {
    let mut command = Command::new(shell()?);
    command
        .args(["-NoProfile", "-NonInteractive", "-STA", "-EncodedCommand"])
        .arg(code)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if !ui {
        command.creation_flags(0x0800_0000);
    }
    if let Some(value) = elevated {
        command.env("CODEROAM_ELEVATED_ACTION", value);
    }
    let mut child = command.spawn().map_err(|_| MIGRATION_ERROR)?;
    timeout(duration, async {
        let stream = child.stdout.take().ok_or(MIGRATION_ERROR)?;
        let mut bytes = Vec::new();
        stream
            .take(65537)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| MIGRATION_ERROR)?;
        if bytes.len() > 65536 || !child.wait().await.map_err(|_| MIGRATION_ERROR)?.success() {
            return Err(MIGRATION_ERROR);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| MIGRATION_ERROR)?
}

pub async fn action<T: DeserializeOwned>(request: Value, ui: bool) -> Result<T, &'static str> {
    // 计时包含 Windows PowerShell 冷启动。旧服务已停用时，完整归属探测仍可能超过 10 秒。
    // 延长等待仍要求脚本成功退出并返回可核验结果，超时不能按无旧服务处理。
    let out = execute(
        script(request)?,
        ui,
        Duration::from_secs(if ui { 300 } else { 30 }),
        None,
    )
    .await?;
    decode(&out).map_err(|_| MIGRATION_ERROR)
}

pub async fn probe() -> Result<Option<LegacyService>, &'static str> {
    action(json!({"action":"probe"}), false).await
}

async fn elevate(service: &LegacyService, supervisor: u32) -> Result<(), &'static str> {
    // 只提权执行内置服务迁移脚本。路径与配置通过 JSON 编码后仍会在管理员进程中重新核对。
    let command = script(json!({"action":"retire","service":service,"supervisor":supervisor}))?;
    let wrapper = encoded(
        r#"
        $ErrorActionPreference='Stop'
        $engine=Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'
        $process=Start-Process -FilePath $engine -Verb RunAs -WindowStyle Hidden -PassThru -Wait -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand',$env:CODEROAM_ELEVATED_ACTION)
        exit $process.ExitCode
    "#,
    );
    execute(wrapper, false, Duration::from_secs(110), Some(command))
        .await
        .map(|_| ())
        .map_err(|_| ADMIN_ERROR)
}

struct Process(OwnedHandle);

impl Process {
    fn open(pid: u32) -> Result<Option<Self>, &'static str> {
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            if io::Error::last_os_error().raw_os_error() == Some(87) {
                return Ok(None);
            }
            return Err(MIGRATION_ERROR);
        }
        Ok(Some(Self(unsafe { OwnedHandle::from_raw_handle(handle) })))
    }

    fn alive(&self) -> Result<bool, &'static str> {
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(MIGRATION_ERROR),
        }
    }

    async fn wait(&self) -> Result<(), &'static str> {
        for _ in 0..80 {
            if !self.alive()? {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("旧守护或桥接尚未退出，请稍后重试")
    }
}

impl PreviousTray {
    async fn read(supervisor: u32) -> Result<Option<Self>, &'static str> {
        let identity: Option<TrayIdentity> = action(
            json!({"action":"tray-owner", "supervisor":supervisor}),
            false,
        )
        .await?;
        let Some(identity) = identity else {
            return Ok(None);
        };
        let process = Process::open(identity.pid)?.ok_or(MIGRATION_ERROR)?;
        Ok(Some(Self {
            identity,
            process,
            restart: false,
            connected: false,
        }))
    }

    /// 使用该运行中托盘自己提供的退出入口，等原托管界面退出后再结束移交。
    pub async fn close(&self) -> Result<(), &'static str> {
        if self.process.alive()? {
            let mut messenger = Command::new(&self.identity.executable)
                .arg("--quit")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| MIGRATION_ERROR)?;
            let _ = timeout(Duration::from_secs(8), messenger.wait()).await;
            self.process.wait().await?;
        }
        Ok(())
    }

    /// 只有原桥接确实在运行且新守护已退出时，才用核验过的原入口恢复业务。
    pub async fn restore(&self, worker: &Worker) -> Result<(), &'static str> {
        if !self.restart {
            return Ok(());
        }
        self.close().await?;
        Command::new(&self.identity.executable)
            .args(["--tray", "--worker-config"])
            .arg(&worker.file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| MIGRATION_ERROR)?;
        for _ in 0..25 {
            if let Ok(Some((endpoint, _))) = Endpoint::read(worker).await {
                if endpoint
                    .request::<Status>("status")
                    .await
                    .is_ok_and(|status| status.pid.is_some())
                {
                    return Ok(());
                }
            }
            sleep(Duration::from_millis(200)).await;
        }
        Err("原托盘已经重新打开，尚未确认旧守护恢复")
    }
}

impl Endpoint {
    async fn read(worker: &Worker) -> Result<Option<(Self, Process)>, &'static str> {
        let file = worker.paths.run_directory.join("management.json");
        let raw = match file_bytes(&file, 65536) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(MIGRATION_ERROR),
        };
        let record: Self = decode(&raw).map_err(|_| MIGRATION_ERROR)?;
        let Some(process) = Process::open(record.pid)? else {
            return Ok(None);
        };
        if !process.alive()? {
            return Ok(None);
        }
        let accepted: bool = action(json!({"action":"endpoint","file":file}), false).await?;
        let id = record
            .address
            .strip_prefix(r"\\.\pipe\codex-mobile-manager-");
        if !accepted
            || record.version != 1
            || id.is_none_or(|id| id.len() != 36 || Uuid::parse_str(id).is_err())
            || record.token.len() != 64
            || !record
                .token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || record.worker_identity != worker.identity
            || record
                .worker_config_revision
                .as_ref()
                .is_some_and(|revision| revision != &worker.revision)
            || file_bytes(&file, 65536).map_err(|_| MIGRATION_ERROR)? != raw
        {
            return Err(MIGRATION_ERROR);
        }
        Ok(Some((record, process)))
    }

    async fn request<T: DeserializeOwned>(&self, method: &'static str) -> Result<T, &'static str> {
        timeout(Duration::from_secs(27), async {
            let mut pipe = ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&self.address)
                .map_err(|_| MIGRATION_ERROR)?;
            let mut pid = 0;
            if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0
                || pid != self.pid
            {
                return Err(MIGRATION_ERROR);
            }
            let id = Uuid::new_v4().to_string();
            let mut bytes = serde_json::to_vec(
                &json!({"version":1,"id":id,"token":self.token,"method":method,"params":{}}),
            )
            .map_err(|_| MIGRATION_ERROR)?;
            bytes.push(b'\n');
            pipe.write_all(&bytes).await.map_err(|_| MIGRATION_ERROR)?;
            let mut input = BufReader::new(pipe).take(262145);
            let mut output = vec![];
            input
                .read_until(b'\n', &mut output)
                .await
                .map_err(|_| MIGRATION_ERROR)?;
            if output.len() > 262144 || output.last() != Some(&b'\n') {
                return Err(MIGRATION_ERROR);
            }
            let body: Value = decode(&output).map_err(|_| MIGRATION_ERROR)?;
            if body["version"] != 1 || body["pid"] != self.pid || body["id"] != id {
                return Err(MIGRATION_ERROR);
            }
            if body["error"]["code"] == "MANAGEMENT_IN_FLIGHT" {
                return Err(PENDING);
            }
            serde_json::from_value(body.get("result").cloned().ok_or(MIGRATION_ERROR)?)
                .map_err(|_| MIGRATION_ERROR)
        })
        .await
        .map_err(|_| MIGRATION_ERROR)?
    }
}

/// 核实旧端点、正常排空，然后回收旧服务。旧管理器关不掉时保留唯一的后台所有者。
pub async fn migrate(
    worker: &Worker,
    legacy: Option<LegacyService>,
    inspect_tray: bool,
) -> Result<Handover, &'static str> {
    let switching =
        legacy.filter(|service| same_file(&service.worker, &worker.file) && !service.retired());
    let old = Endpoint::read(worker).await?;
    if switching
        .as_ref()
        .is_some_and(|service| match service.state.as_str() {
            "Running" => old.is_none(),
            "Stopped" => old.is_some(),
            _ => true,
        })
    {
        return Err(MIGRATION_ERROR);
    }
    let auto = switching.as_ref().is_some_and(|old| old.mode == "Auto");
    let mut previous = None;
    if let Some((endpoint, process)) = old {
        let status: Status = endpoint.request("status").await?;
        if status.supervisor_pid != endpoint.pid {
            return Err(MIGRATION_ERROR);
        }
        if let Some(service) = &switching {
            let verified: bool = action(
                json!({"action":"owner", "supervisor":endpoint.pid, "parent":service.pid}),
                false,
            )
            .await?;
            if !verified {
                return Err(MIGRATION_ERROR);
            }
        } else if inspect_tray {
            previous = PreviousTray::read(endpoint.pid).await?;
        }
        let bridge = status.pid.map(Process::open).transpose()?.flatten();
        let prepared: Prepared = endpoint.request("service.prepareQuit").await?;
        if let Some(tray) = &mut previous {
            tray.restart = prepared.was_running;
            tray.connected = status.connected;
        }
        let result = async {
            if prepared.pid != endpoint.pid {
                return Err(MIGRATION_ERROR);
            }
            if let Some(service) = &switching {
                elevate(service, prepared.pid).await?;
            } else {
                let _: Value = endpoint.request("service.quit").await?;
            }
            if let Some(child) = &bridge {
                child.wait().await?;
            }
            process.wait().await
        }
        .await;
        if result.is_err() && process.alive().unwrap_or(false) {
            let _ = endpoint.request::<Value>("service.cancelQuit").await;
            if prepared.was_running {
                let _ = endpoint.request::<Value>("service.start").await;
            }
        }
        result?;
    } else if let Some(service) = &switching {
        elevate(service, 0).await?;
    }
    Ok(Handover { auto, previous })
}

pub async fn choose() -> Result<Option<PathBuf>, &'static str> {
    action(json!({"action":"choose"}), true).await
}

pub async fn confirm_exit() -> bool {
    action(json!({"action":"confirm"}), true)
        .await
        .unwrap_or(false)
}

pub async fn login(set: Option<(bool, bool)>) -> Result<LoginItem, &'static str> {
    let error = "无法核对或更新 Windows 登录启动项";
    let executable = env::current_exe().map_err(|_| error)?;
    let request = match set {
        Some((enabled, adopt)) => {
            json!({"action":"login-set", "executable":executable, "enabled":enabled, "adopt":adopt})
        }
        None => json!({"action":"login-read", "executable":executable}),
    };
    action(request, false).await.map_err(|_| error)
}
