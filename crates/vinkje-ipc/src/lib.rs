//! The protocol between the Vinkje service and everything that talks to it:
//! the command line tool, the app, and the file manager adapters.
//!
//! It is one JSON object per line over a local socket (a named pipe on
//! Windows), simple enough to speak from Swift, Python or C++. A client
//! sends requests and gets one response per request. After `subscribe` it
//! also gets events. The full list of methods is in `docs/protocol.md`.

mod transport;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, broadcast, oneshot};

pub use transport::{Listener, connect};

/// Raised when the meaning of an existing message changes. Adding methods,
/// fields or events does not raise it.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    /// A stable word for programs: `not_found`, `refused`, `bad_request`,
    /// `auth`, `unavailable`, `internal`.
    pub code: String,
    /// A sentence for people.
    pub message: String,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        RpcError { code: code.to_string(), message: message.into() }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new("bad_request", message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }
    pub fn refused(message: impl Into<String>) -> Self {
        Self::new("refused", message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub event: String,
    #[serde(default)]
    pub params: Value,
}

/// Where the service listens. `VINKJE_SOCKET` overrides it.
///
/// - Linux: `$XDG_RUNTIME_DIR/vinkje/v.sock`
/// - macOS: inside the app group container, which the sandboxed File
///   Provider extension may reach
/// - Windows: the named pipe `\\.\pipe\vinkje-<user>`
pub fn default_socket() -> PathBuf {
    if let Some(p) = std::env::var_os("VINKJE_SOCKET") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        PathBuf::from(format!(r"\\.\pipe\vinkje-{user}"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()).unwrap_or_default();
        home.join("Library/Group Containers").join(APP_GROUP).join("v.sock")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dirs = directories::BaseDirs::new();
        let base = dirs
            .as_ref()
            .and_then(|d| d.runtime_dir().map(|p| p.to_path_buf()))
            .or_else(|| dirs.as_ref().map(|d| d.data_local_dir().to_path_buf()))
            .unwrap_or_else(std::env::temp_dir);
        base.join("vinkje").join("v.sock")
    }
}

/// The macOS app group shared by the app, the service and the extension.
pub const APP_GROUP: &str = "group.io.github.berendkleinhaneveld.vinkje";

/// What the service implements.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError>;
    /// Events for clients that subscribed.
    fn events(&self) -> broadcast::Receiver<Event>;
}

/// Accepts clients until the listener fails or the task is dropped.
pub async fn serve(mut listener: Listener, handler: Arc<dyn Handler>) -> std::io::Result<()> {
    loop {
        let stream = listener.accept().await?;
        let handler = handler.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_client(stream, handler).await {
                tracing::debug!("a client went away: {e}");
            }
        });
    }
}

async fn serve_client<S: AsyncRead + AsyncWrite + Send + 'static>(stream: S, handler: Arc<dyn Handler>) -> std::io::Result<()> {
    let (read, write) = tokio::io::split(stream);
    let write = Arc::new(Mutex::new(write));
    let mut lines = BufReader::new(read).lines();
    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    let result = async {
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let req: Request = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let resp = Response { id: 0, result: None, error: Some(RpcError::bad_request(format!("not a request: {e}"))) };
                    send(&write, &resp).await?;
                    continue;
                }
            };
            if req.method == "subscribe" {
                if forwarder.is_none() {
                    let mut events = handler.events();
                    let out = write.clone();
                    forwarder = Some(tokio::spawn(async move {
                        loop {
                            match events.recv().await {
                                Ok(ev) => {
                                    if send(&out, &ev).await.is_err() {
                                        return;
                                    }
                                }
                                // A slow client missed some events. It is
                                // told, so that it can ask for the state.
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    let ev = Event { event: "resync".into(), params: Value::Null };
                                    if send(&out, &ev).await.is_err() {
                                        return;
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => return,
                            }
                        }
                    }));
                }
                send(&write, &Response { id: req.id, result: Some(serde_json::json!({"protocol": PROTOCOL_VERSION})), error: None }).await?;
                continue;
            }
            // Each request runs on its own, so a slow one (a sign-in that
            // waits for the browser) does not hold up the status queries
            // that share the connection.
            let (handler, out) = (handler.clone(), write.clone());
            tokio::spawn(async move {
                let resp = match handler.call(&req.method, req.params).await {
                    Ok(v) => Response { id: req.id, result: Some(v), error: None },
                    Err(e) => Response { id: req.id, result: None, error: Some(e) },
                };
                let _ = send(&out, &resp).await;
            });
        }
        Ok(())
    }
    .await;
    if let Some(f) = forwarder {
        f.abort();
    }
    result
}

async fn send<W: AsyncWrite + Unpin, T: Serialize>(write: &Mutex<W>, message: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut w = write.lock().await;
    w.write_all(&line).await?;
    w.flush().await
}

type Waiting = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// A connection to the service.
pub struct Client {
    write: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    waiting: Waiting,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Client {
    /// Connects to the service at the default address.
    pub async fn connect_default() -> std::io::Result<Self> {
        Self::connect(&default_socket()).await
    }

    pub async fn connect(socket: &std::path::Path) -> std::io::Result<Self> {
        let stream = connect(socket).await?;
        let (read, write) = tokio::io::split(stream);
        let waiting: Waiting = Arc::default();
        let (events, _) = broadcast::channel(256);
        let (w, ev) = (waiting.clone(), events.clone());
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if v.get("event").is_some() {
                    if let Ok(e) = serde_json::from_value::<Event>(v) {
                        let _ = ev.send(e);
                    }
                } else if let Ok(resp) = serde_json::from_value::<Response>(v) {
                    if let Some(tx) = w.lock().unwrap().remove(&resp.id) {
                        let _ = tx.send(match resp.error {
                            Some(e) => Err(e),
                            None => Ok(resp.result.unwrap_or(Value::Null)),
                        });
                    }
                }
            }
            // The service went away: fail whoever is still waiting.
            for (_, tx) in w.lock().unwrap().drain() {
                let _ = tx.send(Err(RpcError::new("unavailable", "the Vinkje service closed the connection")));
            }
        });
        Ok(Client { write: Mutex::new(Box::new(write)), waiting, next_id: AtomicU64::new(1), events, reader })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let req = Request { id, method: method.to_string(), params };
        if let Err(e) = send(&self.write, &req).await {
            self.waiting.lock().unwrap().remove(&id);
            return Err(RpcError::new("unavailable", format!("cannot reach the Vinkje service: {e}")));
        }
        rx.await.unwrap_or_else(|_| Err(RpcError::new("unavailable", "the Vinkje service closed the connection")))
    }

    /// Asks for events and returns where they arrive.
    pub async fn subscribe(&self) -> Result<broadcast::Receiver<Event>, RpcError> {
        let rx = self.events.subscribe();
        self.call("subscribe", Value::Null).await?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(broadcast::Sender<Event>);

    #[async_trait]
    impl Handler for Echo {
        async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
            match method {
                "echo" => Ok(params),
                "slow" => {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    Ok(Value::from("slow"))
                }
                "shout" => {
                    let _ = self.0.send(Event { event: "shouted".into(), params });
                    Ok(Value::Null)
                }
                other => Err(RpcError::not_found(format!("no method {other}"))),
            }
        }
        fn events(&self) -> broadcast::Receiver<Event> {
            self.0.subscribe()
        }
    }

    #[tokio::test]
    async fn requests_responses_and_events() {
        let dir = tempfile::tempdir().unwrap();
        let socket = if cfg!(windows) { PathBuf::from(format!(r"\\.\pipe\vinkje-test-{}", std::process::id())) } else { dir.path().join("v.sock") };
        let listener = Listener::bind(&socket).unwrap();
        let (tx, _) = broadcast::channel(16);
        let server = tokio::spawn(serve(listener, Arc::new(Echo(tx))));

        let client = Arc::new(Client::connect(&socket).await.unwrap());
        assert_eq!(client.call("echo", serde_json::json!({"a": [1, "ü"]})).await.unwrap(), serde_json::json!({"a": [1, "ü"]}));
        let err = client.call("nope", Value::Null).await.unwrap_err();
        assert_eq!(err.code, "not_found");

        // A slow request does not block a fast one on the same connection.
        let c = client.clone();
        let slow = tokio::spawn(async move { c.call("slow", Value::Null).await });
        let start = std::time::Instant::now();
        client.call("echo", Value::Null).await.unwrap();
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
        assert_eq!(slow.await.unwrap().unwrap(), "slow");

        let mut events = client.subscribe().await.unwrap();
        client.call("shout", serde_json::json!("hi")).await.unwrap();
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        assert_eq!((ev.event.as_str(), ev.params), ("shouted", serde_json::json!("hi")));

        // A second client works next to the first.
        let other = Client::connect(&socket).await.unwrap();
        assert_eq!(other.call("echo", Value::from(7)).await.unwrap(), 7);

        server.abort();
    }

    #[test]
    fn messages_have_the_documented_shape() {
        let req: Request = serde_json::from_str(r#"{"id":3,"method":"status"}"#).unwrap();
        assert_eq!(req.params, Value::Null);
        let ok = serde_json::to_string(&Response { id: 3, result: Some(Value::from(1)), error: None }).unwrap();
        assert_eq!(ok, r#"{"id":3,"result":1}"#);
        let err = serde_json::to_string(&Response { id: 3, result: None, error: Some(RpcError::refused("no")) }).unwrap();
        assert_eq!(err, r#"{"id":3,"error":{"code":"refused","message":"no"}}"#);
    }
}
