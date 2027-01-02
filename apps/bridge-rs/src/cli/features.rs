use super::*;
use sha2::{Digest, Sha256};

pub(super) fn unread(value: &Value) -> Option<bool> {
    value
        .get("revision")
        .filter(|r| !r.is_null())
        .map(|_| !value["firstUnread"].is_null())
}

pub(super) fn goal(g: &Value, id: &Value) -> Option<Value> {
    if g.is_null() {
        return Some(Value::Null);
    }
    if &g["threadId"] != id || !g["objective"].is_string() || !g["status"].is_string() {
        return None;
    }
    Some(
        json!({"objective":g["objective"],"status":g["status"],"tokenBudget":g["tokenBudget"],
        "tokensUsed":g["tokensUsed"],"timeUsedSeconds":g["timeUsedSeconds"],"createdAt":g["createdAt"],"updatedAt":g["updatedAt"]}),
    )
}

// 用量变化不会改变目标的编辑版本。
fn revision(v: &Value) -> String {
    if v.is_null() {
        return "none".into();
    }
    format!(
        "{:x}",
        Sha256::digest(
            json!([
                v["objective"],
                v["status"],
                v["tokenBudget"],
                v["createdAt"]
            ])
            .to_string()
        )
    )
}

impl Conversation {
    pub fn features(&self, v: &mut Value) {
        if let Some(g) = self.goal.as_ref() {
            v["goal"] = g.clone();
            v["goalRevision"] = json!(revision(g));
            v["supportsGoals"] = json!(true);
            v["supportsGoalControl"] = json!(true);
        }
        if let Some(unread) = self.unread {
            v["supportsReadState"] = json!(true);
            v["hasUnreadTurn"] = json!(unread);
        }
    }

    pub async fn hydrate(&mut self, server: &mut Server, r: &Value) -> Result<()> {
        let id = &self.state["id"];
        self.unread = unread(&r["readState"]);
        if self.unread.is_none() && !self.state["turns"].as_array().is_none_or(Vec::is_empty) {
            if let Ok(read) = server
                .call("thread/read", json!({"threadId":id,"includeTurns":false}))
                .await
            {
                if read["thread"]["id"] != *id || read["thread"]["cwd"] != self.state["cwd"] {
                    return Err(CHANGED);
                }
                self.unread = unread(&read["readState"]);
            }
        }
        if let Ok(result) = server.call("thread/goal/get", json!({"threadId":id})).await {
            self.goal = result.get("goal").and_then(|g| goal(g, id));
        }
        if server.broken {
            return Err(LOST);
        }
        Ok(())
    }
}

impl Server {
    /// 旧页只读官方索引。首屏可能在请求前增长，按消息编号找到重叠边界后再使用官方游标。
    pub async fn history_page(&mut self, id: &str, p: &Value) -> Result<Value> {
        let row = self.indexed_thread(id).await?;
        if row["cwd"] != self.sessions[id].state["cwd"] {
            return Err(CHANGED);
        }
        let mut cursor = p["before"].as_str().unwrap_or("").to_owned();
        if cursor.len() > 2048 {
            return Err(BAD);
        }
        let anchor = p["beforeMessageId"].as_str().unwrap_or("");
        for _ in 0..4 {
            let mut query =
                json!({"threadId":id,"itemsView":"full","sortDirection":"desc","limit":30});
            if !cursor.is_empty() {
                query["cursor"] = json!(cursor);
            }
            let mut part = self.call("thread/turns/list", query).await?;
            part["data"].as_array_mut().ok_or(BAD)?.reverse();
            let mut thread = row.clone();
            thread["turns"] = part["data"].take();
            let page = Conversation::new(&json!({"thread":thread}))?.snapshot();
            let next = part["nextCursor"].as_str().unwrap_or("");
            if !next.is_empty() && next == cursor {
                return Err(BAD);
            }
            if p["before"].as_str().unwrap_or("").is_empty()
                && !anchor.is_empty()
                && !next.is_empty()
            {
                let first = page["messages"]
                    .as_array()
                    .ok_or(BAD)?
                    .iter()
                    .position(|m| m["id"] == anchor);
                if first.is_none() || first == Some(0) {
                    cursor = next.to_owned();
                    continue;
                }
            }
            return Ok(
                json!({"messages":page["messages"],"turns":page["turns"],"cursor":next,"hasMore":!next.is_empty()}),
            );
        }
        Err(error("HISTORY_CHANGED", "聊天记录有变化，请刷新后重试"))
    }

    pub async fn mark_read(&mut self, id: &str) -> Result<Value> {
        let r = self
            .call("thread/read", json!({"threadId":id,"includeTurns":false}))
            .await?;
        if r["thread"]["id"] != id || r["thread"]["cwd"] != self.sessions[id].state["cwd"] {
            return Err(CHANGED);
        }
        if unread(&r["readState"]).ok_or(UNSUPPORTED)? {
            let result=self.call("thread/readState/update",json!({"threadId":id,"expectedRevision":r["readState"]["revision"],"operation":{"type":"read"}})).await?;
            if unread(&result["readState"]) != Some(false) {
                return Err(CHANGED);
            }
        }
        let s = self.sessions.get_mut(id).ok_or(MISSING)?;
        s.unread = Some(false);
        s.dirty = true;
        Ok(json!({"threadId":id,"read":true}))
    }

    pub async fn manage_goal(&mut self, id: &str, p: &Value, write: bool) -> Result<Value> {
        let raw = self.call("thread/goal/get", json!({"threadId":id})).await?;
        let mut g = goal(raw.get("goal").ok_or(BAD)?, &json!(id)).ok_or(CHANGED)?;
        if write {
            if p["expectedRevision"] != revision(&g) {
                return Err(error("GOAL_CHANGED", "目标已变化，请刷新后重试"));
            }
            let mut params = json!({"threadId":id});
            let action = p["action"].as_str().ok_or(BAD)?;
            if g.is_null() != (action == "create") {
                return Err(BAD);
            }
            match action {
                "create" | "edit" => {
                    params["objective"] = json!(
                        p["objective"]
                            .as_str()
                            .filter(|v| !v.trim().is_empty() && v.encode_utf16().count() <= 4000)
                            .ok_or(BAD)?
                    );
                    if action == "create" {
                        params["status"] = json!("active");
                    }
                }
                "pause" if g["status"] == "active" => params["status"] = json!("paused"),
                "resume" if g["status"] == "paused" => params["status"] = json!("active"),
                "clear" => {}
                _ => return Err(BAD),
            }
            if action == "clear" {
                self.call("thread/goal/clear", params).await?;
                g = Value::Null;
            } else {
                let reply = self.call("thread/goal/set", params).await?;
                g = goal(reply.get("goal").ok_or(UNKNOWN)?, &json!(id))
                    .filter(|g| !g.is_null())
                    .ok_or(UNKNOWN)?;
            }
        }
        let s = self.sessions.get_mut(id).ok_or(MISSING)?;
        s.goal = Some(g.clone());
        s.dirty = true;
        Ok(json!({"goal":g,"goalRevision":revision(&g)}))
    }

    /// 只处理手机已订阅且本实例独占的空闲聊天。绝不在失败后改用文件删除或尝试其他实例。
    pub async fn remove_thread(&mut self, id: &str, delete: bool) -> Result<Value> {
        let row = self.indexed_thread(id).await?;
        let s = &self.sessions[id];
        if s.state["cwd"] != row["cwd"] || s.observer.is_some() {
            return Err(CHANGED);
        }
        if s.current().is_some()
            || s.busy.is_some()
            || !s.queue.is_empty()
            || !s.questions.is_empty()
            || !s.approvals.is_empty()
            || row["status"]["type"] == "active"
        {
            return Err(IN_USE);
        }
        let method = if delete {
            "thread/delete"
        } else {
            "thread/archive"
        };
        self.call(method, json!({"threadId":id})).await?;
        self.sessions.remove(id);
        self.release_writer(id).await;
        if !matches!(self.indexed_thread(id).await, Err(MISSING)) {
            return Err(UNKNOWN);
        }
        Ok(
            json!({"ok":true,"threadId":id,"archived":!delete,"deleted":delete,"deletedThreadIds":if delete{vec![id]}else{vec![]}}),
        )
    }
}
