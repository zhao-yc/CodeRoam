use super::routes::only;
use super::*;

/// 等待中的指令只属于当前写入者。不能写入同目录其他客户端也会消费的共享待发队列。
pub(super) struct Queued {
    id: String,
    device: String,
    params: Value,
    selection: Value,
    state: &'static str,
    work: Option<PendingWork>,
    permission: Value,
}

impl Conversation {
    pub fn execution(&self, v: &mut Value) {
        for k in [
            "supportsThreadMentions",
            "supportsTurnRetry",
            "supportsMessageQueue",
            "supportsQueueEditing",
            "supportsExecutionSettings",
            "supportsMessageChoices",
            "supportsDirectMessageChoices",
        ] {
            v[k] = json!(true);
        }
        v["queuedMessages"]=json!(self.queue.iter().map(|q|{
            let count=q.params["images"].as_array().map_or(0,Vec::len);
            json!({"id":q.id,"plugins":q.selection["plugins"],"threadMentions":q.selection["threadMentions"],"text":q.params["text"],"state":q.state,"imageCount":count,"attachmentCount":q.selection["attachments"].as_array().map_or(0,Vec::len),
                "error":if q.state=="failed"{"发送失败，请撤回后检查设置"}else{""},
                "canSteer":q.state=="queued"&&q.params.get("choices").is_none(),"canCancel":true,"canEdit":true})
        }).collect::<Vec<_>>());
    }

    pub fn update_settings(&mut self, r: &Value) {
        self.sync_permissions(r);
        if r["model"].is_string() {
            self.settings = json!({"model":r["model"],"effort":r["effort"].as_str().unwrap_or(""),
               "serviceTier":r["serviceTier"].as_str().unwrap_or(""),"mode":r["collaborationMode"]["mode"].as_str().unwrap_or("default")});
        }
    }

    fn started(&mut self, response: &Value, work: PendingWork) -> Result<()> {
        self.upsert(&response["turn"], false).map_err(|_| UNKNOWN)?;
        self.needs_guard = false;
        if self.current().is_some() {
            self.busy = Some(work);
        }
        Ok(())
    }

    fn guard(&self, r: &RelayRequest) -> Result<()> {
        if self.needs_guard || r.first_message_guard.is_some() {
            let guard = r.first_message_guard.as_ref().ok_or(BAD)?;
            if !only(guard, &["permissionRevision", "confirmedFullAccess"])
                || !guard["confirmedFullAccess"].is_boolean()
                || r.params["choices"].get("permissionMode").is_some()
                || guard["permissionRevision"] != self.permissions["revision"]
            {
                return Err(error("PERMISSIONS_CHANGED", "电脑权限已变化，请重新确认"));
            }
            if self.permissions["mode"] == "full-access" && guard["confirmedFullAccess"] != true {
                return Err(permissions::CONFIRM);
            }
        }
        // 撤回和取消不执行任务。允许用户取回因权限变更暂停的输入。
        if r.method == "turn.send"
            && matches!(r.params["queueAction"].as_str(), Some("edit" | "cancel"))
        {
            return Ok(());
        }
        let choices = &r.params["choices"];
        if r.method == "turn.send" && choices.get("permissionMode").is_some() {
            return self.check_selection(
                &choices["permissionMode"],
                &choices["permissionRevision"],
                &choices["confirmedFullAccess"],
            );
        }
        match self.permissions["mode"].as_str() {
            Some("default" | "auto-review" | "read-only") => Ok(()),
            Some("full-access")
                if r.first_message_guard.is_some()
                    || self.full_access_devices.contains(&r.device_id) =>
            {
                Ok(())
            }
            Some("full-access") => Err(permissions::CONFIRM),
            _ => Err(error(
                "PERMISSIONS_UNAVAILABLE",
                "无法核实电脑权限，请重新选择，输入已保留",
            )),
        }
    }
}

/// 只投影当前 CLI 实际公布的模型和选项。旧协议缺少目录时保留当前配置。
fn option(row: &Value) -> Option<Value> {
    let id = identifier(&row["model"]).or_else(|| identifier(&row["id"]))?;
    let efforts: Vec<_> = row["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| identifier(&v["reasoningEffort"]))
        .collect();
    let mut speeds = vec![json!({"id":"","label":"默认","description":"跟随默认速度"})];
    for tier in row["serviceTiers"].as_array().into_iter().flatten() {
        if let Some(id) = identifier(&tier["id"]) {
            speeds.push(json!({"id":id,"label":tier["name"].as_str().unwrap_or(id),"description":tier["description"].as_str().unwrap_or("")}));
        }
    }
    if speeds.len() == 1
        && row["additionalSpeedTiers"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("fast")))
    {
        speeds.push(json!({"id":"fast","label":"快速","description":""}));
    }
    Some(
        json!({"id":id,"label":row["displayName"].as_str().unwrap_or(id),"defaultEffort":row["defaultReasoningEffort"].as_str().unwrap_or(""),
        "efforts":efforts,"speeds":speeds,"supportsImages":images::supported(row)}),
    )
}

impl Server {
    pub fn options(&self, current: &Value, supports: bool) -> Value {
        let mut result = images::settings(current, supports);
        let mut models = self
            .models
            .iter()
            .flatten()
            .filter(|r| r["hidden"] != true || r["model"] == current["model"])
            .filter_map(option)
            .collect::<Vec<_>>();
        if !models.iter().any(|m| m["id"] == current["model"]) && result["models"][0].is_object() {
            models.push(result["models"][0].take());
        }
        models.sort_by_key(|m| m["id"] != current["model"]);
        result["models"] = Value::Array(models);
        result
    }

    /// 选择仅允许模型、强度、速度和计划模式；不能通过手机传入沙箱、审查人或开发者指令。
    fn choices(&self, id: &str, changes: &Value, params: &mut Value) -> Result<bool> {
        let s = &self.sessions[id];
        if !only(changes, &["model", "effort", "serviceTier", "mode"])
            || changes
                .as_object()
                .is_none_or(|o| o.is_empty() || o.values().any(|v| !v.is_string()))
        {
            return Err(BAD);
        }
        let catalog = self.options(&s.settings, s.supports_images);
        let model = changes.get("model").unwrap_or(&s.settings["model"]);
        let row = catalog["models"]
            .as_array()
            .and_then(|list| list.iter().find(|m| m["id"] == *model))
            .ok_or(BAD)?;
        let changed = *model != s.settings["model"];
        let effort = changes.get("effort").unwrap_or(if changed {
            &row["defaultEffort"]
        } else {
            &s.settings["effort"]
        });
        if changes.get("effort").is_some()
            && (changed || *effort != s.settings["effort"])
            && !row["efforts"]
                .as_array()
                .is_some_and(|v| v.contains(effort))
        {
            return Err(BAD);
        }
        if changed || changes.get("model").is_some() {
            params["model"] = model.clone();
        }
        if changes.get("effort").is_some() || changed && identifier(effort).is_some() {
            params["effort"] = effort.clone();
        }
        if let Some(tier) = changes.get("serviceTier") {
            if *tier != ""
                && !row["speeds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v["id"] == *tier))
            {
                return Err(BAD);
            }
            params["serviceTier"] = if *tier == "" {
                Value::Null
            } else {
                tier.clone()
            };
        }
        if changes.get("mode").is_some() || s.settings["mode"] == "plan" {
            let mode = changes.get("mode").unwrap_or(&s.settings["mode"]);
            if !matches!(mode.as_str(), Some("plan" | "default")) {
                return Err(BAD);
            }
            params["collaborationMode"] = json!({"mode":mode,"settings":{"model":model,"reasoning_effort":identifier(effort),"developer_instructions":null}});
        }
        Ok(row["supportsImages"] == true)
    }

    pub async fn settings_update(&mut self, id: &str, changes: &Value) -> Result<Value> {
        let mut params = json!({"threadId":id});
        let supports = self.choices(id, changes, &mut params)?;
        if let Some(turn) = self.sessions[id].current() {
            if changes.get("mode").is_some() {
                return Err(IN_USE);
            }
            params["turnId"] = json!(turn);
            params.as_object_mut().unwrap().remove("collaborationMode");
            self.call("turn/settings/update", params).await?;
        } else {
            self.call("thread/settings/update", params).await?;
        }
        let s = self.sessions.get_mut(id).ok_or(UNKNOWN)?;
        for (key, val) in changes.as_object().ok_or(BAD)? {
            s.settings[key] = val.clone();
        }
        s.dirty = true;
        s.supports_images = supports;
        let mut result = self.options(&self.sessions[id].settings, supports);
        result["ok"] = json!(true);
        Ok(result)
    }

    fn input(&self, id: &str, p: &Value, key: &str) -> Result<Value> {
        let mut params = json!({"threadId":id,"clientUserMessageId":key});
        let images = if let Some(c) = p
            .get("choices")
            .filter(|v| v.get("permissionMode").is_some())
        {
            // 权限单独校验并在实际发送时重查，普通设置接口仍拒绝权限字段。
            let mut other = c.clone();
            let fields = other.as_object_mut().ok_or(BAD)?;
            for field in [
                "permissionMode",
                "permissionRevision",
                "confirmedFullAccess",
            ] {
                fields.remove(field);
            }
            if fields.is_empty() {
                self.sessions[id].supports_images
            } else {
                self.choices(id, &other, &mut params)?
            }
        } else if let Some(c) = p.get("choices") {
            self.choices(id, c, &mut params)?
        } else {
            self.sessions[id].supports_images
        };
        params["input"] = Value::Array(images::input(p, images)?);
        Ok(params)
    }

    async fn steer(
        &mut self,
        id: &str,
        p: &Value,
        turn: &Value,
        key: &str,
        device: &str,
    ) -> Result<()> {
        if self.sessions[id].current().is_none() || self.sessions[id].current() != turn.as_str() {
            return Err(error("STALE_TURN", "当前回合已经变化"));
        }
        if p.get("choices").is_some() {
            return Err(error(
                "BAD_SETTINGS",
                "同轮追加沿用当前任务设置，请清除本条选择或排队发送",
            ));
        }
        let mut params = self.input(id, p, key)?;
        self.references(id, p, &mut params).await?;
        self.sessions[id].attach(device, p, &mut params)?;
        params["expectedTurnId"] = turn.clone();
        let result = self.call("turn/steer", params).await?;
        if result["turnId"] != *turn {
            return Err(UNKNOWN);
        }
        Ok(())
    }

    pub async fn submit(&mut self, id: &str, r: &RelayRequest, work: PendingWork) -> Result<Value> {
        let p = &r.params;
        let key = &r.request_id;
        let s = &self.sessions[id];
        s.guard(r)?;
        let done = json!({"ok":true,"commandId":key});
        if r.method == "turn.steer" {
            if !only(
                p,
                &[
                    "threadId",
                    "expectedTurnId",
                    "text",
                    "images",
                    "attachments",
                    "choices",
                    "pluginIds",
                    "threadMentionIds",
                ],
            ) {
                return Err(BAD);
            }
            self.steer(id, p, &p["expectedTurnId"], key, &r.device_id)
                .await?;
            return Ok(done);
        }
        if r.method == "turn.send"
            && p.get("queueAction").is_some()
            && p["queueAction"] != "enqueue"
        {
            if !only(p, &["threadId", "queueAction", "queueId", "expectedTurnId"]) {
                return Err(BAD);
            }
            let i = s
                .queue
                .iter()
                .position(|q| q.id == p["queueId"] && q.device == r.device_id)
                .ok_or(error("STALE_QUEUE", "此消息已离开队列"))?;
            let q = &s.queue[i];
            match p["queueAction"].as_str() {
                Some("edit") => {
                    let mut draft = json!({"plugins":q.selection["plugins"],"threadMentions":q.selection["threadMentions"],"text":q.params["text"],"images":q.params["images"].as_array().cloned().unwrap_or_default(),"attachments":q.selection["attachments"]});
                    if let Some(c) = q.params.get("choices") {
                        draft["choices"] = c.clone();
                    }
                    let s = self.sessions.get_mut(id).ok_or(MISSING)?;
                    s.queue[i].state = "editing";
                    s.queue[i].work = None;
                    s.dirty = true;
                    return Ok(json!({"edited":true,"draft":draft,"queueId":p["queueId"]}));
                }
                Some("steer") if q.state == "queued" => {
                    let original = q.params.clone();
                    self.steer(id, &original, &p["expectedTurnId"], key, &r.device_id)
                        .await?;
                }
                Some("cancel") => {}
                _ => return Err(BAD),
            }
            let s = self.sessions.get_mut(id).ok_or(MISSING)?;
            s.queue.remove(i);
            s.dirty = true;
            return Ok(done);
        }
        let running = s.busy.is_some()
            || s.current().is_some()
            || !s.approvals.is_empty()
            || !s.questions.is_empty()
            || s.queue.iter().any(|q| q.state == "queued");
        let mut params = if r.method == "turn.retry" {
            let last = s.state["turns"]
                .as_array()
                .and_then(|a| a.last())
                .ok_or(BAD)?;
            if !only(p, &["threadId", "expectedTurnId"])
                || last["status"] != "failed"
                || last["turnId"] != p["expectedTurnId"]
            {
                return Err(error("STALE_TURN", "失败回合已变化"));
            }
            json!({"threadId":id,"input":[]})
        } else {
            if !only(
                p,
                &[
                    "threadId",
                    "text",
                    "images",
                    "attachments",
                    "queueAction",
                    "choices",
                    "pluginIds",
                    "threadMentionIds",
                ],
            ) {
                return Err(UNSUPPORTED);
            }
            self.input(id, p, key)?
        };
        if running && (p["queueAction"] != "enqueue" || s.needs_guard) {
            return Err(IN_USE);
        }
        let attachments = s.selected(&r.device_id, p)?;
        let mut selection = if r.method == "turn.retry" {
            json!({})
        } else {
            self.references(id, p, &mut params).await?
        };
        selection["attachments"] = json!(attachments);
        let s = &self.sessions[id];
        if running {
            if s.queue.len() >= 10 {
                return Err(BUSY);
            }
            let s = self.sessions.get_mut(id).ok_or(MISSING)?;
            if s.queue.iter().any(|q| q.id == *key) {
                return Err(BUSY);
            }
            s.queue.push(Queued {
                id: key.clone(),
                device: r.device_id.clone(),
                params: p.clone(),
                selection,
                state: "queued",
                work: Some(work),
                permission: s.permissions["revision"].clone(),
            });
            s.dirty = true;
            return Ok(json!({"ok":true,"queued":true,"queueId":key,"commandId":key}));
        }
        s.attach(&r.device_id, p, &mut params)?;
        let confirm_current =
            r.first_message_guard.is_some() && s.permissions["mode"] == "full-access";
        let reply = self
            .start_with_permissions(id, params, &p["choices"], &r.device_id, confirm_current)
            .await?;
        self.sessions
            .get_mut(id)
            .ok_or(UNKNOWN)?
            .started(&reply, work)?;
        Ok(done)
    }

    /// 仅在原实例仍持锁、权限未变化且前一回合成功后启动下一条。失败或中断保留草稿，绝不自动重试。
    pub async fn send_next(&mut self) -> Result<()> {
        let Some((id, i)) = self.sessions.iter().find_map(|(id, s)| {
            if s.observer.is_some()
                || s.busy.is_some()
                || s.current().is_some()
                || !s.approvals.is_empty()
                || !s.questions.is_empty()
            {
                return None;
            }
            s.queue
                .iter()
                .position(|q| q.state == "queued")
                .map(|i| (id.clone(), i))
        }) else {
            return Ok(());
        };
        let s = &self.sessions[&id];
        let item = &s.queue[i];
        let valid = s.state["turns"]
            .as_array()
            .and_then(|a| a.last())
            .is_some_and(|v| v["status"] == "completed")
            && item.permission == s.permissions["revision"];
        let result = if valid {
            match self.input(&id, &item.params, &item.id) {
                Ok(mut params) => {
                    let original = item.params.clone();
                    let device = item.device.clone();
                    match self.references(&id, &original, &mut params).await {
                        Ok(_) => match self.sessions[&id].attach(&device, &original, &mut params) {
                            Ok(()) => {
                                self.start_with_permissions(
                                    &id,
                                    params,
                                    &original["choices"],
                                    &device,
                                    false,
                                )
                                .await
                            }
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        } else {
            Err(IN_USE)
        };
        let s = self.sessions.get_mut(&id).ok_or(MISSING)?;
        s.dirty = true;
        match result {
            Ok(reply) => {
                let work = s.queue.remove(i).work.ok_or(UNKNOWN)?;
                s.started(&reply, work)?;
            }
            Err(LOST) => return Err(LOST),
            Err(_) => {
                for q in &mut s.queue {
                    if q.state == "queued" {
                        q.state = "paused";
                        q.work = None;
                    }
                }
                if valid {
                    s.queue[i].state = "failed";
                }
            }
        }
        Ok(())
    }
}
