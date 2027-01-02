use crate::{
    desktop_ipc::{
        Frames, HANDSHAKE, IpcError, OWNER_TIMEOUT, SNAPSHOT_TIMEOUT, decline_request, find_owner,
        follow_frame, initialize, outgoing_request,
    },
    journal::{CommandError, Journal, PriorResult, Reservation},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, WriteHalf, split},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

const IO_BUDGET: Duration = Duration::from_secs(1);
const COMMAND_BUDGET: Duration = Duration::from_secs(7);
const WRITE_SNAPSHOT_BUDGET: Duration = Duration::from_secs(2);
const MAX_PATCHES: usize = 4096;
const MAX_PATH_DEPTH: usize = 128;
const MAX_MESSAGES: usize = 80;
const MAX_TEXT: usize = 120_000;

pub(crate) struct LiveSession<S> {
    input: mpsc::Receiver<Value>,
    reader: JoinHandle<()>,
    output: Frames<WriteHalf<S>>,
    source: String,
    owner: String,
    thread: String,
    host: String,
    current: Option<(Value, Value)>,
}

impl<S> Drop for LiveSession<S> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> LiveSession<S> {
    pub(crate) async fn open(
        stream: S,
        thread: &str,
        host: &str,
        verify_owner: impl Future<Output = Result<(), IpcError>>,
    ) -> Result<Self, IpcError> {
        let mut frames = Frames(stream);
        let source = timeout(HANDSHAKE, initialize(&mut frames))
            .await
            .map_err(|_| IpcError::Timeout)??;
        let owner = timeout(
            OWNER_TIMEOUT,
            find_owner(&mut frames, &source, thread, host),
        )
        .await
        .map_err(|_| IpcError::Timeout)??;
        verify_owner.await?;
        let (input, output) = split(frames.0);
        let (queue, receive) = mpsc::channel(4);
        // 保持一个连续的读任务。中转等待被取消时，已经读到半帧的字节仍属于此连接。
        let reader = tokio::spawn(async move {
            let mut input = Frames(input);
            while let Ok(frame) = input.receive().await {
                if queue.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let mut session = Self {
            input: receive,
            reader,
            output: Frames(output),
            source,
            owner,
            thread: thread.into(),
            host: host.into(),
            current: None,
        };
        session.follow(true).await?;
        timeout(SNAPSHOT_TIMEOUT, session.next_snapshot())
            .await
            .map_err(|_| IpcError::Timeout)??;
        Ok(session)
    }

    async fn follow(&mut self, following: bool) -> Result<(), IpcError> {
        timeout(
            IO_BUDGET,
            self.output.send(follow_frame(
                &self.source,
                &self.owner,
                &self.thread,
                &self.host,
                following,
            )),
        )
        .await
        .map_err(|_| IpcError::Timeout)?
    }

    pub(crate) async fn close(mut self) {
        let _ = self.follow(false).await;
    }

    pub(crate) fn snapshot(&self) -> Result<Value, IpcError> {
        let (state, _) = self.current.as_ref().ok_or(IpcError::Unverified)?;
        Ok(project(state))
    }

    pub(crate) fn snapshot_with_files(
        &self,
    ) -> Result<(Value, crate::assistant_images::Files), IpcError> {
        let (state, _) = self.current.as_ref().ok_or(IpcError::Unverified)?;
        Ok(project_with_files(state, |_| 0))
    }

    pub(crate) async fn next_snapshot(&mut self) -> Result<Value, IpcError> {
        loop {
            let frame = self.input.recv().await.ok_or(IpcError::Unavailable)?;
            if self.consume(frame).await? {
                return self.snapshot();
            }
        }
    }

    fn accept_frame(&mut self, frame: &Value) -> Result<bool, IpcError> {
        let params = &frame["params"];
        if frame["method"] == "client-status-changed"
            && frame["type"] == "broadcast"
            && params["clientId"] == self.owner
            && params["status"] == "disconnected"
        {
            self.current = None;
            return Err(IpcError::Unverified);
        }
        if frame["type"] != "broadcast"
            || frame["method"] != "thread-stream-state-changed"
            || frame["sourceClientId"] != self.owner
            || params["conversationId"] != self.thread
            || params["hostId"] != self.host
        {
            return Ok(false);
        }
        apply_change(&mut self.current, &self.thread, &params["change"])
    }

    pub(crate) async fn receive(&mut self) -> Option<Value> {
        self.input.recv().await
    }

    pub(crate) async fn consume(&mut self, frame: Value) -> Result<bool, IpcError> {
        match self.accept_frame(&frame) {
            Ok(changed) => {
                timeout(IO_BUDGET, decline_request(&mut self.output, &frame))
                    .await
                    .map_err(|_| IpcError::Timeout)??;
                Ok(changed)
            }
            // 补丁断档时立即失效，重取完整快照。同一所有者断线后必须重新连接。
            Err(IpcError::InvalidFrame) => {
                self.follow(true).await?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn operate(
        &mut self,
        journal: &Arc<Mutex<Journal>>,
        device: &str,
        id: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, CommandError> {
        let operation = Operation::parse(method, params)?;
        if operation.thread != self.thread {
            return Err(rejected("INSTANCE_CHANGED", "聊天归属已变化，请重新同步"));
        }
        // 写前清掉已经排队的桌面变化，防止对早已处理的审批作答。
        for _ in 0..8 {
            match self.input.try_recv() {
                Ok(frame) => {
                    self.consume(frame).await.map_err(|_| unavailable())?;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return Err(unavailable()),
            }
        }
        if !self.input.is_empty() {
            return Err(unavailable());
        }
        let reservation = journal
            .lock()
            .map_err(|_| unavailable())?
            .reserve(device, id, method, params)
            .map_err(|error| {
                let code = error.code();
                let unknown = code == "OUTCOME_UNKNOWN";
                CommandError {
                    code: code.into(),
                    message: error.to_string(),
                    outcome_unknown: unknown,
                }
            })?;
        let permit = match reservation {
            Reservation::Replay(PriorResult::Success(result)) => return Ok(result),
            Reservation::Replay(PriorResult::Failed(error)) => return Err(error),
            Reservation::Proceed(permit) => permit,
        };
        let result = match self.refresh_for_write().await {
            Ok(()) => match self.current.as_ref() {
                Some((state, _)) => match operation.prepare(state, id) {
                    Ok((method, version, body)) => self.dispatch(id, method, version, body).await,
                    Err(error) => Err(error),
                },
                None => Err(unavailable()),
            },
            Err(_) => Err(unavailable()),
        };
        match result {
            Ok(receipt) => {
                journal
                    .lock()
                    .map_err(|_| unknown())?
                    .complete(permit, receipt.clone())
                    .map_err(|_| unknown())?;
                Ok(receipt)
            }
            Err(error) => {
                let recorded = CommandError {
                    code: error.code.clone(),
                    message: error.message.clone(),
                    outcome_unknown: error.outcome_unknown,
                };
                journal
                    .lock()
                    .map_err(|_| unknown())?
                    .fail(permit, recorded)
                    .map_err(|_| unknown())?;
                Err(error)
            }
        }
    }

    async fn refresh_for_write(&mut self) -> Result<(), IpcError> {
        self.current = None;
        timeout(WRITE_SNAPSHOT_BUDGET, async {
            self.follow(true).await?;
            self.next_snapshot().await?;
            Ok(())
        })
        .await
        .map_err(|_| IpcError::Timeout)?
    }

    async fn dispatch(
        &mut self,
        command: &str,
        method: &str,
        version: u8,
        body: Value,
    ) -> Result<Value, CommandError> {
        let id = Uuid::new_v4().to_string();
        let mut request = outgoing_request(&id, &self.source, method, body, version);
        request["targetClientId"] = json!(&self.owner);
        request["timeoutMs"] = json!(COMMAND_BUDGET.as_millis() as u64);
        let result = timeout(COMMAND_BUDGET, async {
            self.output.send(request).await.map_err(|_| unknown())?;
            loop {
                let frame = self.input.recv().await.ok_or_else(unknown)?;
                if frame["type"] == "response" && frame["requestId"] == id {
                    if frame["resultType"] == "success" && frame["handledByClientId"] == self.owner
                    {
                        // 业务收到明确成功即可。桌面回执不直接转发内部字段。
                        return Ok(json!({ "ok": true, "commandId": command }));
                    }
                    if frame["error"] == "no-client-found" && frame["handledByClientId"].is_null() {
                        return Err(rejected("INSTANCE_CHANGED", "原桌面会话已离线，请重新同步"));
                    }
                    return Err(unknown());
                }
                self.consume(frame).await.map_err(|_| unknown())?;
            }
        })
        .await
        .unwrap_or_else(|_| Err(unknown()));
        if result.as_ref().is_err_and(|error| error.outcome_unknown) {
            // 送出后超时的连接不能继续作为可操作的当前会话。
            self.current = None;
            self.reader.abort();
        }
        result
    }
}

fn apply_change(
    current: &mut Option<(Value, Value)>,
    thread: &str,
    change: &Value,
) -> Result<bool, IpcError> {
    let revision = &change["revision"];
    if revision.is_null() {
        return Ok(false);
    }
    if change["type"] == "snapshot" {
        let state = &change["conversationState"];
        if !state.is_object() || state["id"] != thread {
            *current = None;
            return Err(IpcError::Unverified);
        }
        *current = Some((state.clone(), revision.clone()));
        return Ok(true);
    }
    if change["type"] != "patches" {
        return Ok(false);
    }
    let Some((mut state, known)) = current.take() else {
        return Err(IpcError::InvalidFrame);
    };
    let patches = change["patches"]
        .as_array()
        .filter(|patches| patches.len() <= MAX_PATCHES)
        .ok_or(IpcError::InvalidFrame)?;
    if known != change["baseRevision"] {
        return Err(IpcError::InvalidFrame);
    }
    for patch in patches {
        apply_patch(&mut state, patch)?;
    }
    if state["id"] != thread {
        return Err(IpcError::Unverified);
    }
    *current = Some((state, revision.clone()));
    Ok(true)
}

fn apply_patch(state: &mut Value, patch: &Value) -> Result<(), IpcError> {
    let invalid = IpcError::InvalidFrame;
    let (last, path) = patch["path"]
        .as_array()
        .filter(|path| path.len() <= MAX_PATH_DEPTH)
        .and_then(|path| path.split_last())
        .ok_or(invalid)?;
    if path.iter().chain([last]).any(|key| {
        matches!(
            key.as_str(),
            Some("__proto__" | "constructor" | "prototype")
        )
    }) {
        return Err(invalid);
    }
    let mut target = state;
    for key in path {
        target = match target {
            Value::Object(object) => object.get_mut(key.as_str().ok_or(invalid)?),
            Value::Array(array) => array.get_mut(index(key).ok_or(invalid)?),
            _ => None,
        }
        .ok_or(invalid)?;
    }
    let op = patch["op"].as_str().ok_or(invalid)?;
    match target {
        Value::Object(object) => {
            let key = last.as_str().ok_or(invalid)?;
            match op {
                "add" => {
                    object.insert(key.into(), patch.get("value").ok_or(invalid)?.clone());
                }
                "replace" => {
                    *object.get_mut(key).ok_or(invalid)? =
                        patch.get("value").ok_or(invalid)?.clone()
                }
                "remove" => {
                    object.remove(key).ok_or(invalid)?;
                }
                _ => return Err(invalid),
            }
        }
        Value::Array(array) => {
            let at = index(last).ok_or(invalid)?;
            match op {
                "add" if at <= array.len() => {
                    array.insert(at, patch.get("value").ok_or(invalid)?.clone())
                }
                "replace" if at < array.len() => {
                    array[at] = patch.get("value").ok_or(invalid)?.clone()
                }
                "remove" if at < array.len() => {
                    array.remove(at);
                }
                _ => return Err(invalid),
            }
        }
        _ => return Err(invalid),
    }
    Ok(())
}

fn index(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

struct Operation<'a> {
    thread: &'a str,
    action: Action<'a>,
}

enum Action<'a> {
    Send(&'a str),
    Approve {
        id: &'a str,
        turn: &'a str,
        decision: &'a str,
    },
}

impl<'a> Operation<'a> {
    fn parse(method: &str, params: &'a Value) -> Result<Self, CommandError> {
        let invalid = || rejected("BAD_PARAMS", "手机操作参数无效");
        let object = params.as_object().ok_or_else(invalid)?;
        let thread = identifier(&params["threadId"]).ok_or_else(invalid)?;
        let action = match method {
            "turn.send"
                if object
                    .keys()
                    .all(|key| matches!(key.as_str(), "threadId" | "text")) =>
            {
                let text = params["text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty() && text.encode_utf16().count() <= 32000)
                    .ok_or_else(invalid)?;
                Action::Send(text)
            }
            "approval.reply"
                if object.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "threadId" | "approvalId" | "turnId" | "decision"
                    )
                }) =>
            {
                let decision = params["decision"]
                    .as_str()
                    .filter(|value| matches!(*value, "accept" | "decline" | "cancel"))
                    .ok_or_else(|| rejected("BAD_DECISION", "只允许本次通过、拒绝或取消"))?;
                Action::Approve {
                    id: identifier(&params["approvalId"]).ok_or_else(invalid)?,
                    turn: identifier(&params["turnId"]).ok_or_else(invalid)?,
                    decision,
                }
            }
            _ => {
                return Err(rejected(
                    "METHOD_NOT_ALLOWED",
                    "当前会话不支持此操作或附加选项",
                ));
            }
        };
        Ok(Self { thread, action })
    }

    fn prepare(
        &self,
        state: &Value,
        command: &str,
    ) -> Result<(&'static str, u8, Value), CommandError> {
        if state["id"] != self.thread {
            return Err(unavailable());
        }
        let turns = turns(state);
        let active = active_turn(&turns);
        match self.action {
            Action::Send(text) => {
                if !active.is_empty() || state["threadRuntimeStatus"]["type"] == "active" {
                    return Err(rejected("TURN_ACTIVE", "任务正在运行，请等当前轮次结束"));
                }
                let cwd = state["cwd"]
                    .as_str()
                    .or_else(|| state["environments"][0]["cwd"].as_str())
                    .unwrap_or("/");
                Ok((
                    "thread-follower-start-turn",
                    2,
                    json!({
                        "conversationId": self.thread, "turnStart": {
                            "request": { "threadId": self.thread, "clientUserMessageId": command,
                                "input": [{"type":"text", "text":text, "text_elements":[]}] },
                            "context": { "inheritThreadSettings": true, "restoreMessage": {
                                "id": command, "text": text, "cwd": cwd, "createdAt": now_ms(),
                                "context": { "prompt":text, "addedFiles":[], "fileAttachments":[],
                                    "ideContext":null, "imageAttachments":[], "workspaceRoots":[cwd] },
                            } },
                        }
                    }),
                ))
            }
            Action::Approve { id, turn, decision } => {
                let mut matched =
                    approvals(state, active).filter(|row| row.id == id && row.turn == turn);
                let approval = matched
                    .next()
                    .filter(|_| matched.next().is_none())
                    .ok_or_else(|| rejected("STALE_APPROVAL", "这条审批已处理或已经失效"))?;
                let method = if approval.kind == "command" {
                    "thread-follower-command-approval-decision"
                } else {
                    "thread-follower-file-approval-decision"
                };
                Ok((
                    method,
                    1,
                    json!({
                        "conversationId": self.thread, "requestId": approval.raw_id, "decision": decision,
                    }),
                ))
            }
        }
    }
}

fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty() && value.encode_utf16().count() <= 200)
}

fn turns(state: &Value) -> Vec<&Value> {
    let history = &state["turnHistory"]["history"];
    if let Some(entities) = history["entitiesByKey"].as_object() {
        list(&history["islands"])
            .iter()
            .flat_map(|island| list(&island["entries"]))
            .filter_map(|entry| entry["value"].as_str().and_then(|key| entities.get(key)))
            .collect()
    } else {
        list(&state["turns"]).iter().collect()
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn active_turn<'a>(turns: &[&'a Value]) -> &'a str {
    turns
        .iter()
        .rev()
        .find(|turn| turn["status"] == "inProgress")
        .and_then(|turn| turn["turnId"].as_str())
        .unwrap_or("")
}

struct Approval<'a> {
    raw_id: &'a Value,
    id: String,
    turn: &'a str,
    kind: &'static str,
    params: &'a Value,
}

fn approvals<'a>(state: &'a Value, active: &'a str) -> impl Iterator<Item = Approval<'a>> {
    list(&state["requests"]).iter().filter_map(move |entry| {
        let request = entry.get("request").unwrap_or(entry);
        let kind = match request["method"].as_str()? {
            "item/commandExecution/requestApproval" => "command",
            "item/fileChange/requestApproval" => "file",
            _ => return None,
        };
        let raw_id = request.get("id")?;
        let id = identifier(raw_id)
            .map(str::to_owned)
            .or_else(|| raw_id.as_i64().map(|id| id.to_string()))?;
        let params = &request["params"];
        let turn = params["turnId"].as_str().unwrap_or(active);
        Some(Approval {
            raw_id,
            id,
            kind,
            turn,
            params,
        })
    })
}

/// 手机只收到显式选择的对话与待审批字段。桌面内部对象和执行结果都不能直接跨中转。
pub(crate) fn project(state: &Value) -> Value {
    project_with_images(state, |_| 0)
}

/// 用户图片数量仅由已校验的 CLI 输入提供，不信任桌面原始帧自报的数量。
pub(crate) fn project_with_images(state: &Value, count: impl Fn(&Value) -> usize) -> Value {
    project_with_files(state, count).0
}

/// 图片索引与可见快照一起生成，路径只留在电脑内存，重复编号和截断使用同一套规则。
pub(crate) fn project_with_files(
    state: &Value,
    count: impl Fn(&Value) -> usize,
) -> (Value, crate::assistant_images::Files) {
    let mut files = crate::assistant_images::Files::new();
    let turns = turns(state);
    let active = active_turn(&turns);
    let mut visible = VecDeque::new();
    let mut seen = HashSet::new();
    let mut budget = MAX_TEXT;
    let mut candidates = Vec::new();
    let mut reserved = HashMap::new();
    let mut reserved_chars = 0;
    for turn in turns.iter().rev() {
        for item in list(&turn["items"]).iter().rev() {
            let Some(id) = identifier(&item["id"]) else {
                continue;
            };
            let kind = item["type"].as_str().unwrap_or_default();
            let (role, content) = match kind {
                "userMessage" | "steeringUserMessage" => {
                    ("user", item.get("content").unwrap_or(&item["input"]))
                }
                "agentMessage" | "assistantMessage" => {
                    ("assistant", item.get("text").unwrap_or(&item["content"]))
                }
                _ => continue,
            };
            if !seen.insert(id) {
                continue;
            }
            // 和历史读取保持相同的对话优先策略，给最新进度留出空间。先预留再按原序投影，图片索引也只绑定实际可见项。
            if (role == "user" || item["phase"] == "final_answer")
                && reserved.len() < MAX_MESSAGES / 2
            {
                let size = visible_chars(content).take(32000).count();
                if reserved_chars + size <= MAX_TEXT * 3 / 4 {
                    reserved.insert(id, size);
                    reserved_chars += size;
                }
            }
            candidates.push((turn, item, id, kind, role, content));
        }
    }
    for (turn, item, id, kind, role, content) in candidates {
        if let Some(size) = reserved.remove(id) {
            reserved_chars -= size;
        } else if visible.len() + reserved.len() >= MAX_MESSAGES || budget <= reserved_chars {
            continue;
        }
        let text = visible_chars(content)
            .take(budget.saturating_sub(reserved_chars).min(32000))
            .collect();
        let (text, image_count) = if role == "user" {
            (text, count(item))
        } else {
            let (body, paths) = crate::assistant_images::extract(text);
            let n = paths.len();
            if n > 0 {
                files.insert(id.to_owned(), paths);
            }
            (body, n)
        };
        if text.is_empty() && image_count == 0 {
            continue;
        }
        budget = budget.saturating_sub(text.chars().count());
        let mut message = json!({
            "id":id, "role":role, "kind":kind, "text":text,
            "turnId":turn["turnId"], "phase":item["phase"], "status":turn["status"],
        });
        if image_count > 0 {
            message["imageCount"] = json!(image_count);
        }
        visible.push_front(message);
        if visible.len() == MAX_MESSAGES || (budget == 0 && reserved.is_empty()) {
            break;
        }
    }
    let pending: Vec<_> = approvals(state, active).map(|approval| json!({
        "id":approval.id, "turnId":approval.turn, "kind":approval.kind,
        "title":if approval.kind == "command" { "执行命令审批" } else { "修改文件审批" },
        "detail":approval.params["command"].as_str().or_else(|| approval.params["reason"].as_str())
            .unwrap_or("请核对桌面聊天后选择是否允许").chars().take(6000).collect::<String>(),
        "cwd":approval.params["cwd"].as_str().unwrap_or(""),
    })).take(64).collect();
    (
        json!({
            "threadId":state["id"], "title":state["title"].as_str().or_else(|| state["fallbackSearchTitle"].as_str()).unwrap_or("未命名聊天"),
            "cwd":state["cwd"].as_str().unwrap_or(""),
            "status": state["threadRuntimeStatus"]["type"].as_str().unwrap_or(if active.is_empty() {"idle"} else {"active"}),
            "activeTurnId":active, "messages":visible, "approvals":pending, "turns":[], "questionGroups":[],
            "updatedAt":now_ms(),
        }),
        files,
    )
}

fn visible_chars(value: &Value) -> impl Iterator<Item = char> + '_ {
    value
        .as_str()
        .into_iter()
        .chain(
            list(value)
                .iter()
                .filter_map(|part| part.as_str().or_else(|| part["text"].as_str())),
        )
        .flat_map(str::chars)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn rejected(code: &str, message: &str) -> CommandError {
    CommandError {
        code: code.into(),
        message: message.into(),
        outcome_unknown: false,
    }
}

fn unavailable() -> CommandError {
    rejected("INSTANCE_NOT_READY", "无法核对当前桌面与聊天，请重新同步")
}

fn unknown() -> CommandError {
    CommandError {
        code: "OUTCOME_UNKNOWN".into(),
        message: "操作已提交，执行结果需要核对，请勿重发".into(),
        outcome_unknown: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_gap_or_foreign_thread_discards_the_current_snapshot() {
        let thread = "synthetic-chat";
        let base = json!({ "type":"snapshot", "revision":1, "conversationState":{"id":thread,"turns":[]} });
        let mut current = None;
        assert_eq!(apply_change(&mut current, thread, &base), Ok(true));
        let old = json!({"type":"patches", "baseRevision":0,"revision":2,"patches":[]});
        assert_eq!(
            apply_change(&mut current, thread, &old),
            Err(IpcError::InvalidFrame)
        );
        assert!(current.is_none());
        assert_eq!(apply_change(&mut current, thread, &base), Ok(true));
        let foreign = json!({"type":"patches","baseRevision":1,"revision":2,
            "patches":[{"op":"replace","path":["id"],"value":"another-thread"}]});
        assert_eq!(
            apply_change(&mut current, thread, &foreign),
            Err(IpcError::Unverified)
        );
        assert!(current.is_none());
    }

    #[test]
    fn approval_requires_the_current_request_and_preserves_its_id_type() {
        let state = json!({
            "id":"synthetic-chat","turns":[{"turnId":"synthetic-turn","status":"inProgress"}],
            "requests":[{"request":{"id":42,"method":"item/commandExecution/requestApproval",
                "params":{"turnId":"synthetic-turn"}}}]
        });
        let good = json!({"threadId":"synthetic-chat","turnId":"synthetic-turn","approvalId":"42","decision":"accept"});
        let operation = Operation::parse("approval.reply", &good).unwrap();
        let (method, _, payload) = operation.prepare(&state, "synthetic-command").unwrap();
        assert_eq!(method, "thread-follower-command-approval-decision");
        assert_eq!(payload["requestId"], 42);
        let mut wrong = good;
        wrong["turnId"] = json!("previous-turn");
        let operation = Operation::parse("approval.reply", &wrong).unwrap();
        assert_eq!(
            operation
                .prepare(&state, "synthetic-command")
                .unwrap_err()
                .code,
            "STALE_APPROVAL"
        );
        wrong["decision"] = json!("acceptForSession");
        assert_eq!(
            Operation::parse("approval.reply", &wrong)
                .err()
                .unwrap()
                .code,
            "BAD_DECISION"
        );
    }
}
