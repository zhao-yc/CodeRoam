use super::*;

const UNAVAILABLE: ReplyError = error("PERMISSIONS_UNAVAILABLE", "无法核实电脑权限，请重新读取");
const DENIED: ReplyError = error("PERMISSION_NOT_ALLOWED", "电脑不允许所选权限");
const STALE: ReplyError = error("PERMISSIONS_CHANGED", "电脑权限已变化，请重新选择");
pub(super) const CONFIRM: ReplyError = error(
    "PERMISSION_CONFIRMATION_REQUIRED",
    "请在权限菜单确认完全访问后发送",
);

// 手机只能选择固定档位。沙箱、审批人和审批策略一律由桥接按当前项目能力生成。
struct Preset {
    mode: &'static str,
    profile: &'static str,
    sandbox: &'static str,
    policy: &'static str,
    reviewer: &'static str,
}

fn allowed(list: &Value, value: &str) -> bool {
    list.is_null()
        || list
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == value))
}

impl Preset {
    fn new(mode: &str, reviewer: &'static str) -> Result<Self> {
        let (mode, profile, sandbox) = match mode {
            "default" => ("default", ":workspace", "workspace-write"),
            "auto-review" => ("auto-review", ":workspace", "workspace-write"),
            "full-access" => ("full-access", ":danger-full-access", "danger-full-access"),
            "read-only" => ("read-only", ":read-only", "read-only"),
            _ => return Err(DENIED),
        };
        Ok(Self {
            mode,
            profile,
            sandbox,
            policy: if mode == "full-access" {
                "never"
            } else {
                "on-request"
            },
            reviewer: if mode == "auto-review" {
                reviewer
            } else {
                "user"
            },
        })
    }

    fn enabled(&self, config: &Value, requirements: &Value, profiles: &Value) -> bool {
        let restriction = &requirements["allowedPermissionProfiles"];
        let permitted = if restriction.is_object() {
            restriction[self.profile] == true
        } else {
            allowed(restriction, self.profile)
        };
        permitted
            && profiles.as_array().is_some_and(|a| {
                a.iter()
                    .any(|p| p["id"] == self.profile && p["allowed"] == true)
            })
            && allowed(&requirements["allowedApprovalPolicies"], self.policy)
            && allowed(&requirements["allowedApprovalsReviewers"], self.reviewer)
            && allowed(&requirements["allowedSandboxModes"], self.sandbox)
            && (self.mode != "auto-review"
                || (config["features"]["guardian_approval"] != false
                    && config["features.guardian_approval"] != false
                    && requirements["featureRequirements"]["guardian_approval"] != false))
    }

    fn apply(&self, params: &mut Value) {
        params["permissions"] = json!(self.profile);
        params["approvalPolicy"] = json!(self.policy);
        params["approvalsReviewer"] = json!(self.reviewer);
    }
}

// 项目配置可能省略由 CLI 动态决定的默认值，未确定的默认值不能当成已授权。
fn project_state(config: &Value) -> Value {
    let sandbox = match config["sandbox_mode"].as_str() {
        Some("workspace-write") => json!({"type":"workspaceWrite","networkAccess":false}),
        Some("read-only") => json!({"type":"readOnly","networkAccess":false}),
        Some("danger-full-access") => json!({"type":"dangerFullAccess"}),
        _ => Value::Null,
    };
    let mut state = conversation::permissions(&json!({
        "sandbox":sandbox,"approvalPolicy":config["approval_policy"],
        "approvalsReviewer":config["approvals_reviewer"],"activePermissionProfile":{"id":config["permissions"]}
    }));
    let workspace = &config["sandbox_workspace_write"];
    if workspace["network_access"] == true
        || workspace["writable_roots"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    {
        state["mode"] = json!("custom");
    } else if config["sandbox_mode"].is_null()
        || config["approval_policy"].is_null()
        || config["approvals_reviewer"].is_null()
    {
        state["mode"] = json!("desktop-default");
    }
    state
}

impl Conversation {
    /// 收到 CLI 的实际设置后才更新权限。档位相同但审批策略或沙箱改变也会让旧确认失效。
    pub(super) fn sync_permissions(&mut self, settings: &Value) {
        if settings.get("sandboxPolicy").is_none() && settings.get("approvalPolicy").is_none() {
            return;
        }
        let current = conversation::permissions(settings);
        if current != self.permissions {
            self.full_access_devices.clear();
            self.permissions = current;
            self.dirty = true;
        }
    }

    pub(super) fn check_selection(
        &self,
        mode: &Value,
        revision: &Value,
        confirmed: &Value,
    ) -> Result<()> {
        if !revision.is_string() || *revision != self.permissions["revision"] {
            return Err(STALE);
        }
        if !confirmed.is_null() && !confirmed.is_boolean() {
            return Err(BAD);
        }
        Preset::new(mode.as_str().ok_or(BAD)?, "auto_review")?;
        if mode == "full-access" && confirmed != true {
            return Err(CONFIRM);
        }
        Ok(())
    }
}

impl Server {
    /// 每次选择时在同一实例重新检查托管策略；不向手机返回配置、路径或自定义档案。
    async fn catalog(&mut self, cwd: &str) -> Result<(Value, Vec<Preset>)> {
        let config = self
            .call("config/read", json!({"cwd":cwd,"includeLayers":false}))
            .await?;
        let config = &config["config"];
        let policy = self.call("configRequirements/read", json!({})).await?;
        let req = policy
            .get("requirements")
            .filter(|v| v.is_null() || v.is_object())
            .ok_or(UNAVAILABLE)?;
        if !config.is_object() {
            return Err(UNAVAILABLE);
        }
        // 只收集内置档案的允许状态，忽略自定义档案的名称和说明。
        let mut profiles = vec![];
        let mut cursor = Value::Null;
        for _ in 0..20 {
            let page = self
                .call(
                    "permissionProfile/list",
                    json!({"cwd":cwd,"limit":100,"cursor":cursor}),
                )
                .await?;
            let rows = page["data"].as_array().ok_or(UNAVAILABLE)?;
            profiles.extend(
                rows.iter()
                    .filter(|p| {
                        matches!(
                            p["id"].as_str(),
                            Some(":workspace" | ":read-only" | ":danger-full-access")
                        )
                    })
                    .cloned(),
            );
            if page["nextCursor"].is_null() {
                break;
            }
            if !page["nextCursor"].is_string() || page["nextCursor"] == cursor {
                return Err(UNAVAILABLE);
            }
            cursor = page["nextCursor"].clone();
        }
        let profiles = Value::Array(profiles);
        let reviewers = &req["allowedApprovalsReviewers"];
        let reviewer = if allowed(reviewers, "guardian_subagent")
            && (config["approvals_reviewer"] == "guardian_subagent"
                || !allowed(reviewers, "auto_review"))
        {
            "guardian_subagent"
        } else {
            "auto_review"
        };
        let mut state = project_state(config);
        let mut options = vec![];
        let mut available = vec![];
        for mode in ["default", "auto-review", "full-access", "read-only"] {
            let preset = Preset::new(mode, reviewer)?;
            let enabled = preset.enabled(config, req, &profiles);
            options.push(json!({"id":mode,"enabled":enabled,"disabledReason":if enabled {""} else {"电脑配置或托管策略不允许此权限"}}));
            if enabled {
                available.push(preset);
            }
        }
        state["options"] = json!(options);
        Ok((state, available))
    }

    pub(super) async fn permission_options(
        &mut self,
        cwd: &str,
        id: Option<&str>,
    ) -> Result<Value> {
        let catalog = self.catalog(cwd).await;
        if let Some(id) = id {
            // 不支持档案查询的 CLI 仍可用原有受限权限完成首条发送。
            let mut result = self.sessions[id].permissions.clone();
            match catalog {
                Ok((options, _)) => result["options"] = options["options"].clone(),
                Err(UNSUPPORTED) => (),
                Err(e) => return Err(e),
            }
            return Ok(result);
        }
        Ok(catalog?.0)
    }

    async fn selected_preset(
        &mut self,
        id: &str,
        mode: &Value,
        revision: &Value,
        confirmed: &Value,
    ) -> Result<Preset> {
        self.sessions[id].check_selection(mode, revision, confirmed)?;
        let cwd = self.sessions[id].state["cwd"]
            .as_str()
            .ok_or(BAD)?
            .to_owned();
        let (_, available) = self.catalog(&cwd).await?;
        self.sessions[id].check_selection(mode, revision, confirmed)?;
        available.into_iter().find(|p| mode == p.mode).ok_or(DENIED)
    }

    /// 设置回执可能早于通知，等同一聊天的真实权限，不重发写请求。超时后禁止沿用旧权限。
    async fn confirm_permissions(&mut self, id: &str, mode: &str, device: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if self.sessions[id].permissions["mode"] == mode {
                if mode == "full-access" {
                    self.sessions
                        .get_mut(id)
                        .ok_or(MISSING)?
                        .full_access_devices
                        .insert(device.into());
                }
                return Ok(());
            }
            match self.consume_writer_frame(id, deadline).await {
                Ok(()) if tokio::time::Instant::now() < deadline => (),
                Err(LOST) => return Err(LOST),
                _ => break,
            }
        }
        let s = self.sessions.get_mut(id).ok_or(MISSING)?;
        s.permissions["mode"] = json!("unknown");
        s.full_access_devices.clear();
        s.dirty = true;
        Err(UNKNOWN)
    }

    pub(super) async fn change_permissions(
        &mut self,
        id: &str,
        p: &Value,
        device: &str,
    ) -> Result<Value> {
        let preset = self
            .selected_preset(
                id,
                &p["mode"],
                &p["expectedRevision"],
                &p["confirmedFullAccess"],
            )
            .await?;
        let active = self.sessions[id].current().map(str::to_owned);
        let mut params = json!({"threadId":id});
        preset.apply(&mut params);
        self.call("thread/settings/update", params).await?;
        self.confirm_permissions(id, preset.mode, device).await?;
        let mut state = self.sessions[id].permissions.clone();
        state["ok"] = json!(true);
        // 运行中只同步审批人；既有审批和这一轮沙箱不可追溯修改，也不能改到后来启动的轮次。
        if let Some(turn) = active.filter(|t| self.sessions[id].current() == Some(t.as_str())) {
            let response = self
                .call(
                    "turn/settings/update",
                    json!({"threadId":id,"turnId":turn,"approvalsReviewer":preset.reviewer}),
                )
                .await;
            match response {
                Err(LOST) => return Err(LOST),
                Ok(r) if r["status"] == "applied" => (),
                _ if self.sessions[id].current() == Some(&turn) => {
                    state["reviewerDeferred"] = json!(true)
                }
                _ => (),
            }
        }
        Ok(state)
    }

    /// 有选择时和消息一并交给 turn/start。排队消息在真正出队时再次查策略和版本。
    pub(super) async fn start_with_permissions(
        &mut self,
        id: &str,
        mut params: Value,
        choices: &Value,
        device: &str,
        confirm_current: bool,
    ) -> Result<Value> {
        let mode = if let Some(mode) = choices.get("permissionMode") {
            let preset = self
                .selected_preset(
                    id,
                    mode,
                    &choices["permissionRevision"],
                    &choices["confirmedFullAccess"],
                )
                .await?;
            preset.apply(&mut params);
            Some(preset.mode)
        } else if confirm_current {
            Some("full-access")
        } else {
            None
        };
        let reply = self.call("turn/start", params).await?;
        if let Some(mode) = mode {
            // 消息已经发送时，无论设置通知是否到达都不能让客户端重发消息。
            if self.confirm_permissions(id, mode, device).await == Err(LOST) {
                return Err(LOST);
            }
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_policy_and_profile_must_both_allow_selection() {
        let full = Preset::new("full-access", "auto_review").unwrap();
        let entries = json!([{"id":":danger-full-access","allowed":true}]);
        assert!(full.enabled(&json!({}), &Value::Null, &entries));
        for restriction in [
            json!({"allowedPermissionProfiles":{":danger-full-access":false}}),
            json!({"allowedPermissionProfiles":[":workspace"]}),
            json!({"allowedSandboxModes":["workspace-write"]}),
            json!({"allowedApprovalPolicies":["on-request"]}),
            json!({"allowedApprovalsReviewers":["auto_review"]}),
        ] {
            assert!(!full.enabled(&json!({}), &restriction, &entries));
        }
        assert!(!full.enabled(
            &json!({}),
            &Value::Null,
            &json!([{"id":":danger-full-access","allowed":false}])
        ));
        let auto = Preset::new("auto-review", "guardian_subagent").unwrap();
        let workspace = json!([{"id":":workspace","allowed":true}]);
        assert!(!auto.enabled(
            &json!({"features":{"guardian_approval":false}}),
            &Value::Null,
            &workspace
        ));
        assert!(auto.enabled(
            &json!({}),
            &json!({"allowedApprovalsReviewers":["guardian_subagent"]}),
            &workspace
        ));
        assert!(Preset::new("custom", "user").is_err());
    }

    #[test]
    fn actual_settings_invalidate_old_confirmations() {
        let mut s = Conversation::new(
            &json!({"thread":{"id":Uuid::new_v4().to_string(),"cwd":"/example"}}),
        )
        .unwrap();
        let full = json!({"sandboxPolicy":{"type":"dangerFullAccess"},"activePermissionProfile":{"id":":danger-full-access"},"approvalPolicy":"never","approvalsReviewer":"user"});
        s.sync_permissions(&full);
        assert_eq!(s.permissions["mode"], "full-access");
        let revision = s.permissions["revision"].clone();
        assert_eq!(
            s.check_selection(&json!("full-access"), &revision, &json!(false)),
            Err(CONFIRM)
        );
        s.full_access_devices.insert("phone".into());
        s.sync_permissions(&full);
        assert!(s.full_access_devices.contains("phone"));
        s.sync_permissions(&json!({"sandboxPolicy":{"type":"workspaceWrite","networkAccess":false},"approvalPolicy":"on-request","approvalsReviewer":"user"}));
        assert!(s.full_access_devices.is_empty());
        assert_eq!(
            s.check_selection(&json!("full-access"), &revision, &json!(true)),
            Err(STALE)
        );
        assert_eq!(s.permissions["mode"], "default");
    }
}
