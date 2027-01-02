use super::*;
use std::{env, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    time::{Instant, timeout, timeout_at},
};

pub(super) struct Server {
    pub home: PathBuf,
    child: Child,
    stdin: ChildStdin,
    pub frames: mpsc::Receiver<Value>,
    next: u64,
    pub(super) models: Option<Vec<Value>>,
    pub sessions: HashMap<String, Conversation>,
    pub broken: bool,
}

impl Server {
    pub async fn start(executable: &Path, home: &Path) -> Result<Self> {
        let mut command = Command::new(executable);
        command
            .args(["app-server", "--listen", "stdio://"])
            .current_dir(home)
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, _) in env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if ["CODEROAM_", "CODEX_MOBILE_", "CODEX_BRIDGE_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                || matches!(name.as_str(), "CODEX_THREAD_ID" | "CODEX_SESSION_ID")
            {
                command.env_remove(key);
            }
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command.spawn().map_err(|_| LOST)?;
        let stdin = child.stdin.take().ok_or(LOST)?;
        let mut reader = BufReader::new(child.stdout.take().ok_or(LOST)?);
        let (tx, frames) = mpsc::channel(32);
        // 单独持有半帧。主循环切换到手机请求时不能丢掉已读取的半行或半个汉字。
        tokio::spawn(async move {
            const MAX: u64 = 32 * 1024 * 1024;
            loop {
                let mut line = vec![];
                if (&mut reader)
                    .take(MAX + 1)
                    .read_until(b'\n', &mut line)
                    .await
                    .is_err()
                    || line.last() != Some(&b'\n')
                    || line.len() as u64 > MAX
                {
                    break;
                }
                let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                    break;
                };
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            home: home.to_owned(),
            child,
            stdin,
            frames,
            next: 0,
            models: None,
            sessions: HashMap::new(),
            broken: false,
        };
        let hello=server.call("initialize",json!({"capabilities":{"experimentalApi":true},"clientInfo":{"name":"coderoam_cli","title":"CodeRoam CLI","version":env!("CARGO_PKG_VERSION")}})).await?;
        if !hello["userAgent"].is_string()
            || !hello["codexHome"]
                .as_str()
                .is_some_and(|s| config::same(Path::new(s), home))
        {
            return Err(LOST);
        }
        server
            .write(json!({"method":"initialized","params":{}}))
            .await?;
        Ok(server)
    }

    /// 模型目录只在当前实例的 CLI 进程内复用。旧版不提供目录时仍可使用已配置的模型。
    pub async fn model(&mut self, model: &Value) -> Result<Value> {
        if self.models.is_none() {
            let rows = match self.call("model/list", json!({})).await {
                Ok(mut response) => response["data"].take(),
                Err(UNSUPPORTED) => json!([]),
                Err(e) if e.code == "CLI_REJECTED" => return Ok(Value::Null),
                Err(e) => return Err(e),
            };
            if let Value::Array(rows) = rows {
                self.models = Some(rows);
            }
        }
        Ok(self
            .models
            .iter()
            .flatten()
            .find(|row| {
                if model.is_string() {
                    row["model"] == *model || row["id"] == *model
                } else {
                    row["isDefault"] == true
                }
            })
            .cloned()
            .unwrap_or_default())
    }

    pub async fn close(mut self) {
        let _ = self.stdin.shutdown().await;
        drop(self.stdin);
        if timeout(Duration::from_millis(800), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    async fn write(&mut self, frame: Value) -> Result<()> {
        let mut line = frame.to_string();
        line.push('\n');
        if !matches!(
            timeout(
                Duration::from_secs(2),
                self.stdin.write_all(line.as_bytes())
            )
            .await,
            Ok(Ok(()))
        ) {
            self.broken = true;
            return Err(LOST);
        }
        Ok(())
    }

    pub async fn consume(&mut self, f: &Value) -> Result<()> {
        let Some(method) = f["method"].as_str() else {
            return Ok(());
        };
        let p = &f["params"];
        let session = p["threadId"]
            .as_str()
            .and_then(|id| self.sessions.get_mut(id))
            .filter(|s| s.observer.is_none());
        if !f["id"].is_null() {
            if !session.is_some_and(|s| s.approval(f) || s.question(f)) {
                self.write(
                    json!({"id":f["id"],"error":{"code":-32601,"message":"不支持此 CLI 请求"}}),
                )
                .await?;
            }
        } else if let Some(session) = session {
            session.notify(method, p)?;
        }
        Ok(())
    }

    async fn next_frame(&mut self, deadline: Instant) -> Result<Value> {
        match timeout_at(deadline, self.frames.recv()).await {
            Ok(Some(f)) => Ok(f),
            _ => {
                self.broken = true;
                Err(LOST)
            }
        }
    }

    /// 在每个用户目录内串行提交 RPC。服务端请求和客户端回执可以使用相同编号。
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.write(json!({"id":id,"method":method,"params":params}))
            .await?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let f = self.next_frame(deadline).await?;
            if !f["method"].is_null() || f["id"] != id {
                self.consume(&f).await?;
                continue;
            }
            if let Some(err) = f.get("error") {
                if err["code"] == -32601 {
                    return Err(UNSUPPORTED);
                }
                let msg = err["message"].as_str().unwrap_or("").to_lowercase();
                if [
                    "active writer",
                    "already in use",
                    "already locked",
                    "exclusive lock",
                    "another client",
                ]
                .iter()
                .any(|v| msg.contains(v))
                {
                    return Err(IN_USE);
                }
                return Err(error(
                    "CLI_REJECTED",
                    "Codex CLI 拒绝了本次操作，请核对权限和聊天状态",
                ));
            }
            return f.get("result").cloned().ok_or(LOST);
        }
    }

    pub async fn approve(&mut self, id: &str, p: &Value) -> Result<()> {
        let s = self.sessions.get_mut(id).ok_or(MISSING)?;
        let key = identifier(&p["approvalId"]).ok_or(BAD)?;
        let stale = error("STALE_APPROVAL", "审批已处理或不属于当前回合");
        if s.current().is_none() || s.current() != p["turnId"].as_str() {
            return Err(stale);
        }
        let a = s.approvals.get_mut(key).ok_or(stale)?;
        if a.sent || a.turn != p["turnId"] {
            return Err(stale);
        }
        let mut decision = p["decision"].as_str().ok_or(BAD)?;
        if !matches!(decision, "accept" | "decline" | "cancel") {
            return Err(BAD);
        }
        if let Some(choices) = a.choices.as_array() {
            if decision == "decline" && !choices.contains(&json!("decline")) {
                decision = "cancel";
            }
            if !choices.contains(&json!(decision)) {
                return Err(BAD);
            }
        }
        a.sent = true;
        let raw = a.raw.clone();
        self.write(json!({"id":raw,"result":{"decision":decision}}))
            .await?;
        self.resolved(id, raw).await
    }

    pub async fn reply_question(&mut self, id: &str, p: &Value) -> Result<()> {
        let frame = self.sessions.get_mut(id).ok_or(MISSING)?.answer(p)?;
        let raw = frame["id"].clone();
        self.write(frame).await?;
        self.resolved(id, raw).await
    }

    async fn resolved(&mut self, id: &str, raw: Value) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let f = self.next_frame(deadline).await?;
            self.consume(&f).await?;
            if f["method"] == "serverRequest/resolved"
                && f["params"]["threadId"] == id
                && f["params"]["requestId"] == raw
            {
                return Ok(());
            }
            if !self.sessions[id].approvals.values().any(|a| a.raw == raw)
                && !self.sessions[id].questions.values().any(|q| q.raw == raw)
            {
                return Err(UNKNOWN);
            }
        }
    }
}
