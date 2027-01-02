use crate::{
    discovery::DesktopInstance,
    journal::{CommandError, Journal},
    live_session::LiveSession,
    relay::{InstanceStatus, RelayConnection, RelayError, RelayRequest, ReplyError},
    thread_reader::{self, InstanceCatalog},
    windows_session::{ProcessIdentity, SharedPipe, direct_transport, verify_direct_owner},
    worker::{PendingWork, RuntimeInstance, RuntimeSignals, WorkKind},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashSet},
    env, fs,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use uuid::Uuid;

const MAX_SESSIONS: usize = 32;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(11);
const OFFLINE: ReplyError = ReplyError {
    code: "INSTANCE_OFFLINE",
    message: "所选桌面实例已经离线",
};
const CHANGED: ReplyError = ReplyError {
    code: "INSTANCE_CHANGED",
    message: "所选实例已换代，请重新同步",
};
const NOT_READY: ReplyError = ReplyError {
    code: "INSTANCE_NOT_READY",
    message: "无法核对所选的桌面会话",
};
const BAD_PARAMS: ReplyError = ReplyError {
    code: "BAD_PARAMS",
    message: "聊天或操作参数无效",
};
const NOT_ALLOWED: ReplyError = ReplyError {
    code: "METHOD_NOT_ALLOWED",
    message: "此操作尚未启用",
};
const UNKNOWN: ReplyError = ReplyError {
    code: "OUTCOME_UNKNOWN",
    message: "连接中断，操作结果需要核对，请勿重发",
};

use crate::paired::PairedConfig;

pub(crate) async fn run_configured(
    config: PairedConfig,
    home: PathBuf,
    directory: PathBuf,
    signals: RuntimeSignals,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    // 原配对必须已建立数据目录。旧桥接仍持锁时，禁止争用共享端点或连接中转。
    let journal = Journal::open(&directory).await.map_err(io::Error::other)?;
    let label = config
        .label
        .as_deref()
        .filter(|label| !label.trim().is_empty())
        .unwrap_or("电脑");
    let catalog = InstanceCatalog::open(&directory, &config.host_id, &home, label)?;
    let mut bridge = LiveBridge {
        backend: None,
        hosts: BTreeMap::new(),
        journal: Arc::new(Mutex::new(journal)),
        active: BTreeMap::new(),
        catalog: Some(catalog),
        root_host: config.host_id.clone(),
        directory,
        instance_journals: BTreeMap::new(),
        signals,
    };
    let hostname = env::var("COMPUTERNAME").unwrap_or_else(|_| "CodeRoam".to_owned());
    let mut backoff = 1;
    let stopping = Cell::new(false);
    let stop = async {
        stop.await;
        stopping.set(true);
    };
    tokio::pin!(stop);
    loop {
        let relay = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = RelayConnection::connect(&config.relay_url, &config.token, &config.host_id, label, &hostname, true) => result,
        };
        match relay {
            Ok(relay) => {
                backoff = 1;
                let result = bridge.serve(relay, &mut stop).await;
                if stopping.get() || result == Err(RelayError::Superseded) {
                    return Ok(());
                }
            }
            Err(
                RelayError::InvalidConfig | RelayError::BadGreeting | RelayError::MissingInstances,
            ) => {
                return Err(io::Error::other("无法核对原配对的中转配置"));
            }
            Err(_) => {}
        }
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            _ = sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = (backoff * 2).min(15);
    }
}

/// 测试身份只来自父管道，并由工作进程确认使用临时目录和回环中转。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Fixture {
    pipe_id: Uuid,
    desktop_pids: Vec<u32>,
}

impl Fixture {
    pub(crate) async fn run(
        self,
        directory: &Path,
        address: &str,
        token: &str,
        host: &str,
        stop: impl Future<Output = ()>,
    ) -> io::Result<()> {
        if !(1..=2).contains(&self.desktop_pids.len())
            || self
                .desktop_pids
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .len()
                != self.desktop_pids.len()
        {
            return Err(io::Error::other("隔离实例配置无效"));
        }
        let mut hosts = BTreeMap::new();
        for (position, pid) in self.desktop_pids.into_iter().enumerate() {
            let id = if position == 0 {
                host.to_owned()
            } else {
                format!("{host}~{}", Uuid::new_v4())
            };
            let owner = ProcessIdentity::from_running_process(pid).map_err(io::Error::other)?;
            hosts.insert(
                id,
                Host {
                    label: format!("隔离验收实例 {}", position + 1),
                    owner,
                    generation: Uuid::new_v4().to_string(),
                    online: true,
                    desktop: None,
                    direct: false,
                },
            );
        }
        let journal = Journal::open(directory).await.map_err(io::Error::other)?;
        let backend = SharedPipe::bind_isolated(self.pipe_id).map_err(io::Error::other)?;
        let mut bridge = LiveBridge {
            backend: Some(backend),
            hosts,
            journal: Arc::new(Mutex::new(journal)),
            active: BTreeMap::new(),
            catalog: None,
            root_host: host.to_owned(),
            directory: directory.to_owned(),
            instance_journals: BTreeMap::new(),
            signals: RuntimeSignals::default(),
        };
        tokio::pin!(stop);
        let relay = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = RelayConnection::connect(address, token, host, "隔离会话验收", "fixture", true) =>
                result.map_err(io::Error::other)?,
        };
        bridge.serve(relay, stop).await.map_err(io::Error::other)
    }
}

struct Host {
    owner: ProcessIdentity,
    label: String,
    generation: String,
    online: bool,
    desktop: Option<DesktopInstance>,
    direct: bool,
}

#[derive(Clone)]
struct Snapshot {
    seq: u64,
    value: Value,
    files: crate::assistant_images::Files,
}

struct Command {
    device: String,
    id: String,
    method: String,
    params: Value,
    result: oneshot::Sender<Result<Value, CommandError>>,
    _work: PendingWork,
}

struct Session {
    epoch: String,
    devices: HashSet<String>,
    commands: mpsc::Sender<Command>,
    updates: watch::Receiver<Snapshot>,
    task: JoinHandle<()>,
    forwarded: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Session {
    async fn start<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        stream: S,
        thread: &str,
        journal: Arc<Mutex<Journal>>,
        verify_owner: impl Future<Output = Result<(), crate::desktop_ipc::IpcError>>,
    ) -> Result<Self, ReplyError> {
        let link = timeout(
            Duration::from_secs(8),
            LiveSession::open(stream, thread, "local", verify_owner),
        )
        .await
        .map_err(|_| NOT_READY)?
        .map_err(|_| NOT_READY)?;
        let (value, files) = link.snapshot_with_files().map_err(|_| NOT_READY)?;
        let first = Snapshot {
            seq: 1,
            value,
            files,
        };
        let (publisher, updates) = watch::channel(first.clone());
        let (commands, inbox) = mpsc::channel(4);
        let task = tokio::spawn(run_session(link, journal, publisher, inbox, first));
        Ok(Self {
            epoch: Uuid::new_v4().to_string(),
            devices: HashSet::new(),
            commands,
            updates,
            task,
            forwarded: 1,
        })
    }

    async fn command(&self, request: &RelayRequest, work: PendingWork) -> Result<Value, ReplyError> {
        let (result, wait) = oneshot::channel();
        self.commands
            .try_send(Command {
                device: request.device_id.clone(),
                id: request.request_id.clone(),
                method: request.method.clone(),
                params: request.params.clone(),
                result,
                _work: work,
            })
            .map_err(|_| NOT_READY)?;
        timeout(COMMAND_TIMEOUT, wait)
            .await
            .map_err(|_| UNKNOWN)?
            .map_err(|_| UNKNOWN)?
            .map_err(reply_error)
    }
}

fn reply_error(error: CommandError) -> ReplyError {
    if error.outcome_unknown {
        return UNKNOWN;
    }
    match error.code.as_str() {
        "BAD_PARAMS" => BAD_PARAMS,
        "METHOD_NOT_ALLOWED" => NOT_ALLOWED,
        "INSTANCE_CHANGED" => CHANGED,
        "STALE_APPROVAL" => ReplyError {
            code: "STALE_APPROVAL",
            message: "这条审批已处理或失效",
        },
        "BAD_DECISION" => ReplyError {
            code: "BAD_DECISION",
            message: "只允许本次通过、拒绝或取消",
        },
        "TURN_ACTIVE" => ReplyError {
            code: "TURN_ACTIVE",
            message: "任务正在运行，请等它结束",
        },
        "REQUEST_ID_REUSED" => ReplyError {
            code: "REQUEST_ID_REUSED",
            message: "此请求编号已经用于其他操作",
        },
        _ => NOT_READY,
    }
}

async fn run_session<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut link: LiveSession<S>,
    journal: Arc<Mutex<Journal>>,
    publisher: watch::Sender<Snapshot>,
    mut inbox: mpsc::Receiver<Command>,
    mut published: Snapshot,
) {
    loop {
        let changed = tokio::select! {
            frame = link.receive() => {
                let Some(frame) = frame else { break };
                let Ok(changed) = link.consume(frame).await else { break };
                changed
            }
            command = inbox.recv() => {
                let Some(command) = command else { break };
                let result = link.operate(&journal, &command.device, &command.id, &command.method, &command.params).await;
                let expired = result.as_ref().is_err_and(|error| error.outcome_unknown);
                let _ = command.result.send(result);
                if expired { break; }
                true
            }
        };
        if changed {
            let Ok((value, files)) = link.snapshot_with_files() else { continue };
            if value != published.value || files != published.files {
                published = Snapshot {
                    seq: published.seq + 1,
                    value,
                    files,
                };
                publisher.send_replace(published.clone());
            }
        }
    }
    link.close().await;
}

struct LiveBridge {
    backend: Option<SharedPipe>,
    hosts: BTreeMap<String, Host>,
    journal: Arc<Mutex<Journal>>,
    active: BTreeMap<(String, String), Session>,
    catalog: Option<InstanceCatalog>,
    root_host: String,
    directory: PathBuf,
    instance_journals: BTreeMap<String, Arc<Mutex<Journal>>>,
    signals: RuntimeSignals,
}

impl LiveBridge {
    async fn serve(
        &mut self,
        mut relay: RelayConnection,
        stop: impl Future<Output = ()>,
    ) -> Result<(), RelayError> {
        let mut publish = interval(Duration::from_millis(100));
        let mut refresh = interval(Duration::from_secs(if self.catalog.is_some() {
            3
        } else {
            1
        }));
        publish.set_missed_tick_behavior(MissedTickBehavior::Skip);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::pin!(stop);
        let mut stopping=false;
        self.signals.connected(true);
        let result = async {
            self.publish_hosts(&mut relay).await?;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop => { stopping=true; break Ok(()); },
                    _ = refresh.tick() => {
                        let changed = tokio::select! {
                            biased;
                            _ = &mut stop => { stopping=true; break Ok(()); },
                            outcome = self.refresh() => outcome?,
                        };
                        if changed { self.publish_hosts(&mut relay).await?; }
                    }
                    _ = publish.tick() => self.publish_changes(&mut relay).await?,
                    message = relay.next_request() => {
                        let Some(message) = message? else { break Ok(()) };
                        let response = tokio::select! {
                            biased;
                            _ = &mut stop => { stopping=true; break Ok(()); },
                            result = self.request(&message) => result,
                        };
                        relay.respond(&message, response).await?;
                    }
                }
            }
        }
        .await;
        if stopping { self.signals.drain().await; }
        self.active.clear();
        self.signals.connected(false);
        relay.close().await;
        result
    }

    async fn refresh(&mut self) -> Result<bool, RelayError> {
        if let Some(catalog) = self.catalog.as_mut() {
            let current = self.backend.as_ref().is_some_and(SharedPipe::is_open);
            if !current {
                self.backend = SharedPipe::bind_default().ok();
            }
            let scanned = timeout(Duration::from_secs(3), catalog.refresh()).await;
            let mut next = BTreeMap::new();
            if scanned.is_ok_and(|result| result.is_ok()) {
                for (id, route) in &catalog.routes {
                    let desktop = &route.desktop;
                    let owner = ProcessIdentity {
                        pid: desktop.pid,
                        started_at: desktop.started_at,
                    };
                    let direct = self.backend.is_none() && desktop.has_sole_session_pipe();
                    let online = if let Some(backend) = &self.backend {
                        backend.has_desktop(owner).await && is_alive(owner)
                    } else {
                        direct && is_alive(owner)
                    };
                    let generation = self
                        .hosts
                        .get(id)
                        .filter(|known| {
                            known.online == online
                                && known.direct == direct
                                && known.desktop.as_ref() == Some(desktop)
                                && (current || direct)
                        })
                        .map(|known| known.generation.clone())
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                    next.insert(
                        id.clone(),
                        Host {
                            owner,
                            label: route.label.clone(),
                            generation,
                            online,
                            direct,
                            desktop: Some(desktop.clone()),
                        },
                    );
                }
            }
            self.active.retain(|(id, _), _| {
                self.hosts
                    .get(id)
                    .zip(next.get(id))
                    .is_some_and(|(previous, next)| {
                        next.online && previous.generation == next.generation
                    })
            });
            let changed = self.hosts.len() != next.len()
                || next.iter().any(|(id, updated)| {
                    self.hosts.get(id).is_none_or(|previous| {
                        previous.generation != updated.generation || previous.label != updated.label
                    })
                });
            self.hosts = next;
            self.instance_journals
                .retain(|id, _| self.hosts.contains_key(id));
            return Ok(changed);
        }
        let mut changed = false;
        for (key, host) in &mut self.hosts {
            if host.online && !is_alive(host.owner) {
                host.online = false;
                self.active.retain(|(id, _), _| id != key);
                changed = true;
            }
        }
        Ok(changed)
    }

    async fn publish_hosts(&self, relay: &mut RelayConnection) -> Result<(), RelayError> {
        self.signals.instances(self.hosts.values().map(|host|RuntimeInstance {
            label:host.label.clone(), ready:host.online,
        }).collect());
        let rows: Vec<_> = self
            .hosts
            .iter()
            .map(|(id, host)| InstanceStatus {
                id,
                label: &host.label,
                generation: &host.generation,
                online: host.online,
            })
            .collect();
        relay.publish_instances(&rows).await
    }

    async fn publish_changes(&mut self, relay: &mut RelayConnection) -> Result<(), RelayError> {
        for ((id, thread), session) in &mut self.active {
            if session.task.is_finished() {
                continue;
            }
            let host = &self.hosts[id];
            let update = session.updates.borrow_and_update().clone();
            if update.seq > session.forwarded && host.online && is_alive(host.owner) {
                relay
                    .publish_thread_snapshot(
                        id,
                        &host.generation,
                        thread,
                        &session.epoch,
                        update.seq,
                        &update.value,
                    )
                    .await?;
                session.forwarded = update.seq;
            }
        }
        self.active.retain(|_, session| !session.task.is_finished());
        Ok(())
    }

    async fn request(&mut self, request: &RelayRequest) -> Result<Value, ReplyError> {
        let host = self.hosts.get(&request.host_id).ok_or(OFFLINE)?;
        if Some(host.generation.as_str()) != request.generation.as_deref()
            || request
                .expected_generation
                .as_ref()
                .is_some_and(|generation| generation != &host.generation)
        {
            return Err(CHANGED);
        }
        if !host.online || !is_alive(host.owner) {
            return Err(OFFLINE);
        }
        if request.method == "command.status" {
            let command = request.params["commandId"]
                .as_str()
                .filter(|id| {
                    (16..=80).contains(&id.len())
                        && id
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
                })
                .ok_or(BAD_PARAMS)?;
            let journal = self.instance_journal(&request.host_id).await?;
            return journal
                .lock()
                .map_err(|_| NOT_READY)?
                .status(&request.device_id, command)
                .map_err(|_| NOT_READY);
        }
        if matches!(request.method.as_str(), "threads.list" | "threads.mentions") {
            let desktop = host.desktop.as_ref().ok_or(NOT_ALLOWED)?;
            let home = desktop.codex_home().to_owned();
            let method = request.method.clone();
            let params = request.params.clone();
            let result =
                tokio::task::spawn_blocking(move || thread_reader::read(&home, &method, params))
                    .await
                    .map_err(|_| NOT_READY)?;
            if !is_alive(host.owner) {
                return Err(OFFLINE);
            }
            return result;
        }
        if !matches!(
            request.method.as_str(),
            "thread.watch" | "thread.unwatch" | "thread.images" | "turn.send" | "approval.reply"
        ) {
            return Err(NOT_ALLOWED);
        }
        let thread = request.params["threadId"]
            .as_str()
            .filter(|id| !id.trim().is_empty() && id.encode_utf16().count() <= 200)
            .ok_or(BAD_PARAMS)?;
        let key = (request.host_id.clone(), thread.to_owned());
        match request.method.as_str() {
            "thread.watch" => {
                if request.params["activate"] == true {
                    return Err(NOT_ALLOWED);
                }
                if self
                    .active
                    .get(&key)
                    .is_some_and(|session| session.task.is_finished())
                {
                    self.active.remove(&key);
                }
                if !self.active.contains_key(&key) {
                    if self.active.len() >= MAX_SESSIONS {
                        return Err(NOT_READY);
                    }
                    let journal = self.instance_journal(&request.host_id).await?;
                    let host = self.hosts.get(&request.host_id).ok_or(OFFLINE)?;
                    let session = if host.direct {
                        let desktop = host.desktop.as_ref().ok_or(NOT_READY)?;
                        let stream = direct_transport(desktop).map_err(|_| NOT_READY)?;
                        Session::start(stream, thread, journal, verify_direct_owner(desktop))
                            .await?
                    } else {
                        let stream = self
                            .backend
                            .as_ref()
                            .ok_or(NOT_READY)?
                            .connect(host.owner)
                            .map_err(|_| NOT_READY)?;
                        Session::start(stream, thread, journal, std::future::ready(Ok(()))).await?
                    };
                    if !is_alive(host.owner) {
                        return Err(OFFLINE);
                    }
                    self.active.insert(key.clone(), session);
                }
                let session = self.active.get_mut(&key).ok_or(NOT_READY)?;
                session.devices.insert(request.device_id.clone());
                let data = session.updates.borrow();
                Ok(json!({ "snapshot":data.value, "seq":data.seq, "epoch":session.epoch }))
            }
            "thread.unwatch" => {
                if let Some(session) = self.active.get_mut(&key) {
                    session.devices.remove(&request.device_id);
                    if session.devices.is_empty() {
                        self.active.remove(&key);
                    }
                }
                Ok(json!({ "ok":true }))
            }
            "thread.images" | "turn.send" | "approval.reply" => {
                if host.direct {
                    timeout(
                        Duration::from_secs(3),
                        verify_direct_owner(host.desktop.as_ref().ok_or(NOT_READY)?),
                    )
                    .await
                    .map_err(|_| NOT_READY)?
                    .map_err(|_| CHANGED)?;
                }
                let session = self
                    .active
                    .get(&key)
                    .filter(|item| item.devices.contains(&request.device_id))
                    .ok_or(NOT_READY)?;
                if request.method == "thread.images" {
                    if session.task.is_finished() { return Err(NOT_READY); }
                    let desktop = host.desktop.as_ref().ok_or(NOT_READY)?;
                    let id = request.params["messageId"].as_str().ok_or(BAD_PARAMS)?;
                    let data = session.updates.borrow();
                    let paths = data.files.get(id).ok_or(ReplyError {
                        code: "IMAGE_UNAVAILABLE", message: "当前聊天记录中未找到可预览的图片",
                    })?;
                    return crate::assistant_images::preview(paths, desktop.codex_home(), &data.value, &request.params);
                }
                let work=self.signals.enter(WorkKind::Write).ok_or(ReplyError{
                    code:"SERVICE_DRAINING",message:"电脑连接服务正在收尾",
                })?;
                session.command(request,work).await
            }
            _ => Err(NOT_ALLOWED),
        }
    }

    async fn instance_journal(&mut self, id: &str) -> Result<Arc<Mutex<Journal>>, ReplyError> {
        if id == self.root_host {
            return Ok(Arc::clone(&self.journal));
        }
        if let Some(journal) = self.instance_journals.get(id) {
            return Ok(Arc::clone(journal));
        }
        let suffix = id
            .strip_prefix(&self.root_host)
            .and_then(|id| id.strip_prefix('~'))
            .filter(|id| id.len() == 36 && Uuid::parse_str(id).is_ok())
            .ok_or(CHANGED)?;
        // 与旧版实例使用同一个文件。两个实例可收到相同的请求编号，但不能共用回执。
        let root = fs::canonicalize(&self.directory).map_err(|_| NOT_READY)?;
        let parent = root.join("instances");
        owned_directory(&parent, &root)?;
        let directory = parent.join(suffix);
        owned_directory(&directory, &parent)?;
        let journal = Arc::new(Mutex::new(
            Journal::open(&directory).await.map_err(|_| NOT_READY)?,
        ));
        self.instance_journals
            .insert(id.into(), Arc::clone(&journal));
        Ok(journal)
    }
}

fn owned_directory(directory: &Path, parent: &Path) -> Result<(), ReplyError> {
    match fs::create_dir(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(NOT_READY),
    }
    let actual = fs::canonicalize(directory).map_err(|_| NOT_READY)?;
    if actual.parent() != Some(parent) || !actual.is_dir() {
        return Err(NOT_READY);
    }
    Ok(())
}

fn is_alive(expected: ProcessIdentity) -> bool {
    ProcessIdentity::from_running_process(expected.pid).is_ok_and(|found| found == expected)
}
