use std::path::{Path, PathBuf};

#[cfg(any(windows, target_os = "macos"))]
use std::{collections::HashSet, io};

#[derive(Clone, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopInstance {
    pub(crate) pid: u32,
    pub(crate) started_at: u64,
    pub(crate) executable: PathBuf,
    pub(crate) codex_home: PathBuf,
    pub(crate) user_data: Option<PathBuf>,
    pub(crate) native_pipe: String,
    pub(crate) ipc_socket_path: Option<PathBuf>,
    pub(crate) port: Option<u16>,
    #[serde(default)]
    pub(crate) sole_ipc: bool,
}

impl DesktopInstance {
    pub fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    pub fn user_data(&self) -> Option<&Path> {
        self.user_data.as_deref()
    }

    /// Windows 单主进程直连资格仍来自系统检查。调试端口存在不是实例归属证明。
    pub fn has_sole_session_pipe(&self) -> bool {
        cfg!(windows) && self.sole_ipc && self.port.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanError {
    Unsupported,
    Unavailable,
    InvalidIdentity,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "当前平台暂不支持 Codex 实例发现",
            Self::Unavailable => "实例身份核对暂时失败",
            Self::InvalidIdentity => "桌面实例身份核对不完整",
        })
    }
}

impl std::error::Error for ScanError {}

/// 复用系统探测程序。每轮重新核对进程与管道，脚本由构建产物提供。
#[derive(Default)]
pub struct Discovery {
    #[cfg(windows)]
    scanner: Option<platform::Scanner>,
}

impl Discovery {
    pub async fn scan(&mut self) -> Result<Vec<DesktopInstance>, ScanError> {
        #[cfg(windows)]
        {
            // 本轮持有进程。超时、取消或读到异常帧时，下一轮新建扫描器，避免读到上轮迟到的回执。
            let mut scanner = match self.scanner.take() {
                Some(scanner) => scanner,
                None => platform::Scanner::start()?,
            };
            let rows = validate(scanner.scan().await?)?;
            self.scanner = Some(scanner);
            Ok(rows)
        }
        #[cfg(target_os = "macos")]
        {
            validate(platform::scan().await?)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Err(ScanError::Unsupported)
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn validate(rows: Vec<DesktopInstance>) -> Result<Vec<DesktopInstance>, ScanError> {
    let mut processes = HashSet::new();
    let mut native_pipes = HashSet::new();
    if rows.len() > 16
        || rows.iter().any(|row| {
            row.pid == 0
                || row.started_at == 0
                || !row.executable.is_absolute()
                || !row.codex_home.is_absolute()
                || row.user_data.as_ref().is_some_and(|dir| !dir.is_absolute())
                || row.port == Some(0)
                || !processes.insert(row.pid)
                || !native_pipes.insert(&row.native_pipe)
                || !platform::valid(row)
        })
    {
        return Err(ScanError::InvalidIdentity);
    }
    Ok(rows)
}

#[cfg(target_os = "macos")]
async fn scan_output(
    mut command: tokio::process::Command,
    duration: std::time::Duration,
) -> Result<Vec<u8>, ScanError> {
    use std::process::Stdio;
    use tokio::{io::AsyncReadExt, time::timeout};
    const LIMIT: usize = 64 * 1024;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ScanError::Unavailable)?;
    let result = timeout(duration, async {
        let mut data = Vec::new();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("扫描器输出未绑定"))?;
        stdout
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut data)
            .await?;
        if data.len() > LIMIT || !child.wait().await?.success() {
            return Err(io::Error::other("扫描器结果无效"));
        }
        Ok(data)
    })
    .await;
    result
        .map_err(|_| ScanError::Unavailable)?
        .map_err(|_| ScanError::Unavailable)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{env, fs, process::Stdio, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        process::{Child, ChildStdin, ChildStdout, Command},
        time::timeout,
    };

    #[derive(serde::Deserialize)]
    struct Output {
        rows: Vec<DesktopInstance>,
    }

    pub struct Scanner {
        control: ChildStdin,
        replies: BufReader<ChildStdout>,
        _child: Child,
        _scratch: tempfile::TempDir,
    }

    impl Scanner {
        pub fn start() -> Result<Self, ScanError> {
            let scratch = tempfile::Builder::new()
                .prefix("coderoam-scan-")
                .tempdir()
                .map_err(|_| ScanError::Unavailable)?;
            let scanner = scratch.path().join("windows-instances.ps1");
            fs::write(
                &scanner,
                include_bytes!("../../bridge/windows-instances.ps1"),
            )
            .and_then(|_| {
                fs::write(
                    scratch.path().join("windows-native-pipe.ps1"),
                    include_bytes!("../../bridge/windows-native-pipe.ps1"),
                )
            })
            .map_err(|_| ScanError::Unavailable)?;
            let root = env::var_os("SystemRoot").ok_or(ScanError::Unavailable)?;
            let mut child = Command::new(
                PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
            )
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&scanner)
            .arg("-Serve")
            .creation_flags(0x0800_0000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| ScanError::Unavailable)?;
            let control = child.stdin.take().ok_or(ScanError::Unavailable)?;
            let replies = BufReader::new(child.stdout.take().ok_or(ScanError::Unavailable)?);
            Ok(Self {
                control,
                replies,
                _child: child,
                _scratch: scratch,
            })
        }

        pub async fn scan(&mut self) -> Result<Vec<DesktopInstance>, ScanError> {
            const LIMIT: usize = 64 * 1024;
            let bytes = timeout(Duration::from_secs(12), async {
                self.control.write_all(b"scan\n").await?;
                let mut reply = Vec::new();
                (&mut self.replies)
                    .take((LIMIT + 1) as u64)
                    .read_until(b'\n', &mut reply)
                    .await?;
                Ok::<_, io::Error>(reply)
            })
            .await
            .map_err(|_| ScanError::Unavailable)?
            .map_err(|_| ScanError::Unavailable)?;
            if bytes.len() > LIMIT || bytes.last() != Some(&b'\n') {
                return Err(ScanError::InvalidIdentity);
            }
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            let output: Output =
                serde_json::from_slice(bytes).map_err(|_| ScanError::InvalidIdentity)?;
            Ok(output.rows)
        }
    }

    pub fn valid(instance: &DesktopInstance) -> bool {
        let lower = instance.native_pipe.to_ascii_lowercase();
        let Some(pipe) = lower.strip_prefix(r"\\.\pipe\codex-app-tools-") else {
            return false;
        };
        let executable = instance.executable.to_string_lossy().to_ascii_lowercase();
        let Some((_, installed)) = executable.rsplit_once(r"\windowsapps\openai.codex_") else {
            return false;
        };
        let Some((package, entry)) = installed.split_once('\\') else {
            return false;
        };
        !package.is_empty()
            && matches!(entry, r"app\chatgpt.exe" | r"app\codex.exe")
            && !pipe.is_empty()
            && pipe.len() <= 80
            && pipe.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && instance.ipc_socket_path.is_none()
            && (!instance.sole_ipc || instance.port.is_none())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{fs, time::Duration};
    use tokio::process::Command;

    pub async fn scan() -> Result<Vec<DesktopInstance>, ScanError> {
        let scratch = tempfile::Builder::new()
            .prefix("coderoam-scan-")
            .tempdir()
            .map_err(|_| ScanError::Unavailable)?;
        let scanner = scratch.path().join("macos-instances.py");
        fs::write(&scanner, include_bytes!("../../bridge/macos-instances.py"))
            .map_err(|_| ScanError::Unavailable)?;
        let mut command = Command::new("/usr/bin/python3");
        command.arg(&scanner).env("LC_ALL", "C");
        let bytes = scan_output(command, Duration::from_secs(20)).await?;
        serde_json::from_slice(&bytes).map_err(|_| ScanError::InvalidIdentity)
    }

    pub fn valid(instance: &DesktopInstance) -> bool {
        let Some(socket) = instance
            .native_pipe
            .strip_prefix("/private/tmp/codex-app-tools/")
            .and_then(|name| name.strip_suffix(".sock"))
        else {
            return false;
        };
        let app = instance.executable.to_string_lossy();
        (app.ends_with("/Codex.app/Contents/MacOS/Codex")
            || app.ends_with("/ChatGPT.app/Contents/MacOS/ChatGPT"))
            && socket.len() == 36
            && uuid::Uuid::parse_str(socket).is_ok()
            && instance.ipc_socket_path.as_deref()
                == Some(instance.codex_home.join("ipc/ipc.sock").as_path())
            && !instance.sole_ipc
    }
}
