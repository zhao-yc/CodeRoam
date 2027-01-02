use super::*;
use sha2::{Digest, Sha256};
use std::{env, fs, io::Read};

// 手机只传保留编号。它既不是未选项目的空值，也不能作为真实项目编号交给 CLI。
pub(super) const PROJECTLESS: &str = "coderoam:projectless";
const NO_DIRECTORY: ReplyError = error(
    "PROJECTLESS_DIRECTORY_UNAVAILABLE",
    "无法使用独立聊天目录，请检查电脑的文档目录及写入权限",
);

/// 只读设置时不建目录。实际创建时逐层核对目录，禁止链接把新聊天引到其他项目。
pub(super) fn projectless_root(create: bool) -> Result<PathBuf> {
    let mut dir = env::home_dir()
        .filter(|p| p.is_absolute() && p.is_dir())
        .ok_or(NO_DIRECTORY)?;
    for name in ["Documents", "Codex"] {
        let child = dir.join(name);
        if create {
            match fs::create_dir(&child) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(NO_DIRECTORY),
            }
        }
        match child.symlink_metadata() {
            Ok(m)
                if m.is_dir()
                    && child
                        .canonicalize()
                        .is_ok_and(|p| p.parent().is_some_and(|parent| same(parent, &dir))) =>
            {
                ()
            }
            Err(e) if !create && e.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(NO_DIRECTORY),
        }
        dir = child;
    }
    Ok(dir)
}

/// 每次发送新聊天独占一个目录，原命令重试由操作账本去重，不按标题或手机路径复用。
pub(super) fn new_projectless_directory(id: Uuid) -> Result<String> {
    let root = projectless_root(true)?;
    let dir = root.join(format!("chat-{id}"));
    fs::create_dir(&dir).map_err(|_| NO_DIRECTORY)?;
    if !dir
        .canonicalize()
        .is_ok_and(|p| p.parent().is_some_and(|parent| same(parent, &root)))
    {
        return Err(NO_DIRECTORY);
    }
    dir.into_os_string().into_string().map_err(|_| NO_DIRECTORY)
}

fn invalid() -> io::Error {
    io::Error::other("请核对本机 CLI、用户目录及允许的项目目录")
}

pub(super) fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(left), Ok(right)) if cfg!(windows) => {
            left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
        }
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// 只接受本机配置和官方安装目录，不按手机参数或任意工作目录搜索可执行文件。
pub(super) fn executable(config: &PairedConfig) -> io::Result<PathBuf> {
    if let Some(path) = config
        .codex_cli_path
        .clone()
        .or_else(|| env::var_os("CODEX_CLI_PATH").map(PathBuf::from))
    {
        if !path.is_absolute()
            || !path.is_file()
            || cfg!(windows)
                && !path
                    .extension()
                    .is_some_and(|v| v.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid());
        }
        return Ok(path);
    }
    #[cfg(windows)]
    {
        if let Some(root) =
            env::var_os("ProgramFiles").map(|v| PathBuf::from(v).join("WindowsApps"))
        {
            let matches = |p: &Path| {
                let Ok(rel) = p.strip_prefix(&root) else {
                    return false;
                };
                let mut it = rel.iter();
                let Some(package) = it.next().and_then(|v| v.to_str()) else {
                    return false;
                };
                package.starts_with("OpenAI.Codex_")
                    && package.ends_with("__2p2nqsd0c76g0")
                    && it.as_path() == Path::new(r"app\resources\codex.exe")
                    && p.is_file()
            };
            for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
                let p = dir.join("codex.exe");
                if matches(&p) {
                    return Ok(p);
                }
            }
            if let Some(system) = env::var_os("SystemRoot") {
                use std::os::windows::process::CommandExt;
                let output = std::process::Command::new(
                    PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
                )
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "(Get-AppxPackage -Name OpenAI.Codex).InstallLocation",
                ])
                .creation_flags(0x08000000)
                .output();
                if let Ok(output) = output {
                    let p = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
                        .join(r"app\resources\codex.exe");
                    if output.status.success() && matches(&p) {
                        return Ok(p);
                    }
                }
            }
        }
        if let Some(base) = env::var_os("LOCALAPPDATA") {
            let dir = PathBuf::from(base).join(r"OpenAI\Codex\bin");
            let candidates = fs::read_dir(dir)?
                .flatten()
                .filter(|e| {
                    e.file_name().to_str().is_some_and(|n| {
                        (16..=64).contains(&n.len()) && n.bytes().all(|c| c.is_ascii_hexdigit())
                    }) && e.file_type().is_ok_and(|ty| ty.is_dir())
                })
                .map(|e| e.path().join("codex.exe"))
                .filter(|p| p.is_absolute() && p.symlink_metadata().is_ok_and(|m| m.is_file()));
            if let Some(path) =
                candidates.max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
            {
                return Ok(path);
            }
        }
    }
    #[cfg(target_os = "macos")]
    for app in ["Codex", "ChatGPT"] {
        for file in ["codex-cli/CodexCLI.app/Contents/MacOS/codex", "codex"] {
            let path = PathBuf::from(format!("/Applications/{app}.app/Contents/Resources/{file}"));
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    Err(invalid())
}

pub(super) fn homes(config: &PairedConfig, home: &Path) -> io::Result<Vec<PathBuf>> {
    let mut homes = vec![home.to_owned()];
    if config.multi_instance != Some(false) {
        homes.extend(config.cli_homes.clone().unwrap_or_default());
    }
    if homes.len() > 16
        || homes
            .iter()
            .enumerate()
            .any(|(i, p)| !p.is_absolute() || !p.is_dir() || homes[..i].iter().any(|h| same(h, p)))
    {
        return Err(invalid());
    }
    if let Some(roots) = &config.cli_workspaces {
        if roots.is_empty() || roots.iter().any(|p| !p.is_absolute() || !p.is_dir()) {
            return Err(invalid());
        }
    }
    Ok(homes)
}

/// 项目列表只从选中实例的本机配置读取，每次创建都重新核对，禁止手机提交任意 cwd。
pub(super) fn projects(home: &Path, roots: Option<&[PathBuf]>) -> Result<Value> {
    let mut projects = vec![];
    let mut selected = String::new();
    if let Some(roots) = roots {
        for p in roots.iter().filter(|p| p.is_absolute() && p.is_dir()) {
            let mut path = p.to_string_lossy().into_owned();
            if cfg!(windows) {
                path = path.to_lowercase();
            }
            let id = format!("{:x}", Sha256::digest(path.as_bytes()));
            if selected.is_empty() {
                selected = id.clone();
            }
            projects.push(json!({"id":id,"cwd":p,"label":p.file_name().unwrap_or_default().to_string_lossy()}));
        }
    } else {
        let err = error("PROJECTS_UNAVAILABLE", "无法读取当前 CLI 实例的项目列表");
        let mut data = vec![];
        let limit = 8 * 1024 * 1024;
        fs::File::open(home.join(".codex-global-state.json"))
            .and_then(|f| f.take(limit + 1).read_to_end(&mut data))
            .map_err(|_| err)?;
        if data.len() as u64 > limit {
            return Err(err);
        }
        let state: Value = serde_json::from_slice(&data).map_err(|_| err)?;
        let current = &state["selected-project"];
        if current["type"] == "local" {
            selected = current["projectId"]
                .as_str()
                .or(current["id"].as_str())
                .unwrap_or("")
                .to_owned();
        }
        for record in state["local-projects"]
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
        {
            let (Some(id), Some(path)) = (record["id"].as_str(), record["rootPaths"][0].as_str())
            else {
                continue;
            };
            let p = Path::new(path);
            if id != PROJECTLESS && p.is_absolute() && p.is_dir() {
                projects.push(json!({"id":id,"cwd":path,"label":record["name"].as_str().or_else(||p.file_name()?.to_str()).unwrap_or("项目")}));
            }
        }
    }
    Ok(
        json!({"projects":projects,"selectedProjectId":selected,"supportsThreadCreation":true,"newConversationMode":"cliDirect","connectionBackend":"cli","supportsDirectMessageChoices":true,"supportsPermissionSettings":true,"supportsNewChatMentions":true,"supportsAttachments":true}),
    )
}
