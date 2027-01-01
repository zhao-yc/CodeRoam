use serde_json::{Value, json};
use std::{fmt, io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};
use uuid::Uuid;

const MAX_FRAME: usize = 256 * 1024 * 1024;
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(4);
pub(crate) const OWNER_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const RETIRE_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_TYPE: &str = "codex-mobile-bridge";
const FOLLOW: &str = "thread-stream-following-changed";
const OWNER_DISCOVERY: &str = "thread-owner-discovery";
const SNAPSHOT: &str = "thread-stream-state-changed";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcError {
    Unavailable,
    Timeout,
    InvalidFrame,
    Unverified,
    OwnerMissing,
}

impl fmt::Display for IpcError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Unavailable => "桌面会话通道已关闭",
            Self::Timeout => "等待桌面会话回执超时",
            Self::InvalidFrame => "桌面会话消息格式无效",
            Self::Unverified => "无法核对桌面会话归属",
            Self::OwnerMissing => "桌面尚未加载这条聊天",
        })
    }
}

impl std::error::Error for IpcError {}

impl From<io::Error> for IpcError {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

/// 官方桌面 IPC 使用四字节小端长度。逐段读取，超时或取消时丢弃整个连接。
pub(crate) struct Frames<S>(pub(crate) S);

impl<S: AsyncRead + Unpin> Frames<S> {
    pub(crate) async fn receive(&mut self) -> Result<Value, IpcError> {
        let len = self.0.read_u32_le().await? as usize;
        if !(1..=MAX_FRAME).contains(&len) {
            return Err(IpcError::InvalidFrame);
        }
        let mut body = Vec::with_capacity(len.min(64 * 1024));
        if (&mut self.0)
            .take(len as u64)
            .read_to_end(&mut body)
            .await?
            != len
        {
            return Err(IpcError::InvalidFrame);
        }
        serde_json::from_slice::<Value>(&body)
            .ok()
            .filter(Value::is_object)
            .ok_or(IpcError::InvalidFrame)
    }
}

impl<S: AsyncWrite + Unpin> Frames<S> {
    pub(crate) async fn send(&mut self, frame: Value) -> Result<(), IpcError> {
        self.send_ref(&frame).await
    }

    pub(crate) async fn send_ref(&mut self, frame: &Value) -> Result<(), IpcError> {
        let body = serde_json::to_vec(frame).map_err(|_| IpcError::InvalidFrame)?;
        if body.len() > MAX_FRAME {
            return Err(IpcError::InvalidFrame);
        }
        self.0.write_u32_le(body.len() as u32).await?;
        self.0.write_all(&body).await?;
        self.0.flush().await?;
        Ok(())
    }
}

pub(crate) fn key(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.encode_utf16().count() <= 160)
}

pub(crate) fn outgoing_request(
    id: &str,
    source: &str,
    method: &str,
    params: Value,
    version: u8,
) -> Value {
    json!({
        "type": "request", "requestId": id, "sourceClientId": source,
        "method": method, "params": params, "version": version,
    })
}

async fn response<S: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut Frames<S>,
    request_id: &str,
) -> Result<Value, IpcError> {
    loop {
        let frame = frames.receive().await?;
        if frame["type"] == "response" && frame["requestId"] == request_id {
            return Ok(frame);
        }
        decline_request(frames, &frame).await?;
    }
}

// 保留原有接入行为。桥接只跟随桌面所有者，任何对端都不能让桥接宣称拥有聊天。
pub(crate) async fn decline_request<S: AsyncWrite + Unpin>(
    frames: &mut Frames<S>,
    frame: &Value,
) -> Result<(), IpcError> {
    let Some(id) = key(&frame["requestId"]) else {
        return Ok(());
    };
    match frame["type"].as_str() {
        Some("client-discovery-request") => frames.send(json!({
            "type": "client-discovery-response", "requestId": id, "response": { "canHandle": false },
        })).await,
        Some("request") => frames.send(json!({
            "type": "response", "requestId": id, "resultType": "error", "error": "no-handler-for-request",
        })).await,
        _ => Ok(()),
    }
}

#[cfg(any(windows, test))]
pub(crate) async fn snapshot_from_desktop<S: AsyncRead + AsyncWrite + Unpin>(
    transport: S,
    thread: &str,
    host: &str,
    verify_owner: impl Future<Output = Result<(), IpcError>>,
) -> Result<Value, IpcError> {
    let mut frames = Frames(transport);
    let client_id = timeout(HANDSHAKE, initialize(&mut frames))
        .await
        .map_err(|_| IpcError::Timeout)??;
    let owner = timeout(
        OWNER_TIMEOUT,
        find_owner(&mut frames, &client_id, thread, host),
    )
    .await
    .map_err(|_| IpcError::Timeout)??;
    // 系统核验可能在所有者发现期间失效。仅当这一轮仍是独占实例时，向发现的客户端订阅。
    verify_owner.await?;
    follow_snapshot(frames, &client_id, &owner, thread, host).await
}

pub(crate) async fn initialize<S: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut Frames<S>,
) -> Result<String, IpcError> {
    let id = Uuid::new_v4().to_string();
    frames
        .send(outgoing_request(
            &id,
            "initializing-client",
            "initialize",
            json!({ "clientType": CLIENT_TYPE }),
            0,
        ))
        .await?;
    let reply = response(frames, &id).await?;
    if reply["resultType"] != "success" {
        return Err(IpcError::Unverified);
    }
    key(&reply["result"]["clientId"])
        .map(str::to_owned)
        .ok_or(IpcError::Unverified)
}

pub(crate) async fn find_owner<S: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut Frames<S>,
    source: &str,
    thread: &str,
    host: &str,
) -> Result<String, IpcError> {
    let id = Uuid::new_v4().to_string();
    frames
        .send(outgoing_request(
            &id,
            source,
            OWNER_DISCOVERY,
            json!({ "hostId": host, "conversationId": thread }),
            1,
        ))
        .await?;
    let reply = response(frames, &id).await?;
    owner_from_response(&reply, source, thread, host)
}

fn owner_from_response(
    reply: &Value,
    source: &str,
    thread: &str,
    host: &str,
) -> Result<String, IpcError> {
    if reply["resultType"] == "error" && reply["error"] == "no-client-found" {
        return Err(IpcError::OwnerMissing);
    }
    let result = &reply["result"];
    if reply["resultType"] != "success"
        || result.get("conversationId").is_some_and(|id| id != thread)
        || result.get("hostId").is_some_and(|id| id != host)
    {
        return Err(IpcError::Unverified);
    }
    key(&reply["handledByClientId"])
        .filter(|owner| *owner != source)
        .map(str::to_owned)
        .ok_or(IpcError::Unverified)
}

pub(crate) fn follow_frame(
    source: &str,
    owner: &str,
    thread: &str,
    host: &str,
    following: bool,
) -> Value {
    json!({
        "type": "broadcast", "method": FOLLOW, "version": 1, "sourceClientId": source,
        "targetClientIds": [owner],
        "params": { "hostId": host, "conversationId": thread, "following": following },
    })
}

async fn follow_snapshot<S: AsyncRead + AsyncWrite + Unpin>(
    mut frames: Frames<S>,
    source: &str,
    owner: &str,
    thread: &str,
    host: &str,
) -> Result<Value, IpcError> {
    let snapshot = timeout(SNAPSHOT_TIMEOUT, async {
        frames
            .send(follow_frame(source, owner, thread, host, true))
            .await?;
        loop {
            let mut frame = frames.receive().await?;
            if frame["type"] == "broadcast"
                && frame["method"] == "client-status-changed"
                && frame["params"]["clientId"] == owner
                && frame["params"]["status"] == "disconnected"
            {
                return Err(IpcError::Unverified);
            }
            if frame["type"] != "broadcast"
                || frame["method"] != SNAPSHOT
                || frame["sourceClientId"] != owner
                || frame["params"]["conversationId"] != thread
                || frame["params"]["hostId"] != host
            {
                decline_request(&mut frames, &frame).await?;
                continue;
            }
            // 官方 IPC 消息版本可能递增。只按所有者、会话和快照结构接收首帧。
            let change = &frame["params"]["change"];
            if change["type"] != "snapshot" || change["revision"].is_null() {
                continue;
            }
            let state = &change["conversationState"];
            if !state.is_object() || state["id"] != thread {
                return Err(IpcError::Unverified);
            }
            return Ok(frame["params"]["change"]["conversationState"].take());
        }
    })
    .await
    .map_err(|_| IpcError::Timeout)?;
    // 订阅仅用于本次快照，超时或错误也尝试定向退订。随后释放连接。
    let _ = timeout(
        RETIRE_TIMEOUT,
        frames.send(follow_frame(source, owner, thread, host, false)),
    )
    .await;
    snapshot
}

pub(crate) struct RouterPeer<S> {
    frames: Frames<S>,
    id: String,
}

impl<S: AsyncRead + AsyncWrite + Unpin> RouterPeer<S> {
    /// 在接收通道已经由内核鉴定后初始化。对端自报的 PID 和客户端编号都不参与绑定。
    pub(crate) async fn accept(transport: S) -> Result<Self, IpcError> {
        timeout(HANDSHAKE, async {
            let mut frames = Frames(transport);
            let frame = frames.receive().await?;
            let request = key(&frame["requestId"]).ok_or(IpcError::InvalidFrame)?;
            if frame["type"] != "request" || frame["method"] != "initialize"
                || key(&frame["params"]["clientType"]).is_none()
            {
                return Err(IpcError::InvalidFrame);
            }
            let id = Uuid::new_v4().to_string();
            frames.send(json!({
                "type": "response", "requestId": request, "method": "initialize", "resultType": "success",
                "handledByClientId": id, "result": { "clientId": id },
            })).await?;
            Ok(Self { frames, id })
        }).await.map_err(|_| IpcError::Timeout)?
    }

    pub(crate) async fn snapshot(mut self, thread: &str, host: &str) -> Result<Value, IpcError> {
        let source = Uuid::new_v4().to_string();
        timeout(OWNER_TIMEOUT, async {
            let id = Uuid::new_v4().to_string();
            let mut request = outgoing_request(
                &id,
                &source,
                OWNER_DISCOVERY,
                json!({ "hostId": host, "conversationId": thread }),
                1,
            );
            request["targetClientId"] = json!(&self.id);
            let probe = Uuid::new_v4().to_string();
            self.frames
                .send(json!({
                    "type": "client-discovery-request", "requestId": probe, "request": request,
                }))
                .await?;
            loop {
                let frame = self.frames.receive().await?;
                if frame["type"] == "client-discovery-response" && frame["requestId"] == probe {
                    if frame["response"]["canHandle"] != true {
                        return Err(IpcError::OwnerMissing);
                    }
                    break;
                }
                decline_request(&mut self.frames, &frame).await?;
            }
            self.frames.send(request).await?;
            let mut reply = response(&mut self.frames, &id).await?;
            // 与旧路由一致，回执来源由已经核实的连接赋值。
            reply["handledByClientId"] = json!(&self.id);
            owner_from_response(&reply, &source, thread, host)?;
            Ok::<(), IpcError>(())
        })
        .await
        .map_err(|_| IpcError::Timeout)??;
        follow_snapshot(self.frames, &source, &self.id, thread, host).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::duplex;

    pub(crate) const THREAD: &str = "synthetic-session";
    pub(crate) const HOST: &str = "local";

    fn snapshot(owner: &str, host: &str, thread: &str, state_id: &str) -> Value {
        json!({
            "type": "broadcast", "method": SNAPSHOT, "version": 14, "sourceClientId": owner,
            "params": {
                "conversationId": thread, "hostId": host,
                "change": { "type": "snapshot", "revision": 1, "conversationState": { "id": state_id, "turns": [] } }
            },
        })
    }

    async fn verify_follow<S: AsyncRead + AsyncWrite + Unpin>(
        frames: &mut Frames<S>,
        owner: &str,
        fake_id: bool,
    ) {
        let follow = frames.receive().await.unwrap();
        assert_eq!(follow["targetClientIds"], json!([owner]));
        assert_eq!(follow["params"]["following"], true);
        assert_eq!(follow["params"]["conversationId"], THREAD);
        for other in [
            snapshot("another-owner", HOST, THREAD, THREAD),
            snapshot(owner, "another-host", THREAD, THREAD),
            snapshot(owner, HOST, "another-thread", "another-thread"),
        ] {
            frames.send(other).await.unwrap();
        }
        frames
            .send(snapshot(
                owner,
                HOST,
                THREAD,
                if fake_id { "wrong-state" } else { THREAD },
            ))
            .await
            .unwrap();
        let retire = frames.receive().await.unwrap();
        assert_eq!(retire["targetClientIds"], json!([owner]));
        assert_eq!(retire["params"]["following"], false);
    }

    async fn accept_direct_probe<S: AsyncRead + AsyncWrite + Unpin>(frames: &mut Frames<S>) {
        let initialize = frames.receive().await.unwrap();
        assert_eq!(initialize["method"], "initialize");
        frames
            .send(json!({
                "type": "response", "requestId": initialize["requestId"], "resultType": "success",
                "result": { "clientId":"synthetic-bridge" }, "version": 6,
            }))
            .await
            .unwrap();
        let discover = frames.receive().await.unwrap();
        assert_eq!(discover["method"], OWNER_DISCOVERY);
        frames.send(json!({
            "type": "client-discovery-request", "requestId": "other-probe", "request": { "method": OWNER_DISCOVERY },
        })).await.unwrap();
        let decline = frames.receive().await.unwrap();
        assert_eq!(decline["response"]["canHandle"], false);
        frames.send(json!({
            "type": "response", "requestId": discover["requestId"], "resultType": "success",
            "handledByClientId": "synthetic-owner", "result": { "hostId":HOST, "conversationId":THREAD },
        })).await.unwrap();
    }

    pub(crate) async fn fake_direct_desktop<S: AsyncRead + AsyncWrite + Unpin>(
        stream: S,
        wrong_state: bool,
    ) {
        let mut frames = Frames(stream);
        accept_direct_probe(&mut frames).await;
        verify_follow(&mut frames, "synthetic-owner", wrong_state).await;
    }

    pub(crate) async fn fake_routed_desktop<S: AsyncRead + AsyncWrite + Unpin>(stream: S) {
        let mut frames = Frames(stream);
        frames.send(json!({
            "type": "request", "requestId": "init-request", "method": "initialize", "version": 5,
            "sourceClientId": "spoofed-number", "pid": 1, "params": { "clientType": "desktop" },
        })).await.unwrap();
        let init = frames.receive().await.unwrap();
        let owner = key(&init["result"]["clientId"]).unwrap();
        assert_ne!(owner, "spoofed-number");
        let probe = frames.receive().await.unwrap();
        assert_eq!(probe["type"], "client-discovery-request");
        assert_eq!(probe["request"]["targetClientId"], owner);
        frames.send(json!({
            "type": "client-discovery-response", "requestId": probe["requestId"], "response": { "canHandle": true },
        })).await.unwrap();
        let discover = frames.receive().await.unwrap();
        frames
            .send(json!({
                "type": "response", "requestId": discover["requestId"], "resultType": "success",
                "handledByClientId": "spoofed-number", "result": { "conversationId": THREAD },
            }))
            .await
            .unwrap();
        verify_follow(&mut frames, owner, false).await;
    }

    #[tokio::test]
    async fn read_selects_the_right_owner_host_and_thread_across_message_versions() {
        for wrong_state in [false, true] {
            // 小缓冲区强制长度和正文分多次从流返回。
            let (bridge, desktop) = duplex(19);
            let (result, ()) = tokio::join!(
                snapshot_from_desktop(bridge, THREAD, HOST, std::future::ready(Ok(()))),
                fake_direct_desktop(desktop, wrong_state),
            );
            if wrong_state {
                assert_eq!(result.unwrap_err(), IpcError::Unverified);
            } else {
                assert_eq!(result.unwrap()["id"], THREAD);
            }
        }
    }

    #[tokio::test]
    async fn routed_peer_uses_connection_identity_instead_of_claimed_client_id() {
        let (bridge, desktop) = duplex(64);
        let (result, ()) = tokio::join!(
            async {
                RouterPeer::accept(bridge)
                    .await
                    .unwrap()
                    .snapshot(THREAD, HOST)
                    .await
            },
            fake_routed_desktop(desktop),
        );
        assert_eq!(result.unwrap()["id"], THREAD);
    }

    #[tokio::test]
    async fn losing_exclusive_ownership_prevents_subscription() {
        let (bridge, desktop) = duplex(64);
        let (result, ()) = tokio::join!(
            snapshot_from_desktop(
                bridge,
                THREAD,
                HOST,
                std::future::ready(Err(IpcError::Unverified))
            ),
            async {
                let mut frames = Frames(desktop);
                accept_direct_probe(&mut frames).await;
                assert_eq!(frames.receive().await.unwrap_err(), IpcError::Unavailable);
            },
        );
        assert_eq!(result.unwrap_err(), IpcError::Unverified);
    }

    #[tokio::test]
    async fn owner_disconnect_retires_the_subscription_before_using_a_late_snapshot() {
        let (bridge, desktop) = duplex(128);
        let (result, ()) = tokio::join!(
            snapshot_from_desktop(bridge, THREAD, HOST, std::future::ready(Ok(()))),
            async {
                let mut frames = Frames(desktop);
                accept_direct_probe(&mut frames).await;
                assert_eq!(frames.receive().await.unwrap()["params"]["following"], true);
                frames
                    .send(json!({
                        "type": "broadcast", "method": "client-status-changed",
                        "params": { "clientId": "synthetic-owner", "status": "disconnected" },
                    }))
                    .await
                    .unwrap();
                assert_eq!(
                    frames.receive().await.unwrap()["params"]["following"],
                    false
                );
            },
        );
        assert_eq!(result.unwrap_err(), IpcError::Unverified);
    }

    #[tokio::test]
    async fn rejects_large_and_truncated_frames() {
        let (reader, mut writer) = duplex(64);
        writer.write_u32_le((MAX_FRAME + 1) as u32).await.unwrap();
        assert_eq!(
            Frames(reader).receive().await.unwrap_err(),
            IpcError::InvalidFrame
        );
        let (reader, mut writer) = duplex(64);
        writer.write_u32_le(2).await.unwrap();
        writer.write_u8(b'{').await.unwrap();
        drop(writer);
        assert_eq!(
            Frames(reader).receive().await.unwrap_err(),
            IpcError::InvalidFrame
        );
    }
}
