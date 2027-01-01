//! The Dropbox backend.
//!
//! Dropbox has one change feed for the whole account: `list_folder` with a
//! cursor, and a long poll that returns when the cursor is out of date.
//! Dropbox addresses files by path and treats paths case-insensitively,
//! while the engine works with stable ids and parent links, so this
//! backend translates between the two with the engine's index.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use vinkje_backend::hash::{ContentHash, HashKind};
use vinkje_backend::http::{self, Auth, Limits};
use vinkje_backend::oauth::{OAuthConfig, TokenSource};
use vinkje_backend::{
    AccountInfo, Backend, BackendError, Capabilities, Change, ChangeSet, ErrorKind, Kind, Progress, RemoteId, RemoteIndex, RemoteItem,
    Result, child_path,
};

/// The largest file `files/upload` takes in one request.
const SINGLE_UPLOAD_MAX: u64 = 150 * 1024 * 1024;
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;
const ROOT: &str = "dropbox:root";

pub const SCOPES: &[&str] = &[
    "account_info.read",
    "files.metadata.read",
    "files.metadata.write",
    "files.content.read",
    "files.content.write",
    "sharing.read",
    "sharing.write",
];

/// The fixed port of the sign-in redirect. Dropbox wants the redirect
/// address registered exactly, so it cannot be a random one.
pub const REDIRECT_PORT: u16 = 47650;

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub api: String,
    pub content: String,
    pub notify: String,
    pub authorize: String,
    pub token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            api: "https://api.dropboxapi.com/2".into(),
            content: "https://content.dropboxapi.com/2".into(),
            notify: "https://notify.dropboxapi.com/2".into(),
            authorize: "https://www.dropbox.com/oauth2/authorize".into(),
            token: "https://api.dropboxapi.com/oauth2/token".into(),
        }
    }
}

/// The sign-in settings for a Dropbox app key.
pub fn oauth_config(app_key: &str, app_secret: Option<&str>, endpoints: &Endpoints) -> OAuthConfig {
    OAuthConfig {
        auth_url: endpoints.authorize.clone(),
        token_url: endpoints.token.clone(),
        client_id: app_key.to_string(),
        client_secret: app_secret.map(str::to_string),
        scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        extra_auth_params: vec![("token_access_type".into(), "offline".into())],
        redirect_port: Some(REDIRECT_PORT),
        redirect_host: "127.0.0.1".into(),
        redirect_path: "/callback".into(),
    }
}

pub struct Dropbox {
    http: reqwest::Client,
    auth: Auth,
    endpoints: Endpoints,
    limits: Limits,
    single_max: u64,
    chunk_size: u64,
}

/// JSON for the `Dropbox-API-Arg` header: HTTP headers carry ASCII only, so
/// every other character is written as a `\u` escape.
fn header_json(v: &Value) -> String {
    let mut out = String::new();
    for c in v.to_string().chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for unit in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Dropbox reports most refusals as HTTP 409 with a tagged reason.
fn refine(e: BackendError) -> BackendError {
    if e.kind != ErrorKind::Conflict {
        return e;
    }
    let m = &e.message;
    let kind = if m.contains("not_found") {
        ErrorKind::NotFound
    } else if m.contains("insufficient_space") || m.contains("insufficient_quota") {
        ErrorKind::QuotaExceeded
    } else if m.contains("reset") {
        ErrorKind::CursorReset
    } else if m.contains("malformed_path") || m.contains("disallowed_name") {
        ErrorKind::InvalidName
    } else {
        ErrorKind::Conflict
    };
    BackendError { kind, ..e }
}

fn api_path(path: &str) -> String {
    if path.is_empty() { String::new() } else { format!("/{path}") }
}

impl Dropbox {
    pub fn new(tokens: Arc<TokenSource>, endpoints: Endpoints, limits: Limits) -> Self {
        Dropbox { http: http::client(), auth: Auth::Bearer(tokens), endpoints, limits, single_max: SINGLE_UPLOAD_MAX, chunk_size: CHUNK_SIZE }
    }

    /// Overrides when and how uploads are split into chunks. For tests.
    pub fn with_chunking(mut self, single_max: u64, chunk_size: u64) -> Self {
        self.single_max = single_max;
        self.chunk_size = chunk_size.max(1);
        self
    }

    /// One JSON-in, JSON-out call.
    async fn rpc(&self, endpoint: &str, arg: &Value) -> Result<Value> {
        let url = format!("{}{endpoint}", self.endpoints.api);
        let resp = http::send(endpoint, &self.auth, || async {
            // Endpoints without arguments want the literal body `null`.
            Ok(self.http.post(&url).header("Content-Type", "application/json").body(arg.to_string()))
        })
        .await
        .map_err(refine)?;
        Ok(resp.json().await?)
    }

    fn item(&self, meta: &Value, parent: RemoteId) -> Option<RemoteItem> {
        let id = meta["id"].as_str()?;
        let name = meta["name"].as_str()?;
        let is_folder = meta[".tag"] == "folder";
        Some(RemoteItem {
            id: RemoteId::new(id),
            parent,
            name: name.to_string(),
            kind: if is_folder { Kind::Folder } else { Kind::File },
            size: meta["size"].as_u64().unwrap_or(0),
            mtime: meta["client_modified"].as_str().and_then(http::parse_rfc3339).unwrap_or(0),
            rev: meta["rev"].as_str().unwrap_or("").to_string(),
            hash: meta["content_hash"].as_str().map(|h| ContentHash::new(HashKind::Dropbox, h)),
            link: None,
        })
    }

    /// Turns one page of `list_folder` entries into changes.
    fn to_changes(&self, entries: &[Value], index: &dyn RemoteIndex) -> Vec<Change> {
        // Folders listed on this page, by lowercase path, so that their
        // children find them before the engine has stored them.
        let mut here: HashMap<String, RemoteId> = HashMap::new();
        for e in entries {
            if e[".tag"] == "folder" {
                if let (Some(p), Some(id)) = (e["path_lower"].as_str(), e["id"].as_str()) {
                    here.insert(p.to_string(), RemoteId::new(id));
                }
            }
        }
        let listed: HashSet<&str> = entries.iter().filter(|e| e[".tag"] != "deleted").filter_map(|e| e["id"].as_str()).collect();
        let mut sorted: Vec<&Value> = entries.iter().collect();
        // Parents before children; deletions first, so that a delete and a
        // re-create at one path land in the right order.
        sorted.sort_by_key(|e| (e[".tag"] != "deleted", e["path_lower"].as_str().map(|p| p.matches('/').count()).unwrap_or(0)));
        let mut out = Vec::new();
        for e in sorted {
            let Some(lower) = e["path_lower"].as_str() else { continue };
            let rel = lower.trim_start_matches('/');
            if e[".tag"] == "deleted" {
                // A deletion names only the path. If the item that was there
                // is listed on this page too, it moved, and must stay.
                if let Some(old) = index.by_path(rel, true) {
                    if !listed.contains(old.id.as_str()) {
                        out.push(Change::Deleted(old.id));
                    }
                }
                continue;
            }
            let parent_lower = match lower.rfind('/') {
                Some(0) | None => "",
                Some(i) => &lower[..i],
            };
            let parent = if parent_lower.is_empty() {
                Some(RemoteId::new(ROOT))
            } else {
                here.get(parent_lower).cloned().or_else(|| index.by_path(parent_lower.trim_start_matches('/'), true).map(|i| i.id))
            };
            match parent.and_then(|p| self.item(e, p)) {
                Some(item) => out.push(Change::Upsert(item)),
                None => tracing::warn!("skipping a Dropbox entry whose folder is unknown: {lower}"),
            }
        }
        out
    }

    fn path_of(&self, index: &dyn RemoteIndex, id: &RemoteId) -> Result<String> {
        if id.as_str() == ROOT {
            return Ok(String::new());
        }
        index.path_of(id).map(|p| api_path(&p)).ok_or_else(|| BackendError::not_found(format!("unknown item {id}")))
    }

    async fn upload_session(&self, src: &Path, size: u64, commit: &Value, progress: &Progress) -> Result<Value> {
        let content = &self.endpoints.content;
        let start: Value = http::send("upload_session/start", &self.auth, || async {
            Ok(self
                .http
                .post(format!("{content}/files/upload_session/start"))
                .header("Dropbox-API-Arg", "{}")
                .header("Content-Type", "application/octet-stream")
                .body(Vec::<u8>::new()))
        })
        .await
        .map_err(refine)?
        .json()
        .await?;
        let session = start["session_id"].as_str().ok_or_else(|| BackendError::other("Dropbox opened no upload session"))?.to_string();
        let mut offset = 0u64;
        let chunk = self.chunk_size;
        while size - offset > chunk {
            let arg = header_json(&json!({"cursor": {"session_id": session, "offset": offset}, "close": false}));
            http::send("upload_session/append", &self.auth, || async {
                let body = http::file_body(src, offset, chunk, &self.limits, progress).await?;
                Ok(self
                    .http
                    .post(format!("{content}/files/upload_session/append_v2"))
                    .header("Dropbox-API-Arg", &arg)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", chunk.to_string())
                    .body(body))
            })
            .await
            .map_err(refine)?;
            offset += chunk;
        }
        let rest = size - offset;
        let arg = header_json(&json!({"cursor": {"session_id": session, "offset": offset}, "commit": commit}));
        let done = http::send("upload_session/finish", &self.auth, || async {
            let body = http::file_body(src, offset, rest, &self.limits, progress).await?;
            Ok(self
                .http
                .post(format!("{content}/files/upload_session/finish"))
                .header("Dropbox-API-Arg", &arg)
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", rest.to_string())
                .body(body))
        })
        .await
        .map_err(refine)?;
        Ok(done.json().await?)
    }
}

#[async_trait]
impl Backend for Dropbox {
    fn capabilities(&self) -> Capabilities {
        Capabilities { case_insensitive: true, hash: Some(HashKind::Dropbox), push: true }
    }

    async fn root(&self) -> Result<RemoteId> {
        Ok(RemoteId::new(ROOT))
    }

    async fn account(&self) -> Result<AccountInfo> {
        let who = self.rpc("/users/get_current_account", &Value::Null).await?;
        let space = self.rpc("/users/get_space_usage", &Value::Null).await?;
        Ok(AccountInfo {
            name: who["name"]["display_name"].as_str().unwrap_or_default().to_string(),
            email: who["email"].as_str().unwrap_or_default().to_string(),
            used: space["used"].as_u64(),
            total: space["allocation"]["allocated"].as_u64(),
        })
    }

    async fn changes(&self, cursor: Option<&str>, index: &dyn RemoteIndex) -> Result<ChangeSet> {
        let page = match cursor {
            None => self.rpc("/files/list_folder", &json!({"path": "", "recursive": true, "include_deleted": false, "limit": 2000})).await?,
            Some(c) => self.rpc("/files/list_folder/continue", &json!({"cursor": c})).await?,
        };
        let entries = page["entries"].as_array().cloned().unwrap_or_default();
        Ok(ChangeSet {
            changes: self.to_changes(&entries, index),
            cursor: page["cursor"].as_str().ok_or_else(|| BackendError::other("Dropbox returned no cursor"))?.to_string(),
            reset: cursor.is_none(),
            more: page["has_more"].as_bool().unwrap_or(false),
        })
    }

    async fn wait_for_change(&self, cursor: &str, timeout: Duration) -> Result<bool> {
        // The long poll takes 30 to 480 seconds and no authorization.
        let secs = timeout.as_secs().clamp(30, 480);
        let resp = self
            .http
            .post(format!("{}/files/list_folder/longpoll", self.endpoints.notify))
            .timeout(Duration::from_secs(secs + 90))
            .json(&json!({"cursor": cursor, "timeout": secs}))
            .send()
            .await?;
        let v: Value = http::check(resp).await.map_err(refine)?.json().await?;
        if let Some(backoff) = v["backoff"].as_u64() {
            tokio::time::sleep(Duration::from_secs(backoff.min(600))).await;
        }
        Ok(v["changes"].as_bool().unwrap_or(true))
    }

    async fn list_children(&self, folder: &RemoteId, index: &dyn RemoteIndex) -> Result<Vec<RemoteItem>> {
        let path = self.path_of(index, folder)?;
        let mut out = Vec::new();
        let mut page = self.rpc("/files/list_folder", &json!({"path": path, "recursive": false, "limit": 2000})).await?;
        loop {
            for e in page["entries"].as_array().into_iter().flatten() {
                if let Some(item) = self.item(e, folder.clone()) {
                    out.push(item);
                }
            }
            if !page["has_more"].as_bool().unwrap_or(false) {
                return Ok(out);
            }
            page = self.rpc("/files/list_folder/continue", &json!({"cursor": page["cursor"]})).await?;
        }
    }

    async fn download(&self, item: &RemoteItem, _index: &dyn RemoteIndex, dest: &Path, progress: Progress) -> Result<()> {
        // Asking by revision gets exactly the content the plan was made for.
        let arg = header_json(&json!({"path": format!("rev:{}", item.rev)}));
        let resp = http::send("files/download", &self.auth, || async {
            Ok(self.http.post(format!("{}/files/download", self.endpoints.content)).header("Dropbox-API-Arg", &arg))
        })
        .await
        .map_err(refine)?;
        http::save_body(resp, dest, &self.limits, &progress).await?;
        Ok(())
    }

    async fn upload(
        &self,
        parent: &RemoteId,
        name: &str,
        src: &Path,
        mtime: i64,
        replace: Option<&RemoteItem>,
        index: &dyn RemoteIndex,
        progress: Progress,
    ) -> Result<RemoteItem> {
        let path = api_path(&child_path(index, &RemoteId::new(ROOT), parent, name)?);
        let size = tokio::fs::metadata(src).await?.len();
        let mode = match replace {
            Some(old) => json!({".tag": "update", "update": old.rev}),
            None => json!("add"),
        };
        let commit = json!({
            "path": path,
            "mode": mode,
            "autorename": false,
            "client_modified": http::format_rfc3339(mtime),
            "mute": true,
            "strict_conflict": true,
        });
        let meta: Value = if size > self.single_max {
            self.upload_session(src, size, &commit, &progress).await?
        } else {
            let arg = header_json(&commit);
            http::send("files/upload", &self.auth, || async {
                let body = http::file_body(src, 0, size, &self.limits, &progress).await?;
                Ok(self
                    .http
                    .post(format!("{}/files/upload", self.endpoints.content))
                    .header("Dropbox-API-Arg", &arg)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", size.to_string())
                    .body(body))
            })
            .await
            .map_err(refine)?
            .json()
            .await?
        };
        let mut meta = meta;
        if meta[".tag"].is_null() {
            meta[".tag"] = json!("file");
        }
        self.item(&meta, parent.clone()).ok_or_else(|| BackendError::other("Dropbox returned no metadata for the upload"))
    }

    async fn create_folder(&self, parent: &RemoteId, name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let path = api_path(&child_path(index, &RemoteId::new(ROOT), parent, name)?);
        let meta = match self.rpc("/files/create_folder_v2", &json!({"path": path, "autorename": false})).await {
            Ok(v) => v["metadata"].clone(),
            // Already there: use it, if it is a folder.
            Err(e) if e.kind == ErrorKind::Conflict => self.rpc("/files/get_metadata", &json!({"path": path})).await?,
            Err(e) => return Err(e),
        };
        let mut meta = meta;
        if meta[".tag"].is_null() {
            meta[".tag"] = json!("folder");
        }
        if meta[".tag"] != "folder" {
            return Err(BackendError::new(ErrorKind::Conflict, "a file has this name"));
        }
        self.item(&meta, parent.clone()).ok_or_else(|| BackendError::other("Dropbox returned no metadata for the folder"))
    }

    async fn move_item(&self, item: &RemoteItem, new_parent: &RemoteId, new_name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let from = self.path_of(index, &item.id)?;
        let to = api_path(&child_path(index, &RemoteId::new(ROOT), new_parent, new_name)?);
        let v = self.rpc("/files/move_v2", &json!({"from_path": from, "to_path": to, "autorename": false, "allow_ownership_transfer": false})).await?;
        self.item(&v["metadata"], new_parent.clone()).ok_or_else(|| BackendError::other("Dropbox returned no metadata for the move"))
    }

    async fn delete(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<()> {
        let path = self.path_of(index, &item.id)?;
        self.rpc("/files/delete_v2", &json!({"path": path})).await?;
        Ok(())
    }

    async fn share_link(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<String> {
        let path = self.path_of(index, &item.id)?;
        match self.rpc("/sharing/create_shared_link_with_settings", &json!({"path": path})).await {
            Ok(v) => v["url"].as_str().map(str::to_string).ok_or_else(|| BackendError::other("Dropbox created no link")),
            Err(e) if e.kind == ErrorKind::Conflict && e.message.contains("shared_link_already_exists") => {
                let v = self.rpc("/sharing/list_shared_links", &json!({"path": path, "direct_only": true})).await?;
                v["links"][0]["url"].as_str().map(str::to_string).ok_or_else(|| BackendError::other("Dropbox listed no link"))
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_json_is_ascii() {
        let s = header_json(&json!({"path": "/Ünïcode 🎉.txt"}));
        assert!(s.is_ascii());
        assert_eq!(serde_json::from_str::<Value>(&s).unwrap()["path"], "/Ünïcode 🎉.txt");
    }

    #[test]
    fn refusals_are_told_apart() {
        let e = |m: &str| refine(BackendError::new(ErrorKind::Conflict, m)).kind;
        assert_eq!(e("path/not_found/.."), ErrorKind::NotFound);
        assert_eq!(e("path/conflict/file/.."), ErrorKind::Conflict);
        assert_eq!(e("path/insufficient_space/"), ErrorKind::QuotaExceeded);
        assert_eq!(e("reset/.."), ErrorKind::CursorReset);
        assert_eq!(e("path/malformed_path/"), ErrorKind::InvalidName);
    }
}
