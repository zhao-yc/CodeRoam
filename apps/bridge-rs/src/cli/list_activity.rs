use super::*;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Watch {
    next: Option<Instant>,
    last: Value,
}

impl Watch {
    pub fn due(&self) -> bool {
        self.next.is_none_or(|next| Instant::now() >= next)
    }

    pub fn defer(&mut self) {
        self.next = Some(Instant::now() + Duration::from_secs(2));
    }

    /// 只比较手机能看到的行，忽略每次读取都会变化的版本号。
    pub fn changed(&mut self, rows: &Value) -> bool {
        if self.last == *rows {
            return false;
        }
        self.last = rows.clone();
        true
    }
}

/// 文件本身可在退出后留存。只确认已有的独占写锁，不新建锁文件或申请会话写入权。
pub(super) fn has_writer(dir: &Path, id: &str) -> bool {
    let path = dir.join(format!("{id}.lock"));
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

/// CLI 的 notLoaded 只表示本进程未加载。只查当前账号本页已返回的编号，
/// 先取末轮再判断状态，避免把崩溃遗留的旧轮次当成运行中。缺索引时保留原始列表。
pub(super) fn enrich(home: &Path, rows: &mut [Value], sessions: &HashMap<String, Conversation>) {
    let locks = home.join("thread-writer-locks");
    if !locks.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(db) = crate::thread_index::open_readonly(
        &home.join("thread_history_1.sqlite"),
        Duration::from_millis(30),
    ) else {
        return;
    };
    let Ok(tx) = db.unchecked_transaction() else {
        return;
    };
    let Ok(mut latest) = tx.prepare(
        "SELECT turn_id FROM (
            SELECT turn_id,status,started_at,completed_at,duration_ms,error_json
            FROM thread_turns WHERE thread_id=?1 ORDER BY rollout_ordinal DESC LIMIT 1
        ) WHERE status='inProgress' AND started_at IS NOT NULL
            AND completed_at IS NULL AND duration_ms IS NULL AND error_json IS NULL",
    ) else {
        return;
    };
    for row in rows {
        let Ok(id) = thread_id(&row["id"]) else {
            continue;
        };
        if sessions.contains_key(id) {
            continue;
        }
        let Ok(turn) = latest.query_row([id], |r| r.get::<_, String>(0)) else {
            continue;
        };
        if !turn.trim().is_empty() && turn.len() <= 200 && has_writer(&locks, id) {
            row["status"] = json!("active");
            row["activeTurnId"] = json!(turn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_watch_compares_rows_and_tracks_turn_changes() {
        let mut watch = Watch::default();
        let rows = json!([{"status":"active","activeTurnId":"first"}]);
        assert!(watch.due());
        assert!(watch.changed(&rows));
        watch.defer();
        assert!(!watch.due());
        assert!(!watch.changed(&rows));
        assert!(watch.changed(&json!([{"status":"active","activeTurnId":"second"}])));
        assert!(watch.changed(&json!([{}])));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn list_needs_latest_unfinished_turn_and_live_writer_in_same_home() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let locks = home.join("thread-writer-locks");
        fs::create_dir(&locks).unwrap();
        let id = Uuid::new_v4().to_string();
        let file = fs::File::create(locks.join(format!("{id}.lock"))).unwrap();
        let read = || {
            let mut rows = [json!({"id":id})];
            enrich(home, &mut rows, &HashMap::new());
            rows[0].clone()
        };
        assert!(read()["status"].is_null());
        let db = rusqlite::Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE thread_turns(thread_id,rollout_ordinal,turn_id,status,started_at,completed_at,duration_ms,error_json,PRIMARY KEY(thread_id,rollout_ordinal))").unwrap();
        db.execute(
            "INSERT INTO thread_turns VALUES (?1,1,'first','inProgress',10,NULL,NULL,NULL)",
            [&id],
        )
        .unwrap();
        assert!(read()["status"].is_null());
        file.lock().unwrap();
        assert_eq!(
            read(),
            json!({"id":id,"status":"active","activeTurnId":"first"})
        );
        db.execute(
            "INSERT INTO thread_turns VALUES (?1,2,'second','completed',20,21,1000,NULL)",
            [&id],
        )
        .unwrap();
        assert!(read()["status"].is_null());
        for status in ["interrupted", "failed", "completed"] {
            db.execute("UPDATE thread_turns SET status=?1,completed_at=NULL,duration_ms=NULL WHERE rollout_ordinal=2",[status]).unwrap();
            assert!(read()["status"].is_null());
        }
        db.execute_batch(
            "UPDATE thread_turns SET status='inProgress',error_json='{}' WHERE rollout_ordinal=2",
        )
        .unwrap();
        assert!(read()["status"].is_null());
        db.execute_batch("UPDATE thread_turns SET error_json=NULL WHERE rollout_ordinal=2")
            .unwrap();
        assert_eq!(read()["activeTurnId"], "second");
        drop(file);
        assert!(read()["status"].is_null());
    }
}
