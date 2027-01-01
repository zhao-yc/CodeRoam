use crate::worker::RuntimeSignals;
use serde::Deserialize;
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// 兼容现有桌面配对文件，所有凭据留在后台。路径由已完成迁移的桌面进程传入。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairedConfig {
    pub connection_backend: Option<String>,
    pub cli_homes: Option<Vec<PathBuf>>,
    pub cli_workspaces: Option<Vec<PathBuf>>,
    pub codex_cli_path: Option<PathBuf>,
    pub background_sync_enabled: Option<bool>,
    pub new_conversation_settings_cache: Option<SettingsCache>,
    pub relay_url: String,
    pub token: String,
    pub host_id: String,
    pub label: Option<String>,
    pub codex_home: Option<PathBuf>,
    pub data_path: Option<PathBuf>,
    pub ipc_socket_path: Option<String>,
    pub multi_instance: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsCache {
    pub ttl_ms: Option<u64>,
    pub max_entries: Option<usize>,
}

pub(crate) async fn run_paired(
    path: &Path,
    project: &Path,
    signals: RuntimeSignals,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let (config, home, directory) = paired_config(path, project)?;
    if config.connection_backend.as_deref() == Some("cli") {
        return crate::cli::run(config, home, directory, signals, stop).await;
    }
    #[cfg(windows)]
    return crate::live_bridge::run_configured(config, home, directory, signals, stop).await;
    #[cfg(not(windows))]
    Err(io::Error::other("当前平台暂不支持桌面共享通道"))
}

pub(crate) fn validate_pairing(path: &Path, project: &Path) -> io::Result<()> {
    paired_config(path, project).map(|_| ())
}

fn paired_config(path: &Path, project: &Path) -> io::Result<(PairedConfig, PathBuf, PathBuf)> {
    if !path.is_absolute() || !project.is_absolute() || !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("桌面配对文件路径无效"));
    }
    let mut bytes = Vec::new();
    const LIMIT: u64 = 1024 * 1024;
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("桌面配对文件过大"));
    }
    let input = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let mut config: PairedConfig =
        serde_json::from_slice(input).map_err(|_| io::Error::other("桌面配对文件格式无效"))?;
    crate::relay::validate_pairing(&config.relay_url, &config.token, &config.host_id)
        .map_err(io::Error::other)?;
    if let Ok(backend) = env::var("CODEROAM_BACKEND") {
        config.connection_backend = Some(backend);
    }
    let cli = match config.connection_backend.as_deref() {
        Some("cli") => true,
        None | Some("desktop") => false,
        _ => return Err(io::Error::other("未知连接方式")),
    };
    if !cli
        && (config.multi_instance == Some(false)
            || config
                .ipc_socket_path
                .as_deref()
                .is_some_and(|path| path != r"\\.\pipe\codex-ipc"))
    {
        return Err(io::Error::other("当前配对使用的自定义 IPC 设置尚未接入"));
    }
    let home = config
        .codex_home
        .clone()
        .or_else(|| env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(|| {
            env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|path| PathBuf::from(path).join(".codex"))
        })
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("找不到原桌面的用户目录"))?;
    let directory = project.join(
        config
            .data_path
            .as_deref()
            .unwrap_or_else(|| Path::new(".local/bridge")),
    );
    if !directory.is_dir() {
        return Err(io::Error::other("找不到原配对的数据目录"));
    }
    if cli {
        crate::cli::validate(&config, &home)?;
    }
    Ok((config, home, directory))
}
