pub use crate::desktop_ipc::IpcError;
use crate::{
    desktop_ipc::{RouterPeer, snapshot_from_desktop},
    discovery::{DesktopInstance, Discovery},
    ipc_router::{self, Router, RouterTask},
};
use serde_json::Value;
use std::{
    ffi::c_void,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr::{NonNull, null_mut},
    time::Duration,
};
use tokio::{
    io::DuplexStream,
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{FILETIME, LocalFree, WAIT_TIMEOUT},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY, TokenLogonSid,
    },
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::{
            GetNamedPipeClientProcessId, GetNamedPipeClientSessionId, GetNamedPipeServerProcessId,
            GetNamedPipeServerSessionId,
        },
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    },
};

const OFFICIAL_PIPE: &str = r"\\.\pipe\codex-ipc";
const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at: u64,
}

struct Process {
    handle: OwnedHandle,
    identity: ProcessIdentity,
}

impl Process {
    fn open(pid: u32) -> Result<Self, IpcError> {
        if pid == 0 {
            return Err(IpcError::Unverified);
        }
        // 查询权限和等待权限足以检查创建时间及存活。进程句柄在会话结束前一直保留。
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Err(IpcError::Unverified);
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return Err(IpcError::Unverified);
        }
        let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        let started_at = ticks
            .checked_sub(UNIX_EPOCH_FILETIME)
            .ok_or(IpcError::Unverified)?
            / 10_000;
        let process = Self {
            handle,
            identity: ProcessIdentity { pid, started_at },
        };
        process.check_liveness()?;
        Ok(process)
    }

    fn check_liveness(&self) -> Result<(), IpcError> {
        if unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } != WAIT_TIMEOUT {
            return Err(IpcError::Unverified);
        }
        Ok(())
    }
}

impl ProcessIdentity {
    pub fn from_running_process(pid: u32) -> Result<Self, IpcError> {
        Ok(Process::open(pid)?.identity)
    }

    fn route(self) -> ipc_router::ProcessIdentity {
        ipc_router::ProcessIdentity {
            pid: self.pid,
            started_at: self.started_at,
        }
    }
}

fn session(pid: u32) -> Result<u32, IpcError> {
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        return Err(IpcError::Unverified);
    }
    Ok(session)
}

#[derive(Clone, Copy)]
enum PeerEnd {
    Server,
    Client,
}

fn peer_process(pipe: RawHandle, end: PeerEnd) -> Result<Process, IpcError> {
    let mut pid = 0;
    let mut peer_session = 0;
    // 管道对端信息来自内核。客户端初始化帧、命令行或自行上报的进程号都不能替代。
    let valid = unsafe {
        match end {
            PeerEnd::Server => {
                GetNamedPipeServerProcessId(pipe, &mut pid) != 0
                    && GetNamedPipeServerSessionId(pipe, &mut peer_session) != 0
            }
            PeerEnd::Client => {
                GetNamedPipeClientProcessId(pipe, &mut pid) != 0
                    && GetNamedPipeClientSessionId(pipe, &mut peer_session) != 0
            }
        }
    };
    if !valid || peer_session != session(std::process::id())? || peer_session != session(pid)? {
        return Err(IpcError::Unverified);
    }
    Process::open(pid)
}

/// 独占直连只走已发现的同用户桌面。打开句柄后再核对对端，避免用旧的扫描结果接到其他实例。
pub async fn read_direct_snapshot(
    instance: &DesktopInstance,
    thread: &str,
    host: &str,
) -> Result<Value, IpcError> {
    if !instance.has_sole_session_pipe() {
        return Err(IpcError::Unverified);
    }
    let mut discovery = Discovery::default();
    check_single_instance(&mut discovery, instance).await?;
    let expected = ProcessIdentity {
        pid: instance.pid,
        started_at: instance.started_at,
    };
    let snapshot = read_on_pipe(
        OFFICIAL_PIPE,
        expected,
        thread,
        host,
        check_single_instance(&mut discovery, instance),
    )
    .await?;
    check_single_instance(&mut discovery, instance).await?;
    Ok(snapshot)
}

async fn check_single_instance(
    discovery: &mut Discovery,
    instance: &DesktopInstance,
) -> Result<(), IpcError> {
    let rows = discovery.scan().await.map_err(|_| IpcError::Unverified)?;
    if rows.as_slice() != std::slice::from_ref(instance) {
        return Err(IpcError::Unverified);
    }
    Ok(())
}

pub(crate) async fn verify_direct_owner(instance: &DesktopInstance) -> Result<(), IpcError> {
    check_single_instance(&mut Discovery::default(), instance).await
}

pub(crate) fn direct_transport(instance: &DesktopInstance) -> Result<NamedPipeClient, IpcError> {
    if !instance.has_sole_session_pipe() {
        return Err(IpcError::Unverified);
    }
    let transport = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(OFFICIAL_PIPE)?;
    let owner = peer_process(transport.as_raw_handle(), PeerEnd::Server)?;
    if owner.identity
        != (ProcessIdentity {
            pid: instance.pid,
            started_at: instance.started_at,
        })
    {
        return Err(IpcError::Unverified);
    }
    Ok(transport)
}

async fn read_on_pipe(
    path: &str,
    expected: ProcessIdentity,
    thread: &str,
    host: &str,
    verify_owner: impl Future<Output = Result<(), IpcError>>,
) -> Result<Value, IpcError> {
    // 服务端在完成归属核验前只能查询客户端身份，不能模拟客户端执行操作。
    let transport = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    let owner = peer_process(transport.as_raw_handle(), PeerEnd::Server)?;
    if owner.identity != expected {
        return Err(IpcError::Unverified);
    }
    let result = snapshot_from_desktop(transport, thread, host, verify_owner).await?;
    owner.check_liveness()?;
    Ok(result)
}

struct LocalAllocation(NonNull<c_void>);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SID 文本和安全描述符均由 Windows 分配，按对应 Win32 约定释放。
        unsafe {
            LocalFree(self.0.as_ptr());
        }
    }
}

fn logon_sid() -> io::Result<String> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut bytes = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenLogonSid,
            null_mut(),
            0,
            &mut bytes,
        );
    }
    if (bytes as usize) < size_of::<TOKEN_GROUPS>() || bytes > 4096 {
        return Err(io::Error::other("无法确认当前 Windows 登录身份"));
    }
    // TOKEN_GROUPS 包含对齐的指针。传入带机器字对齐的缓冲区，令牌数据仅在函数内有效。
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenLogonSid,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let groups = unsafe { &*buffer.as_ptr().cast::<TOKEN_GROUPS>() };
    if groups.GroupCount != 1 || groups.Groups[0].Sid.is_null() {
        return Err(io::Error::other("无法确认当前 Windows 登录身份"));
    }
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation =
        LocalAllocation(NonNull::new(text.cast()).ok_or_else(|| io::Error::other("登录身份为空"))?);
    let mut length = 0;
    // 此 API 返回以 NUL 结尾的 UTF-16 字符串。
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) })
        .map_err(|_| io::Error::other("登录身份编码无效"))
}

/// 测试管道与正式名称分开，避免影响已有桌面。
pub fn isolated_pipe_name(id: Uuid) -> String {
    format!(r"\\.\pipe\coderoam-rust-ipc-test-{id}")
}

/// 共享管道持有监听、路由和会话任务。父端释放此对象时不会留下独立服务。
pub struct SharedPipe {
    router: RouterTask,
    listener: JoinHandle<Result<(), IpcError>>,
}

impl SharedPipe {
    /// 仅由同时持有运行锁和托盘的后台启动。已有提供者仍在运行时首次创建失败。
    pub fn bind_default() -> Result<Self, IpcError> {
        Self::bind(OFFICIAL_PIPE.to_owned())
    }

    pub fn bind_isolated(id: Uuid) -> Result<Self, IpcError> {
        Self::bind(isolated_pipe_name(id))
    }

    fn bind(name: String) -> Result<Self, IpcError> {
        let address = PipeAddress::new(name)?;
        let first = address.listen(true)?;
        let router = RouterTask::start();
        let listener = tokio::spawn(run_shared_pipe(address, first, router.handle()));
        Ok(Self { router, listener })
    }

    pub(crate) fn connect(&self, owner: ProcessIdentity) -> Result<DuplexStream, IpcError> {
        let running = Process::open(owner.pid)?;
        if running.identity != owner || self.listener.is_finished() {
            return Err(IpcError::Unverified);
        }
        Ok(self.router.handle().connect(owner.route()))
    }

    pub(crate) async fn has_desktop(&self, owner: ProcessIdentity) -> bool {
        !self.listener.is_finished() && self.router.handle().has_desktop(owner.route()).await
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.listener.is_finished()
    }
}

impl Drop for SharedPipe {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

async fn run_shared_pipe(
    address: PipeAddress,
    mut listener: NamedPipeServer,
    router: Router,
) -> Result<(), IpcError> {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            result = listener.connect() => result,
            _ = connections.join_next(), if !connections.is_empty() => continue,
        };
        // 先保留下一条监听，杜绝切换间隙被其他提供者抢占。
        let accepted_pipe = std::mem::replace(&mut listener, address.listen(false)?);
        match accepted {
            Ok(()) => {}
            Err(error) if matches!(error.raw_os_error(), Some(109 | 232 | 233)) => continue,
            Err(error) => return Err(error.into()),
        }
        if connections.len() >= 64 {
            continue;
        }
        if let Ok(process) = peer_process(accepted_pipe.as_raw_handle(), PeerEnd::Client) {
            let selected = router.clone();
            connections.spawn(async move {
                let _ = selected
                    .accept(accepted_pipe, process.identity.route())
                    .await;
                // 保留进程句柄直到这一条连接结束，避免将旧连接归到复用的 PID。
                drop(process);
            });
        }
    }
}

struct PipeAddress {
    name: String,
    sddl: Vec<u16>,
}

impl PipeAddress {
    fn new(name: String) -> Result<Self, IpcError> {
        let sddl = format!("D:P(A;;GA;;;{})", logon_sid()?)
            .encode_utf16()
            .chain([0])
            .collect();
        Ok(Self { name, sddl })
    }

    fn listen(&self, first: bool) -> Result<NamedPipeServer, IpcError> {
        let mut descriptor = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                self.sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(IpcError::Unavailable);
        }
        let descriptor = LocalAllocation(NonNull::new(descriptor).ok_or(IpcError::Unavailable)?);
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.as_ptr(),
            bInheritHandle: 0,
        };
        // 内核限制远程访问，句柄只开放给同一登录身份。
        Ok(unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    &self.name,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }?)
    }
}

pub struct IsolatedPipe {
    listener: NamedPipeServer,
}

impl IsolatedPipe {
    pub fn bind(id: Uuid) -> Result<Self, IpcError> {
        let listener = PipeAddress::new(isolated_pipe_name(id))?.listen(true)?;
        Ok(Self { listener })
    }

    pub async fn read_snapshot(
        self,
        expected: ProcessIdentity,
        thread: &str,
        host: &str,
    ) -> Result<Value, IpcError> {
        let owner = timeout(ACCEPT_TIMEOUT, async {
            loop {
                self.listener.connect().await?;
                if let Ok(owner) = peer_process(self.listener.as_raw_handle(), PeerEnd::Client) {
                    if owner.identity == expected {
                        return Ok::<_, IpcError>(owner);
                    }
                }
                self.listener.disconnect()?;
            }
        })
        .await
        .map_err(|_| IpcError::Timeout)??;
        let peer = RouterPeer::accept(self.listener).await?;
        let state = peer.snapshot(thread, host).await?;
        owner.check_liveness()?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_ipc::tests::{HOST, THREAD, fake_direct_desktop, fake_routed_desktop};
    use std::{env, process::Stdio};
    use tokio::{io::AsyncReadExt, process::Command, time::sleep};

    const TEST_PIPE: &str = "CODEROAM_TEST_SESSION_PIPE_ID";

    #[tokio::test]
    async fn direct_pipe_checks_kernel_owner_before_sending_any_frame() {
        let expected = ProcessIdentity::from_running_process(std::process::id()).unwrap();
        for correct in [false, true] {
            let id = Uuid::new_v4();
            let server = IsolatedPipe::bind(id).unwrap().listener;
            let direct = isolated_pipe_name(id);
            let mut selected = expected;
            if !correct {
                selected.started_at -= 1;
            }
            let ((), result) = tokio::join!(
                async move {
                    server.connect().await.unwrap();
                    if correct {
                        fake_direct_desktop(server, false).await;
                    } else {
                        // 旧的进程代次连初始化帧都收不到。
                        let mut server = server;
                        let received = server.read_u8().await;
                        assert!(received.is_err());
                    }
                },
                read_on_pipe(&direct, selected, THREAD, HOST, std::future::ready(Ok(()))),
            );
            if correct {
                assert_eq!(result.unwrap()["id"], THREAD);
            } else {
                assert_eq!(result.unwrap_err(), IpcError::Unverified);
            }
        }
    }

    #[tokio::test]
    async fn shared_pipe_ignores_another_process_and_rejects_duplicate_ownership() {
        let id = Uuid::new_v4();
        let pipe = IsolatedPipe::bind(id).unwrap();
        assert!(IsolatedPipe::bind(id).is_err());
        let name = isolated_pipe_name(id);
        // 当前测试进程先接入，共享端必须拒绝它，只接受子进程的真实 PID 和启动时间。
        let mut unselected = ClientOptions::new().open(&name).unwrap();
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--exact", "windows_session::tests::routed_fixture_process"])
            .env(TEST_PIPE, id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let process = ProcessIdentity::from_running_process(child.id().unwrap()).unwrap();
        let result = pipe.read_snapshot(process, THREAD, HOST).await.unwrap();
        assert_eq!(result["id"], THREAD);
        assert!(unselected.read_u8().await.is_err());
        drop(child.stdin.take());
        assert!(
            timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }

    #[tokio::test]
    async fn routed_fixture_process() {
        let Ok(id) = env::var(TEST_PIPE) else { return };
        let pipe = isolated_pipe_name(Uuid::parse_str(&id).unwrap());
        let socket = timeout(Duration::from_secs(5), async {
            loop {
                match ClientOptions::new().open(&pipe) {
                    Ok(socket) => return socket,
                    Err(error) if error.raw_os_error() == Some(231) => {
                        sleep(Duration::from_millis(20)).await
                    }
                    Err(error) => panic!("合成窗口无法连接测试管道：{error}"),
                }
            }
        })
        .await
        .unwrap();
        fake_routed_desktop(socket).await;
        let mut release = [0u8];
        let _ = tokio::io::stdin().read(&mut release).await;
    }
}
