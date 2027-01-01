use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fmt, time::Duration};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PAYLOAD: usize = 2 * 1024 * 1024;

#[derive(Debug, Eq, PartialEq)]
pub enum RelayError {
    InvalidConfig,
    Unavailable,
    BadGreeting,
    MissingInstances,
    BadRequest,
    Superseded,
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 不返回底层连接错误，避免把配对材料或本机地址带入日志和界面。
        f.write_str(match self {
            Self::InvalidConfig => "中转连接配置无效",
            Self::Unavailable => "暂时无法连接中转",
            Self::BadGreeting => "中转返回的电脑身份不一致",
            Self::MissingInstances => "中转未开放多实例连接能力",
            Self::BadRequest => "中转请求格式无效",
            Self::Superseded => "中转已有新的电脑连接",
        })
    }
}

impl std::error::Error for RelayError {}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayCapabilities {
    pub host_instances: bool,
    pub client_presence: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Welcome {
    v: u8,
    #[serde(rename = "type")]
    kind: String,
    role: String,
    host_id: String,
    #[serde(default)]
    capabilities: RelayCapabilities,
}

#[derive(Serialize)]
pub struct InstanceStatus<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub generation: &'a str,
    pub online: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayRequest {
    pub v: u8,
    pub request_id: String,
    pub transport_id: String,
    pub device_id: String,
    pub host_id: String,
    pub generation: Option<String>,
    pub expected_generation: Option<String>,
    pub method: String,
    pub params: Value,
    pub first_message_guard: Option<Value>,
}

impl RelayRequest {
    fn valid(&self) -> bool {
        self.v == 1
            && (16..=80).contains(&self.request_id.len())
            && self
                .request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && self.transport_id.len() == 36
            && uuid::Uuid::parse_str(&self.transport_id).is_ok()
            && !self.device_id.trim().is_empty()
            && self.device_id.encode_utf16().count() <= 200
            && !self.host_id.trim().is_empty()
            && self.host_id.encode_utf16().count() <= 200
            && self
                .generation
                .as_ref()
                .is_none_or(|value| !value.is_empty() && value.len() <= 80)
            && self
                .expected_generation
                .as_ref()
                .is_none_or(|value| !value.is_empty() && value.len() <= 80)
            && !self.method.is_empty()
            && self.method.len() <= 128
            && self.params.is_object()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyError {
    pub code: &'static str,
    pub message: &'static str,
}

pub struct RelayConnection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    capabilities: RelayCapabilities,
}

fn relay_url(address: &str) -> Result<Url, RelayError> {
    let url = Url::parse(address).map_err(|_| RelayError::InvalidConfig)?;
    let permitted = match url.scheme() {
        "wss" => url.has_host(),
        "ws" => matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
        _ => false,
    };
    if !permitted
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(RelayError::InvalidConfig);
    }
    Ok(url)
}

pub(crate) fn validate_pairing(address: &str, token: &str, host: &str) -> Result<(), RelayError> {
    if token.is_empty() || token.len() > 4096 || host.trim().is_empty() {
        return Err(RelayError::InvalidConfig);
    }
    relay_url(address)?;
    HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| RelayError::InvalidConfig)?;
    Ok(())
}

impl RelayConnection {
    /// 复用现有中转的 Bearer 握手及 v1 host.ready。URL 和协议消息中不包含令牌。
    pub async fn connect(
        address: &str,
        token: &str,
        host_id: &str,
        label: &str,
        hostname: &str,
        multi_instance: bool,
    ) -> Result<Self, RelayError> {
        validate_pairing(address, token, host_id)?;
        let url = relay_url(address)?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| RelayError::InvalidConfig)?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| RelayError::InvalidConfig)?;
        bearer.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, bearer);

        timeout(CONNECT_TIMEOUT, async {
            let limits = WebSocketConfig::default()
                .max_message_size(Some(MAX_PAYLOAD))
                .max_frame_size(Some(MAX_PAYLOAD))
                .max_write_buffer_size(8 * 1024 * 1024);
            let (mut socket, _) = connect_async_with_config(request, Some(limits), false)
                .await
                .map_err(|_| RelayError::Unavailable)?;
            let welcome = loop {
                match socket.next().await {
                    Some(Ok(Message::Text(message))) => {
                        break serde_json::from_str::<Welcome>(message.as_str())
                            .map_err(|_| RelayError::BadGreeting)?;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        socket.flush().await.map_err(|_| RelayError::Unavailable)?;
                    }
                    _ => return Err(RelayError::Unavailable),
                }
            };
            if welcome.v != 1
                || welcome.kind != "welcome"
                || welcome.role != "host"
                || welcome.host_id != host_id
            {
                return Err(RelayError::BadGreeting);
            }
            if multi_instance && !welcome.capabilities.host_instances {
                return Err(RelayError::MissingInstances);
            }
            let mut connection = Self {
                socket,
                capabilities: welcome.capabilities,
            };
            connection
                .send(json!({
                    "v": 1,
                    "type": "host.ready",
                    "label": label,
                    "hostname": hostname,
                    "connectionType": "codex-desktop"
                }))
                .await?;
            Ok(connection)
        })
        .await
        .map_err(|_| RelayError::Unavailable)?
    }

    pub fn capabilities(&self) -> RelayCapabilities {
        self.capabilities
    }

    pub async fn publish_instances(
        &mut self,
        instances: &[InstanceStatus<'_>],
    ) -> Result<(), RelayError> {
        if !self.capabilities.host_instances {
            return Err(RelayError::MissingInstances);
        }
        self.send(json!({"v": 1, "type": "host.instances", "instances": instances}))
            .await
    }

    /// 只接受已经鉴权中转的请求。实例和代次仍由桥接在读取前核对。
    pub async fn next_request(&mut self) -> Result<Option<RelayRequest>, RelayError> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value =
                        serde_json::from_str(text.as_str()).map_err(|_| RelayError::BadRequest)?;
                    if value["type"] != "request" {
                        continue;
                    }
                    let request: RelayRequest =
                        serde_json::from_value(value).map_err(|_| RelayError::BadRequest)?;
                    if !request.valid() {
                        return Err(RelayError::BadRequest);
                    }
                    return Ok(Some(request));
                }
                Some(Ok(Message::Ping(_))) => {
                    self.socket
                        .flush()
                        .await
                        .map_err(|_| RelayError::Unavailable)?;
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 4001 => {
                    return Err(RelayError::Superseded);
                }
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                _ => return Err(RelayError::Unavailable),
            }
        }
    }

    pub async fn respond(
        &mut self,
        request: &RelayRequest,
        result: Result<Value, ReplyError>,
    ) -> Result<(), RelayError> {
        let mut message = json!({
            "v": 1, "type": "response", "transportId": request.transport_id,
            "hostId": request.host_id,
        });
        if let Some(generation) = &request.generation {
            message["generation"] = json!(generation);
        }
        match result {
            Ok(value) => message["result"] = value,
            Err(error) => {
                message["error"] = json!({
                    "code":error.code, "message":error.message, "outcomeUnknown":error.code == "OUTCOME_UNKNOWN",
                })
            }
        }
        self.send(message).await
    }

    pub(crate) async fn publish_thread_snapshot(
        &mut self,
        host: &str,
        generation: &str,
        thread: &str,
        epoch: &str,
        seq: u64,
        snapshot: &Value,
    ) -> Result<(), RelayError> {
        self.send(json!({
            "v":1, "type":"event", "hostId":host, "generation":generation, "threadId":thread,
            "epoch":epoch, "seq":seq, "kind":"snapshot", "snapshot":snapshot,
        }))
        .await
    }

    pub(crate) async fn send(&mut self, value: Value) -> Result<(), RelayError> {
        let content = value.to_string();
        if content.len() > MAX_PAYLOAD {
            return Err(RelayError::InvalidConfig);
        }
        self.socket
            .send(Message::Text(content.into()))
            .await
            .map_err(|_| RelayError::Unavailable)
    }

    pub async fn close(mut self) {
        let _ = timeout(CLOSE_TIMEOUT, self.socket.close(None)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    #[test]
    fn token_bearing_urls_and_insecure_non_loopback_are_rejected() {
        for url in [
            "ws://example.com/bridge",
            "wss://user:pass@example.com/bridge",
            "wss://example.com/bridge?token=synthetic",
            "wss://example.com/bridge#fragment",
            "file:///example",
        ] {
            assert_eq!(relay_url(url), Err(RelayError::InvalidConfig));
        }
    }

    #[tokio::test]
    async fn authenticates_and_publishes_wire_compatible_manifest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/bridge", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
                assert_eq!(
                    request.headers()[AUTHORIZATION],
                    "Bearer synthetic-host-token"
                );
                assert_eq!(request.uri().path_and_query().unwrap().as_str(), "/bridge");
                Ok(response)
            })
            .await
            .unwrap();
            socket
                .send(Message::Text(
                    json!({
                        "v": 1, "type": "welcome", "role": "host", "hostId": "synthetic-host",
                        "capabilities": {"hostInstances": true, "clientPresence": true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            for kind in ["host.ready", "host.instances"] {
                let message = socket.next().await.unwrap().unwrap();
                let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(value["v"], 1);
                assert_eq!(value["type"], kind);
                assert!(!value.to_string().contains("synthetic-host-token"));
                if kind == "host.instances" {
                    assert_eq!(value["instances"][0]["generation"], "synthetic-generation");
                }
            }
        });
        let mut connection = RelayConnection::connect(
            &url,
            "synthetic-host-token",
            "synthetic-host",
            "测试电脑",
            "fixture",
            true,
        )
        .await
        .unwrap();
        assert!(connection.capabilities().client_presence);
        connection
            .publish_instances(&[InstanceStatus {
                id: "synthetic-host",
                label: "测试电脑",
                generation: "synthetic-generation",
                online: true,
            }])
            .await
            .unwrap();
        server.await.unwrap();
        connection.close().await;
    }
}
