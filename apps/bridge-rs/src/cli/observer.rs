use super::*;
use tokio::time::Instant;

/// 外部进程持有写入权。手机可跟随进度，只有核实末轮已结束后才可向官方队列提交文本。
#[derive(PartialEq, Eq)]
pub(super) struct Observer {
    paused: bool,
    ready: Option<String>,
    queued: bool,
    activity: &'static str,
}

impl Observer {
    pub fn project(&self, v: &mut Value) {
        v["liveReadOnly"] = json!(true);
        v["readOnly"] = json!(true);
        v["approvals"] = json!([]);
        v["supportsImages"] = json!(false);
        v["supportsAttachments"] = json!(false);
        if self.paused {
            v["syncPaused"] = json!(true);
            v["status"] = json!("unknown");
            v["activeTurnId"] = json!("");
        } else if v["status"] == "active" {
            v["activity"] = json!(self.activity);
        } else if self.queued {
            v["desktopQueuePending"] = json!(true);
        } else if let Some(id) = &self.ready {
            v["desktopTurnId"] = json!(id);
        }
    }
}

/// 另一进程读取未结束回合时，CLI 可能返回 interrupted。只修正已有写入者且
/// 已开始、没有结束时间或错误的最后一轮。真实停止、失败及较早的回合保持原样。
fn progress(thread: &mut Value) -> &'static str {
    let Some(last) = thread["turns"].as_array_mut().and_then(|a| a.last_mut()) else {
        return "";
    };
    if last["status"] == "interrupted"
        && last["startedAt"].is_number()
        && last.get("completedAt").is_some_and(Value::is_null)
        && last["durationMs"].is_null()
        && last["error"].is_null()
    {
        last["status"] = json!("inProgress");
    }
    if last["status"] != "inProgress" {
        return "";
    }
    // 只输出动作类别，禁止转发命令、参数、工具结果和内部推理。
    let item = last["items"].as_array().and_then(|a| a.last());
    match item.and_then(|v| v["type"].as_str()) {
        Some("commandExecution") => "正在处理命令",
        Some("fileChange") => "正在处理文件",
        Some("webSearch") => "正在搜索",
        Some("mcpToolCall" | "dynamicToolCall") => "正在使用工具",
        _ => "正在执行",
    }
}

/// 只读核对当前实例保存的权限，不向手机返回目录授权详情。未知沙箱继续只读。
fn restricted(home: &Path, id: &str, cwd: &str) -> bool {
    let Ok(db) = crate::thread_index::open_index(home) else {
        return false;
    };
    let Ok((dir, raw)) = db.query_row(
        "SELECT cwd,sandbox_policy FROM threads WHERE id=?1 AND archived=0 AND approval_mode='on-request'",
        [id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))
    ) else {return false};
    let Ok(policy) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    config::same(Path::new(cwd), Path::new(&dir))
        && policy["type"] == "managed"
        && policy["file_system"]["type"] == "restricted"
        && policy["network"] == "restricted"
}

impl Server {
    /// 只探测一项，不把队列里的其他草稿或参数带到手机。旧 CLI 仍能正常查看进度。
    async fn continuation(&mut self, row: &Value) -> Result<(Option<String>, bool)> {
        let Some(last) = row["turns"].as_array().and_then(|a| a.last()) else {
            return Ok((None, false));
        };
        let Some(turn) = identifier(&last["id"]) else {
            return Err(BAD);
        };
        let id = thread_id(&row["id"])?;
        if !matches!(row["status"]["type"].as_str(), Some("notLoaded" | "idle"))
            || !matches!(
                last["status"].as_str(),
                Some("completed" | "failed" | "interrupted")
            )
            || !last["completedAt"].is_number()
            || !restricted(&self.home, id, row["cwd"].as_str().ok_or(BAD)?)
        {
            return Ok((None, false));
        }
        match self
            .call("thread/queue/list", json!({"threadId":id,"limit":1}))
            .await
        {
            Ok(page)
                if page["data"].as_array().is_some_and(Vec::is_empty)
                    && page["nextCursor"].is_null() =>
            {
                Ok((Some(turn.to_owned()), false))
            }
            Ok(page) if page["data"].as_array().is_some_and(|rows| !rows.is_empty()) => {
                Ok((None, true))
            }
            Err(LOST) => Err(LOST),
            _ => Ok((None, false)),
        }
    }

    /// 入队前重新核实账号、目录、最新回合、权限和队列。写入只做一次，取件交给原桌面。
    pub(super) async fn enqueue_continuation(
        &mut self,
        id: &str,
        r: &RelayRequest,
    ) -> Result<Value> {
        let p = &r.params;
        let expected = identifier(&p["expectedTurnId"]).ok_or(IN_USE)?;
        let eligible = |s: &Conversation| {
            s.current().is_none()
                && s.observer
                    .as_ref()
                    .is_some_and(|o| !o.paused && o.ready.as_deref() == Some(expected))
        };
        if !eligible(&self.sessions[id]) {
            return Err(IN_USE);
        }
        let input = images::input(p, false)?;
        let row = self.indexed_thread(id).await?;
        if row["cwd"] != self.sessions[id].state["cwd"] {
            return Err(CHANGED);
        }
        let turns = self.recent_turns(id, 1).await?;
        let fresh = self.observe(row, turns).await?;
        if !eligible(&fresh) {
            return Err(IN_USE);
        }
        let reply = self
            .call(
                "thread/queue/add",
                json!({"threadId":id,"clientUserMessageId":r.request_id,"input":input}),
            )
            .await?;
        let session = self.sessions.get_mut(id).ok_or(UNKNOWN)?;
        let observer = session.observer.as_mut().ok_or(UNKNOWN)?;
        observer.ready = None;
        observer.queued = true;
        session.dirty = true;
        let item = &reply["queuedSubmission"];
        if identifier(&item["id"]).is_none()
            || item["clientUserMessageId"] != r.request_id
            || item["input"].as_array().map(Vec::len) != Some(1)
            || item["input"][0]["type"] != "text"
            || item["input"][0]["text"] != p["text"]
        {
            return Err(UNKNOWN);
        }
        Ok(json!({"ok":true,"queued":true,"commandId":r.request_id}))
    }

    /// 每次读取前用当前实例、当前账号的索引验证唯一归属，不接受手机指定的目录。
    pub(super) async fn indexed_thread(&mut self, id: &str) -> Result<Value> {
        let mut query = routes::listing();
        query["includedThreadIds"] = json!([id]);
        query["limit"] = json!(1);
        let mut page = self.call("thread/list", query).await?;
        let row = &page["data"][0];
        if row["id"] != id
            || !row["cwd"].is_string()
            || page["data"].as_array().is_none_or(|a| a.len() != 1)
        {
            return Err(MISSING);
        }
        Ok(page["data"][0].take())
    }

    pub(super) async fn recent_turns(&mut self, id: &str, limit: usize) -> Result<Option<Value>> {
        match self
            .call(
                "thread/turns/list",
                json!({"threadId":id,"itemsView":"full","sortDirection":"desc","limit":limit}),
            )
            .await
        {
            Ok(mut page) => {
                page["data"].as_array_mut().ok_or(BAD)?.reverse();
                Ok(Some(page["data"].take()))
            }
            Err(UNSUPPORTED | IN_USE) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn observe(
        &mut self,
        mut row: Value,
        turns: Option<Value>,
    ) -> Result<Conversation> {
        if let Some(turns) = turns {
            row["turns"] = turns;
        } else {
            let mut result = self
                .call(
                    "thread/read",
                    json!({"threadId":row["id"],"includeTurns":true}),
                )
                .await?;
            if result["thread"]["id"] != row["id"] || result["thread"]["cwd"] != row["cwd"] {
                return Err(CHANGED);
            }
            row["turns"] = result["thread"]["turns"].take();
        }
        if !row["turns"].is_array() {
            return Err(BAD);
        }
        let activity = progress(&mut row);
        let (ready, queued) = self.continuation(&row).await?;
        let mut result = json!({});
        result["thread"] = row;
        let mut session = Conversation::new(&result)?;
        session.observer = Some(Observer {
            paused: false,
            ready,
            queued,
            activity,
        });
        session.dirty = false;
        Ok(session)
    }

    /// 同一轮只拉取最新一轮。跨轮时重取最近一页，补上两次刷新之间结束的回合。
    async fn refresh_observer(&mut self, id: &str) -> Result<(Conversation, bool)> {
        let row = self.indexed_thread(id).await?;
        let previous = &self.sessions[id].state;
        if row["cwd"] != previous["cwd"] {
            return Err(CHANGED);
        }
        let previous_id = previous["turns"]
            .as_array()
            .and_then(|a| a.last())
            .map(|v| v["turnId"].clone());
        let mut turns = self.recent_turns(id, 1).await?;
        let same = turns.as_ref().is_some_and(|page| {
            page.as_array().is_some_and(|a| a.len() == 1)
                && Some(&page[0]["id"]) == previous_id.as_ref()
        });
        if !same && turns.is_some() {
            turns = self.recent_turns(id, 30).await?;
        }
        let mut fresh = self.observe(row, turns).await?;
        let was_active = self.sessions[id].current().map(str::to_owned);
        if same {
            // 不反复复制历史中的大图。完成所有可能失败的读取后再交换已投影的旧回合。
            let old = self.sessions.get_mut(id).ok_or(MISSING)?;
            let previous = old.state["turns"].as_array_mut().ok_or(BAD)?;
            let latest = fresh.state["turns"].as_array_mut().ok_or(BAD)?;
            let current = latest.pop().ok_or(BAD)?;
            let last = previous.last_mut().ok_or(BAD)?;
            fresh.dirty = *last != current;
            *last = current;
            std::mem::swap(previous, latest);
        } else {
            fresh.dirty = self.sessions[id].state["turns"] != fresh.state["turns"];
        }
        let changed = was_active.as_deref() != fresh.current();
        Ok((fresh, changed))
    }
}

impl Instance {
    /// 每次调度最多刷新一条显式订阅，按最早检查时间轮转。空闲时降频，断连立即停止。
    pub(super) async fn poll_observer(&mut self, server: &mut Server) -> Result<()> {
        let next = server
            .sessions
            .iter()
            .filter(|(_, s)| s.observer.is_some() && !s.devices.is_empty())
            .filter(|(_, s)| {
                s.touched.elapsed()
                    >= Duration::from_secs(
                        if s.current().is_some() || s.observer.as_ref().is_some_and(|o| o.queued) {
                            1
                        } else {
                            3
                        },
                    )
            })
            .min_by_key(|(_, s)| s.touched)
            .map(|(id, _)| id.clone());
        let Some(id) = next else {
            return Ok(());
        };
        let result = server.refresh_observer(&id).await;
        let s = server.sessions.get_mut(&id).ok_or(MISSING)?;
        match result {
            Ok((mut fresh, changed)) => {
                self.refresh |= changed || s.state["title"] != fresh.state["title"];
                fresh.dirty |= s.dirty
                    || s.observer != fresh.observer
                    || s.state["title"] != fresh.state["title"];
                fresh.devices = std::mem::take(&mut s.devices);
                *s = fresh;
            }
            Err(LOST) => return Err(LOST),
            Err(e) => {
                let observer = s.observer.as_mut().ok_or(BAD)?;
                s.touched = Instant::now();
                s.dirty |= !observer.paused;
                observer.paused = true;
                // 无法核对账号或工作区时，撤掉旧正文，禁止继续将缓存返回给新订阅者。
                if matches!(e, MISSING | CHANGED) {
                    s.dirty |= s.state["title"] != "";
                    s.state["turns"] = json!([]);
                    s.state["title"] = json!("");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_latest_unfinished_external_turn_is_running() {
        let pending = json!({"status":"interrupted","startedAt":1,"completedAt":null,
            "items":[{"type":"commandExecution","command":"私有参数"}]});
        let mut thread = json!({"turns":[pending,pending]});
        assert_eq!(progress(&mut thread), "正在处理命令");
        assert_eq!(thread["turns"][0]["status"], "interrupted");
        assert_eq!(thread["turns"][1]["status"], "inProgress");
        for (key, value) in [
            ("completedAt", json!(2)),
            ("durationMs", json!(0)),
            ("status", json!("failed")),
            ("error", json!({})),
            ("startedAt", Value::Null),
        ] {
            let mut thread = json!({"turns":[pending]});
            thread["turns"][0][key] = value;
            let before = thread.clone();
            assert_eq!(progress(&mut thread), "");
            assert_eq!(thread, before);
        }
    }
}
