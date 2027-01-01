use crate::desktop_ipc::{Frames, IpcError, key};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, duplex, split},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, interval},
};
use uuid::Uuid;

const PEER_LIMIT: usize = 64;
const REQUEST_LIMIT: usize = 64;
const QUEUE_LIMIT: usize = 8;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: u64 = 10_000;
const MAX_REQUEST_TIMEOUT: u64 = 300_000;
const STATUS: &str = "client-status-changed";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ProcessIdentity {
    pub(crate) pid: u32,
    pub(crate) started_at: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Desktop(ProcessIdentity),
    Bridge(ProcessIdentity),
}

impl Scope {
    fn allows(self, destination: Self) -> bool {
        match (self, destination) {
            (Self::Desktop(_), Self::Desktop(_)) => true,
            (Self::Bridge(owner), Self::Desktop(target))
            | (Self::Desktop(target), Self::Bridge(owner)) => owner == target,
            (Self::Bridge(_), Self::Bridge(_)) => false,
        }
    }
}

enum Input {
    Joined(Uuid, Scope, mpsc::Sender<Arc<Value>>, oneshot::Sender<()>),
    Frame(Uuid, Value),
    Left(Uuid),
    HasDesktop(ProcessIdentity, oneshot::Sender<bool>),
}

/// 桌面与桥接共用同一个路由表。桥接客户端的目标实例只由调用方提供，不能随帧改写。
#[derive(Clone)]
pub(crate) struct Router(mpsc::Sender<Input>);

pub(crate) struct RouterTask {
    router: Router,
    task: JoinHandle<()>,
}

impl RouterTask {
    pub(crate) fn start() -> Self {
        let (send, receive) = mpsc::channel(PEER_LIMIT);
        Self {
            router: Router(send),
            task: tokio::spawn(State::default().run(receive)),
        }
    }

    pub(crate) fn handle(&self) -> Router {
        self.router.clone()
    }
}

impl Drop for RouterTask {
    fn drop(&mut self) {
        // 关闭路由会释放所有发送队列，接入任务随即结束并关闭管道。
        self.task.abort();
    }
}

impl Router {
    pub(crate) async fn has_desktop(&self, owner: ProcessIdentity) -> bool {
        let (result, receive) = oneshot::channel();
        if self.0.try_send(Input::HasDesktop(owner, result)).is_err() {
            return false;
        }
        matches!(
            tokio::time::timeout(Duration::from_millis(150), receive).await,
            Ok(Ok(true))
        )
    }

    pub(crate) async fn accept(
        &self,
        transport: impl AsyncRead + AsyncWrite + Unpin,
        owner: ProcessIdentity,
    ) -> Result<(), IpcError> {
        self.serve(transport, Scope::Desktop(owner)).await
    }

    pub(crate) fn connect(&self, owner: ProcessIdentity) -> DuplexStream {
        let (client, server) = duplex(64 * 1024);
        let router = self.clone();
        tokio::spawn(async move {
            let _ = router.serve(server, Scope::Bridge(owner)).await;
        });
        client
    }

    async fn serve(
        &self,
        transport: impl AsyncRead + AsyncWrite + Unpin,
        scope: Scope,
    ) -> Result<(), IpcError> {
        let peer = Uuid::new_v4();
        let (mut reader, mut writer) = {
            let (read, write) = split(transport);
            (Frames(read), Frames(write))
        };
        let (out, mut queued) = mpsc::channel(QUEUE_LIMIT);
        let (closing, closed) = oneshot::channel();
        self.0
            .send(Input::Joined(peer, scope, out, closing))
            .await
            .map_err(|_| IpcError::Unavailable)?;
        let result = tokio::select! {
            _ = closed => Ok(()),
            result = async {
                loop {
                    let frame = reader.receive().await?;
                    self.0.send(Input::Frame(peer, frame)).await.map_err(|_| IpcError::Unavailable)?;
                }
            } => result,
            result = async {
                while let Some(frame) = queued.recv().await {
                    writer.send_ref(&frame).await?;
                }
                Ok(())
            } => result,
        };
        let _ = self.0.send(Input::Left(peer)).await;
        result
    }
}

struct Peer {
    scope: Scope,
    out: mpsc::Sender<Arc<Value>>,
    client_type: Option<String>,
    initialized_by: Instant,
    _closing: oneshot::Sender<()>,
}

struct Pending {
    source: Uuid,
    frame: Value,
    candidates: HashSet<Uuid>,
    target: Option<Uuid>,
    expires: Instant,
}

#[derive(Default)]
struct State {
    peers: HashMap<Uuid, Peer>,
    pending: HashMap<Uuid, Pending>,
    probes: HashMap<Uuid, (Uuid, Uuid)>,
    retire: HashSet<Uuid>,
}

impl State {
    async fn run(mut self, mut incoming: mpsc::Receiver<Input>) {
        let mut timer = interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                input = incoming.recv() => match input {
                    Some(Input::Joined(id, scope, out, closing)) => self.join(id, scope, out, closing),
                    Some(Input::Frame(id, frame)) => self.received(id, frame),
                    Some(Input::Left(id)) => self.disconnect(id),
                    Some(Input::HasDesktop(owner, result)) => {
                        let matching=self.peers.iter().any(|(id, peer)| {
                            !self.retire.contains(id) && peer.scope == Scope::Desktop(owner)
                                && peer.client_type.is_some()
                        });
                        let _ = result.send(matching);
                    }
                    None => break,
                },
                _ = timer.tick() => self.expire(),
            }
            while let Some(id) = self.retire.iter().copied().next() {
                self.retire.remove(&id);
                self.disconnect(id);
            }
        }
    }

    fn join(
        &mut self,
        id: Uuid,
        scope: Scope,
        out: mpsc::Sender<Arc<Value>>,
        closing: oneshot::Sender<()>,
    ) {
        if self.peers.len() < PEER_LIMIT {
            self.peers.insert(
                id,
                Peer {
                    scope,
                    out,
                    client_type: None,
                    initialized_by: Instant::now() + INITIALIZE_TIMEOUT,
                    _closing: closing,
                },
            );
        }
    }

    fn received(&mut self, source: Uuid, frame: Value) {
        let Some(peer) = self.peers.get(&source) else {
            return;
        };
        if frame["type"] == "request" && frame["method"] == "initialize" {
            self.initialize(source, &frame);
            return;
        }
        if peer.client_type.is_none() {
            return;
        }
        match frame["type"].as_str() {
            Some("request") => self.request(source, frame),
            Some("response") => self.response(source, frame),
            Some("broadcast") => self.broadcast(source, frame),
            Some("client-discovery-response") => self.discovered(source, &frame),
            _ => {}
        }
    }

    fn initialize(&mut self, source: Uuid, frame: &Value) {
        let Some(id) = key(&frame["requestId"]) else {
            return;
        };
        let Some(kind) = key(&frame["params"]["clientType"]) else {
            return;
        };
        let peer = self.peers.get_mut(&source).unwrap();
        let first = peer.client_type.is_none();
        if first {
            peer.client_type = Some(kind.to_owned());
        }
        let scope = peer.scope;
        self.send(source, json!({
            "type": "response", "requestId": id, "method": "initialize", "resultType": "success",
            "handledByClientId": source, "result": { "clientId": source }
        }));
        if first {
            self.status(source, scope, kind, "connected");
        }
    }

    fn available(&self, source: Uuid, target: Uuid) -> bool {
        source != target
            && !self.retire.contains(&target)
            && self.peers.get(&target).is_some_and(|destination| {
                destination.client_type.is_some()
                    && self.peers[&source].scope.allows(destination.scope)
            })
    }

    fn broadcast(&mut self, source: Uuid, mut frame: Value) {
        if key(&frame["method"]).is_none() || frame["method"] == STATUS {
            return;
        }
        let targets = match frame
            .get("targetClientIds")
            .filter(|value| !value.is_null())
        {
            Some(value) => {
                let Some(list) = value.as_array().filter(|list| list.len() <= PEER_LIMIT) else {
                    return;
                };
                let parsed = list
                    .iter()
                    .map(|value| key(value).and_then(|id| Uuid::parse_str(id).ok()))
                    .collect::<Option<HashSet<_>>>();
                let Some(parsed) = parsed else { return };
                Some(parsed)
            }
            None => None,
        };
        frame["sourceClientId"] = json!(source);
        let frame = Arc::new(frame);
        for target in self.peers.keys().copied().collect::<Vec<_>>() {
            if self.available(source, target)
                && targets.as_ref().is_none_or(|ids| ids.contains(&target))
            {
                self.queue(target, Arc::clone(&frame));
            }
        }
    }

    fn request(&mut self, source: Uuid, mut frame: Value) {
        let Some(request_id) = key(&frame["requestId"]) else {
            return;
        };
        if key(&frame["method"]).is_none() {
            return;
        }
        if self
            .pending
            .values()
            .filter(|pending| pending.source == source)
            .count()
            >= REQUEST_LIMIT
        {
            self.send(source, error(request_id, "request-timeout"));
            return;
        }
        let targets =
            if let Some(target) = frame.get("targetClientId").filter(|value| !value.is_null()) {
                key(target)
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .into_iter()
                    .filter(|target| self.available(source, *target))
                    .collect::<Vec<_>>()
            } else {
                self.peers
                    .keys()
                    .copied()
                    .filter(|target| self.available(source, *target))
                    .collect()
            };
        if targets.is_empty() {
            self.send(source, error(request_id, "no-client-found"));
            return;
        }
        frame["sourceClientId"] = json!(source);
        let id = Uuid::new_v4();
        let mut probes = HashSet::new();
        for candidate in targets {
            let probe = Uuid::new_v4();
            self.probes.insert(probe, (candidate, id));
            probes.insert(probe);
            self.send(
                candidate,
                json!({
                    "type": "client-discovery-request", "requestId": probe, "request": frame,
                }),
            );
        }
        self.pending.insert(
            id,
            Pending {
                source,
                frame,
                candidates: probes,
                target: None,
                expires: Instant::now() + DISCOVERY_TIMEOUT,
            },
        );
    }

    fn discovered(&mut self, source: Uuid, frame: &Value) {
        let Some(probe) = uuid(&frame["requestId"]) else {
            return;
        };
        let Some(&(candidate, id)) = self.probes.get(&probe) else {
            return;
        };
        if candidate != source {
            return;
        }
        if frame["response"]["canHandle"] != true {
            self.decline(id, probe);
            return;
        }
        let pending = self.pending.get_mut(&id).unwrap();
        for probe in pending.candidates.drain() {
            self.probes.remove(&probe);
        }
        let duration = pending.frame["timeoutMs"]
            .as_u64()
            .filter(|ms| *ms > 0)
            .unwrap_or(REQUEST_TIMEOUT)
            .min(MAX_REQUEST_TIMEOUT);
        pending.expires = Instant::now() + Duration::from_millis(duration);
        pending.target = Some(source);
        let mut forwarded = pending.frame.clone();
        forwarded["requestId"] = json!(id);
        self.send(source, forwarded);
    }

    fn response(&mut self, source: Uuid, mut frame: Value) {
        let Some(id) = uuid(&frame["requestId"]) else {
            return;
        };
        let Some(pending) = self.pending.get(&id) else {
            return;
        };
        if pending.target != Some(source)
            || !matches!(frame["resultType"].as_str(), Some("success" | "error"))
        {
            return;
        }
        let pending = self.remove_pending(id).unwrap();
        frame["requestId"] = pending.frame["requestId"].clone();
        frame["handledByClientId"] = json!(source);
        frame["sourceClientId"] = json!(source);
        self.send(pending.source, frame);
    }

    fn remove_pending(&mut self, id: Uuid) -> Option<Pending> {
        let pending = self.pending.remove(&id)?;
        for probe in &pending.candidates {
            self.probes.remove(probe);
        }
        Some(pending)
    }

    fn fail(&mut self, id: Uuid) {
        if let Some(pending) = self.remove_pending(id) {
            let kind = if pending.target.is_some() {
                "request-timeout"
            } else {
                "no-client-found"
            };
            let request = pending.frame["requestId"].as_str().unwrap();
            self.send(pending.source, error(request, kind));
        }
    }

    fn decline(&mut self, request: Uuid, probe: Uuid) {
        self.probes.remove(&probe);
        if let Some(pending) = self.pending.get_mut(&request) {
            pending.candidates.remove(&probe);
            if pending.candidates.is_empty() {
                self.fail(request);
            }
        }
    }

    fn expire(&mut self) {
        let now = Instant::now();
        for (id, peer) in &self.peers {
            if peer.client_type.is_none() && peer.initialized_by <= now {
                self.retire.insert(*id);
            }
        }
        for id in self
            .pending
            .iter()
            .filter(|(_, pending)| pending.expires <= now)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
        {
            self.fail(id);
        }
    }

    fn disconnect(&mut self, source: Uuid) {
        let Some(peer) = self.peers.remove(&source) else {
            return;
        };
        for id in self.pending.keys().copied().collect::<Vec<_>>() {
            let pending = &self.pending[&id];
            if pending.source == source {
                self.remove_pending(id);
            } else if pending.target == Some(source) {
                self.fail(id);
            }
        }
        for (probe, id) in self
            .probes
            .iter()
            .filter(|(_, (candidate, _))| *candidate == source)
            .map(|(probe, (_, id))| (*probe, *id))
            .collect::<Vec<_>>()
        {
            self.decline(id, probe);
        }
        if let Some(kind) = peer.client_type {
            self.status(source, peer.scope, &kind, "disconnected");
        }
    }

    fn status(&mut self, source: Uuid, scope: Scope, kind: &str, status: &str) {
        let frame = Arc::new(json!({
            "type": "broadcast", "method": STATUS, "sourceClientId": source, "version": 0,
            "params": { "clientId": source, "clientType": kind, "status": status },
        }));
        for (target, peer) in &self.peers {
            if *target != source
                && scope.allows(peer.scope)
                && peer.client_type.is_some()
                && peer.out.try_send(Arc::clone(&frame)).is_err()
            {
                self.retire.insert(*target);
            }
        }
    }

    fn send(&mut self, target: Uuid, frame: Value) {
        self.queue(target, Arc::new(frame));
    }

    fn queue(&mut self, target: Uuid, frame: Arc<Value>) {
        if let Some(peer) = self.peers.get(&target) {
            if peer.out.try_send(frame).is_err() {
                self.retire.insert(target);
            }
        }
    }
}

fn uuid(value: &Value) -> Option<Uuid> {
    key(value).and_then(|value| Uuid::parse_str(value).ok())
}

fn error(request: &str, kind: &str) -> Value {
    json!({ "type": "response", "requestId": request, "resultType": "error", "error": kind })
}
