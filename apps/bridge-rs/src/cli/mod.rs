mod attachments;
mod config;
mod conversation;
mod details;
mod execution;
mod features;
mod images;
mod list_activity;
mod observer;
mod permissions;
mod plugins;
mod questions;
mod routes;
mod settings_cache;
#[cfg(test)]
mod tests;
mod transport;

use crate::{
    instance_registry::InstanceRegistry,
    journal::Journal,
    paired::PairedConfig,
    relay::{InstanceStatus, RelayConnection, RelayError, RelayRequest, ReplyError},
    worker::{PendingWork, RuntimeInstance, RuntimeSignals, WorkKind},
};
use conversation::Conversation;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use transport::Server;
use uuid::Uuid;

type Result<T> = std::result::Result<T, ReplyError>;
const fn error(code: &'static str, message: &'static str) -> ReplyError {
    ReplyError { code, message }
}
const BAD: ReplyError = error("BAD_PARAMS", "CLI 参数无效");
const MISSING: ReplyError = error("THREAD_NOT_FOUND", "当前 CLI 实例找不到这条聊天");
const CHANGED: ReplyError = error("INSTANCE_CHANGED", "CLI 实例已变化，请重新连接");
const LOST: ReplyError = error("CLI_DISCONNECTED", "CLI 连接中断");
const IN_USE: ReplyError = error("THREAD_IN_USE", "这条聊天正在执行或已被其他会话占用");
const UNSUPPORTED: ReplyError = error("METHOD_NOT_ALLOWED", "CLI 暂不支持此操作或附加选项");
const UNKNOWN: ReplyError = error("OUTCOME_UNKNOWN", "操作结果需要核对，请勿重复发送");
const BUSY: ReplyError = error("CLI_BUSY", "当前 CLI 正忙，请稍后再试");
fn identifier(v: &Value) -> Option<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 200)
}
fn thread_id(v: &Value) -> Result<&str> {
    identifier(v)
        .filter(|s| s.len() == 36 && Uuid::parse_str(s).is_ok())
        .ok_or(BAD)
}

pub(crate) fn validate(config: &PairedConfig, home: &Path) -> io::Result<()> {
    config::homes(config, home)?;
    config::executable(config)?;
    Ok(())
}

enum Input {
    Request(RelayRequest, PendingWork),
    Disconnected,
}
enum Output {
    Ready(String, Option<String>),
    Reply(RelayRequest, Result<Value>),
    Event(Value),
}
struct Host {
    label: String,
    generation: Option<String>,
    tx: mpsc::Sender<Input>,
}
struct Instance {
    id: String,
    home: PathBuf,
    roots: Option<Vec<PathBuf>>,
    signals: RuntimeSignals,
    defaults: settings_cache::Defaults,
    journal: Journal,
    outgoing: mpsc::Sender<Output>,
    generation: String,
    seq: u64,
    revision: u64,
    viewers: HashSet<String>,
    list_activity: list_activity::Watch,
    refresh: bool,
}

impl Instance {
    /// 一个目录独占一组 CLI 连接和回执账本，目录连接重启后旧订阅、旧审批及旧代次全部失效。
    async fn run(mut self, path: PathBuf, mut rx: mpsc::Receiver<Input>) {
        loop {
            let server = tokio::select! {
                value=Server::start(&path,&self.home)=>value,
                _=self.outgoing.closed()=>return,
            };
            if let Ok(mut server) = server {
                self.defaults.clear();
                self.generation = Uuid::new_v4().to_string();
                self.seq = 0;
                self.viewers.clear();
                self.list_activity = Default::default();
                if self
                    .outgoing
                    .send(Output::Ready(
                        self.id.clone(),
                        Some(self.generation.clone()),
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                let mut tick = interval(Duration::from_millis(60));
                tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        next=rx.recv()=>match next{
                            Some(Input::Disconnected)=>{
                                self.viewers.clear();
                                self.list_activity = Default::default();
                                server.sessions.retain(|_,s|{s.devices.clear();s.full_access_devices.clear();s.observer.is_none()});
                            },
                            Some(Input::Request(r,work))=>{
                                if rx.is_closed(){server.close().await;return;}
                                let result=if r.generation.as_ref()!=Some(&self.generation){Err(CHANGED)}else{self.handle(&mut server,&r,work).await};
                                if self.outgoing.send(Output::Reply(r,result)).await.is_err(){break;}
                            },
                            None=>{server.close().await;return;}
                        },
                        (source, frame)=server.receive()=>{
                            if let Some(f) = frame {
                                if matches!(f["method"].as_str(),Some("turn/completed"|"turn/started"|"thread/name/updated"|"serverRequest/resolved"))||f["id"].is_number(){self.refresh=true;}
                                if server.consume(source.as_deref(), &f).await.is_err() {
                                    server.disconnected(source.as_deref()).await;
                                }
                            } else {
                                self.refresh=true;
                                server.disconnected(source.as_deref()).await;
                            }
                        },
                        _=tick.tick()=>if self.flush(&mut server).await.is_err(){break;},
                    }
                    if server.broken {
                        break;
                    }
                }
                if self
                    .outgoing
                    .send(Output::Ready(self.id.clone(), None))
                    .await
                    .is_err()
                {
                    return;
                }
                server.close().await;
            }
            if rx.is_closed() {
                return;
            }
            tokio::select! {_=sleep(Duration::from_secs(3))=>{},_=self.outgoing.closed()=>return}
        }
    }

    async fn flush(&mut self, server: &mut Server) -> Result<()> {
        self.poll_observer(server).await?;
        match server.send_next().await {
            Ok(()) => {}
            Err(LOST) if !server.broken => self.refresh = true,
            Err(e) => return Err(e),
        }
        let mut idle = vec![];
        let mut release = vec![];
        for (id, s) in &mut server.sessions {
            if s.ready_to_release() {
                release.push(id.clone());
            }
            if s.devices.is_empty()
                && s.busy.is_none()
                && s.current().is_none()
                && s.approvals.is_empty()
                && s.queue.is_empty()
                && s.questions.is_empty()
                && s.touched.elapsed() >= Duration::from_secs(30)
            {
                idle.push(id.clone());
            } else if s.dirty && !s.devices.is_empty() {
                self.seq += 1;
                let event = json!({"type":"event","v":1,"hostId":self.id,"generation":self.generation,"threadId":id,"kind":"snapshot","epoch":self.generation,"seq":self.seq,"snapshot":s.snapshot()});
                self.outgoing
                    .send(Output::Event(event))
                    .await
                    .map_err(|_| LOST)?;
                s.dirty = false;
            }
        }
        for id in release {
            server.release_writer(&id).await;
            if let Some(s) = server.sessions.get_mut(&id) {
                s.detach();
            }
        }
        for id in idle {
            if server.sessions[&id].observer.is_some() {
                server.sessions.remove(&id);
            }
        }
        // 外部桌面的开始和结束不会通知这个 CLI。只在有人订阅且允许后台同步时补查。
        if !self.viewers.is_empty()
            && self.signals.background_enabled()
            && (self.refresh || self.list_activity.due())
        {
            self.refresh = false;
            self.list_activity.defer();
            if let Ok(mut event) = self.list(server, &json!({})).await {
                if !self.list_activity.changed(&event["threads"]) {
                    return Ok(());
                }
                event["v"] = json!(1);
                event["type"] = json!("threads.event");
                event["hostId"] = json!(self.id);
                event["generation"] = json!(self.generation);
                self.outgoing
                    .send(Output::Event(event))
                    .await
                    .map_err(|_| LOST)?;
            }
        }
        Ok(())
    }
}

async fn publish(
    relay: &mut RelayConnection,
    hosts: &HashMap<String, Host>,
    signals: &RuntimeSignals,
) -> std::result::Result<(), RelayError> {
    let rows: Vec<_> = hosts
        .iter()
        .filter_map(|(id, h)| {
            Some(InstanceStatus {
                id,
                label: &h.label,
                generation: h.generation.as_deref()?,
                online: true,
            })
        })
        .collect();
    relay.publish_instances(&rows).await?;
    signals.instances(
        hosts
            .values()
            .map(|h| RuntimeInstance {
                label: h.label.clone(),
                ready: h.generation.is_some(),
            })
            .collect(),
    );
    Ok(())
}

/// 读请求也要遵守停止接单的边界，但不应阻止用户停服。未知方法保守按写入处理。
fn work_kind(method: &str) -> WorkKind {
    match method {
        "ping"
        | "command.status"
        | "threads.list"
        | "threads.watch"
        | "threads.unwatch"
        | "threads.mentions"
        | "projects.list"
        | "thread.create.plugins"
        | "thread.create.permissions"
        | "thread.create.settings"
        | "thread.plugins.read"
        | "thread.history"
        | "thread.watch"
        | "thread.unwatch"
        | "thread.images"
        | "thread.goal.read"
        | "thread.permissions.read"
        | "thread.settings.read" => WorkKind::Query,
        _ => WorkKind::Write,
    }
}

async fn serve(
    mut relay: RelayConnection,
    hosts: &mut HashMap<String, Host>,
    signals: &RuntimeSignals,
    out: &mut mpsc::Receiver<Output>,
) -> std::result::Result<(), RelayError> {
    publish(&mut relay, hosts, signals).await?;
    signals.connected(true);
    loop {
        tokio::select! {
            request=relay.next_request()=>{
                let Some(request)=request? else{return Ok(())};
                let Some(host)=hosts.get(&request.host_id).filter(|h|h.generation.is_some()&&request.generation==h.generation&&
                    request.expected_generation.as_ref().is_none_or(|g|Some(g)==h.generation.as_ref())) else{
                    relay.respond(&request,Err(CHANGED)).await?;continue;
                };
                let Some(work)=signals.enter(work_kind(&request.method))else{relay.respond(&request,Err(error("SERVICE_DRAINING","服务正在退出"))).await?;continue;};
                if let Err(e)=host.tx.try_send(Input::Request(request,work)){
                    if let Input::Request(r,_)=e.into_inner(){relay.respond(&r,Err(BUSY)).await?;}
                }
            },
            event=out.recv()=>match event{
                Some(Output::Ready(id,generation))=>{
                    if let Some(host)=hosts.get_mut(&id){host.generation=generation;}
                    publish(&mut relay,hosts,signals).await?;
                },
                Some(Output::Reply(r,result))=>relay.respond(&r,result).await?,
                Some(Output::Event(event))=>relay.send(event).await?,
                None=>return Err(RelayError::InvalidConfig),
            }
        }
    }
}

fn subdirectory(base: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = base.join(name);
    if !dir.exists() {
        fs::create_dir(&dir)?;
    }
    if !dir.symlink_metadata()?.is_dir() || dir.canonicalize()?.parent() != Some(base) {
        return Err(io::Error::other("无法核对实例账本目录"));
    }
    Ok(dir)
}

pub(crate) async fn run(
    cfg: PairedConfig,
    home: PathBuf,
    dir: PathBuf,
    signals: RuntimeSignals,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let path = config::executable(&cfg)?;
    let root = dir.canonicalize()?;
    let mut primary = Some(Journal::open(&root).await.map_err(io::Error::other)?);
    signals.init_sync(&root, cfg.background_sync_enabled != Some(false))?;
    let label = format!("{} · CLI", cfg.label.as_deref().unwrap_or("电脑"));
    let mut registry = InstanceRegistry::open(&root, &cfg.host_id, &home, &label)?;
    let (sender, mut out) = mpsc::channel(32);
    let mut hosts = HashMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    for home in config::homes(&cfg, &home)? {
        let who = registry.identify(&home, None)?;
        let journal = if who.id == cfg.host_id {
            primary
                .take()
                .ok_or_else(|| io::Error::other("重复的主实例"))?
        } else {
            let suffix = who
                .id
                .strip_prefix(&format!("{}~", cfg.host_id))
                .filter(|s| s.len() == 36 && Uuid::parse_str(s).is_ok())
                .ok_or_else(|| io::Error::other("实例编号无效"))?;
            let folder = subdirectory(&subdirectory(&root, "instances")?, suffix)?;
            Journal::open(&folder).await.map_err(io::Error::other)?
        };
        let (tx, rx) = mpsc::channel(16);
        let instance = Instance {
            id: who.id.clone(),
            home,
            roots: cfg.cli_workspaces.clone(),
            signals: signals.clone(),
            defaults: settings_cache::Defaults::new(cfg.new_conversation_settings_cache.as_ref()),
            journal,
            outgoing: sender.clone(),
            generation: String::new(),
            seq: 0,
            revision: 0,
            viewers: HashSet::new(),
            list_activity: Default::default(),
            refresh: false,
        };
        hosts.insert(
            who.id,
            Host {
                label: who.label,
                generation: None,
                tx,
            },
        );
        tasks.spawn(instance.run(path.clone(), rx));
    }
    drop(sender);
    let connect = async {
        let mut delay = 1;
        loop {
            let result = match RelayConnection::connect(
                &cfg.relay_url,
                &cfg.token,
                &cfg.host_id,
                &label,
                "CodeRoam",
                true,
            )
            .await
            {
                Ok(relay) => {
                    delay = 1;
                    let r = serve(relay, &mut hosts, &signals, &mut out).await;
                    signals.connected(false);
                    for host in hosts.values() {
                        let _ = host.tx.try_send(Input::Disconnected);
                    }
                    r
                }
                Err(e) => Err(e),
            };
            if matches!(
                result,
                Err(RelayError::Superseded
                    | RelayError::InvalidConfig
                    | RelayError::BadGreeting
                    | RelayError::MissingInstances)
            ) {
                break;
            }
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(15);
        }
    };
    tokio::select! {biased;_=stop=>{},_=connect=>{}}
    // 父管道关闭后立即停止接单，给在途写操作有限收尾时间。超时由 kill_on_drop 回收子进程。
    signals.connected(false);
    drop(hosts);
    let _ = timeout(Duration::from_millis(1800), async {
        while !tasks.is_empty() {
            tokio::select! {
                _=tasks.join_next()=>{},
                Some(_)=out.recv()=>{},
            }
        }
    })
    .await;
    tasks.shutdown().await;
    Ok(())
}
