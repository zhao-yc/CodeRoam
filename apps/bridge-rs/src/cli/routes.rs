use super::*;
use crate::journal::{CommandError, CommandPermit, PriorResult, Reservation};
use tokio::time::Instant;

pub(super) fn only(v: &Value, allowed: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
}

pub(super) fn listing() -> Value {
    // 手机列表只需索引元数据。逐条扫描历史文件可能超过中转时限，导致同实例的发送和审批也被阻塞。
    json!({
        "sourceKinds":["cli","vscode","appServer","unknown"],
        "currentAccountOnly":true,
        "useStateDbOnly":true,
        "modelProviders":[],
        "sortKey":"updated_at"
    })
}

#[test]
fn list_and_resume_use_current_account_index() {
    let query = listing();
    assert_eq!(query["currentAccountOnly"], true);
    assert_eq!(query["useStateDbOnly"], true);
    assert_eq!(
        query["sourceKinds"],
        json!(["cli", "vscode", "appServer", "unknown"])
    );
}

impl Instance {
    pub(super) async fn list(&mut self, server: &mut Server, p: &Value) -> Result<Value> {
        let offset = p["offset"].as_u64().unwrap_or(0).min(10000) as usize;
        let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let mut query = listing();
        let archived = p["archived"] == true;
        query["archived"] = json!(archived);
        query["limit"] = json!(100);
        let mut rows = HashMap::new();
        if let Some(term) = p["search"].as_str().filter(|s| !s.is_empty()) {
            query["searchTerm"] = json!(term);
        } else if !archived {
            for (id, s) in &server.sessions {
                rows.insert(id.clone(),json!({"id":id,"title":s.state["title"],"cwd":s.state["cwd"],"updatedAt":s.state["updatedAt"]}));
            }
        }
        for _ in 0..=100 {
            let page = server.call("thread/list", query.clone()).await?;
            let data = page["data"].as_array().ok_or(BAD)?;
            for row in data {
                if let Ok(mut summary) = conversation::summary(row) {
                    if !archived && row["status"]["type"] == "active" {
                        summary["status"] = json!("active");
                    }
                    if let Some(flag) = row["id"]
                        .as_str()
                        .and_then(|id| features::unread(&page["readStates"][id]))
                    {
                        summary["hasUnreadTurn"] = json!(flag);
                    }
                    rows.insert(row["id"].as_str().unwrap().to_owned(), summary);
                }
            }
            if data.is_empty()
                || rows.len() >= offset + limit
                || !page["nextCursor"].is_string()
                || page["nextCursor"] == query["cursor"]
            {
                break;
            }
            query["cursor"] = page["nextCursor"].clone();
        }
        let mut items = rows.into_values().collect::<Vec<_>>();
        items.sort_by_key(|row| {
            std::cmp::Reverse((row["updatedAt"].as_u64(), row["id"].to_string()))
        });
        let mut threads = items
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        if !archived {
            list_activity::enrich(&self.home, &mut threads, &server.sessions);
        }
        for row in &mut threads {
            if let Some(s) = row["id"].as_str().and_then(|key| server.sessions.get(key)) {
                row["activeTurnId"] = json!(s.current().unwrap_or(""));
                row["status"] = json!(if s.current().is_some() {
                    "active"
                } else {
                    "idle"
                });
                row["approvalCount"] = json!(s.approvals.len());
                row["pendingQuestionCount"] = json!(s.questions.len());
                row["notificationState"] = s.notifications();
            }
        }
        self.revision += 1;
        Ok(json!({"threads":threads,"revision":self.revision,"catchup":true,"archived":archived}))
    }

    /// 显式目录优先。无配置时结合官方项目目录和同一用户目录的已保存项目，完全离线也可读取原项目。
    async fn project_list(&mut self, server: &mut Server) -> Result<Value> {
        if let Some(roots) = self.roots.as_deref() {
            return config::projects(&self.home, Some(roots));
        }
        let mut result = config::projects(&self.home, None)
            .or_else(|_| config::projects(&self.home, Some(&[])))?;
        let mut cursor = Value::Null;
        for _ in 0..20 {
            let page = match server
                .call("project/list", json!({"cursor":cursor,"limit":100}))
                .await
            {
                Ok(v) => v,
                Err(LOST) => return Err(LOST),
                Err(_) => break,
            };
            let Some(rows) = page["data"].as_array() else {
                break;
            };
            for row in rows {
                let (Some(id), Some(root)) =
                    (identifier(&row["id"]), row["roots"][0]["path"].as_str())
                else {
                    continue;
                };
                let path = Path::new(root);
                if id == config::PROJECTLESS || !path.is_absolute() || !path.is_dir() {
                    continue;
                }
                let projects = result["projects"].as_array_mut().ok_or(BAD)?;
                if projects.iter().any(|v| v["id"] == id || v["cwd"] == root) {
                    continue;
                }
                projects.push(
                    json!({"id":id,"cwd":root,"label":row["name"].as_str().unwrap_or("项目")}),
                );
            }
            if rows.is_empty() || !page["nextCursor"].is_string() || page["nextCursor"] == cursor {
                break;
            }
            cursor = page["nextCursor"].clone();
        }
        if result["selectedProjectId"] == "" && result["projects"][0]["id"].is_string() {
            result["selectedProjectId"] = result["projects"][0]["id"].clone();
        }
        // 保留已有项目默认值。显式配置 cliWorkspaces 的实例已在上方返回，不能越过目录白名单。
        // 独立提供能力，旧手机不认识独立目录回执，不能把父目录当成普通项目。
        if let Ok(root) = config::projectless_root(false) {
            result["projectless"] = json!({"id":config::PROJECTLESS,"cwd":root});
        }
        Ok(result)
    }

    async fn project(&mut self, server: &mut Server, p: &Value) -> Result<String> {
        let id = identifier(&p["projectId"]).ok_or(BAD)?;
        if id == config::PROJECTLESS && self.roots.is_none() {
            return Ok(config::projectless_root(false)?
                .to_string_lossy()
                .into_owned());
        }
        let list = self.project_list(server).await?;
        list["projects"]
            .as_array()
            .and_then(|items| items.iter().find(|v| v["id"] == id))
            .and_then(|v| v["cwd"].as_str())
            .map(str::to_owned)
            .ok_or(error("PROJECT_NOT_FOUND", "未找到所选的本机项目"))
    }

    async fn settings(&mut self, server: &mut Server, p: &Value) -> Result<Value> {
        let cwd = self.project(server, p).await?;
        let stamp = settings_cache::stamp(&self.home, Path::new(&cwd));
        if let Some(value) = self.defaults.get(&cwd, &stamp) {
            return Ok(value);
        }
        let value = server
            .call("config/read", json!({"cwd":cwd,"includeLayers":false}))
            .await?;
        let cfg = &value["config"];
        let mut model = cfg["model"].clone();
        let mut effort = cfg["model_reasoning_effort"].clone();
        let row = server.model(&model).await?;
        if !model.is_string() {
            model = row["model"].clone();
        }
        if !effort.is_string() {
            effort = row["defaultReasoningEffort"].clone();
        }
        let result = server.options(
            &json!({"model":model,"effort":effort,"serviceTier":cfg["service_tier"].as_str().unwrap_or(""),"mode":"default"}),
            images::supported(&row),
        );
        if model.is_string() && effort.is_string() {
            self.defaults.insert(cwd, stamp, result.clone());
        }
        Ok(result)
    }

    /// 查看和后台重连不申请写锁。模型来自已保存记录，权限以写入前的 resume 回执为准。
    async fn open(&mut self, server: &mut Server, id: &str, read: bool) -> Result<Conversation> {
        if server.sessions.len() >= 32 && !server.sessions.contains_key(id) {
            return Err(BUSY);
        }
        let row = server.indexed_thread(id).await?;
        let turns = server.recent_turns(id, 30).await?;
        let mut session = server.observe(row, turns).await?;
        if !read && !session.read_only() {
            session.supports_images =
                images::supported(&server.model(&session.settings["model"]).await?);
            session.hydrate(server, &Value::Null).await?;
        }
        Ok(session)
    }

    /// 写入时在同一账号、工作区和末轮上重新取得独占权。桌面抢先写入时保留原输入，不代发。
    async fn acquire(&mut self, server: &mut Server, id: &str) -> Result<()> {
        let previous = &server.sessions[id];
        if previous.read_only() {
            return Err(IN_USE);
        }
        if previous.observer.is_none() {
            return Ok(());
        }
        let cwd = previous.state["cwd"].clone();
        let last = |s: &Conversation| {
            s.state["turns"]
                .as_array()
                .and_then(|a| a.last())
                .map(|v| (v["turnId"].clone(), v["status"].clone()))
        };
        let expected = last(previous);
        let mut writer = server.begin_writer().await?;
        let row = writer.indexed_thread(id).await?;
        if row["cwd"] != cwd {
            return Err(CHANGED);
        }
        if row["status"]["type"] == "active"
            || list_activity::has_writer(&self.home.join("thread-writer-locks"), id)
        {
            return Err(IN_USE);
        }
        let mut result = writer
            .call("thread/resume", json!({"threadId":id,"excludeTurns":true}))
            .await?;
        if result["thread"]["id"] != id || result["thread"]["cwd"] != cwd {
            return Err(CHANGED);
        }
        if result["thread"]["status"]["type"] == "active" {
            return Err(IN_USE);
        }
        result["thread"]["turns"] = match writer.recent_turns(id, 30).await? {
            Some(turns) => turns,
            None => {
                let mut r = writer
                    .call("thread/read", json!({"threadId":id,"includeTurns":true}))
                    .await?;
                if r["thread"]["id"] != id || r["thread"]["cwd"] != cwd {
                    return Err(CHANGED);
                }
                r["thread"]["turns"].take()
            }
        };
        if !result["thread"]["turns"].is_array() {
            return Err(BAD);
        }
        let mut owned = Conversation::new(&result)?;
        if owned.current().is_some() || last(&owned) != expected {
            return Err(error("STALE_TURN", "聊天已更新，请核对最新消息后再发送"));
        }
        owned.supports_images = images::supported(&server.model(&result["model"]).await?);
        owned.hydrate(&mut writer, &result).await?;
        server.attach_writer(id, writer)?;
        let s = server.sessions.get_mut(id).ok_or(MISSING)?;
        owned.devices = std::mem::take(&mut s.devices);
        owned.uploads = std::mem::take(&mut s.uploads);
        // 仅同一聊天、末轮和权限均未变时沿用本设备的确认，避免短暂释放写锁导致每轮都须确认。
        if owned.permissions == s.permissions {
            owned.full_access_devices = std::mem::take(&mut s.full_access_devices);
        }
        owned.needs_guard = s.needs_guard;
        owned.dirty = true;
        *s = owned;
        Ok(())
    }

    async fn watch(&mut self, server: &mut Server, r: &RelayRequest) -> Result<Value> {
        let p = &r.params;
        if p.get("executionMessageId").is_some()
            || (!p["view"].is_null() && p["view"] != "prefetch")
            || p.get("page").is_some()
        {
            return Err(UNSUPPORTED);
        }
        let id = thread_id(&p["threadId"])?;
        let read = r.method == "thread.history";
        let mut temporary;
        let session = if let Some(s) = server.sessions.get_mut(id) {
            s
        } else {
            let s = self.open(server, id, read).await?;
            if read {
                temporary = s;
                &mut temporary
            } else {
                server.sessions.entry(id.into()).or_insert(s)
            }
        };
        let mut snapshot = session.snapshot();
        let observing = session.read_only();
        if read {
            snapshot["supportsPermissionSettings"] = json!(false);
            snapshot["liveReadOnly"] = json!(false);
            snapshot["readOnly"] = json!(true);
            snapshot["approvals"] = json!([]);
            snapshot["questionGroups"] = json!([]);
            snapshot["queuedMessages"] = json!([]);
        } else {
            session.devices.insert(r.device_id.clone());
            // 重连和重复查看不推迟空闲释放，也不能让观察者一直错过下一次核对。
            if session.needs_guard {
                session.touched = Instant::now();
            }
        }
        Ok(
            json!({"snapshot":snapshot,"epoch":self.generation,"seq":self.seq,"cliActivated":!read&&!observing&&p["activate"]==true}),
        )
    }

    async fn create(
        &mut self,
        server: &mut Server,
        p: &Value,
        permit: &CommandPermit,
    ) -> Result<Value> {
        if !only(p, &["projectId", "title"])
            || p.get("title").is_some_and(|v| {
                !v.as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.encode_utf16().count() <= 80)
            })
        {
            return Err(BAD);
        }
        if server.sessions.len() >= 32 {
            return Err(BUSY);
        }
        let directory_id =
            (p["projectId"] == config::PROJECTLESS && self.roots.is_none()).then(Uuid::new_v4);
        let cwd = if let Some(uuid) = directory_id {
            config::new_projectless_directory(uuid)?
        } else {
            self.project(server, p).await?
        };
        let mut writer = server.begin_writer().await?;
        let r = writer.call("thread/start", json!({"cwd":cwd})).await?;
        let id = thread_id(&r["thread"]["id"]).map_err(|_| UNKNOWN)?;
        let mut result = json!({"threadId":id});
        if let Some(uuid) = directory_id {
            result["directoryId"] = json!(uuid);
        }
        self.journal
            .checkpoint(permit, result.clone())
            .map_err(|_| UNKNOWN)?;
        if server.sessions.contains_key(id)
            || directory_id.is_some() && !r["thread"]["projectId"].is_null()
            || !r["thread"]["cwd"]
                .as_str()
                .is_some_and(|s| config::same(Path::new(s), Path::new(&cwd)))
        {
            return Err(UNKNOWN);
        }
        let mut session = Conversation::new(&r).map_err(|_| UNKNOWN)?;
        session.supports_images =
            images::supported(&server.model(&r["model"]).await.map_err(|_| UNKNOWN)?);
        session.needs_guard = true;
        session
            .hydrate(&mut writer, &r)
            .await
            .map_err(|_| UNKNOWN)?;
        server.attach_writer(id, writer)?;
        server.sessions.insert(id.to_owned(), session);
        if let Some(title) = p["title"].as_str() {
            server
                .call("thread/name/set", json!({"threadId":id,"name":title}))
                .await
                .map_err(|_| UNKNOWN)?;
            server.sessions.get_mut(id).unwrap().state["title"] = json!(title);
        }
        self.refresh = true;
        Ok(result)
    }

    async fn write(
        &mut self,
        server: &mut Server,
        r: &RelayRequest,
        permit: &CommandPermit,
        work: PendingWork,
    ) -> Result<Value> {
        let p = &r.params;
        if r.method == "thread.create" {
            return self.create(server, p, permit).await;
        }
        let id = thread_id(&p["threadId"])?;
        server
            .sessions
            .get(id)
            .filter(|s| s.devices.contains(&r.device_id))
            .ok_or(MISSING)?;
        self.acquire(server, id).await?;
        let session = &server.sessions[id];
        match r.method.as_str() {
            "turn.send" | "turn.steer" | "turn.retry" => {
                self.refresh = true;
                return server.submit(id, r, work).await;
            }
            "thread.settings.update" if only(p, &["threadId", "changes"]) => {
                return server.settings_update(id, &p["changes"]).await;
            }
            "thread.permissions.update"
                if only(
                    p,
                    &[
                        "threadId",
                        "mode",
                        "expectedRevision",
                        "confirmedFullAccess",
                    ],
                ) =>
            {
                return server.change_permissions(id, p, &r.device_id).await;
            }
            "question.reply" if only(p, &["threadId", "turnId", "questionGroupId", "answers"]) => {
                server.reply_question(id, p).await?
            }
            "thread.goal.update"
                if only(p, &["threadId", "expectedRevision", "action", "objective"]) =>
            {
                return server.manage_goal(id, p, true).await;
            }
            "thread.delete" | "thread.archive" if only(p, &["threadId"]) => {
                self.refresh = true;
                return server.remove_thread(id, r.method == "thread.delete").await;
            }
            "turn.stop" => {
                if !only(p, &["threadId", "expectedTurnId"])
                    || session.current().is_none()
                    || session.current() != p["expectedTurnId"].as_str()
                {
                    return Err(error("STALE_TURN", "当前回合已经变化"));
                }
                server
                    .call(
                        "turn/interrupt",
                        json!({"threadId":id,"turnId":p["expectedTurnId"]}),
                    )
                    .await?;
            }
            "approval.reply" if only(p, &["threadId", "turnId", "approvalId", "decision"]) => {
                server.approve(id, p).await?
            }
            _ => return Err(UNSUPPORTED),
        }
        self.refresh = true;
        Ok(json!({"ok":true,"commandId":r.request_id}))
    }

    pub(super) async fn handle(
        &mut self,
        server: &mut Server,
        r: &RelayRequest,
        work: PendingWork,
    ) -> Result<Value> {
        let p = &r.params;
        if r.first_message_guard.is_some() && r.method != "turn.send" {
            return Err(BAD);
        }
        match r.method.as_str() {
            "ping" => Ok(json!({"ok":true})),
            "command.status" => self
                .journal
                .status(&r.device_id, identifier(&p["commandId"]).ok_or(BAD)?)
                .map_err(|_| UNKNOWN),
            "threads.list" => self.list(server, p).await,
            "threads.watch" => {
                let result = self.list(server, &json!({})).await?;
                // 后加入的设备不能更新共同基线，避免先前的查看者错过一次变化。
                if self.viewers.is_empty() {
                    self.list_activity.changed(&result["threads"]);
                    self.list_activity.defer();
                }
                self.viewers.insert(r.device_id.clone());
                Ok(result)
            }
            "threads.unwatch" => {
                self.viewers.remove(&r.device_id);
                if self.viewers.is_empty() {
                    self.list_activity = Default::default();
                }
                Ok(json!({"ok":true}))
            }
            "threads.mentions" if only(p, &["search", "offset", "limit", "excludeThreadId"]) => {
                let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
                let mut query = p.clone();
                query["limit"] = json!(limit + 2);
                let list = self.list(server, &query).await?;
                let mut threads = vec![];
                for row in list["threads"].as_array().ok_or(BAD)? {
                    if row["id"] == p["excludeThreadId"] {
                        continue;
                    }
                    let label = row["cwd"]
                        .as_str()
                        .and_then(|v| Path::new(v).file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    threads.push(json!({"id":row["id"],"title":row["title"],"projectLabel":label,"updatedAt":row["updatedAt"]}));
                }
                let more = threads.len() > limit;
                threads.truncate(limit);
                Ok(
                    json!({"threads":threads,"hasMore":more,"supportsThreadMentions":true,"threadMentionMode":"savedContext"}),
                )
            }
            "thread.create.plugins" if only(p, &["projectId"]) => {
                let cwd = self.project(server, p).await?;
                server.plugins(&cwd).await
            }
            "thread.create.permissions" if only(p, &["projectId"]) => {
                let cwd = self.project(server, p).await?;
                server.permission_options(&cwd, None).await
            }
            "thread.plugins.read" if only(p, &["threadId"]) => {
                let s = server
                    .sessions
                    .get(thread_id(&p["threadId"])?)
                    .filter(|s| s.devices.contains(&r.device_id) && !s.read_only())
                    .ok_or(MISSING)?;
                let cwd = s.state["cwd"].as_str().ok_or(BAD)?.to_owned();
                server.plugins(&cwd).await
            }
            "projects.list" => self.project_list(server).await,
            "attachment.begin" | "attachment.chunk" | "attachment.finish" | "attachment.abort" => {
                let id = thread_id(&p["threadId"])?;
                let s = server
                    .sessions
                    .get_mut(id)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                if s.read_only() {
                    return Err(IN_USE);
                }
                s.upload(r)
            }
            "thread.create.settings" if only(p, &["projectId"]) => self.settings(server, p).await,
            "thread.history"
                if p.get("executionMessageId").is_some() || p["view"] == "file-report" =>
            {
                let id = thread_id(&p["threadId"])?;
                let s = server
                    .sessions
                    .get(id)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                if only(p, &["threadId", "executionMessageId"]) {
                    s.detail(p)
                } else if only(p, &["threadId", "view", "reportId", "fileId"]) {
                    s.report(p)
                } else {
                    Err(BAD)
                }
            }
            "thread.history"
                if p["page"] == true
                    && only(p, &["threadId", "page", "before", "beforeMessageId"]) =>
            {
                let id = thread_id(&p["threadId"])?;
                server
                    .sessions
                    .get(id)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                server.history_page(id, p).await
            }
            "thread.read" | "thread.goal.read" if only(p, &["threadId"]) => {
                let id = thread_id(&p["threadId"])?;
                let s = server
                    .sessions
                    .get(id)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                if s.read_only() {
                    return Err(IN_USE);
                }
                if r.method == "thread.read" {
                    self.refresh = true;
                    server.mark_read(id).await
                } else {
                    server.manage_goal(id, p, false).await
                }
            }
            "thread.history" | "thread.watch" => self.watch(server, r).await,
            "thread.unwatch" => {
                let id = thread_id(&p["threadId"])?;
                if let Some(s) = server.sessions.get_mut(id) {
                    s.devices.remove(&r.device_id);
                    s.full_access_devices.remove(&r.device_id);
                    s.touched = Instant::now();
                    if s.observer.is_some() && s.devices.is_empty() {
                        // 跟随记录不持有执行管道，最后一台设备离开时可直接停止。
                        server.sessions.remove(id);
                    }
                }
                Ok(json!({"ok":true}))
            }
            "thread.permissions.read" if only(p, &["threadId"]) => {
                let id = thread_id(&p["threadId"])?;
                server
                    .sessions
                    .get(id)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                // 空闲时执行进程已释放。仅显式打开权限菜单时核对原会话，不能用历史推测有效权限。
                self.acquire(server, id).await?;
                let cwd = server.sessions[id].state["cwd"]
                    .as_str()
                    .ok_or(BAD)?
                    .to_owned();
                server.permission_options(&cwd, Some(id)).await
            }
            "thread.settings.read" | "thread.images" => {
                let s = server
                    .sessions
                    .get(thread_id(&p["threadId"])?)
                    .filter(|s| s.devices.contains(&r.device_id))
                    .ok_or(MISSING)?;
                if r.method == "thread.images" {
                    if !only(p, &["threadId", "messageId", "imageIndex", "chunkIndex"]) {
                        return Err(BAD);
                    }
                    images::message_preview(s, &server.home, p)
                } else {
                    Ok(server.options(&s.settings, s.supports_images))
                }
            }
            "thread.create"
            | "turn.send"
            | "turn.stop"
            | "approval.reply"
            | "question.reply"
            | "turn.retry"
            | "turn.steer"
            | "thread.settings.update"
            | "thread.permissions.update"
            | "thread.goal.update"
            | "thread.archive"
            | "thread.delete" => {
                if p.get("firstMessageGuard").is_some() {
                    return Err(BAD);
                }
                // 写请求先登记手机、请求编号和参数指纹。即使 CLI 已执行而回执丢失也不能自动重发。
                let mut params = p.clone();
                if let Some(guard) = &r.first_message_guard {
                    params["firstMessageGuard"] = guard.clone();
                }
                let permit =
                    match self
                        .journal
                        .reserve(&r.device_id, &r.request_id, &r.method, &params)
                    {
                        Ok(Reservation::Proceed(permit)) => permit,
                        Ok(Reservation::Replay(PriorResult::Success(value))) => return Ok(value),
                        Ok(Reservation::Replay(PriorResult::Failed(e))) => {
                            return Err(if e.outcome_unknown {
                                UNKNOWN
                            } else {
                                error("CLI_REJECTED", "此操作先前已被拒绝")
                            });
                        }
                        Err(e) => return Err(error(e.code(), "无法确认请求编号和上次操作结果")),
                    };
                let result = self
                    .write(server, r, &permit, work)
                    .await
                    .map_err(|e| if e == LOST { UNKNOWN } else { e });
                match &result {
                    Ok(value) => self.journal.complete(permit, value.clone()),
                    Err(e) => self.journal.fail(
                        permit,
                        CommandError {
                            code: e.code.into(),
                            message: e.message.into(),
                            outcome_unknown: *e == UNKNOWN,
                        },
                    ),
                }
                .map_err(|_| UNKNOWN)?;
                result
            }
            _ => Err(UNSUPPORTED),
        }
    }
}
