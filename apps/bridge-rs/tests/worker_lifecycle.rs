use coderoam_bridge::worker::{OwnedWorker, Role};
use serde_json::Value;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{sleep, timeout},
};

fn executable() -> PathBuf {
    let built = PathBuf::from(env!("CARGO_BIN_EXE_coderoam-worker"));
    if built.is_file() {
        return built;
    }
    // Windows 交叉编译的验收程序与对应的 Rust 子进程放在同一目录。
    std::env::current_exe()
        .unwrap()
        .with_file_name(format!("coderoam-worker{}", std::env::consts::EXE_SUFFIX))
}

#[tokio::test]
async fn no_owner_means_no_worker() {
    let status = timeout(
        Duration::from_secs(10),
        Command::new(executable())
            .args(["--coderoam-worker", "supervisor"])
            .stdin(Stdio::null())
            .status(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!status.success());
}

#[tokio::test]
async fn starts_one_bridge_and_stops_with_supervisor() {
    let mut worker = OwnedWorker::spawn(&executable(), Role::Supervisor)
        .await
        .unwrap();
    let state = worker.status().await.unwrap();
    assert_eq!(state, worker.initial_state());
    let bridge_pid = state.bridge_pid.unwrap();
    assert_ne!(state.pid, bridge_pid);
    worker.stop().await.unwrap();
    assert_gone(bridge_pid).await;
}

#[tokio::test]
async fn owner_disconnect_and_forced_supervisor_exit_both_stop_bridge() {
    for kill in [false, true] {
        let mut supervisor = Command::new(executable())
            .args(["--coderoam-worker", "supervisor"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut parent = supervisor.stdin.take().unwrap();
        parent
            .write_all(b"{\"type\":\"hello\",\"version\":1,\"role\":\"supervisor\"}\n")
            .await
            .unwrap();
        let mut output = BufReader::new(supervisor.stdout.take().unwrap());
        let mut line = String::new();
        timeout(Duration::from_secs(10), output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        let bridge_pid = reply["state"]["bridge_pid"].as_u64().unwrap() as u32;
        if kill {
            supervisor.kill().await.unwrap();
        }
        drop(parent);
        let status = timeout(Duration::from_secs(7), supervisor.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.success(), !kill);
        assert_gone(bridge_pid).await;
    }
}

async fn assert_gone(pid: u32) {
    timeout(Duration::from_secs(8), async {
        while still_running(pid).await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("桥接子进程未随守护退出");
}

#[cfg(unix)]
async fn still_running(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .await
        .unwrap();
    // 最小容器的 PID 1 可能延迟回收孤儿。已终止的僵尸不会继续处理任务。
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

#[cfg(windows)]
async fn still_running(pid: u32) -> bool {
    let pid_field = format!("\"{pid}\"");
    let output = Command::new("tasklist.exe")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "未能核对 Windows 进程");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.starts_with('"') && line.split(',').nth(1) == Some(pid_field.as_str()))
}
