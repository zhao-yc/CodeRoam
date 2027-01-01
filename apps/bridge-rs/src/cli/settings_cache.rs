use crate::paired::SettingsCache;
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs, io,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

type Stamp = Vec<Option<(SystemTime, u64)>>;

/// 只检查配置的元数据。无法核对时禁用命中，新建、修改或删除项目配置均会令缓存失效。
pub(super) fn stamp(home: &Path, cwd: &Path) -> Option<Stamp> {
    std::iter::once(home.join("config.toml"))
        .chain(cwd.ancestors().map(|p| p.join(".codex/config.toml")))
        .map(|path| match fs::metadata(path) {
            Ok(m) => Some(Some((m.modified().ok()?, m.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
            _ => None,
        })
        .collect()
}

struct Entry {
    cwd: String,
    stamp: Stamp,
    since: Instant,
    value: Value,
}

/// 每个 CLI 实例仅复用新聊天表单的默认显示值，权限、项目归属和实际创建仍实时核对。
pub(super) struct Defaults {
    ttl: Duration,
    limit: usize,
    entries: VecDeque<Entry>,
}

impl Defaults {
    pub fn new(options: Option<&SettingsCache>) -> Self {
        Self {
            ttl: Duration::from_millis(
                options
                    .and_then(|o| o.ttl_ms)
                    .unwrap_or(7_200_000)
                    .min(86_400_000),
            ),
            limit: options.and_then(|o| o.max_entries).unwrap_or(64).min(512),
            entries: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn get(&mut self, cwd: &str, stamp: &Option<Stamp>) -> Option<Value> {
        let index = self.entries.iter().position(|e| e.cwd == cwd)?;
        let entry = self.entries.remove(index)?;
        if entry.since.elapsed() >= self.ttl || &entry.stamp != stamp.as_ref()? {
            return None;
        }
        let result = entry.value.clone();
        self.entries.push_back(entry);
        Some(result)
    }

    pub fn insert(&mut self, cwd: String, stamp: Option<Stamp>, value: Value) {
        let Some(stamp) = stamp else { return };
        if self.limit == 0 || self.ttl.is_zero() {
            return;
        }
        if self.entries.len() >= self.limit {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            cwd,
            stamp,
            since: Instant::now(),
            value,
        });
    }
}

#[test]
fn settings_expire_and_evict_least_recent() {
    let mut cache = Defaults::new(Some(&SettingsCache {
        ttl_ms: None,
        max_entries: Some(2),
    }));
    let stamp = Some(vec![None]);
    for name in ["first", "second"] {
        cache.insert(name.into(), stamp.clone(), Value::Bool(true));
    }
    assert!(cache.get("first", &stamp).is_some());
    cache.insert("third".into(), stamp.clone(), Value::Bool(true));
    assert!(cache.get("second", &stamp).is_none());
    assert!(cache.get("first", &Some(vec![None, None])).is_none());
    cache.ttl = Duration::ZERO;
    assert!(cache.get("third", &stamp).is_none());
}
