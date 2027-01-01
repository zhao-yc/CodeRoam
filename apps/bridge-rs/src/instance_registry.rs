use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const MAX_REGISTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    home: String,
    #[serde(rename = "userData")]
    user_data: String,
    id: String,
    ordinal: u64,
}

#[derive(Serialize, Deserialize)]
struct SavedRegistry {
    version: u8,
    entries: Vec<Entry>,
}

pub struct InstanceIdentity {
    pub id: String,
    pub label: String,
}

/// 读写现有 instances.json 格式。目录只用于本机匹配，发送中转的身份沿用旧编号。
pub struct InstanceRegistry {
    file: PathBuf,
    host_id: String,
    default_home: String,
    label: String,
    saved: SavedRegistry,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "本机实例身份记录无效")
}

fn canonical(path: &Path) -> io::Result<String> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(part.as_os_str()),
        }
    }
    #[cfg(target_os = "macos")]
    let normalized = normalized.canonicalize().unwrap_or(normalized);
    let normalized = normalized.to_str().ok_or_else(invalid)?;
    if normalized.contains('\0') {
        return Err(invalid());
    }
    if cfg!(windows) {
        Ok(normalized.to_lowercase())
    } else {
        Ok(normalized.to_owned())
    }
}

fn read(file: &Path) -> io::Result<SavedRegistry> {
    match fs::symlink_metadata(file) {
        Ok(info) if !info.is_file() || info.len() > MAX_REGISTRY_BYTES as u64 => {
            return Err(invalid());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SavedRegistry {
                version: 1,
                entries: vec![],
            });
        }
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    fs::File::open(file)?
        .take((MAX_REGISTRY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REGISTRY_BYTES {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

impl InstanceRegistry {
    /// 调用方持有数据目录运行锁，整个桥接生命周期内只打开一份登记。
    pub fn open(
        directory: &Path,
        host_id: &str,
        default_home: &Path,
        label: &str,
    ) -> io::Result<Self> {
        if host_id.is_empty() || host_id.contains('~') {
            return Err(invalid());
        }
        let default_home = canonical(default_home)?;
        let file = directory.join("instances.json");
        let saved = read(&file)?;
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        if saved.version != 1 {
            return Err(invalid());
        }
        let child_prefix = format!("{host_id}~");
        for row in &saved.entries {
            let owns_id = row.id == host_id
                || row
                    .id
                    .strip_prefix(&child_prefix)
                    .is_some_and(|id| id.len() == 36 && Uuid::parse_str(id).is_ok());
            if !owns_id
                || !Path::new(&row.home).is_absolute()
                || row.user_data != "default" && !Path::new(&row.user_data).is_absolute()
                || row.ordinal == 0
                || row.ordinal > (1u64 << 53) - 1
                || row.home.contains('\0')
                || row.user_data.contains('\0')
                || !ids.insert(row.id.as_str())
                || !paths.insert((&row.home, &row.user_data))
            {
                return Err(invalid());
            }
        }
        Ok(Self {
            file,
            host_id: host_id.to_owned(),
            default_home,
            label: label.to_owned(),
            saved,
        })
    }

    /// 普通启动和同一 CODEX_HOME 下的多个桌面分别按原用户数据目录绑定。
    pub fn identify(
        &mut self,
        home: &Path,
        user_data: Option<&Path>,
    ) -> io::Result<InstanceIdentity> {
        let home = canonical(home)?;
        let user_data = user_data
            .map(canonical)
            .transpose()?
            .unwrap_or_else(|| "default".to_owned());
        if let Some(entry) = self
            .saved
            .entries
            .iter()
            .find(|row| row.home == home && row.user_data == user_data)
        {
            return Ok(self.identity(entry));
        }
        let default = home == self.default_home
            && !self.saved.entries.iter().any(|row| row.id == self.host_id);
        let id = if default {
            self.host_id.clone()
        } else {
            format!("{}~{}", self.host_id, Uuid::new_v4())
        };
        let ordinal = self.saved.entries.len() as u64 + 1;
        let entry = Entry {
            home,
            user_data,
            id,
            ordinal,
        };
        let identity = self.identity(&entry);
        self.saved.entries.push(entry);
        if let Err(error) = self.write() {
            self.saved.entries.pop();
            return Err(error);
        }
        Ok(identity)
    }

    fn identity(&self, entry: &Entry) -> InstanceIdentity {
        InstanceIdentity {
            id: entry.id.clone(),
            label: if entry.id == self.host_id {
                self.label.clone()
            } else {
                format!("{} · 实例 {}", self.label, entry.ordinal)
            },
        }
    }

    fn write(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.saved).map_err(|_| invalid())?;
        if bytes.len() > MAX_REGISTRY_BYTES {
            return Err(invalid());
        }
        let temporary = self
            .file
            .with_extension(format!("json.{}.tmp", Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        let written = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        let renamed = written.and_then(|_| fs::rename(&temporary, &self.file));
        if renamed.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        renamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_legacy_identity_and_only_allocates_for_new_user_data() {
        let directory = std::env::temp_dir().join(format!("coderoam-registry-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("instances.json");
        let home = directory.join("codex-home");
        let old = directory.join("old-profile");
        let secondary = "synthetic~a0000000-0000-4000-8000-000000000001";
        fs::write(&file, json!({
            "version": 1,
            "entries": [
                {"home": canonical(&home).unwrap(), "userData": "default", "id": "synthetic", "ordinal": 1},
                {"home": canonical(&home).unwrap(), "userData": canonical(&old).unwrap(), "id": secondary, "ordinal": 2}
            ]
        }).to_string()).unwrap();
        let new_id = {
            let mut registry =
                InstanceRegistry::open(&directory, "synthetic", &home, "测试电脑").unwrap();
            assert_eq!(registry.identify(&home, None).unwrap().id, "synthetic");
            assert_eq!(registry.identify(&home, Some(&old)).unwrap().id, secondary);
            let new = registry
                .identify(&home, Some(&directory.join("new-profile")))
                .unwrap();
            assert_ne!(new.id, secondary);
            assert_eq!(new.label, "测试电脑 · 实例 3");
            new.id
        };
        let mut reopened =
            InstanceRegistry::open(&directory, "synthetic", &home, "测试电脑").unwrap();
        assert_eq!(
            reopened
                .identify(&home, Some(&directory.join("new-profile")))
                .unwrap()
                .id,
            new_id
        );
        fs::remove_file(file).unwrap();
        fs::remove_dir(directory).unwrap();
    }
}
