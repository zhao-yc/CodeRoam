use crate::{
    discovery::{DesktopInstance, Discovery},
    instance_registry::InstanceRegistry,
    relay::{InstanceStatus, RelayConnection, RelayError, RelayRequest, ReplyError},
    runtime_lock::RuntimeLock,
    thread_index::{self, ListOptions, MentionOptions},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    io,
    path::Path,
    time::Duration,
};
use tokio::time::{MissedTickBehavior, interval, timeout};
use uuid::Uuid;

const VERIFY_AND_READ_TIMEOUT: Duration = Duration::from_secs(12);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(10);
const OFFLINE: ReplyError = ReplyError {
    code: "INSTANCE_OFFLINE",
    message: "所选实例已离线，请重新选择设备",
};
const CHANGED: ReplyError = ReplyError {
    code: "INSTANCE_CHANGED",
    message: "实例已重启，请重新连接后核对原操作",
};
const UNVERIFIED: ReplyError = ReplyError {
    code: "INSTANCE_NOT_READY",
    message: "暂时无法核对所选实例的归属，请稍后重试",
};
const BAD_PARAMS: ReplyError = ReplyError {
    code: "BAD_PARAMS",
    message: "聊天读取参数无效",
};
const NOT_ALLOWED: ReplyError = ReplyError {
    code: "METHOD_NOT_ALLOWED",
    message: "此接口不支持通过电脑执行",
};

#[derive(Clone)]
pub(crate) struct Route {
    pub(crate) label: String,
    pub(crate) generation: String,
    pub(crate) desktop: DesktopInstance,
}

pub(crate) struct InstanceCatalog {
    registry: InstanceRegistry,
    discovery: Discovery,
    pub(crate) routes: BTreeMap<String, Route>,
}

impl InstanceCatalog {
    /// 调用方持有同一数据目录的运行锁。目录名仅用于本机匹配登记。
    pub(crate) fn open(
        data: &Path,
        host_id: &str,
        default_home: &Path,
        label: &str,
    ) -> io::Result<Self> {
        let registry = InstanceRegistry::open(data, host_id, default_home, label)?;
        Ok(Self {
            registry,
            discovery: Discovery::default(),
            routes: BTreeMap::new(),
        })
    }

    fn replace_routes(&mut self, rows: Vec<DesktopInstance>) -> io::Result<bool> {
        let mut rows = rows;
        // 保留旧版默认实例的选择顺序。普通实例优先，同类实例按建立时间区分。
        rows.sort_by_key(|row| (row.user_data().is_some(), row.started_at, row.pid));
        let mut refreshed: BTreeMap<String, Route> = BTreeMap::new();
        let mut duplicate_ids = HashSet::new();
        for row in rows {
            let identity = self.registry.identify(row.codex_home(), row.user_data())?;
            if duplicate_ids.contains(&identity.id) {
                continue;
            }
            if refreshed.remove(&identity.id).is_some() {
                duplicate_ids.insert(identity.id);
                continue;
            }
            let generation = self
                .routes
                .get(&identity.id)
                .filter(|known| known.desktop == row)
                .map(|known| known.generation.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            refreshed.insert(
                identity.id,
                Route {
                    label: identity.label,
                    generation,
                    desktop: row,
                },
            );
        }
        let changed = self.routes.len() != refreshed.len()
            || refreshed.iter().any(|(id, next)| {
                self.routes.get(id).is_none_or(|known| {
                    known.generation != next.generation || known.label != next.label
                })
            });
        self.routes = refreshed;
        Ok(changed)
    }

    pub(crate) async fn refresh(&mut self) -> io::Result<bool> {
        match self.discovery.scan().await {
            Ok(rows) => self.replace_routes(rows),
            // 探测失败后撤下原身份，避免继续把旧进程当成当前实例。
            Err(_) => {
                let changed = !self.routes.is_empty();
                self.routes.clear();
                Ok(changed)
            }
        }
    }
}

pub struct ThreadReader {
    catalog: InstanceCatalog,
    manifest_dirty: bool,
    _lock: RuntimeLock,
}

impl ThreadReader {
    /// 只同步 CodeRoam 自己的实例登记。Codex 的目录保持只读。
    pub async fn open(
        data: &Path,
        host_id: &str,
        default_home: &Path,
        label: &str,
    ) -> io::Result<Self> {
        let lock = RuntimeLock::acquire(data).await?;
        let catalog = InstanceCatalog::open(data, host_id, default_home, label)?;
        Ok(Self {
            catalog,
            manifest_dirty: true,
            _lock: lock,
        })
    }

    async fn refresh(&mut self) -> io::Result<()> {
        self.manifest_dirty |= self.catalog.refresh().await?;
        Ok(())
    }

    fn manifest(&self) -> Vec<InstanceStatus<'_>> {
        self.catalog
            .routes
            .iter()
            .map(|(id, route)| InstanceStatus {
                id,
                label: &route.label,
                generation: &route.generation,
                online: true,
            })
            .collect()
    }

    async fn publish(&mut self, relay: &mut RelayConnection) -> Result<(), RelayError> {
        if self.manifest_dirty {
            relay.publish_instances(&self.manifest()).await?;
            self.manifest_dirty = false;
        }
        Ok(())
    }

    fn select(&self, request: &RelayRequest) -> Result<Route, ReplyError> {
        let route = self.catalog.routes.get(&request.host_id).ok_or(OFFLINE)?;
        if request.generation.as_deref() != Some(route.generation.as_str())
            || request
                .expected_generation
                .as_ref()
                .is_some_and(|generation| generation != &route.generation)
        {
            return Err(CHANGED);
        }
        Ok(route.clone())
    }

    async fn reply(&mut self, request: &RelayRequest) -> Result<Value, ReplyError> {
        if !matches!(request.method.as_str(), "threads.list" | "threads.mentions") {
            return Err(NOT_ALLOWED);
        }
        // 先校验进入时的路由，再从系统事实更新一轮，不能因碰到同名目录而落到其他实例。
        let original = self.select(request)?;
        self.refresh().await.map_err(|_| UNVERIFIED)?;
        let current = self.select(request)?;
        if current.desktop != original.desktop {
            return Err(CHANGED);
        }
        let home = current.desktop.codex_home().to_owned();
        let method = request.method.clone();
        let params = request.params.clone();
        let result = tokio::task::spawn_blocking(move || read(&home, &method, params))
            .await
            .map_err(|_| UNVERIFIED)?;
        // SQLite 分页可能在休眠、断开或 PID 更替期间完成，只有同一代次仍在时才返回。
        self.refresh().await.map_err(|_| UNVERIFIED)?;
        if self.select(request)?.desktop != original.desktop {
            return Err(CHANGED);
        }
        result
    }

    /// 用已有中转协议执行只读列表请求，停止或失去所有者后关闭连接。
    pub async fn serve(
        mut self,
        mut relay: RelayConnection,
        stop: impl Future<Output = ()>,
    ) -> Result<(), RelayError> {
        let mut refresh = interval(DISCOVERY_INTERVAL);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::pin!(stop);
        let result = async {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop => return Ok(()),
                    _ = refresh.tick() => {
                        tokio::select! {
                            biased;
                            _ = &mut stop => return Ok(()),
                            outcome = self.refresh() => outcome.map_err(|_| RelayError::Unavailable)?,
                        };
                        self.publish(&mut relay).await?;
                    }
                    request = relay.next_request() => {
                        let Some(request) = request? else { return Ok(()) };
                        let result = tokio::select! {
                            biased;
                            _ = &mut stop => return Ok(()),
                            result = timeout(VERIFY_AND_READ_TIMEOUT, self.reply(&request)) =>
                                result.unwrap_or(Err(UNVERIFIED)),
                        };
                        relay.respond(&request, result).await?;
                        self.publish(&mut relay).await?;
                    }
                }
            }
        }.await;
        relay.close().await;
        result
    }
}

pub(crate) fn read(home: &Path, method: &str, params: Value) -> Result<Value, ReplyError> {
    let index_error = |error: thread_index::IndexError| ReplyError {
        code: error.code(),
        message: match error {
            thread_index::IndexError::BadParams => BAD_PARAMS.message,
            thread_index::IndexError::NotFound => "未找到 Codex 聊天索引，请先打开桌面客户端",
            thread_index::IndexError::Unavailable => "聊天索引暂时不可用",
        },
    };
    match method {
        "threads.list" => {
            let options: ListOptions = serde_json::from_value(params).map_err(|_| BAD_PARAMS)?;
            let threads = thread_index::list_threads(home, &options).map_err(index_error)?;
            let mut result = json!({ "threads": threads });
            if options.archived {
                result["archived"] = Value::Bool(true);
            }
            Ok(result)
        }
        "threads.mentions" => {
            if params.get("excludeThreadId").is_some_and(Value::is_null) {
                return Err(BAD_PARAMS);
            }
            let options: MentionOptions = serde_json::from_value(params).map_err(|_| BAD_PARAMS)?;
            let mentions = thread_index::list_mentions(home, &options).map_err(index_error)?;
            serde_json::to_value(mentions).map_err(|_| UNVERIFIED)
        }
        _ => Err(NOT_ALLOWED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn desktop(pid: u32, home: PathBuf, user_data: Option<PathBuf>) -> DesktopInstance {
        DesktopInstance {
            pid,
            started_at: u64::from(pid),
            executable: home.join("test"),
            codex_home: home,
            user_data,
            native_pipe: format!("test-{pid}"),
            ipc_socket_path: None,
            port: None,
            sole_ipc: false,
        }
    }

    #[tokio::test]
    async fn only_current_instance_routes_and_fails_closed_on_duplicate_identity() {
        let dir = std::env::temp_dir().join(format!("coderoam-read-routing-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let home = dir.join("home");
        let default = desktop(1, home.clone(), None);
        let second = desktop(2, home.clone(), Some(dir.join("profile")));
        let mut reader = ThreadReader::open(&dir, "test-host", &home, "测试电脑")
            .await
            .unwrap();
        reader
            .catalog
            .replace_routes(vec![second.clone(), default.clone()])
            .unwrap();
        assert_eq!(reader.manifest().len(), 2);
        let old = reader.catalog.routes["test-host"].generation.clone();
        let mut request = RelayRequest {
            first_message_guard: None,
            v: 1,
            request_id: "synthetic-request-001".into(),
            transport_id: Uuid::new_v4().to_string(),
            device_id: "test-phone".into(),
            host_id: "test-host".into(),
            generation: Some(old.clone()),
            expected_generation: Some("superseded".into()),
            method: "threads.list".into(),
            params: json!({}),
        };
        assert_eq!(reader.select(&request).err(), Some(CHANGED));
        request.expected_generation = None;
        assert_eq!(reader.select(&request).unwrap().desktop.pid, 1);
        request.generation = None;
        assert_eq!(reader.select(&request).err(), Some(CHANGED));
        request.generation = Some(old);
        reader
            .catalog
            .replace_routes(vec![
                default.clone(),
                second.clone(),
                desktop(3, home.clone(), None),
            ])
            .unwrap();
        assert_eq!(reader.manifest().len(), 1);
        assert_eq!(reader.select(&request).err(), Some(OFFLINE));
        reader
            .catalog
            .replace_routes(vec![desktop(4, home, None), second])
            .unwrap();
        assert_eq!(reader.select(&request).err(), Some(CHANGED));
        drop(reader);
        fs::remove_file(dir.join("instances.json")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
