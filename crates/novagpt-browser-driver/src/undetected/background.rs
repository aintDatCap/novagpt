//! Background-safe CDP commands for a specific tab in NovaGPT-owned Chrome.
//! Unlike WebDriver `switch to window`, targeting a page's CDP endpoint does
//! not request foreground activation. This transport is internal only: no
//! arbitrary JavaScript, URLs, or debugging ports come from MCP callers.
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as CacheMutex},
};
use tokio::{
    net::TcpStream,
    sync::Mutex,
    time::{Duration, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::UpstreamError;

const MAX_TARGETS_BYTES: usize = 128 * 1024;
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_EXPRESSION_BYTES: usize = 256 * 1024;
const MAX_CACHED_TARGETS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

type CdpSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type TargetSlot = Arc<Mutex<Option<CdpConnection>>>;
type TargetCache = Arc<CacheMutex<HashMap<String, TargetSlot>>>;

struct CdpConnection {
    socket: CdpSocket,
    next_id: u64,
}

impl CdpConnection {
    async fn connect(ws: String) -> Result<Self, UpstreamError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_REPLY_BYTES))
            .max_frame_size(Some(MAX_REPLY_BYTES));
        let (socket, _) = timeout(
            CONNECT_TIMEOUT,
            connect_async_with_config(ws, Some(config), false),
        )
        .await
        .map_err(|_| UpstreamError::Timeout)?
        .map_err(|_| UpstreamError::WebDriver)?;
        Ok(Self { socket, next_id: 1 })
    }

    async fn command(&mut self, method: &str, params: &Value) -> Result<Value, UpstreamError> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(UpstreamError::Protocol)?;
        let request = json!({"id":id,"method":method,"params":params});
        // Bound both the write and the entire response loop, including events.
        timeout(COMMAND_TIMEOUT, async {
            self.socket
                .send(Message::Text(request.to_string().into()))
                .await
                .map_err(|_| UpstreamError::WebDriver)?;
            while let Some(frame) = self.socket.next().await {
                let frame = frame.map_err(|error| match error {
                    tokio_tungstenite::tungstenite::Error::Capacity(_) => UpstreamError::TooLarge,
                    _ => UpstreamError::Protocol,
                })?;
                match frame {
                    Message::Text(text) => {
                        if text.len() > MAX_REPLY_BYTES {
                            return Err(UpstreamError::TooLarge);
                        }
                        let value: Value =
                            serde_json::from_str(&text).map_err(|_| UpstreamError::Protocol)?;
                        if value["id"] == json!(id) {
                            if value.get("error").is_some() {
                                return Err(UpstreamError::Protocol);
                            }
                            return Ok(value["result"].clone());
                        }
                    }
                    Message::Ping(_) => {
                        // Tungstenite queues the pong automatically.
                        self.socket
                            .flush()
                            .await
                            .map_err(|_| UpstreamError::WebDriver)?;
                    }
                    Message::Close(_) => return Err(UpstreamError::WebDriver),
                    _ => {}
                }
            }
            Err(UpstreamError::WebDriver)
        })
        .await
        .map_err(|_| UpstreamError::Timeout)?
    }
}

#[derive(Clone)]
pub struct BackgroundTarget {
    endpoint: CdpEndpoint,
    id: String,
}

/// Shared loopback transport; authorization of the target belongs to callers.
#[derive(Clone)]
pub struct CdpEndpoint {
    port: u16,
    http: Client,
    connections: TargetCache,
}

#[derive(Debug, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub websocket: Option<String>,
}

impl CdpEndpoint {
    pub fn new(port: u16) -> Result<Self, UpstreamError> {
        if port == 0 {
            return Err(UpstreamError::Protocol);
        }
        let http = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| UpstreamError::Protocol)?;
        Ok(Self {
            port,
            http,
            connections: Arc::new(CacheMutex::new(HashMap::new())),
        })
    }

    pub async fn targets(&self) -> Result<Vec<CdpTarget>, UpstreamError> {
        let response = self
            .http
            .get(format!("http://127.0.0.1:{}/json/list", self.port))
            .send()
            .await
            .map_err(|_| UpstreamError::WebDriver)?;
        if !response.status().is_success() {
            return Err(UpstreamError::WebDriver);
        }
        let bytes = super::read_bounded_body(response, MAX_TARGETS_BYTES).await?;
        serde_json::from_slice(&bytes).map_err(|_| UpstreamError::Protocol)
    }

    fn websocket(&self, target: &CdpTarget) -> Result<String, UpstreamError> {
        if target.kind != "page" || !valid_target_id(&target.id) {
            return Err(UpstreamError::Protocol);
        }
        let ws = target.websocket.as_deref().ok_or(UpstreamError::Protocol)?;
        let expected = format!("ws://127.0.0.1:{}/devtools/page/{}", self.port, target.id);
        let localhost = format!("ws://localhost:{}/devtools/page/{}", self.port, target.id);
        if ws != expected && ws != localhost {
            return Err(UpstreamError::Protocol);
        }
        Ok(expected)
    }

    /// Endpoint clones share a bounded cache; independent target I/O never
    /// holds the cache lock. A slot in use (including lock waiters) cannot
    /// be evicted, so there is at most one active batch per target.
    fn target_slot(&self, id: &str) -> Result<TargetSlot, UpstreamError> {
        let mut cache = self
            .connections
            .lock()
            .map_err(|_| UpstreamError::Protocol)?;
        if let Some(slot) = cache.get(id) {
            return Ok(Arc::clone(slot));
        }
        if cache.len() >= MAX_CACHED_TARGETS {
            let idle = cache
                .iter()
                .find(|(_, slot)| Arc::strong_count(slot) == 1)
                .map(|(key, _)| key.clone())
                .ok_or(UpstreamError::Timeout)?;
            cache.remove(&idle);
        }
        let slot = Arc::new(Mutex::new(None));
        cache.insert(id.to_owned(), Arc::clone(&slot));
        Ok(slot)
    }

    /// Commands are ordered on one CDP socket. The target is immutable and
    /// independently selected; worker A cannot change worker B's tab.
    async fn commands_for(
        &self,
        target: &CdpTarget,
        requests: &[(&str, Value)],
    ) -> Result<Vec<Value>, UpstreamError> {
        if requests.is_empty() || requests.len() > 4 {
            return Err(UpstreamError::Protocol);
        }
        for (method, params) in requests {
            if method.is_empty()
                || method.len() > 128
                || !method
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.')
                || serde_json::to_vec(params)
                    .map_err(|_| UpstreamError::Protocol)?
                    .len()
                    > MAX_REPLY_BYTES
            {
                return Err(UpstreamError::Protocol);
            }
        }
        // Validate even on a cache hit: the caller's current target record
        // must authorize exactly this page and loopback endpoint.
        let ws = self.websocket(target)?;
        let slot = self.target_slot(&target.id)?;
        let mut stored = timeout(COMMAND_TIMEOUT, slot.lock())
            .await
            .map_err(|_| UpstreamError::Timeout)?;
        // Move the socket out before any fallible/cancellable I/O. Only a
        // successful complete batch returns it to the slot. Dropping this
        // future after a possible write closes the socket, never replays it.
        let mut connection = match stored.take() {
            Some(connection) => connection,
            None => CdpConnection::connect(ws).await?,
        };
        let mut results = Vec::with_capacity(requests.len());
        for (method, params) in requests {
            results.push(connection.command(method, params).await?);
        }
        *stored = Some(connection);
        Ok(results)
    }

    pub async fn evaluate(
        &self,
        target: &CdpTarget,
        expression: &str,
    ) -> Result<Value, UpstreamError> {
        if expression.is_empty()
            || expression.len() > MAX_EXPRESSION_BYTES
            || expression.contains('\0')
        {
            return Err(UpstreamError::Protocol);
        }
        let results = self
            .commands_for(
                target,
                &[(
                    "Runtime.evaluate",
                    json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
                )],
            )
            .await?;
        let result = results.into_iter().next().ok_or(UpstreamError::Protocol)?;
        if result.get("exceptionDetails").is_some() {
            return Err(UpstreamError::Protocol);
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }
}

impl BackgroundTarget {
    pub fn new(port: u16, handle: &str) -> Result<Self, UpstreamError> {
        let id = handle.strip_prefix("CDwindow-").unwrap_or(handle);
        if !valid_target_id(id) {
            return Err(UpstreamError::Protocol);
        }
        Ok(Self {
            endpoint: CdpEndpoint::new(port)?,
            id: id.to_owned(),
        })
    }

    async fn target(&self) -> Result<CdpTarget, UpstreamError> {
        self.endpoint
            .targets()
            .await?
            .into_iter()
            .find(|target| target.id == self.id && target.kind == "page")
            .ok_or(UpstreamError::WebDriver)
    }

    pub async fn commands(&self, requests: &[(&str, Value)]) -> Result<Vec<Value>, UpstreamError> {
        self.endpoint
            .commands_for(&self.target().await?, requests)
            .await
    }

    pub async fn command(&self, method: &str, params: Value) -> Result<Value, UpstreamError> {
        self.commands(&[(method, params)])
            .await?
            .into_iter()
            .next()
            .ok_or(UpstreamError::Protocol)
    }

    /// Raise and focus exactly this tab. Only input that a human would see
    /// may request activation; ordinary observation must not.
    pub async fn bring_to_front(&self) -> Result<(), UpstreamError> {
        self.command("Page.bringToFront", json!({}))
            .await
            .map(|_| ())
    }

    pub async fn evaluate(&self, expression: &str) -> Result<Value, UpstreamError> {
        self.endpoint
            .evaluate(&self.target().await?, expression)
            .await
    }
}

pub fn valid_target_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_target(port: u16, id: &str) -> CdpTarget {
        CdpTarget {
            id: id.into(),
            kind: "page".into(),
            title: String::new(),
            url: String::new(),
            websocket: Some(format!("ws://127.0.0.1:{port}/devtools/page/{id}")),
        }
    }

    async fn receive_request<S>(socket: &mut WebSocketStream<S>) -> Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let frame = socket.next().await.expect("request").expect("frame");
        serde_json::from_str(frame.to_text().expect("text")).expect("JSON")
    }

    async fn send_result<S>(socket: &mut WebSocketStream<S>, request: &Value, result: Value)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        socket
            .send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("reply");
    }

    #[tokio::test]
    async fn persistent_connections_isolate_concurrent_targets() {
        use tokio::{net::TcpListener, sync::Barrier, task::JoinSet};
        use tokio_tungstenite::{
            accept_hdr_async,
            tungstenite::handshake::server::{Callback, ErrorResponse, Request, Response},
        };

        struct CaptureTarget<'a>(&'a mut String);

        impl Callback for CaptureTarget<'_> {
            fn on_request(
                self,
                request: &Request,
                response: Response,
            ) -> Result<Response, ErrorResponse> {
                *self.0 = request
                    .uri()
                    .path()
                    .strip_prefix("/devtools/page/")
                    .unwrap()
                    .to_owned();
                Ok(response)
            }
        }

        for count in [1, 2, 4, 6, 8, 12] {
            timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let barrier = Arc::new(Barrier::new(count));
                let server = async {
                    let mut sockets = JoinSet::new();
                    for _ in 0..count {
                        let (stream, _) = listener.accept().await.unwrap();
                        let barrier = Arc::clone(&barrier);
                        sockets.spawn(async move {
                            let mut target_id = String::new();
                            let mut socket =
                                accept_hdr_async(stream, CaptureTarget(&mut target_id))
                                    .await
                                    .unwrap();
                            assert!(valid_target_id(&target_id));
                            for expected_id in 1..=3 {
                                let request = receive_request(&mut socket).await;
                                assert_eq!(request["id"], json!(expected_id));
                                assert_eq!(request["params"]["target"], target_id);
                                barrier.wait().await;
                                send_result(&mut socket, &request, json!(target_id)).await;
                            }
                        });
                    }
                    while let Some(result) = sockets.join_next().await {
                        result.unwrap();
                    }
                };
                let endpoint = CdpEndpoint::new(port).unwrap();
                let clients = futures_util::future::join_all((0..count).map(|index| {
                    let endpoint = endpoint.clone();
                    async move {
                        let id = format!("{index:04X}");
                        let mut target = mock_target(port, &id);
                        let requests = [
                            ("Fixture.first", json!({"target":id})),
                            ("Fixture.second", json!({"target":id})),
                        ];
                        assert_eq!(
                            endpoint.commands_for(&target, &requests).await.unwrap(),
                            vec![json!(id), json!(id)],
                        );
                        target.websocket =
                            Some(format!("ws://127.0.0.1:{port}/devtools/page/FFFF"));
                        assert_eq!(
                            endpoint.commands_for(&target, &requests).await.unwrap_err(),
                            UpstreamError::Protocol,
                        );
                        target = mock_target(port, &id);
                        assert_eq!(
                            endpoint
                                .clone()
                                .commands_for(&target, &[("Fixture.third", json!({"target":id}))])
                                .await
                                .unwrap(),
                            vec![json!(id)],
                        );
                    }
                }));
                tokio::join!(server, clients);
            })
            .await
            .unwrap_or_else(|_| panic!("concurrency fixture stalled at {count} targets"));
        }
    }

    #[tokio::test]
    async fn disconnected_batch_is_not_replayed_and_next_command_reconnects() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let warm = receive_request(&mut socket).await;
                send_result(&mut socket, &warm, json!("warm")).await;
                let mutation = receive_request(&mut socket).await;
                assert_eq!(mutation["id"], 2);
                assert_eq!(mutation["method"], "Fixture.mutate");
                // The operation may have executed, but its response is lost.
                drop(socket);

                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let next = receive_request(&mut socket).await;
                assert_eq!(next["id"], 1);
                assert_eq!(next["method"], "Fixture.next");
                send_result(&mut socket, &next, json!("fresh")).await;
            };
            let client = async {
                let endpoint = CdpEndpoint::new(port).unwrap();
                let target = mock_target(port, "ABCD");
                endpoint
                    .commands_for(&target, &[("Fixture.warm", json!({}))])
                    .await
                    .unwrap();
                assert!(
                    endpoint
                        .commands_for(
                            &target,
                            &[
                                ("Fixture.mutate", json!({"value":1})),
                                ("Fixture.mutate", json!({"value":2})),
                            ]
                        )
                        .await
                        .is_err()
                );
                assert_eq!(
                    endpoint
                        .commands_for(&target, &[("Fixture.next", json!({}))])
                        .await
                        .unwrap(),
                    vec![json!("fresh")],
                );
            };
            tokio::join!(server, client);
        })
        .await
        .expect("disconnect fixture deadline");
    }

    #[tokio::test]
    async fn cancelling_in_flight_command_discards_socket_and_releases_target() {
        use tokio::{net::TcpListener, sync::oneshot};
        use tokio_tungstenite::accept_async;

        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (sent, received) = oneshot::channel();
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let mutation = receive_request(&mut socket).await;
                assert_eq!(mutation["method"], "Fixture.mutate");
                sent.send(()).unwrap();
                assert!(matches!(socket.next().await, None | Some(Err(_))));
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let next = receive_request(&mut socket).await;
                assert_eq!(next["id"], 1);
                assert_eq!(next["method"], "Fixture.next");
                send_result(&mut socket, &next, json!("fresh")).await;
            };
            let client = async {
                let endpoint = CdpEndpoint::new(port).unwrap();
                let clone = endpoint.clone();
                let request = tokio::spawn(async move {
                    clone
                        .commands_for(
                            &mock_target(port, "ABCD"),
                            &[("Fixture.mutate", json!({"value":1}))],
                        )
                        .await
                });
                received.await.unwrap();
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
                assert_eq!(
                    endpoint
                        .commands_for(&mock_target(port, "ABCD"), &[("Fixture.next", json!({}))])
                        .await
                        .unwrap(),
                    vec![json!("fresh")],
                );
            };
            tokio::join!(server, client);
        })
        .await
        .expect("cancellation fixture deadline");
    }

    #[tokio::test]
    async fn concurrent_batches_for_one_target_do_not_interleave() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                for first_id in [1, 3] {
                    let first = receive_request(&mut socket).await;
                    let group = first["params"]["group"].clone();
                    assert_eq!(first["id"], first_id);
                    assert_eq!(first["method"], "Fixture.begin");
                    send_result(&mut socket, &first, group.clone()).await;
                    let second = receive_request(&mut socket).await;
                    assert_eq!(second["id"], first_id + 1);
                    assert_eq!(second["method"], "Fixture.end");
                    assert_eq!(second["params"]["group"], group);
                    send_result(&mut socket, &second, group).await;
                }
            };
            let endpoint = CdpEndpoint::new(port).unwrap();
            let clients = futures_util::future::join_all((0..2).map(|group| {
                let endpoint = endpoint.clone();
                async move {
                    assert_eq!(
                        endpoint
                            .commands_for(
                                &mock_target(port, "ABCD"),
                                &[
                                    ("Fixture.begin", json!({"group":group})),
                                    ("Fixture.end", json!({"group":group})),
                                ]
                            )
                            .await
                            .unwrap(),
                        vec![json!(group), json!(group)],
                    );
                }
            }));
            tokio::join!(server, clients);
        })
        .await
        .expect("same-target fixture deadline");
    }

    #[tokio::test]
    async fn command_timeout_discards_socket_and_next_command_reconnects() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        timeout(COMMAND_TIMEOUT + Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let request = receive_request(&mut socket).await;
                assert_eq!(request["method"], "Fixture.silent");
                assert!(matches!(socket.next().await, None | Some(Err(_))));
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let next = receive_request(&mut socket).await;
                assert_eq!(next["id"], 1);
                assert_eq!(next["method"], "Fixture.next");
                send_result(&mut socket, &next, json!("fresh")).await;
            };
            let client = async {
                let endpoint = CdpEndpoint::new(port).unwrap();
                let target = mock_target(port, "ABCD");
                assert_eq!(
                    endpoint
                        .commands_for(&target, &[("Fixture.silent", json!({}))])
                        .await
                        .unwrap_err(),
                    UpstreamError::Timeout,
                );
                assert_eq!(
                    endpoint
                        .commands_for(&target, &[("Fixture.next", json!({}))])
                        .await
                        .unwrap(),
                    vec![json!("fresh")],
                );
            };
            tokio::join!(server, client);
        })
        .await
        .expect("command timeout fixture deadline");
    }

    #[test]
    fn target_cache_is_bounded_and_does_not_evict_active_slots() {
        let endpoint = CdpEndpoint::new(9222).unwrap();
        let mut active = Vec::new();
        for index in 0..MAX_CACHED_TARGETS {
            active.push(endpoint.target_slot(&format!("{index:04X}")).unwrap());
        }
        assert!(endpoint.target_slot("FFFF").is_err());
        assert!(Arc::ptr_eq(
            &active[0],
            &endpoint.target_slot("0000").unwrap()
        ));
        active.pop();
        assert!(endpoint.target_slot("FFFF").is_ok());
        assert_eq!(
            endpoint.connections.lock().unwrap().len(),
            MAX_CACHED_TARGETS
        );
    }

    #[test]
    fn only_exact_chromedriver_target_handles_are_accepted() {
        assert!(BackgroundTarget::new(9222, "CDwindow-ABCDEF0123456789").is_ok());
        assert!(BackgroundTarget::new(9222, "ABCDEF0123456789").is_ok());
        for handle in [
            "CDwindow-",
            "CDwindow-../other",
            "other",
            "CDwindow-xyz",
            "CDwindow-123/2",
        ] {
            assert!(BackgroundTarget::new(9222, handle).is_err());
        }
        assert!(BackgroundTarget::new(0, "CDwindow-ABCD").is_err());
    }

    #[test]
    fn exact_target_websocket_is_validated_and_normalized_to_loopback() {
        let endpoint = CdpEndpoint::new(9222).unwrap();
        let mut target = CdpTarget {
            id: "abcd".into(),
            kind: "page".into(),
            title: String::new(),
            url: String::new(),
            websocket: Some("ws://localhost:9222/devtools/page/abcd".into()),
        };
        assert_eq!(
            endpoint.websocket(&target).unwrap(),
            "ws://127.0.0.1:9222/devtools/page/abcd"
        );
        for bad in [
            "ws://127.0.0.1:9222/devtools/page/eeee",
            "ws://127.0.0.1:9223/devtools/page/abcd",
            "ws://example.com:9222/devtools/page/abcd",
        ] {
            target.websocket = Some(bad.into());
            assert!(endpoint.websocket(&target).is_err());
        }
    }

    #[tokio::test]
    async fn chunked_target_list_is_rejected_at_streaming_limit() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let body = vec![b'x'; MAX_TARGETS_BYTES + 1];
            let header = format!("{:x}\r\n", body.len());
            stream.write_all(header.as_bytes()).await.unwrap();
            let _ = stream.write_all(&body).await;
            let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
        });
        assert_eq!(
            CdpEndpoint::new(port).unwrap().targets().await.unwrap_err(),
            UpstreamError::TooLarge
        );
        server.await.unwrap();
    }

    /// Opt-in compositor smoke test. It touches only a disposable Chrome
    /// profile and restores the window that was focused before launching.
    /// Niri exposes focused-window state; X11/macOS/other Wayland compositors
    /// require separate manual confirmation.
    #[tokio::test]
    #[ignore = "requires a live niri Wayland session, Chrome and a cached/available ChromeDriver"]
    async fn real_niri_focus_remains_elsewhere_during_concurrent_background_input() {
        use crate::undetected::{ChromeDriverStore, DriverChoice, ManagedConfig, UndetectedChrome};
        use std::{path::Path, sync::Arc};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            process::Command,
        };

        async fn niri(args: &[&str]) -> String {
            let output = Command::new("niri")
                .args(args)
                .output()
                .await
                .expect("niri");
            assert!(output.status.success(), "niri command failed");
            String::from_utf8(output.stdout).expect("JSON")
        }
        let initial: Value = serde_json::from_str(&niri(&["msg", "-j", "focused-window"]).await)
            .expect("initial focus");
        let focus_id = initial["id"].as_u64().expect("focused window id");
        let id_text = focus_id.to_string();

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture server");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0_u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let body = "<html><head><title>Background target</title></head><body><input id='entry'><button id='send' onclick=\"document.querySelector('#out').textContent=document.querySelector('#entry').value\">Go</button><p id='out'>unchanged</p></body></html>";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let root = tempfile::tempdir().expect("profile");
        let store = ChromeDriverStore::new(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/novagpt-chromedriver-store"),
        )
        .expect("store");
        let chrome = crate::undetected::discover_chrome(None).expect("Chrome");
        let driver = UndetectedChrome::launch(ManagedConfig::new(
            chrome,
            root.path().join("profile"),
            DriverChoice::Install(Arc::new(store)),
        ))
        .await
        .expect("launch");
        let url = format!("http://127.0.0.1:{port}/");
        let first = driver.new_tab(&url).await.expect("first");
        let second = driver.new_tab(&url).await.expect("second");
        let a = BackgroundTarget::new(driver.debug_port(), first.handle()).expect("a");
        let b = BackgroundTarget::new(driver.debug_port(), second.handle()).expect("b");
        // ChromeDriver's pageLoadStrategy=none can return before navigation
        // commits. Wait for both fixture pages before sampling desktop focus.
        let mut loaded = false;
        for _ in 0..40 {
            if a.evaluate("document.title").await.ok() == Some(json!("Background target"))
                && b.evaluate("document.title").await.ok() == Some(json!("Background target"))
            {
                loaded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(loaded, "both disposable fixture tabs must be ready");

        // Chrome may activate once at launch. Explicitly return focus to the
        // previously selected user's application before background work.
        let focused = Command::new("niri")
            .args(["msg", "action", "focus-window", "--id", &id_text])
            .output()
            .await
            .expect("focus other app");
        assert!(focused.status.success(), "focus restoration");
        assert_eq!(
            serde_json::from_str::<Value>(&niri(&["msg", "-j", "focused-window"]).await)
                .expect("focus")["id"],
            json!(focus_id),
        );

        for _ in 0..8 {
            assert_eq!(
                a.evaluate("document.title").await.expect("first tab"),
                "Background target"
            );
            assert_eq!(
                b.evaluate("document.title").await.expect("second tab"),
                "Background target"
            );
            assert_eq!(
                serde_json::from_str::<Value>(&niri(&["msg", "-j", "focused-window"]).await)
                    .expect("focus")["id"],
                json!(focus_id),
                "ordinary background polling must not activate Chrome"
            );
        }
        assert_eq!(
            a.evaluate("(() => { const el=document.querySelector('#entry'); el.focus(); return document.activeElement === el })()")
                .await.expect("editor focus"), json!(true),
        );
        a.command("Input.insertText", json!({"text":"background text"}))
            .await
            .expect("input");
        let point = a.evaluate("(() => {const r=document.querySelector('#send').getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()")
            .await.expect("button bounds");
        let x = point["x"].as_f64().expect("x");
        let y = point["y"].as_f64().expect("y");
        a.commands(&[
            (
                "Input.dispatchMouseEvent",
                json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}),
            ),
            (
                "Input.dispatchMouseEvent",
                json!({"type":"mouseReleased","x":x,"y":y,"button":"left","clickCount":1}),
            ),
        ])
        .await
        .expect("background click");
        assert_eq!(
            a.evaluate("document.querySelector('#out').textContent")
                .await
                .expect("output"),
            "background text",
        );
        assert_eq!(
            b.evaluate("document.querySelector('#out').textContent")
                .await
                .expect("isolated"),
            "unchanged",
        );
        assert_eq!(
            serde_json::from_str::<Value>(&niri(&["msg", "-j", "focused-window"]).await)
                .expect("final focus")["id"],
            json!(focus_id),
            "background CDP input must not steal desktop focus",
        );
        driver.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn background_target_can_raise_its_own_tab() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock");
        let port = listener.local_addr().expect("port").port();
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("HTTP");
            let mut request = [0; 4096];
            let count = stream.read(&mut request).await.expect("read");
            assert!(String::from_utf8_lossy(&request[..count]).starts_with("GET /json/list"));
            let body = json!([
                {"id":"ABCDEF","type":"page","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/ABCDEF")}
            ]).to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await
                .expect("write");
            drop(stream);
            let (stream, _) = listener.accept().await.expect("WS");
            let mut socket = accept_async(stream).await.expect("accept");
            let frame = socket.next().await.expect("frame").expect("valid");
            let data: Value = serde_json::from_str(frame.to_text().expect("text")).expect("JSON");
            assert_eq!(data["method"], "Page.bringToFront");
            socket
                .send(Message::Text(
                    json!({"id":1,"result":{}}).to_string().into(),
                ))
                .await
                .expect("respond");
        });
        let target = BackgroundTarget::new(port, "CDwindow-ABCDEF").expect("target");
        target.bring_to_front().await.expect("activate");
        fixture.await.expect("fixture");
    }

    #[tokio::test]
    async fn background_cdp_reads_exact_target_without_window_activation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock");
        let port = listener.local_addr().expect("port").port();
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("HTTP");
            let mut request = [0; 4096];
            let count = stream.read(&mut request).await.expect("read");
            assert!(String::from_utf8_lossy(&request[..count]).starts_with("GET /json/list"));
            let body = json!([
                {"id":"ABCDEF","type":"page","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/ABCDEF")},
                {"id":"OTHER","type":"page","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/OTHER")}
            ]).to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await
                .expect("write");
            drop(stream);
            let (stream, _) = listener.accept().await.expect("WS");
            let mut socket = accept_async(stream).await.expect("accept");
            let frame = socket.next().await.expect("frame").expect("valid");
            let data: Value = serde_json::from_str(frame.to_text().expect("text")).expect("JSON");
            assert_eq!(data["method"], "Runtime.evaluate");
            assert_eq!(data["params"]["expression"], "location.href");
            socket
                .send(Message::Text(
                    json!({"id":1,"result":{"result":{"value":"https://chatgpt.com/"}}})
                        .to_string()
                        .into(),
                ))
                .await
                .expect("respond");
        });
        let target = BackgroundTarget::new(port, "CDwindow-ABCDEF").expect("target");
        assert_eq!(
            target.evaluate("location.href").await.expect("evaluate"),
            "https://chatgpt.com/"
        );
        fixture.await.expect("fixture");
    }
}
