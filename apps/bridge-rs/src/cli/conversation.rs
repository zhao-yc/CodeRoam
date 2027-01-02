use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tokio::time::Instant;

pub(super) struct Conversation {
    pub state: Value,
    pub devices: HashSet<String>,
    pub observer: Option<observer::Observer>,
    pub busy: Option<PendingWork>,
    pub permissions: Value,
    // 完全访问确认仅对本会话中主动确认的手机有效，不能由另一台手机继承。
    pub full_access_devices: HashSet<String>,
    pub settings: Value,
    pub supports_images: bool,
    pub needs_guard: bool,
    pub dirty: bool,
    pub touched: Instant,
    pub uploads: HashMap<String, attachments::Upload>,
    pub questions: HashMap<String, questions::Question>,
    pub queue: Vec<execution::Queued>,
    pub goal: Option<Value>,
    pub unread: Option<bool>,
    pub approvals: HashMap<String, Approval>,
}

pub(super) struct Approval {
    pub raw: Value,
    pub turn: String,
    pub choices: Value,
    pub sent: bool,
}

pub(super) fn permissions(r: &Value) -> Value {
    let profile = &r["activePermissionProfile"]["id"];
    let sandbox = r.get("sandboxPolicy").unwrap_or(&r["sandbox"]);
    let reviewer = &r["approvalsReviewer"];
    let revision = format!(
        "{:x}",
        Sha256::digest(json!([profile, sandbox, r["approvalPolicy"], reviewer]).to_string())
    );
    // 同时核对实际沙箱与档案，避免把自定义权限显示为可直接发送的内置档位。
    let mut mode = "custom";
    let auto = reviewer == "auto_review" || reviewer == "guardian_subagent";
    if r["approvalPolicy"] == "on-request"
        && (auto || reviewer == "user")
        && sandbox["networkAccess"] == false
    {
        if sandbox["type"] == "readOnly" && (profile.is_null() || profile == ":read-only") {
            mode = "read-only";
        }
        if sandbox["type"] == "workspaceWrite" && (profile.is_null() || profile == ":workspace") {
            mode = if auto { "auto-review" } else { "default" };
        }
    }
    if r["approvalPolicy"] == "never"
        && reviewer == "user"
        && sandbox["type"] == "dangerFullAccess"
        && (profile.is_null() || profile == ":danger-full-access")
    {
        mode = "full-access";
    }
    json!({"mode":mode,"revision":revision})
}

pub(super) fn summary(thread: &Value) -> Result<Value> {
    let id = thread_id(&thread["id"])?;
    let title = thread["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| thread["preview"].as_str())
        .unwrap_or("新聊天");
    Ok(
        json!({"id":id,"title":title.chars().take(180).collect::<String>(),"cwd":thread["cwd"].as_str().ok_or(BAD)?,
        "updatedAt":thread["updatedAt"].as_u64().unwrap_or(0).saturating_mul(1000)}),
    )
}

pub(super) fn settings(r: &Value) -> Value {
    json!({"mode":"default","model":r["model"],"effort":r["reasoningEffort"],"serviceTier":r["serviceTier"].as_str().unwrap_or("")})
}

// 图片正文仅保留在当前会话内，不能把本地路径、工具输入输出或模型内部帧传给手机。
fn visible(item: &Value) -> Option<Value> {
    let id = identifier(&item["id"])?;
    match item["type"].as_str()? {
        "userMessage" | "steeringUserMessage" => {
            let text = item["content"]
                .as_array()?
                .iter()
                .filter(|i| i["type"] == "text")
                .filter_map(|i| i["text"].as_str())
                .flat_map(str::chars)
                .take(32000)
                .collect::<String>();
            let images = images::from_content(item["content"].as_array()?);
            Some(json!({"id":id,"type":"userMessage","content":text,"images":images}))
        }
        "agentMessage" if item["phase"] != "analysis" => Some(
            json!({"id":id,"type":"agentMessage","text":item["text"].as_str().unwrap_or("").chars().take(120000).collect::<String>(),"phase":item["phase"].as_str()}),
        ),
        _ => details::item(item),
    }
}

const MAX_TURN_ITEMS: usize = 100;

/// 长任务先淘汰命令和进度，保留提问、图片和最终回复。只有丢失文件或报告边界才影响汇总。
fn push_item(items: &mut Vec<Value>, item: Value) -> bool {
    if let Some(row) = items.iter_mut().find(|v| v["id"] == item["id"]) {
        *row = item;
        return false;
    }
    items.push(item);
    if items.len() <= MAX_TURN_ITEMS {
        return false;
    }
    // 同级按最早出现的顺序淘汰。文件和最终回复共用一级，缺口只会出现在首个保留的报告之前。
    let index = items
        .iter()
        .enumerate()
        .min_by_key(|(_, row)| match row["type"].as_str() {
            Some("commandExecution") => 0,
            Some("agentMessage") if row["phase"] != "final_answer" => 1,
            Some("userMessage") => 3,
            _ => 2,
        })
        .unwrap()
        .0;
    let removed = items.remove(index);
    removed["type"] == "fileChange" || removed["phase"] == "final_answer"
}

impl Conversation {
    pub fn new(r: &Value) -> Result<Self> {
        let mut state = summary(&r["thread"])?;
        state["turns"] = json!([]);
        state["requests"] = json!([]);
        let mut session = Self {
            state,
            devices: HashSet::new(),
            observer: None,
            busy: None,
            permissions: permissions(r),
            full_access_devices: HashSet::new(),
            settings: settings(r),
            supports_images: true,
            needs_guard: false,
            dirty: false,
            touched: Instant::now(),
            uploads: HashMap::new(),
            questions: HashMap::new(),
            queue: vec![],
            goal: None,
            unread: None,
            approvals: HashMap::new(),
        };
        if let Some(turns) = r["thread"]["turns"].as_array() {
            for t in turns.iter().skip(turns.len().saturating_sub(30)) {
                session.upsert(t, false)?;
            }
        }
        Ok(session)
    }

    pub fn current(&self) -> Option<&str> {
        self.state["turns"]
            .as_array()?
            .iter()
            .rev()
            .find(|t| t["status"] == "inProgress")?["turnId"]
            .as_str()
    }

    pub fn snapshot(&self) -> Value {
        let mut v = crate::live_session::project_with_images(&self.state, |item| {
            item["images"].as_array().map_or(0, Vec::len)
        });
        // 手机依赖回合状态渲染中断和失败提示；只投影编号和状态，不传原始错误或工具输出。
        let turns: Vec<_> = self.state["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(
                |t| json!({"turnId":t["turnId"],"status":t["status"],"durationMs":t["durationMs"]}),
            )
            .collect();
        v["latestTurn"] = json!(turns.last());
        v["turns"] = Value::Array(turns);
        v["connectionBackend"] = json!("cli");
        self.timeline(&mut v);
        v["notificationState"] = self.notifications();
        v["supportsHistoryPages"] = json!(true);
        if let Some(observer) = self.observer.as_ref().filter(|_| self.read_only()) {
            observer.project(&mut v);
            return v;
        }
        v["questionGroups"] = json!(
            self.questions
                .values()
                .map(|q| &q.group)
                .collect::<Vec<_>>()
        );
        self.features(&mut v);
        self.execution(&mut v);
        v["supportsPermissionSettings"] = json!(true);
        v["permissionSettings"] = self.permissions.clone();
        v["executionSettings"] = self.settings.clone();
        v["supportsAttachments"] = json!(true);
        v["supportsImages"] = json!(self.supports_images);
        v
    }

    // 开始回执可能迟于增量甚至完成事件，重复开始不能抹去消息或复活已结束的回合。
    pub fn upsert(&mut self, t: &Value, terminal: bool) -> Result<()> {
        let id = identifier(&t["id"]).ok_or(BAD)?;
        let status = t["status"].as_str().ok_or(BAD)?;
        let turns = self.state["turns"].as_array_mut().ok_or(BAD)?;
        let row = if let Some(pos) = turns.iter().position(|v| v["turnId"] == id) {
            if !terminal {
                return Ok(());
            }
            &mut turns[pos]
        } else {
            if turns.len() >= 60 {
                turns.remove(0);
            }
            turns.push(json!({"turnId":id,"items":[]}));
            turns.last_mut().ok_or(BAD)?
        };
        row["status"] = json!(status);
        row["durationMs"] = json!(t["durationMs"].as_u64());
        let items = row["items"].as_array_mut().ok_or(BAD)?;
        let mut truncated = false;
        for item in t["items"].as_array().ok_or(BAD)?.iter().filter_map(visible) {
            truncated |= push_item(items, item);
        }
        if truncated {
            row["truncated"] = json!(true);
        }
        self.bound_reports();
        self.dirty = true;
        Ok(())
    }

    // 仅保留最近的差异。大历史超出内存预算时明确返回不完整，不生成少算的报告。
    fn bound_reports(&mut self) {
        let mut budget = 4 * crate::file_report::MAX_INPUT_BYTES;
        for turn in self.state["turns"].as_array_mut().unwrap().iter_mut().rev() {
            for item in turn["items"].as_array_mut().unwrap().iter_mut().rev() {
                if let Some(size) = item["reportBytes"].as_u64() {
                    if size as usize > budget {
                        item.as_object_mut().unwrap().remove("changes");
                    }
                    budget = budget.saturating_sub(size as usize);
                }
            }
        }
    }

    pub fn notify(&mut self, method: &str, p: &Value) -> Result<()> {
        match method {
            "turn/started" => self.upsert(&p["turn"], false)?,
            "turn/completed" => {
                self.upsert(&p["turn"], true)?;
                let id = &p["turn"]["id"];
                self.approvals.retain(|_, a| id != &a.turn);
                self.questions.retain(|_, q| &q.group["turnId"] != id);
                self.state["requests"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|r| &r["params"]["turnId"] != id);
                if self.current().is_none() {
                    self.busy = None;
                }
            }
            "thread/readState/changed" => self.unread = features::unread(&p["readState"]),
            "thread/goal/updated" => self.goal = features::goal(&p["goal"], &self.state["id"]),
            "thread/goal/cleared" => self.goal = Some(Value::Null),
            "thread/settings/updated" => self.update_settings(&p["threadSettings"]),
            "thread/name/updated" if p["threadName"].is_string() => {
                self.state["title"] = p["threadName"].clone()
            }
            "serverRequest/resolved" => {
                self.questions.retain(|_, q| q.raw != p["requestId"]);
                self.approvals.retain(|_, a| a.raw != p["requestId"]);
                self.state["requests"].as_array_mut().unwrap().retain(|r| {
                    r["id"]
                        .as_str()
                        .is_some_and(|id| self.approvals.contains_key(id))
                });
            }
            "item/started" | "item/completed" | "item/agentMessage/delta" => {
                let Some(current) = self.current() else {
                    return Ok(());
                };
                if p["turnId"] != current {
                    return Ok(());
                }
                let turn = self.state["turns"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .rev()
                    .find(|t| t["turnId"] == p["turnId"])
                    .ok_or(BAD)?;
                let items = turn["items"].as_array_mut().ok_or(BAD)?;
                if method == "item/agentMessage/delta" {
                    let id = identifier(&p["itemId"]).ok_or(BAD)?;
                    let delta = p["delta"].as_str().ok_or(BAD)?;
                    if let Some(row) = items
                        .iter_mut()
                        .find(|i| i["id"] == id && i["type"] == "agentMessage")
                    {
                        let Value::String(text) = &mut row["text"] else {
                            return Err(BAD);
                        };
                        if text.len() < 480000 {
                            text.push_str(delta);
                        }
                    } else if push_item(items, json!({"id":id,"type":"agentMessage","text":delta}))
                    {
                        turn["truncated"] = json!(true);
                    }
                } else if let Some(item) = visible(&p["item"]) {
                    if (method == "item/completed" || !items.iter().any(|r| r["id"] == item["id"]))
                        && push_item(items, item)
                    {
                        turn["truncated"] = json!(true);
                    }
                } else {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }
        if p["item"]["type"] == "fileChange" {
            self.bound_reports();
        }
        self.touched = Instant::now();
        self.dirty = true;
        Ok(())
    }

    /// 临时编号只在当前实例、本次连接、本回合有效。永久授权和额外网络权限不投影给手机。
    pub fn approval(&mut self, frame: &Value) -> bool {
        let p = &frame["params"];
        let raw = &frame["id"];
        let Some(turn) = self.current().map(str::to_owned) else {
            return false;
        };
        let field = match frame["method"].as_str() {
            Some("item/commandExecution/requestApproval") => "command",
            Some("item/fileChange/requestApproval") => "reason",
            _ => return false,
        };
        let Some(detail) = p[field]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 5900)
        else {
            return false;
        };
        let choices = &p["availableDecisions"];
        if (!raw.is_i64() && identifier(raw).is_none())
            || p["turnId"] != turn
            || !p["grantRoot"].is_null()
            || !p["networkApprovalContext"].is_null()
            || self.approvals.len() >= 16
            || self.approvals.values().any(|r| r.raw == *raw)
            || !choices.is_null()
                && !choices.as_array().is_some_and(|a| {
                    a.contains(&json!("accept"))
                        && (a.contains(&json!("decline")) || a.contains(&json!("cancel")))
                })
        {
            return false;
        }
        let cancel = choices
            .as_array()
            .is_some_and(|a| !a.contains(&json!("decline")));
        let text = if cancel {
            format!("拒绝此操作将同时停止本次回合。\n{detail}")
        } else {
            detail.to_owned()
        };
        let key = Uuid::new_v4().to_string();
        let entry = json!({"id":key,"method":frame["method"],"params":{"turnId":turn,"cwd":p["cwd"].as_str().or(self.state["cwd"].as_str()),(field):text}});
        self.state["requests"].as_array_mut().unwrap().push(entry);
        self.approvals.insert(
            key,
            Approval {
                raw: raw.clone(),
                turn,
                choices: choices.clone(),
                sent: false,
            },
        );
        self.dirty = true;
        true
    }
}
