use crate::{request_fingerprint::request_fingerprint, runtime_lock::RuntimeLock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fmt, path::Path, time::Duration};

#[derive(Debug, Eq, PartialEq)]
pub enum JournalError {
    LockUnavailable,
    DatabaseUnavailable,
    RequestIdReused,
    OutcomeUnknown,
    InvalidReceipt,
}

impl JournalError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::LockUnavailable => "BRIDGE_LOCK_UNAVAILABLE",
            Self::DatabaseUnavailable => "JOURNAL_UNAVAILABLE",
            Self::RequestIdReused => "REQUEST_ID_REUSED",
            Self::OutcomeUnknown => "OUTCOME_UNKNOWN",
            Self::InvalidReceipt => "JOURNAL_RECEIPT_INVALID",
        }
    }
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LockUnavailable => "不能取得桥接运行锁",
            Self::DatabaseUnavailable => "无法读取或保存桥接操作账本",
            Self::RequestIdReused => "同一请求编号不能用于不同操作",
            Self::OutcomeUnknown => "操作已经提交，正在核对执行结果，请勿重新发送",
            Self::InvalidReceipt => "桥接操作回执格式无效",
        })
    }
}

impl std::error::Error for JournalError {}

impl From<rusqlite::Error> for JournalError {
    fn from(_: rusqlite::Error) -> Self {
        Self::DatabaseUnavailable
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandError {
    pub code: String,
    pub message: String,
    pub outcome_unknown: bool,
}

#[derive(Debug, PartialEq)]
pub enum PriorResult {
    Success(Value),
    Failed(CommandError),
}

#[derive(Debug, PartialEq)]
pub enum Reservation {
    Proceed(CommandPermit),
    Replay(PriorResult),
}

#[derive(Debug, PartialEq)]
pub struct CommandPermit {
    device_id: String,
    command_id: String,
    fingerprint: String,
}

pub struct Journal {
    // 先释放数据库连接，再释放运行锁。
    db: Connection,
    _lock: RuntimeLock,
}

impl Journal {
    /// 只打开 CodeRoam 自有账本。先取得与旧版共用的运行锁，再恢复未完成回执。
    pub async fn open(data_directory: &Path) -> Result<Self, JournalError> {
        let lock = RuntimeLock::acquire(data_directory)
            .await
            .map_err(|_| JournalError::LockUnavailable)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let db = Connection::open_with_flags(lock.journal(), flags)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS commands (
               device_id TEXT NOT NULL, command_id TEXT NOT NULL, fingerprint TEXT NOT NULL,
               state TEXT NOT NULL, payload TEXT, PRIMARY KEY (device_id, command_id)
             );
             UPDATE commands SET state='unknown' WHERE state='pending';
             COMMIT;",
        )?;
        Ok(Self { db, _lock: lock })
    }

    /// 先持久化操作占位，再允许调用桌面。旧回执按设备和指纹匹配，未知状态不再执行。
    pub fn reserve(
        &mut self,
        device_id: &str,
        command_id: &str,
        method: &str,
        parameters: &Value,
    ) -> Result<Reservation, JournalError> {
        let fingerprint = request_fingerprint(method, parameters);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prior = tx.query_row(
            "SELECT fingerprint,state,payload FROM commands WHERE device_id=?1 AND command_id=?2",
            params![device_id, command_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional()?;
        if let Some((original, state, payload)) = prior {
            if original != fingerprint {
                return Err(JournalError::RequestIdReused);
            }
            if state != "done" {
                return Err(JournalError::OutcomeUnknown);
            }
            let payload: Value =
                serde_json::from_str(payload.as_deref().ok_or(JournalError::InvalidReceipt)?)
                    .map_err(|_| JournalError::InvalidReceipt)?;
            let result = if let Some(error) = payload.get("error") {
                PriorResult::Failed(
                    serde_json::from_value(error.clone())
                        .map_err(|_| JournalError::InvalidReceipt)?,
                )
            } else {
                PriorResult::Success(
                    payload
                        .get("result")
                        .cloned()
                        .ok_or(JournalError::InvalidReceipt)?,
                )
            };
            return Ok(Reservation::Replay(result));
        }
        tx.execute(
            "INSERT INTO commands (device_id,command_id,fingerprint,state) VALUES (?1,?2,?3,'pending')",
            params![device_id, command_id, fingerprint],
        )?;
        tx.commit()?;
        Ok(Reservation::Proceed(CommandPermit {
            device_id: device_id.to_owned(),
            command_id: command_id.to_owned(),
            fingerprint,
        }))
    }

    pub fn checkpoint(
        &mut self,
        permit: &CommandPermit,
        result: Value,
    ) -> Result<(), JournalError> {
        self.store(permit, "pending", json!({ "result": result }))
    }

    /// 查询已鉴权设备的原命令回执。只读取账本，不会重新派发操作。
    pub fn status(&self, device: &str, command: &str) -> Result<Value, JournalError> {
        let row = self
            .db
            .query_row(
                "SELECT state,payload FROM commands WHERE device_id=?1 AND command_id=?2",
                params![device, command],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((state, raw)) = row else {
            return Ok(json!({"state":"not_found"}));
        };
        let mut value: Value = match raw {
            Some(payload) => {
                serde_json::from_str(&payload).map_err(|_| JournalError::InvalidReceipt)?
            }
            None => json!({}),
        };
        let result = value.as_object_mut().ok_or(JournalError::InvalidReceipt)?;
        result.insert("state".into(), json!(state));
        Ok(value)
    }

    pub fn complete(&mut self, permit: CommandPermit, result: Value) -> Result<(), JournalError> {
        self.store(&permit, "done", json!({ "result": result }))
    }

    /// 断线或超时保留已获知的部分结果。新进程不能以失败为由重发本次操作。
    pub fn fail(
        &mut self,
        permit: CommandPermit,
        mut error: CommandError,
    ) -> Result<(), JournalError> {
        let state = if error.outcome_unknown {
            error.code = "OUTCOME_UNKNOWN".into();
            error.message = "连接中断，操作结果需要核对".into();
            "unknown"
        } else {
            "done"
        };
        let previous: Option<String> = self.db.query_row(
            "SELECT payload FROM commands WHERE device_id=?1 AND command_id=?2 AND fingerprint=?3 AND state='pending'",
            params![permit.device_id, permit.command_id, permit.fingerprint],
            |row| row.get(0),
        )?;
        let mut payload = match previous {
            Some(text) => serde_json::from_str(&text).map_err(|_| JournalError::InvalidReceipt)?,
            None => json!({}),
        };
        let fields = payload
            .as_object_mut()
            .ok_or(JournalError::InvalidReceipt)?;
        fields.insert(
            "error".into(),
            serde_json::to_value(error).map_err(|_| JournalError::InvalidReceipt)?,
        );
        self.store(&permit, state, payload)
    }

    fn store(
        &mut self,
        permit: &CommandPermit,
        state: &str,
        payload: Value,
    ) -> Result<(), JournalError> {
        let affected = self.db.execute(
            "UPDATE commands SET state=?1,payload=?2 WHERE device_id=?3 AND command_id=?4 AND fingerprint=?5 AND state='pending'",
            params![state, payload.to_string(), permit.device_id, permit.command_id, permit.fingerprint],
        )?;
        if affected != 1 {
            return Err(JournalError::OutcomeUnknown);
        }
        Ok(())
    }
}
