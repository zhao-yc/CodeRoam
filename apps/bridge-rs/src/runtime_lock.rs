use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn lock_key(identity: &str, case_insensitive: bool) -> String {
    let key = if case_insensitive {
        identity.to_lowercase()
    } else {
        identity.to_owned()
    };
    let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
    hash[..32].to_owned()
}

fn native_identity(directory: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(directory)?;
    if !canonical.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "运行锁需要有效的数据目录",
        ));
    }
    platform::journal_path(canonical)
}

/// 沿用 Node 版进程锁命名。必须在打开同一目录的账本之前持有此锁，防止新旧桥接同时写入。
pub struct RuntimeLock {
    _guard: platform::Guard,
    journal: PathBuf,
}

impl RuntimeLock {
    pub async fn acquire(data_directory: &Path) -> io::Result<Self> {
        let journal = native_identity(data_directory)?;
        let identity = journal.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "运行目录名称不是有效的 UTF-8")
        })?;
        let key = lock_key(identity, cfg!(windows));
        Ok(Self {
            _guard: platform::acquire(&key).await?,
            journal,
        })
    }

    pub(crate) fn journal(&self) -> &Path {
        &self.journal
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    pub struct Guard {
        _pipe: NamedPipeServer,
    }

    pub fn journal_path(path: PathBuf) -> io::Result<PathBuf> {
        let name = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "运行目录名称不是有效的 UTF-8")
        })?;
        // Rust canonicalize 返回 Win32 扩展路径。旧版 realpath.native 的路径使用常规盘符或 UNC。
        let directory = if let Some(share) = name.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{share}"))
        } else {
            PathBuf::from(name.strip_prefix(r"\\?\").unwrap_or(name))
        };
        Ok(directory.join("journal.sqlite"))
    }

    pub async fn acquire(key: &str) -> io::Result<Guard> {
        let address = format!(r"\\.\pipe\codex-mobile-{key}");
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(address)?;
        Ok(Guard { _pipe: pipe })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener},
    };

    pub struct Guard {
        _listener: UnixListener,
    }

    pub fn journal_path(path: PathBuf) -> io::Result<PathBuf> {
        Ok(path.join("journal.sqlite"))
    }

    pub async fn acquire(key: &str) -> io::Result<Guard> {
        let address = SocketAddr::from_abstract_name(format!("codex-mobile-{key}"))?;
        Ok(Guard {
            _listener: UnixListener::bind_addr(&address)?,
        })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
    use std::time::Duration;
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::timeout;

    pub struct Guard {
        _listener: UnixListener,
        path: PathBuf,
        dev: u64,
        ino: u64,
        uid: u32,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if fs::symlink_metadata(&self.path)
                .is_ok_and(|actual| same_socket(&actual, self.dev, self.ino, self.uid))
            {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn same_socket(file: &fs::Metadata, dev: u64, ino: u64, uid: u32) -> bool {
        file.file_type().is_socket() && file.dev() == dev && file.ino() == ino && file.uid() == uid
    }

    pub fn journal_path(path: PathBuf) -> io::Result<PathBuf> {
        Ok(path.join("journal.sqlite"))
    }

    pub async fn acquire(key: &str) -> io::Result<Guard> {
        // geteuid 没有参数，仅用于核对本机锁目录和套接字的归属。
        let uid = unsafe { libc::geteuid() };
        let directory = PathBuf::from(format!("/private/tmp/codex-mobile-{uid}"));
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let info = fs::symlink_metadata(&directory)?;
        if !info.is_dir() || info.uid() != uid || info.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "运行锁目录权限无效",
            ));
        }

        let path = directory.join(format!(".codex-lock-{key}.sock"));
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let before = fs::symlink_metadata(&path)?;
                if !before.file_type().is_socket() || before.uid() != uid {
                    return Err(error);
                }
                let refused = timeout(Duration::from_secs(1), UnixStream::connect(&path))
                    .await
                    .is_ok_and(|result| {
                        result.is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
                    });
                if !refused
                    || !same_socket(
                        &fs::symlink_metadata(&path)?,
                        before.dev(),
                        before.ino(),
                        uid,
                    )
                {
                    return Err(error);
                }
                fs::remove_file(&path)?;
                UnixListener::bind(&path)?
            }
            Err(error) => return Err(error),
        };
        let info = fs::symlink_metadata(&path)?;
        if !info.file_type().is_socket() || info.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "运行锁归属已经变化",
            ));
        }
        Ok(Guard {
            _listener: listener,
            path,
            dev: info.dev(),
            ino: info.ino(),
            uid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_one_owner_per_directory() {
        let prefix = format!("coderoam-rust-lock-test-{}", std::process::id());
        let directory = std::env::temp_dir().join(prefix);
        fs::create_dir(&directory).unwrap();
        let guard = RuntimeLock::acquire(&directory).await.unwrap();
        assert!(RuntimeLock::acquire(&directory).await.is_err());
        drop(guard);
        drop(RuntimeLock::acquire(&directory).await.unwrap());
        fs::remove_dir(&directory).unwrap();
    }
}
