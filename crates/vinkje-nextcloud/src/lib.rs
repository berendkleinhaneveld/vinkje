//! The Nextcloud backend.
//!
//! Files go over WebDAV. Nextcloud has no change feed, but the ETag of a
//! folder changes whenever anything below it changes, so a poll walks only
//! the folders whose ETag differs from the one the engine last recorded.
//! Share links and account data come from the OCS API.

pub mod login;
mod xml;

use std::collections::HashSet;
use std::path::Path;

use async_trait::async_trait;
use reqwest::Method;
use vinkje_backend::hash::{HashKind, hash_file};
use vinkje_backend::http::{self, Auth, Limits, encode_path};
use vinkje_backend::{
    AccountInfo, Backend, BackendError, Capabilities, Change, ChangeSet, ErrorKind, Kind, Progress, RemoteId, RemoteIndex, RemoteItem,
    Result, child_path,
};

/// Files up to this size go up in one request.
const CHUNK_THRESHOLD: u64 = 50 * 1024 * 1024;
/// Chunks must be between 5 MB and 5 GB, except the last.
const CHUNK_SIZE: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct NextcloudConfig {
    /// The address of the server, such as `https://cloud.example.com`.
    pub server: String,
    /// The user id, as the server knows it.
    pub user: String,
    pub app_password: String,
    /// A folder on the server to treat as the top, or empty for everything.
    pub remote_root: String,
}

pub struct Nextcloud {
    http: reqwest::Client,
    config: NextcloudConfig,
    auth: Auth,
    limits: Limits,
    root: tokio::sync::OnceCell<RemoteId>,
    chunk_threshold: u64,
    chunk_size: u64,
}

const PROPFIND_BODY: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:prop>
    <d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/>
    <oc:fileid/><oc:size/><oc:checksums/>
  </d:prop>
</d:propfind>"#;

fn propfind() -> Method {
    Method::from_bytes(b"PROPFIND").expect("a valid method name")
}

impl Nextcloud {
    pub fn new(config: NextcloudConfig, limits: Limits) -> Self {
        let mut config = config;
        config.server = config.server.trim_end_matches('/').to_string();
        config.remote_root = config.remote_root.trim_matches('/').to_string();
        let auth = Auth::Basic { user: config.user.clone(), password: config.app_password.clone() };
        Nextcloud { http: http::client(), config, auth, limits, root: tokio::sync::OnceCell::new(), chunk_threshold: CHUNK_THRESHOLD, chunk_size: CHUNK_SIZE }
    }

    /// Overrides when and how uploads are split into chunks. For tests.
    pub fn with_chunking(mut self, threshold: u64, chunk_size: u64) -> Self {
        self.chunk_threshold = threshold;
        self.chunk_size = chunk_size.max(1);
        self
    }

    fn dav_base(&self) -> String {
        format!("{}/remote.php/dav/files/{}", self.config.server, http::encode_segment(&self.config.user))
    }

    /// The WebDAV address of a path below the synced root.
    fn url(&self, path: &str) -> String {
        let full = match (self.config.remote_root.is_empty(), path.is_empty()) {
            (true, _) => path.to_string(),
            (false, true) => self.config.remote_root.clone(),
            (false, false) => format!("{}/{path}", self.config.remote_root),
        };
        if full.is_empty() { format!("{}/", self.dav_base()) } else { format!("{}/{}", self.dav_base(), encode_path(&full)) }
    }

    fn path_of(&self, index: &dyn RemoteIndex, item: &RemoteItem) -> Result<String> {
        index.path_of(&item.id).ok_or_else(|| BackendError::not_found(format!("unknown item {}", item.id)))
    }

    /// Lists `path` itself (`depth` 0) or with its children (`depth` 1).
    /// The first entry is always the item itself.
    async fn list(&self, path: &str, depth: u8, parent_of_self: &RemoteId) -> Result<Vec<RemoteItem>> {
        let url = self.url(path);
        let resp = http::send("PROPFIND", &self.auth, || async {
            Ok(self.http.request(propfind(), &url).header("Depth", depth.to_string()).header("Content-Type", "application/xml").body(PROPFIND_BODY))
        })
        .await?;
        let body = resp.text().await?;
        let entries = xml::parse_multistatus(&body)?;
        let mut out = Vec::with_capacity(entries.len());
        let mut self_id: Option<RemoteId> = None;
        for (i, e) in entries.into_iter().enumerate() {
            let parent = if i == 0 { parent_of_self.clone() } else { self_id.clone().unwrap_or_else(|| parent_of_self.clone()) };
            let item = e.into_item(parent)?;
            if i == 0 {
                self_id = Some(item.id.clone());
            }
            out.push(item);
        }
        if out.is_empty() {
            return Err(BackendError::other("the server answered a listing without entries"));
        }
        Ok(out)
    }

    async fn stat(&self, path: &str, parent: &RemoteId) -> Result<RemoteItem> {
        Ok(self.list(path, 0, parent).await?.remove(0))
    }

    async fn upload_chunked(&self, url: &str, src: &Path, size: u64, mtime: i64, if_match: Option<&str>, progress: &Progress) -> Result<()> {
        let session = format!(
            "{}/remote.php/dav/uploads/{}/vinkje-{:032x}",
            self.config.server,
            http::encode_segment(&self.config.user),
            rand::random::<u128>()
        );
        http::send("MKCOL upload", &self.auth, || async { Ok(self.http.request(Method::from_bytes(b"MKCOL").expect("valid"), &session).header("Destination", url)) })
            .await?;
        let outcome = async {
            let mut offset = 0u64;
            let mut n = 1u32;
            while offset < size {
                let len = self.chunk_size.min(size - offset);
                let chunk_url = format!("{session}/{n:05}");
                http::send("PUT chunk", &self.auth, || async {
                    let body = http::file_body(src, offset, len, &self.limits, progress).await?;
                    Ok(self.http.put(&chunk_url).header("Destination", url).header("OC-Total-Length", size.to_string()).header("Content-Length", len.to_string()).body(body))
                })
                .await?;
                offset += len;
                n += 1;
            }
            http::send("MOVE upload", &self.auth, || async {
                let mut req = self
                    .http
                    .request(Method::from_bytes(b"MOVE").expect("valid"), format!("{session}/.file"))
                    .header("Destination", url)
                    .header("OC-Total-Length", size.to_string())
                    .header("X-OC-Mtime", mtime.to_string());
                if let Some(etag) = if_match {
                    req = req.header("If", format!("<{url}> ([\"{etag}\"])"));
                }
                Ok(req)
            })
            .await?;
            Ok(())
        }
        .await;
        if outcome.is_err() {
            // Do not leave half an upload on the server.
            let _ = self.http.delete(&session).basic_auth(&self.config.user, Some(&self.config.app_password)).send().await;
        }
        outcome
    }

    async fn ocs_json(&self, method: Method, path_and_query: &str, form: Option<&[(&str, String)]>) -> Result<serde_json::Value> {
        let url = format!("{}{path_and_query}", self.config.server);
        let resp = http::send("OCS", &self.auth, || async {
            let mut req = self.http.request(method.clone(), &url).header("OCS-APIRequest", "true").header("Accept", "application/json");
            if let Some(f) = form {
                req = req.form(f);
            }
            Ok(req)
        })
        .await?;
        let v: serde_json::Value = resp.json().await?;
        Ok(v["ocs"]["data"].clone())
    }
}

#[async_trait]
impl Backend for Nextcloud {
    fn capabilities(&self) -> Capabilities {
        Capabilities { case_insensitive: false, hash: Some(HashKind::Sha1), push: false }
    }

    async fn root(&self) -> Result<RemoteId> {
        self.root
            .get_or_try_init(|| async {
                let nowhere = RemoteId::new("");
                Ok(self.stat("", &nowhere).await?.id)
            })
            .await
            .cloned()
    }

    async fn account(&self) -> Result<AccountInfo> {
        let d = self.ocs_json(Method::GET, "/ocs/v2.php/cloud/user?format=json", None).await?;
        let text = |k: &str| d[k].as_str().unwrap_or_default().to_string();
        let name = if d["display-name"].is_string() { text("display-name") } else { text("displayname") };
        Ok(AccountInfo {
            name: if name.is_empty() { self.config.user.clone() } else { name },
            email: text("email"),
            used: d["quota"]["used"].as_u64(),
            // A negative total means "unlimited".
            total: d["quota"]["total"].as_u64().filter(|t| *t > 0),
        })
    }

    async fn changes(&self, cursor: Option<&str>, index: &dyn RemoteIndex) -> Result<ChangeSet> {
        let root = self.root().await?;
        let nowhere = RemoteId::new("");
        let top = self.stat("", &nowhere).await?;
        if cursor == Some(top.rev.as_str()) {
            return Ok(ChangeSet { changes: Vec::new(), cursor: top.rev, reset: false, more: false });
        }
        let full = cursor.is_none();
        let mut upserts: Vec<RemoteItem> = Vec::new();
        let mut deleted: Vec<RemoteId> = Vec::new();
        let mut queue: Vec<(RemoteId, String)> = vec![(root.clone(), String::new())];
        while let Some((folder, path)) = queue.pop() {
            let mut listing = self.list(&path, 1, &nowhere).await?;
            listing.remove(0);
            let known = if full { Vec::new() } else { index.children(&folder) };
            let mut seen: HashSet<RemoteId> = HashSet::new();
            for mut child in listing {
                child.parent = folder.clone();
                seen.insert(child.id.clone());
                let before = known.iter().find(|k| k.id == child.id);
                let child_path = if path.is_empty() { child.name.clone() } else { format!("{path}/{}", child.name) };
                match child.kind {
                    Kind::File => {
                        if before != Some(&child) {
                            upserts.push(child);
                        }
                    }
                    Kind::Folder => {
                        if index.skip_folder(&child.id) {
                            // Deselected: known, but not walked. The empty
                            // revision makes sure it is walked once it is
                            // selected again.
                            child.rev = String::new();
                            if before != Some(&child) {
                                upserts.push(child);
                            }
                            continue;
                        }
                        let unchanged = before.is_some_and(|b| b.rev == child.rev && b.name == child.name);
                        if !unchanged || full {
                            queue.push((child.id.clone(), child_path));
                            upserts.push(child);
                        }
                    }
                }
            }
            deleted.extend(known.into_iter().filter(|k| !seen.contains(&k.id)).map(|k| k.id));
        }
        // An item that moved is missing from its old folder and present in
        // its new one. It must not be deleted after it was added.
        let moved: HashSet<&RemoteId> = upserts.iter().map(|u| &u.id).collect();
        let mut changes: Vec<Change> = deleted.into_iter().filter(|id| !moved.contains(id)).map(Change::Deleted).collect();
        changes.extend(upserts.into_iter().map(Change::Upsert));
        Ok(ChangeSet { changes, cursor: top.rev, reset: full, more: false })
    }

    fn cursor_after_select(&self, _cursor: String) -> String {
        // No ETag equals the empty one, so the next poll walks again, and
        // goes into every folder whose recorded revision is empty.
        String::new()
    }

    async fn wait_for_change(&self, _cursor: &str, timeout: std::time::Duration) -> Result<bool> {
        // One cheap request per poll tells whether anything changed.
        tokio::time::sleep(timeout.min(std::time::Duration::from_secs(30))).await;
        Ok(true)
    }

    async fn list_children(&self, folder: &RemoteId, index: &dyn RemoteIndex) -> Result<Vec<RemoteItem>> {
        let root = self.root().await?;
        let path = if folder == &root { String::new() } else { index.path_of(folder).ok_or_else(|| BackendError::not_found("unknown folder"))? };
        let mut listing = self.list(&path, 1, folder).await?;
        listing.remove(0);
        for child in &mut listing {
            child.parent = folder.clone();
        }
        Ok(listing)
    }

    async fn download(&self, item: &RemoteItem, index: &dyn RemoteIndex, dest: &Path, progress: Progress) -> Result<()> {
        let url = self.url(&self.path_of(index, item)?);
        let resp = http::send("GET", &self.auth, || async { Ok(self.http.get(&url)) }).await?;
        let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(xml::clean_etag);
        if etag.as_deref().is_some_and(|e| e != item.rev) {
            return Err(BackendError::new(ErrorKind::Conflict, "the file changed on the server"));
        }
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
        let root = self.root().await?;
        let path = child_path(index, &root, parent, name)?;
        let url = self.url(&path);
        let size = tokio::fs::metadata(src).await?.len();
        let if_match = replace.map(|r| r.rev.as_str());
        if size > self.chunk_threshold {
            if replace.is_none() && self.stat(&path, parent).await.is_ok() {
                return Err(BackendError::new(ErrorKind::Conflict, "a file with this name already exists"));
            }
            self.upload_chunked(&url, src, size, mtime, if_match, &progress).await?;
        } else {
            let checksum = hash_file(HashKind::Sha1, src).await?;
            http::send("PUT", &self.auth, || async {
                let body = http::file_body(src, 0, size, &self.limits, &progress).await?;
                let mut req = self
                    .http
                    .put(&url)
                    .header("X-OC-Mtime", mtime.to_string())
                    .header("OC-Checksum", format!("SHA1:{}", checksum.hex))
                    .header("Content-Length", size.to_string())
                    .body(body);
                req = match if_match {
                    Some(etag) => req.header("If-Match", format!("\"{etag}\"")),
                    None => req.header("If-None-Match", "*"),
                };
                Ok(req)
            })
            .await?;
        }
        let mut item = self.stat(&path, parent).await?;
        item.parent = parent.clone();
        Ok(item)
    }

    async fn create_folder(&self, parent: &RemoteId, name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let root = self.root().await?;
        let path = child_path(index, &root, parent, name)?;
        let url = self.url(&path);
        let made = http::send("MKCOL", &self.auth, || async { Ok(self.http.request(Method::from_bytes(b"MKCOL").expect("valid"), &url)) }).await;
        match made {
            Ok(_) => {}
            // 405: something is already there. Fine if it is a folder.
            Err(e) if e.message.contains("HTTP 405") => {}
            Err(e) => return Err(e),
        }
        let mut item = self.stat(&path, parent).await?;
        if item.kind != Kind::Folder {
            return Err(BackendError::new(ErrorKind::Conflict, "a file has this name"));
        }
        item.parent = parent.clone();
        Ok(item)
    }

    async fn move_item(&self, item: &RemoteItem, new_parent: &RemoteId, new_name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let root = self.root().await?;
        let from = self.url(&self.path_of(index, item)?);
        let to_path = child_path(index, &root, new_parent, new_name)?;
        let to = self.url(&to_path);
        http::send("MOVE", &self.auth, || async {
            Ok(self.http.request(Method::from_bytes(b"MOVE").expect("valid"), &from).header("Destination", &to).header("Overwrite", "F"))
        })
        .await?;
        let mut moved = self.stat(&to_path, new_parent).await?;
        moved.parent = new_parent.clone();
        Ok(moved)
    }

    async fn delete(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<()> {
        let url = self.url(&self.path_of(index, item)?);
        http::send("DELETE", &self.auth, || async { Ok(self.http.delete(&url)) }).await?;
        Ok(())
    }

    async fn share_link(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<String> {
        let path = self.path_of(index, item)?;
        let full = if self.config.remote_root.is_empty() { format!("/{path}") } else { format!("/{}/{path}", self.config.remote_root) };
        let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("path", &full).append_pair("reshares", "false").append_pair("format", "json").finish();
        let existing = self.ocs_json(Method::GET, &format!("/ocs/v2.php/apps/files_sharing/api/v1/shares?{query}"), None).await?;
        if let Some(url) = existing.as_array().and_then(|a| a.iter().find(|s| s["share_type"] == 3)).and_then(|s| s["url"].as_str()) {
            return Ok(url.to_string());
        }
        let form = [("path", full), ("shareType", "3".to_string())];
        let made = self.ocs_json(Method::POST, "/ocs/v2.php/apps/files_sharing/api/v1/shares?format=json", Some(&form)).await?;
        made["url"].as_str().map(str::to_string).ok_or_else(|| BackendError::other("the server created no share link"))
    }
}
