//! Mock Nextcloud, Dropbox and Google Drive servers.
//!
//! All three serve one in-memory tree over HTTP, each in its own dialect,
//! so the real backends can be tested end to end without an account. The
//! mocks follow the services' documented behaviour as Vinkje uses it. They
//! prove the plumbing, not the services: tests against real accounts do
//! that.

pub mod cloud;
mod dropbox;
mod gdrive;
mod nextcloud;

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};

pub use cloud::Cloud;

pub const NEXTCLOUD_USER: &str = "beer";
pub const NEXTCLOUD_PASSWORD: &str = "app-pass";
pub const TOKEN: &str = "test-token";
pub const REFRESH_TOKEN: &str = "test-refresh";

/// One incoming request, taken apart.
pub(crate) struct Call {
    pub method: Method,
    /// The path below the facade's prefix, percent-decoded.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Call {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    pub fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

pub(crate) fn json(status: StatusCode, v: serde_json::Value) -> Response {
    (status, [("content-type", "application/json")], v.to_string()).into_response()
}

pub(crate) fn rfc3339(secs: i64) -> String {
    vinkje_backend::http::format_rfc3339(secs)
}

/// A running mock server. It stops when dropped.
pub struct MockServer {
    pub cloud: Cloud,
    pub base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    pub async fn start() -> Self {
        Self::start_with(Cloud::new()).await
    }

    pub async fn start_with(cloud: Cloud) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        cloud.lock().base = base.clone();
        let app = axum::Router::new().fallback(dispatch).with_state(cloud.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockServer { cloud, base, task }
    }

    /// The server address to give the Nextcloud backend.
    pub fn nextcloud_url(&self) -> String {
        format!("{}/nc", self.base)
    }

    pub fn token_url(&self) -> String {
        format!("{}/token", self.base)
    }
}

async fn dispatch(State(cloud): State<Cloud>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, 1 << 30).await.unwrap_or_default();
    {
        let mut t = cloud.lock();
        t.requests += 1;
        if t.fail_next > 0 {
            t.fail_next -= 1;
            return (StatusCode::SERVICE_UNAVAILABLE, "injected failure").into_response();
        }
    }
    let raw_path = parts.uri.path().to_string();
    let query: Vec<(String, String)> = url::form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes()).into_owned().collect();
    let decode = |p: &str| {
        let fake = format!("http://x/?p={}", p.replace('+', "%2B"));
        url::Url::parse(&fake).ok().and_then(|u| u.query_pairs().next().map(|(_, v)| v.into_owned())).unwrap_or_default()
    };
    let call = |prefix: &str| Call { method: parts.method.clone(), path: decode(&raw_path[prefix.len()..]), query: query.clone(), headers: parts.headers.clone(), body: body.clone() };
    if raw_path == "/token" {
        // Every grant yields the same token: the mocks test the plumbing.
        return json(StatusCode::OK, serde_json::json!({"access_token": TOKEN, "refresh_token": REFRESH_TOKEN, "expires_in": 3600, "token_type": "bearer"}));
    }
    if raw_path.starts_with("/nc/") {
        return nextcloud::handle(&cloud, call("/nc")).await;
    }
    if raw_path.starts_with("/dbx/") {
        return dropbox::handle(&cloud, call("/dbx")).await;
    }
    if raw_path.starts_with("/gd/") {
        return gdrive::handle(&cloud, call("/gd")).await;
    }
    (StatusCode::NOT_FOUND, "no such mock").into_response()
}

pub(crate) fn bearer_ok(call: &Call) -> bool {
    call.header("authorization") == Some(&format!("Bearer {TOKEN}"))
}
