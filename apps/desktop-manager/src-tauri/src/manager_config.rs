use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const MAX_CONFIG: u64 = 1024 * 1024;
const MAX_WORKER: u64 = 65536;
pub const CONFIG_ERROR: &str = "无法核对原托管配置，请重新选择现有的 worker.json";

pub fn initial() -> Result<Option<Worker>, &'static str> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let path = |key: &str| -> Result<Option<PathBuf>, &'static str> {
        let Some(index) = args.iter().position(|arg| arg == key) else {
            return Ok(None);
        };
        let value = args
            .get(index + 1)
            .filter(|v| !v.is_empty())
            .ok_or(CONFIG_ERROR)?;
        Ok(Some(std::path::absolute(value).map_err(|_| CONFIG_ERROR)?))
    };
    if let Some(file) = path("--worker-config")? {
        return Worker::read(&file).map(Some);
    }
    if let Some(file) = env::var_os("CODEX_MOBILE_WORKER_CONFIG") {
        return Worker::read(&PathBuf::from(file)).map(Some);
    }
    if let Some(file) = path("--bridge-config")? {
        let root = path("--bridge-working-directory")?
            .unwrap_or(env::current_dir().map_err(|_| CONFIG_ERROR)?);
        let worker = local_worker(file, root, path("--run-directory")?)?;
        remember(&preference_path()?, &worker)?;
        return Ok(Some(worker));
    }
    preference(&preference_path()?)
}

/// 兼容原有开发入口。已有托管文件只核对路径，不覆盖旧端点用来确认身份的原始字节。
fn local_worker(
    bridge: PathBuf,
    root: PathBuf,
    run: Option<PathBuf>,
) -> Result<Worker, &'static str> {
    let config: Value = decode(&file_bytes(&bridge, MAX_CONFIG).map_err(|_| CONFIG_ERROR)?)
        .map_err(|_| CONFIG_ERROR)?;
    let data = root.join(config["dataPath"].as_str().unwrap_or(".local/bridge"));
    let file = bridge.with_extension("worker.json");
    let paths = WorkerPaths {
        entry: crate::worker_executable()?,
        bridge_config: bridge,
        project_root: root,
        run_directory: run.unwrap_or_else(|| data.join("run")),
        log_directory: data.join("logs"),
        status_file: data.join("runtime-status.json"),
    };
    if !file.try_exists().map_err(|_| CONFIG_ERROR)? {
        fs::create_dir_all(&data).map_err(|_| CONFIG_ERROR)?;
        coderoam_bridge::worker::validate_pairing(&paths.bridge_config, &paths.project_root)
            .map_err(|_| CONFIG_ERROR)?;
        let mut out = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&file)
            .map_err(|_| CONFIG_ERROR)?;
        out.write_all(&serde_json::to_vec(&paths).map_err(|_| CONFIG_ERROR)?)
            .map_err(|_| CONFIG_ERROR)?;
    }
    let worker = Worker::read(&file)?;
    for (a, b) in [
        (&paths.bridge_config, &worker.paths.bridge_config),
        (&paths.project_root, &worker.paths.project_root),
        (&paths.run_directory, &worker.paths.run_directory),
        (&paths.log_directory, &worker.paths.log_directory),
        (&paths.status_file, &worker.paths.status_file),
    ] {
        if normalized_path(a) != normalized_path(b) {
            return Err(CONFIG_ERROR);
        }
    }
    Ok(worker)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerPaths {
    pub entry: PathBuf,
    pub bridge_config: PathBuf,
    pub project_root: PathBuf,
    pub run_directory: PathBuf,
    pub log_directory: PathBuf,
    pub status_file: PathBuf,
}

#[derive(Clone)]
pub struct Worker {
    pub file: PathBuf,
    pub paths: WorkerPaths,
    pub revision: String,
    pub identity: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveInput {
    expected_revision: String,
    values: Settings,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    label: String,
    relay_url: String,
    multi_instance: bool,
    new_conversation_settings_cache: Cache,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cache {
    ttl_ms: u64,
    max_entries: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Preferences {
    worker_config_path: PathBuf,
}

pub fn preference_path() -> Result<PathBuf, &'static str> {
    let location = env::var_os("CODEX_MOBILE_MANAGER_USER_DATA").map(PathBuf::from);
    if let Some(location) = location {
        if !location.is_absolute() {
            return Err(CONFIG_ERROR);
        }
        return Ok(location.join("manager.json"));
    }
    let folder = env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|value| value.join("掌上 Codex 电脑管理"));
    #[cfg(target_os = "macos")]
    let folder = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|value| value.join("Library/Application Support/掌上 Codex 电脑管理"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let folder: Option<PathBuf> = None;
    folder
        .filter(|path| path.is_absolute())
        .map(|path| path.join("manager.json"))
        .ok_or(CONFIG_ERROR)
}

pub fn preference(path: &Path) -> Result<Option<Worker>, &'static str> {
    match file_bytes(path, MAX_WORKER) {
        Ok(raw) => {
            let old: Preferences = decode(&raw).map_err(|_| CONFIG_ERROR)?;
            Worker::read(&old.worker_config_path).map(Some)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CONFIG_ERROR),
    }
}

pub fn remember(preferences: &Path, worker: &Worker) -> Result<(), &'static str> {
    if let Some(parent) = preferences.parent() {
        fs::create_dir_all(parent).map_err(|_| CONFIG_ERROR)?;
    }
    replace(
        preferences,
        &Preferences {
            worker_config_path: worker.file.clone(),
        },
    )
    .map_err(|_| CONFIG_ERROR)
}

impl Worker {
    pub fn read(file: &Path) -> Result<Self, &'static str> {
        if !file.is_absolute() {
            return Err(CONFIG_ERROR);
        }
        let raw = file_bytes(file, MAX_WORKER).map_err(|_| CONFIG_ERROR)?;
        let paths: WorkerPaths = decode(&raw).map_err(|_| CONFIG_ERROR)?;
        let files = [
            &paths.entry,
            &paths.bridge_config,
            &paths.project_root,
            &paths.run_directory,
            &paths.status_file,
            &paths.log_directory,
        ];
        let fields = files
            .into_iter()
            .map(|item| normalized_path(item))
            .collect::<Option<Vec<_>>>()
            .ok_or(CONFIG_ERROR)?;
        let bytes = serde_json::to_vec(&fields).map_err(|_| CONFIG_ERROR)?;
        // 旧端点使用 worker.json 原始字节，以及六个路径的规范化摘要来绑定当前托管配置。
        let worker = Self {
            file: file.to_owned(),
            paths,
            revision: digest(&raw),
            identity: digest(&bytes),
        };
        worker.pairing()?;
        Ok(worker)
    }

    pub fn pairing(&self) -> Result<(Value, String), &'static str> {
        let raw = file_bytes(&self.paths.bridge_config, MAX_CONFIG).map_err(|_| CONFIG_ERROR)?;
        let value: Value = decode(&raw).map_err(|_| CONFIG_ERROR)?;
        if !value.is_object()
            || value["hostId"]
                .as_str()
                .is_none_or(|field| field.trim().is_empty())
            || value["token"].as_str().is_none_or(|field| field.is_empty())
            || value["relayUrl"]
                .as_str()
                .is_none_or(|field| field.is_empty())
        {
            return Err(CONFIG_ERROR);
        }
        Ok((value, digest(&raw)))
    }

    /// 仅合并表单白名单。写入前复核托管文件和配对修订号，避免覆盖其他窗口或手工修改。
    pub fn save(&self, input: SaveInput) -> Result<(Value, String), &'static str> {
        const CHANGED: &str = "配置已被其他操作修改，请重新读取后保存";
        const INVALID: &str = "请检查电脑名称、中转地址和缓存范围（最多 24 小时、512 个项目）";
        const FAILED: &str = "无法保存配对配置，请检查文件权限";
        let (mut current, revision) = self.pairing()?;
        if revision != input.expected_revision {
            return Err(CHANGED);
        }
        let mut values = input.values;
        let cache = &values.new_conversation_settings_cache;
        if values.label.chars().any(char::is_control)
            || values.label.trim().is_empty()
            || values.label.trim().encode_utf16().count() > 80
            || values.relay_url.chars().any(char::is_control)
            || !(1..=86_400_000).contains(&cache.ttl_ms)
            || !(1..=512).contains(&cache.max_entries)
        {
            return Err(INVALID);
        }
        values.label = values.label.trim().to_owned();
        values.relay_url = values.relay_url.trim().to_owned();
        let Value::Object(fields) = serde_json::to_value(values).map_err(|_| INVALID)? else {
            return Err(INVALID);
        };
        current.as_object_mut().ok_or(CONFIG_ERROR)?.extend(fields);
        let path = &self.paths.bridge_config;
        let bytes = serde_json::to_vec_pretty(&current).map_err(|_| FAILED)?;
        let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp).map_err(|_| FAILED)?;
        let result = (|| {
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| FAILED)?;
            drop(file);
            // 使用和启动时完全相同的地址、协议、实例及本机目录校验。
            coderoam_bridge::worker::validate_pairing(&temp, &self.paths.project_root)
                .map_err(|_| INVALID)?;
            if Worker::read(&self.file)?.revision != self.revision || self.pairing()?.1 != revision
            {
                return Err(CHANGED);
            }
            replace_pairing(&temp, path).map_err(|_| FAILED)?;
            Ok((current, digest(&bytes)))
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub fn validate_takeover(&self) -> Result<String, &'static str> {
        let (value, revision) = self.pairing()?;
        coderoam_bridge::worker::validate_pairing(
            &self.paths.bridge_config,
            &self.paths.project_root,
        )
        .map_err(|_| "原配对与 Rust 守护的配置校验未通过，旧服务保持当前状态")?;
        let data_path = value["dataPath"].as_str().unwrap_or(".local/bridge");
        if !self.paths.project_root.join(data_path).is_dir() {
            return Err("找不到原配对的数据目录");
        }
        Ok(revision)
    }
}

#[cfg(windows)]
fn replace_pairing(temp: &Path, path: &Path) -> io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let (target, source) = (wide(path), wide(temp));
    // 保留原配对文件的访问控制。两个以零结尾的路径在整个系统调用期间有效。
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::ReplaceFileW(
            target.as_ptr(),
            source.as_ptr(),
            ptr::null(),
            0,
            ptr::null(),
            ptr::null(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_pairing(temp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn save_only_edits_allowed_fields_and_rejects_stale_writes() {
        let root = env::temp_dir().join(format!("coderoam-save-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let file = root.join("worker.json");
        let pairing = root.join("pair.json");
        replace(&file, &json!({"entry":root.join("entry"),"bridgeConfig":pairing,"projectRoot":root,"runDirectory":root,"logDirectory":root,"statusFile":root.join("status")})).unwrap();
        replace(&pairing, &json!({"token":"test-only","hostId":"test-host","relayUrl":"wss://example.com/ws","dataPath":root,"connectionBackend":"desktop","other":42})).unwrap();
        let worker = Worker::read(&file).unwrap();
        let revision = worker.pairing().unwrap().1;
        let mut input = json!({"expectedRevision":revision,"values":{"label":" 测试电脑 ","multiInstance":true,"relayUrl":"wss://example.com/ws","newConversationSettingsCache":{"ttlMs":3600000,"maxEntries":32}}});
        input["values"]["token"] = json!("forbidden");
        assert!(serde_json::from_value::<SaveInput>(input.clone()).is_err());
        input["values"].as_object_mut().unwrap().remove("token");
        for url in [
            "ws://example.com",
            "wss://example.com/?q=1",
            "wss://user@example.com/",
        ] {
            let mut invalid = input.clone();
            invalid["values"]["relayUrl"] = json!(url);
            assert!(
                worker
                    .save(serde_json::from_value(invalid).unwrap())
                    .is_err()
            );
        }
        assert_eq!(worker.pairing().unwrap().1, revision);
        let saved = worker
            .save(serde_json::from_value(input.clone()).unwrap())
            .unwrap();
        assert_eq!(saved, worker.pairing().unwrap());
        assert_eq!(saved.0["label"], "测试电脑");
        assert_eq!(saved.0["token"], "test-only");
        assert_eq!(saved.0["other"], 42);
        assert_eq!(saved.0["connectionBackend"], "desktop");
        assert!(worker.save(serde_json::from_value(input).unwrap()).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }
}

fn normalized_path(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            _ => clean.push(part.as_os_str()),
        }
    }
    let value = clean.to_str()?.to_owned();
    #[cfg(windows)]
    let value = value.replace('/', "\\").to_lowercase();
    Some(value)
}

pub fn same_file(first: &Path, second: &Path) -> bool {
    let Ok(first) = fs::canonicalize(first) else {
        return false;
    };
    let Ok(second) = fs::canonicalize(second) else {
        return false;
    };
    normalized_path(&first) == normalized_path(&second)
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
}

pub fn file_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let info = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if info.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("配置文件不能是链接"));
        }
    }
    if !info.is_file() || info.len() > limit {
        return Err(io::Error::other("配置文件类型或大小无效"));
    }
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::other("配置文件过大"));
    }
    Ok(data)
}

pub fn replace(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut out = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        out.write_all(&serde_json::to_vec(value)?)?;
        out.sync_all()?;
        drop(out);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
