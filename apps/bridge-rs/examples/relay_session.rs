use coderoam_bridge::relay::{InstanceStatus, RelayConnection};
use serde::Deserialize;
use std::process::ExitCode;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    address: String,
    host_id: String,
    token: String,
    generation: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => {
            eprintln!("隔离中转握手未完成");
            ExitCode::FAILURE
        }
    }
}

// 仅供隔离验收。由测试传入临时授权，退出时释放中转连接。
async fn run() -> Result<(), ()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut frame = Vec::new();
    (&mut input)
        .take(4097)
        .read_until(b'\n', &mut frame)
        .await
        .map_err(|_| ())?;
    if frame.len() > 4096 || frame.last() != Some(&b'\n') {
        return Err(());
    }
    let fixture: Fixture = serde_json::from_slice(&frame).map_err(|_| ())?;
    let url = url::Url::parse(&fixture.address).map_err(|_| ())?;
    if url.scheme() != "ws" || url.host_str() != Some("127.0.0.1") {
        return Err(());
    }
    let mut relay = RelayConnection::connect(
        &fixture.address,
        &fixture.token,
        &fixture.host_id,
        "合成电脑",
        "fixture",
        true,
    )
    .await
    .map_err(|_| ())?;
    relay
        .publish_instances(&[InstanceStatus {
            id: &fixture.host_id,
            generation: &fixture.generation,
            label: "合成电脑",
            online: true,
        }])
        .await
        .map_err(|_| ())?;

    let mut ignored = [0];
    let _ = input.read(&mut ignored).await;
    relay.close().await;
    Ok(())
}
