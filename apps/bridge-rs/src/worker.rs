use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(4);
const REAP_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_FRAME_BYTES: usize = 8192;
const PROTOCOL: u8 = 1;
const WORKER_FLAG: &str = "--coderoam-worker";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Supervisor,
    Bridge,
}

impl Role {
    fn argument(self) -> &'static str {
        match self {
            Self::Supervisor => "supervisor",
            Self::Bridge => "bridge",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Hello {
        version: u8,
        role: Role,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_fixture: Option<ReadFixture>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paired: Option<PairedStartup>,
    },
    Status,
    Health,
    SetBackgroundSync {
        enabled: bool,
    },
    PrepareStop {
        confirmed: Option<u64>,
    },
    Stop,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairedStartup {
    configuration: PathBuf,
    project_root: PathBuf,
}

#[derive(Default)]
struct Startup {
    read_fixture: Option<ReadFixture>,
    paired: Option<PairedStartup>,
}

/// 隔离验收与真实配对互斥。验收凭据仅通过父子管道传递。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadFixture {
    address: String,
    token: String,
    host_id: String,
    directory: PathBuf,
    default_home: PathBuf,
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ipc_fixture: Option<crate::live_bridge::Fixture>,
}

impl ReadFixture {
    async fn run(self, stop: impl Future<Output = ()>) -> io::Result<()> {
        let url = url::Url::parse(&self.address).map_err(|_| protocol_error())?;
        let temp = std::fs::canonicalize(env::temp_dir())?;
        let directory = std::fs::canonicalize(&self.directory)?;
        if url.scheme() != "ws"
            || url.host_str() != Some("127.0.0.1")
            || !self.host_id.starts_with("read-fixture-")
            || directory.parent() != Some(temp.as_path())
            || !directory
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|name| name.starts_with("coderoam-read-fixture-"))
            || !self.default_home.is_absolute()
        {
            return Err(protocol_error());
        }
        let label = "只读验收电脑";
        #[cfg(windows)]
        if let Some(fixture) = self.ipc_fixture {
            return fixture
                .run(&directory, &self.address, &self.token, &self.host_id, stop)
                .await;
        }
        tokio::pin!(stop);
        let (reader, relay) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = async {
                let reader = crate::thread_reader::ThreadReader::open(
                    &directory, &self.host_id, &self.default_home, label,
                ).await?;
                let relay = crate::relay::RelayConnection::connect(
                    &self.address, &self.token, &self.host_id, label, "fixture", true,
                ).await.map_err(io::Error::other)?;
                Ok::<_, io::Error>((reader, relay))
            } => result?,
        };
        reader.serve(relay, stop).await.map_err(io::Error::other)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessState {
    pub role: Role,
    pub pid: u32,
    pub bridge_pid: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Ready { version: u8, state: ProcessState },
    Status { state: ProcessState },
    Health { value: RuntimeHealth },
    SettingRejected,
    Prepared { impact: Option<StopImpact> },
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeHealth {
    pub connected: bool,
    pub background_sync_enabled: Option<bool>,
    pub pending: usize,
    pub instances: Vec<RuntimeInstance>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RuntimeInstance {
    pub label: String,
    pub ready: bool,
}

/// 只向本机管理端提供汇总数字。每次接收写入或改变执行阶段都会使旧确认失效。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct StopImpact {
    pub revision: u64,
    pub running: usize,
    pub queued: usize,
    pub writes: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum WorkKind {
    Query,
    Write,
    Running,
    Queued,
}

#[derive(Default)]
struct RuntimeState {
    status: RuntimeHealth,
    impact: StopImpact,
    sync_file: Option<PathBuf>,
    draining: bool,
}

impl RuntimeState {
    fn count(&mut self, kind: WorkKind) -> Option<&mut usize> {
        match kind {
            WorkKind::Query => None,
            WorkKind::Write => Some(&mut self.impact.writes),
            WorkKind::Running => Some(&mut self.impact.running),
            WorkKind::Queued => Some(&mut self.impact.queued),
        }
    }

    fn register(&mut self, kind: WorkKind) {
        if let Some(count) = self.count(kind) {
            *count += 1;
            self.status.pending += 1;
            self.impact.revision += 1;
        }
    }

    fn release(&mut self, kind: WorkKind) {
        if let Some(count) = self.count(kind) {
            *count -= 1;
            self.status.pending -= 1;
            self.impact.revision += 1;
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct RuntimeSignals(Arc<Mutex<RuntimeState>>);

impl RuntimeSignals {
    /// 沿用配对数据目录的独立设置。读取失败时保持暂停，避免无意恢复后台同步。
    pub(crate) fn init_sync(&self, directory: &Path, default: bool) -> io::Result<()> {
        let file = directory.join("background-sync.json");
        let enabled = match file.symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.len() <= 4096 => std::fs::read(&file)
                .ok()
                .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                .is_some_and(|value| value["enabled"] == true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => default,
            _ => false,
        };
        let mut state = self.0.lock().map_err(|_| protocol_error())?;
        state.sync_file = Some(file);
        state.status.background_sync_enabled = Some(enabled);
        Ok(())
    }

    pub(crate) fn background_enabled(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|s| s.status.background_sync_enabled == Some(true))
    }

    /// 仅控制通道可以写入。先落盘再通知所有实例，失败时保留原值和现有连接。
    fn set_background_sync(&self, enabled: bool) -> io::Result<RuntimeHealth> {
        use std::io::Write;
        let mut state = self.0.lock().map_err(|_| protocol_error())?;
        let path = state
            .sync_file
            .as_ref()
            .filter(|_| !state.draining)
            .ok_or_else(protocol_error)?;
        if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            return Err(protocol_error());
        }
        let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        let saved = (|| {
            write!(file, "{{\"enabled\":{enabled}}}")?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, path)
        })();
        if let Err(e) = saved {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        state.status.background_sync_enabled = Some(enabled);
        Ok(state.status.clone())
    }

    fn health(&self) -> RuntimeHealth {
        self.0
            .lock()
            .map(|state| state.status.clone())
            .unwrap_or_default()
    }

    /// 确认期间照常接单。只有风险已消失或仍是刚才确认的那批操作，才原子地关闭入口。
    fn prepare(&self, confirmed: Option<u64>) -> io::Result<Option<StopImpact>> {
        let mut state = self.0.lock().map_err(|_| protocol_error())?;
        if state.status.pending != 0 && confirmed != Some(state.impact.revision) {
            return Ok(Some(state.impact));
        }
        state.draining = true;
        Ok(None)
    }

    pub(crate) fn connected(&self, value: bool) {
        if let Ok(mut state) = self.0.lock() {
            state.status.connected = value;
            if !value {
                state.status.instances.clear();
            }
        }
    }

    pub(crate) fn instances(&self, value: Vec<RuntimeInstance>) {
        if let Ok(mut state) = self.0.lock() {
            state.status.instances = value;
        }
    }

    pub(crate) fn enter(&self, kind: WorkKind) -> Option<PendingWork> {
        let mut state = self.0.lock().ok()?;
        if state.draining {
            return None;
        }
        state.register(kind);
        Some(PendingWork(self.clone(), kind))
    }

    pub(crate) async fn drain(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.draining = true;
        }
        let _ = timeout(Duration::from_millis(2400), async {
            while self.health().pending != 0 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await;
    }
}

pub(crate) struct PendingWork(RuntimeSignals, WorkKind);

impl PendingWork {
    /// 写请求转入队列或开始执行时沿用同一份凭证，避免重复计数或短暂出现零任务。
    pub(crate) fn transition(mut self, kind: WorkKind) -> Self {
        if let Ok(mut state) = self.0.0.lock() {
            state.release(self.1);
            state.register(kind);
            self.1 = kind;
        }
        self
    }
}

impl Drop for PendingWork {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.0.lock() {
            state.release(self.1);
        }
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    #[test]
    fn queries_do_not_block_stop_and_the_gate_stays_closed() {
        let signals = RuntimeSignals::default();
        let _read = signals.enter(WorkKind::Query).unwrap();
        assert_eq!(signals.health().pending, 0);
        assert_eq!(signals.prepare(None).unwrap(), None);
        assert!(signals.enter(WorkKind::Write).is_none());
        assert!(signals.enter(WorkKind::Query).is_none());
    }

    #[test]
    fn confirmation_covers_only_the_same_work_even_if_counts_match() {
        let signals = RuntimeSignals::default();
        let task = signals
            .enter(WorkKind::Write)
            .unwrap()
            .transition(WorkKind::Running);
        let queued = signals
            .enter(WorkKind::Write)
            .unwrap()
            .transition(WorkKind::Queued);
        let write = signals.enter(WorkKind::Write).unwrap();
        let before = signals.prepare(None).unwrap().unwrap();
        assert_eq!((before.running, before.queued, before.writes), (1, 1, 1));
        drop(write);
        drop(task);
        let _next = queued.transition(WorkKind::Running);
        let _new = signals
            .enter(WorkKind::Write)
            .unwrap()
            .transition(WorkKind::Queued);
        let _write = signals.enter(WorkKind::Write).unwrap();
        let current = signals.prepare(Some(before.revision)).unwrap().unwrap();
        assert_eq!((current.running, current.queued, current.writes), (1, 1, 1));
        assert_ne!(before.revision, current.revision);
        drop(signals.enter(WorkKind::Query).unwrap());
        assert_eq!(signals.prepare(Some(current.revision)).unwrap(), None);
        assert!(signals.enter(WorkKind::Write).is_none());
    }

    #[test]
    fn cancelled_prompt_does_not_drain_and_finished_work_needs_no_confirmation() {
        let signals = RuntimeSignals::default();
        let first = signals.enter(WorkKind::Write).unwrap();
        assert!(signals.prepare(None).unwrap().is_some());
        let second = signals.enter(WorkKind::Write).unwrap();
        drop((first, second));
        assert_eq!(signals.prepare(None).unwrap(), None);
    }
}

fn protocol_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "后台服务进程握手或响应无效")
}

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    let mut limited = reader.take((MAX_FRAME_BYTES + 1) as u64);
    if limited.read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.len() > MAX_FRAME_BYTES || line.last() != Some(&b'\n') {
        return Err(protocol_error());
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|_| protocol_error())
}

async fn send_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    let mut frame = serde_json::to_vec(message).map_err(|_| protocol_error())?;
    if frame.len() >= MAX_FRAME_BYTES {
        return Err(protocol_error());
    }
    frame.push(b'\n');
    writer.write_all(&frame).await?;
    writer.flush().await
}

/// 父进程独占子进程输入管道的写端。进程被强制结束时，子进程从 EOF 获知所有权已丢失。
pub struct OwnedWorker {
    child: Child,
    control: Option<ChildStdin>,
    replies: BufReader<ChildStdout>,
    state: ProcessState,
}

pub fn validate_pairing(file: &Path, project: &Path) -> io::Result<()> {
    crate::paired::validate_pairing(file, project)
}

impl OwnedWorker {
    pub async fn spawn(executable: &Path, role: Role) -> io::Result<Self> {
        Self::spawn_configured(executable, role, Startup::default()).await
    }

    /// 桌面确认迁移和托盘已经就绪后，才通过继承管道传递配对文件路径。
    pub async fn spawn_paired(
        executable: &Path,
        configuration: PathBuf,
        project_root: PathBuf,
    ) -> io::Result<Self> {
        Self::spawn_configured(
            executable,
            Role::Supervisor,
            Startup {
                read_fixture: None,
                paired: Some(PairedStartup {
                    configuration,
                    project_root,
                }),
            },
        )
        .await
    }

    async fn spawn_configured(executable: &Path, role: Role, startup: Startup) -> io::Result<Self> {
        let mut command = Command::new(executable);
        command
            .args([WORKER_FLAG, role.argument()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = command.spawn()?;
        let mut control = child.stdin.take().ok_or_else(protocol_error)?;
        let mut replies = BufReader::new(child.stdout.take().ok_or_else(protocol_error)?);
        let state = timeout(HANDSHAKE_TIMEOUT, async {
            send_frame(
                &mut control,
                &Control::Hello {
                    version: PROTOCOL,
                    role,
                    read_fixture: startup.read_fixture,
                    paired: startup.paired,
                },
            )
            .await?;
            match read_frame::<Reply>(&mut replies).await? {
                Some(Reply::Ready {
                    version: PROTOCOL,
                    state,
                }) if state.role == role
                    && child.id() == Some(state.pid)
                    && (role == Role::Supervisor) == state.bridge_pid.is_some() =>
                {
                    Ok(state)
                }
                _ => Err(protocol_error()),
            }
        })
        .await??;
        Ok(Self {
            child,
            control: Some(control),
            replies,
            state,
        })
    }

    pub fn initial_state(&self) -> ProcessState {
        self.state
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        self.child.try_wait().map(|value| value.is_some())
    }

    pub async fn health(&mut self) -> io::Result<RuntimeHealth> {
        match self.exchange(Control::Health).await? {
            Reply::Health { value } => Ok(value),
            _ => Err(protocol_error()),
        }
    }

    pub async fn set_background_sync(&mut self, enabled: bool) -> io::Result<RuntimeHealth> {
        match self
            .exchange(Control::SetBackgroundSync { enabled })
            .await?
        {
            Reply::Health { value } if value.background_sync_enabled == Some(enabled) => Ok(value),
            _ => Err(protocol_error()),
        }
    }

    pub async fn prepare_stop(&mut self, confirmed: Option<u64>) -> io::Result<Option<StopImpact>> {
        match self.exchange(Control::PrepareStop { confirmed }).await? {
            Reply::Prepared { impact } => Ok(impact),
            _ => Err(protocol_error()),
        }
    }

    async fn exchange(&mut self, command: Control) -> io::Result<Reply> {
        timeout(DRAIN_TIMEOUT, async {
            let control = self.control.as_mut().ok_or_else(protocol_error)?;
            send_frame(control, &command).await?;
            read_frame(&mut self.replies)
                .await?
                .ok_or_else(protocol_error)
        })
        .await?
    }

    pub async fn status(&mut self) -> io::Result<ProcessState> {
        timeout(DRAIN_TIMEOUT, async {
            let control = self.control.as_mut().ok_or_else(protocol_error)?;
            send_frame(control, &Control::Status).await?;
            match read_frame::<Reply>(&mut self.replies).await? {
                Some(Reply::Status { state }) if state == self.state => Ok(state),
                _ => Err(protocol_error()),
            }
        })
        .await?
    }

    pub async fn stop(mut self) -> io::Result<()> {
        if let Some(mut control) = self.control.take() {
            let _ = timeout(REAP_TIMEOUT, send_frame(&mut control, &Control::Stop)).await;
        }
        match timeout(DRAIN_TIMEOUT + REAP_TIMEOUT, self.child.wait()).await {
            Ok(result) => {
                if result?.success() {
                    Ok(())
                } else {
                    Err(io::Error::other("后台服务未正常退出"))
                }
            }
            Err(_) => {
                self.child.start_kill()?;
                let _ = timeout(REAP_TIMEOUT, self.child.wait()).await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "后台服务未在规定时间内退出",
                ))
            }
        }
    }
}

/// 守护和桥接由同一个 Rust 后台程序承载，按固定参数进入各自的进程模式。
pub fn worker_entry() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref().and_then(|arg| arg.to_str()) != Some(WORKER_FLAG) {
        return None;
    }
    let role = match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("supervisor") => Role::Supervisor,
        Some("bridge") => Role::Bridge,
        _ => return Some(ExitCode::FAILURE),
    };
    if args.next().is_some() {
        return Some(ExitCode::FAILURE);
    }
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            let result = runtime.block_on(run_worker(role));
            // 若启动握手超时，标准输入的阻塞线程不应延长子进程寿命。
            runtime.shutdown_timeout(REAP_TIMEOUT);
            result
        });
    Some(if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn run_worker(role: Role) -> io::Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let signals = RuntimeSignals::default();
    let startup = match timeout(HANDSHAKE_TIMEOUT, read_frame(&mut input)).await?? {
        Some(Control::Hello {
            version: PROTOCOL,
            role: expected,
            read_fixture,
            paired,
        }) if role == expected && (read_fixture.is_none() || paired.is_none()) => Startup {
            read_fixture,
            paired,
        },
        _ => return Err(protocol_error()),
    };

    let (mut bridge, startup) = match role {
        Role::Supervisor => (
            Some(OwnedWorker::spawn_configured(&env::current_exe()?, Role::Bridge, startup).await?),
            Startup::default(),
        ),
        Role::Bridge => (None, startup),
    };
    let state = ProcessState {
        role,
        pid: std::process::id(),
        bridge_pid: bridge.as_ref().map(|worker| worker.initial_state().pid),
    };
    send_frame(
        &mut output,
        &Reply::Ready {
            version: PROTOCOL,
            state,
        },
    )
    .await?;
    if startup.read_fixture.is_some() || startup.paired.is_some() {
        let mut control_error = None;
        let result = {
            let stop = async {
                control_error = worker_loop(&mut input, &mut output, state, &mut None, &signals)
                    .await
                    .err();
            };
            match (startup.read_fixture, startup.paired) {
                (Some(fixture), None) => fixture.run(stop).await,
                (None, Some(config)) => {
                    crate::paired::run_paired(
                        &config.configuration,
                        &config.project_root,
                        signals.clone(),
                        stop,
                    )
                    .await
                }
                _ => Err(protocol_error()),
            }
        };
        return result.and(control_error.map_or(Ok(()), Err));
    }
    let result = worker_loop(&mut input, &mut output, state, &mut bridge, &signals).await;
    if let Some(worker) = bridge {
        let stop = worker.stop().await;
        result.and(stop)
    } else {
        result
    }
}

async fn worker_loop(
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    state: ProcessState,
    bridge: &mut Option<OwnedWorker>,
    signals: &RuntimeSignals,
) -> io::Result<()> {
    loop {
        // 守护不能将已退出的桥接报告为健康。父通道断开时清理当前子进程。
        let request = if let Some(worker) = bridge {
            tokio::select! {
                biased;
                request = read_frame::<Control>(input) => request,
                _ = worker.child.wait() => break Err(io::Error::other("桥接意外退出")),
            }
        } else {
            read_frame::<Control>(input).await
        };
        match request {
            Ok(Some(Control::Status)) => {
                if let Err(error) = send_frame(output, &Reply::Status { state }).await {
                    break Err(error);
                }
            }
            Ok(Some(Control::Health)) => {
                let value = match bridge {
                    Some(child) => child.health().await?,
                    None => signals.health(),
                };
                send_frame(output, &Reply::Health { value }).await?;
            }
            Ok(Some(Control::PrepareStop { confirmed })) => {
                let impact = match bridge {
                    Some(child) => child.prepare_stop(confirmed).await?,
                    None => signals.prepare(confirmed)?,
                };
                send_frame(output, &Reply::Prepared { impact }).await?;
            }
            Ok(Some(Control::SetBackgroundSync { enabled })) => {
                let changed = match bridge {
                    Some(child) => child.set_background_sync(enabled).await,
                    None => signals.set_background_sync(enabled),
                };
                let reply = changed
                    .map(|value| Reply::Health { value })
                    .unwrap_or(Reply::SettingRejected);
                send_frame(output, &reply).await?;
            }
            Ok(None | Some(Control::Stop)) => break Ok(()),
            Ok(Some(Control::Hello { .. })) => break Err(protocol_error()),
            Err(error) => break Err(error),
        }
    }
}
