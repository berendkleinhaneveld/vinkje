//! The Google Drive backend.
//!
//! Drive has one change feed for the whole Drive. Files are nodes with an
//! id and a parent, which is exactly the engine's model, so little needs
//! translating. The awkward parts are handled here: Docs, Sheets and Slides
//! have no bytes and become link files, several files may share a name (the
//! engine picks one and reports the rest), and deleting means moving to
//! Drive's trash.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use vinkje_backend::hash::{ContentHash, HashKind};
use vinkje_backend::http::{self, Auth, Limits};
use vinkje_backend::oauth::{OAuthConfig, TokenSource};
use vinkje_backend::{
    AccountInfo, Backend, BackendError, Capabilities, Change, ChangeSet, ErrorKind, Kind, Progress, RemoteId, RemoteIndex, RemoteItem,
    Result,
};

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,parents,mimeType,size,modifiedTime,md5Checksum,headRevisionId,webViewLink,trashed";
/// Files up to this size go up in one request.
const MULTIPART_MAX: u64 = 5 * 1024 * 1024;
/// Resumable chunks must be a multiple of 256 KiB.
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;

/// Syncing a whole Drive needs the full `drive` scope.
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive";

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub api: String,
    pub upload: String,
    pub authorize: String,
    pub token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            api: "https://www.googleapis.com/drive/v3".into(),
            upload: "https://www.googleapis.com/upload/drive/v3".into(),
            authorize: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
        }
    }
}

/// The sign-in settings for a Google OAuth client of type "Desktop app".
pub fn oauth_config(client_id: &str, client_secret: Option<&str>, endpoints: &Endpoints) -> OAuthConfig {
    OAuthConfig {
        auth_url: endpoints.authorize.clone(),
        token_url: endpoints.token.clone(),
        client_id: client_id.to_string(),
        client_secret: client_secret.map(str::to_string),
        scopes: vec![SCOPE.to_string()],
        // `offline` asks for a refresh token, and `consent` makes Google
        // issue one even when the user has signed in before.
        extra_auth_params: vec![("access_type".into(), "offline".into()), ("prompt".into(), "consent".into())],
        redirect_port: None,
        redirect_host: "127.0.0.1".into(),
        redirect_path: "/callback".into(),
    }
}

pub struct GoogleDrive {
    http: reqwest::Client,
    auth: Auth,
    endpoints: Endpoints,
    limits: Limits,
    /// A shared drive to sync instead of My Drive.
    drive_id: Option<String>,
    root: tokio::sync::OnceCell<RemoteId>,
    multipart_max: u64,
    chunk_size: u64,
}

/// The ending a document without bytes gets as a local link file.
fn link_suffix(mime: &str) -> &'static str {
    match mime {
        "application/vnd.google-apps.document" => ".gdoc.html",
        "application/vnd.google-apps.spreadsheet" => ".gsheet.html",
        "application/vnd.google-apps.presentation" => ".gslides.html",
        "application/vnd.google-apps.form" => ".gform.html",
        "application/vnd.google-apps.drawing" => ".gdraw.html",
        _ => ".glink.html",
    }
}

const LINK_SUFFIXES: &[&str] = &[".gdoc.html", ".gsheet.html", ".gslides.html", ".gform.html", ".gdraw.html", ".glink.html"];

/// The name Drive knows for a local link file name.
fn strip_link_suffix(name: &str) -> &str {
    LINK_SUFFIXES.iter().find_map(|s| name.strip_suffix(s)).unwrap_or(name)
}

/// Turns Drive's file resource into an item. Files without a parent, such
/// as those only shared with the user, get an empty parent and so stay
/// outside the synced tree.
fn to_item(f: &Value) -> Option<RemoteItem> {
    let id = f["id"].as_str()?;
    let name = f["name"].as_str()?;
    let mime = f["mimeType"].as_str().unwrap_or("");
    let parent = RemoteId::new(f["parents"][0].as_str().unwrap_or(""));
    let mtime = f["modifiedTime"].as_str().and_then(http::parse_rfc3339).unwrap_or(0);
    if mime == FOLDER_MIME {
        return Some(RemoteItem { id: RemoteId::new(id), parent, name: name.to_string(), kind: Kind::Folder, size: 0, mtime, rev: String::new(), hash: None, link: None });
    }
    if mime.starts_with("application/vnd.google-apps.") {
        let link = f["webViewLink"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://drive.google.com/open?id={id}"));
        return Some(RemoteItem {
            id: RemoteId::new(id),
            parent,
            name: format!("{name}{}", link_suffix(mime)),
            kind: Kind::File,
            size: 0,
            mtime,
            // The link never changes, so neither does the local file.
            rev: "link".to_string(),
            hash: None,
            link: Some(link),
        });
    }
    let md5 = f["md5Checksum"].as_str();
    let rev = match (f["headRevisionId"].as_str(), md5) {
        (Some(r), _) => r.to_string(),
        (None, Some(m)) => format!("md5:{m}"),
        (None, None) => format!("t:{}", f["modifiedTime"].as_str().unwrap_or("")),
    };
    Some(RemoteItem {
        id: RemoteId::new(id),
        parent,
        name: name.to_string(),
        kind: Kind::File,
        // Drive sends the size as a string.
        size: f["size"].as_str().and_then(|s| s.parse().ok()).or_else(|| f["size"].as_u64()).unwrap_or(0),
        mtime,
        rev,
        hash: md5.map(|m| ContentHash::new(HashKind::Md5, m)),
        link: None,
    })
}

/// Google reports a spent quota and a rate limit as HTTP 403.
fn refine(e: BackendError) -> BackendError {
    let m = &e.message;
    let kind = if m.contains("storageQuotaExceeded") {
        ErrorKind::QuotaExceeded
    } else if m.contains("rateLimitExceeded") || m.contains("userRateLimitExceeded") {
        ErrorKind::RateLimited
    } else {
        e.kind
    };
    BackendError { kind, ..e }
}

impl GoogleDrive {
    pub fn new(tokens: Arc<TokenSource>, endpoints: Endpoints, limits: Limits, drive_id: Option<String>) -> Self {
        GoogleDrive { http: http::client(), auth: Auth::Bearer(tokens), endpoints, limits, drive_id, root: tokio::sync::OnceCell::new(), multipart_max: MULTIPART_MAX, chunk_size: CHUNK_SIZE }
    }

    /// Overrides when and how uploads are split into chunks. For tests.
    pub fn with_chunking(mut self, multipart_max: u64, chunk_size: u64) -> Self {
        self.multipart_max = multipart_max;
        self.chunk_size = chunk_size.max(1);
        self
    }

    fn drive_params(&self) -> Vec<(&'static str, String)> {
        let mut q = vec![("supportsAllDrives", "true".to_string())];
        if let Some(d) = &self.drive_id {
            q.push(("includeItemsFromAllDrives", "true".into()));
            q.push(("driveId", d.clone()));
        }
        q
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let url = format!("{}{path}", self.endpoints.api);
        let resp = http::send(path, &self.auth, || async { Ok(self.http.get(&url).query(query)) }).await.map_err(refine)?;
        Ok(resp.json().await?)
    }

    async fn patch(&self, id: &RemoteId, query: &[(&str, String)], body: &Value) -> Result<Value> {
        let url = format!("{}/files/{}", self.endpoints.api, http::encode_segment(id.as_str()));
        let mut q = vec![("supportsAllDrives", "true".to_string()), ("fields", FILE_FIELDS.to_string())];
        q.extend(query.iter().cloned());
        let resp = http::send("files.update", &self.auth, || async { Ok(self.http.patch(&url).query(&q).json(body)) }).await.map_err(refine)?;
        Ok(resp.json().await?)
    }

    async fn list_files(&self, q: &str, page_token: Option<&str>) -> Result<Value> {
        let mut query = self.drive_params();
        query.push(("q", q.to_string()));
        query.push(("pageSize", "1000".into()));
        query.push(("fields", format!("nextPageToken,files({FILE_FIELDS})")));
        query.push(("corpora", if self.drive_id.is_some() { "drive" } else { "user" }.into()));
        if let Some(t) = page_token {
            query.push(("pageToken", t.to_string()));
        }
        self.get("/files", &query).await
    }

    async fn upload_multipart(&self, url: &str, method: reqwest::Method, metadata: &Value, src: &Path, progress: &Progress) -> Result<Value> {
        let data = tokio::fs::read(src).await?;
        let boundary = format!("vinkje-{:032x}", rand::random::<u128>());
        let mut body = Vec::with_capacity(data.len() + 512);
        body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        self.limits.up.take(data.len() as u64).await;
        let resp = http::send("files upload", &self.auth, || async {
            Ok(self
                .http
                .request(method.clone(), url)
                .query(&[("uploadType", "multipart"), ("supportsAllDrives", "true"), ("fields", FILE_FIELDS)])
                .header("Content-Type", format!("multipart/related; boundary={boundary}"))
                .body(body.clone()))
        })
        .await
        .map_err(refine)?;
        progress(data.len() as u64);
        Ok(resp.json().await?)
    }

    async fn upload_resumable(&self, url: &str, method: reqwest::Method, metadata: &Value, src: &Path, size: u64, progress: &Progress) -> Result<Value> {
        let start = http::send("files upload start", &self.auth, || async {
            Ok(self
                .http
                .request(method.clone(), url)
                .query(&[("uploadType", "resumable"), ("supportsAllDrives", "true"), ("fields", FILE_FIELDS)])
                .header("X-Upload-Content-Type", "application/octet-stream")
                .header("X-Upload-Content-Length", size.to_string())
                .json(metadata))
        })
        .await
        .map_err(refine)?;
        let session = start
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| BackendError::other("Google opened no upload session"))?
            .to_string();
        let mut offset = 0u64;
        loop {
            let len = self.chunk_size.min(size - offset);
            let last = offset + len == size;
            let range = format!("bytes {}-{}/{}", offset, offset + len - 1, size);
            let resp = http::retry("files upload chunk", || async {
                let body = http::file_body(src, offset, len, &self.limits, progress).await?;
                let mut req = self.http.put(&session).header("Content-Length", len.to_string()).header("Content-Range", &range).body(body);
                if let Auth::Bearer(t) = &self.auth {
                    req = req.bearer_auth(t.access_token().await?);
                }
                let resp = req.send().await?;
                // 308 means "chunk stored, send the next one".
                if resp.status().as_u16() == 308 { Ok(resp) } else { http::check(resp).await }
            })
            .await
            .map_err(refine)?;
            if last {
                return Ok(resp.json().await?);
            }
            offset += len;
        }
    }
}

#[async_trait]
impl Backend for GoogleDrive {
    fn capabilities(&self) -> Capabilities {
        Capabilities { case_insensitive: false, hash: Some(HashKind::Md5), push: false }
    }

    async fn root(&self) -> Result<RemoteId> {
        self.root
            .get_or_try_init(|| async {
                if let Some(d) = &self.drive_id {
                    return Ok(RemoteId::new(d.clone()));
                }
                let v = self.get("/files/root", &[("fields", "id".to_string())]).await?;
                v["id"].as_str().map(RemoteId::new).ok_or_else(|| BackendError::other("Google returned no root folder"))
            })
            .await
            .cloned()
    }

    async fn account(&self) -> Result<AccountInfo> {
        let v = self.get("/about", &[("fields", "user(displayName,emailAddress),storageQuota(limit,usage)".to_string())]).await?;
        let num = |x: &Value| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_u64());
        Ok(AccountInfo {
            name: v["user"]["displayName"].as_str().unwrap_or_default().to_string(),
            email: v["user"]["emailAddress"].as_str().unwrap_or_default().to_string(),
            used: num(&v["storageQuota"]["usage"]),
            total: num(&v["storageQuota"]["limit"]),
        })
    }

    /// The cursor is `list:<start token>:<page token>` while the first
    /// complete listing is under way, and `chg:<page token>` after that.
    async fn changes(&self, cursor: Option<&str>, _index: &dyn RemoteIndex) -> Result<ChangeSet> {
        let listing = match cursor {
            None => {
                // Take the feed's position before listing, so that nothing
                // that changes during the listing is missed.
                let v = self.get("/changes/startPageToken", &self.drive_params()).await?;
                let start = v["startPageToken"].as_str().ok_or_else(|| BackendError::other("Google returned no start token"))?.to_string();
                Some((start, None))
            }
            Some(c) => match c.strip_prefix("list:") {
                Some(rest) => {
                    let (start, page) = rest.split_once(':').ok_or_else(|| BackendError::new(ErrorKind::CursorReset, "bad cursor"))?;
                    Some((start.to_string(), Some(page.to_string())))
                }
                None => None,
            },
        };
        if let Some((start, page)) = listing {
            let v = self.list_files("trashed = false", page.as_deref()).await?;
            let changes = v["files"].as_array().into_iter().flatten().filter_map(to_item).map(Change::Upsert).collect();
            return Ok(match v["nextPageToken"].as_str() {
                Some(next) => ChangeSet { changes, cursor: format!("list:{start}:{next}"), reset: page.is_none(), more: true },
                None => ChangeSet { changes, cursor: format!("chg:{start}"), reset: page.is_none(), more: false },
            });
        }
        let token = cursor.and_then(|c| c.strip_prefix("chg:")).ok_or_else(|| BackendError::new(ErrorKind::CursorReset, "bad cursor"))?;
        let mut query = self.drive_params();
        query.push(("pageToken", token.to_string()));
        query.push(("pageSize", "1000".into()));
        query.push(("includeRemoved", "true".into()));
        query.push(("fields", format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FILE_FIELDS}))")));
        if self.drive_id.is_none() {
            query.push(("restrictToMyDrive", "true".into()));
        }
        let v = self.get("/changes", &query).await?;
        let mut changes = Vec::new();
        for c in v["changes"].as_array().into_iter().flatten() {
            let Some(id) = c["fileId"].as_str() else { continue };
            let gone = c["removed"].as_bool().unwrap_or(false) || c["file"]["trashed"].as_bool().unwrap_or(false);
            match (gone, to_item(&c["file"])) {
                (false, Some(item)) => changes.push(Change::Upsert(item)),
                _ => changes.push(Change::Deleted(RemoteId::new(id))),
            }
        }
        match (v["nextPageToken"].as_str(), v["newStartPageToken"].as_str()) {
            (Some(next), _) => Ok(ChangeSet { changes, cursor: format!("chg:{next}"), reset: false, more: true }),
            (None, Some(new)) => Ok(ChangeSet { changes, cursor: format!("chg:{new}"), reset: false, more: false }),
            (None, None) => Err(BackendError::other("Google returned no next token")),
        }
    }

    async fn list_children(&self, folder: &RemoteId, _index: &dyn RemoteIndex) -> Result<Vec<RemoteItem>> {
        let q = format!("'{}' in parents and trashed = false", folder.as_str().replace('\\', "\\\\").replace('\'', "\\'"));
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let v = self.list_files(&q, page.as_deref()).await?;
            out.extend(v["files"].as_array().into_iter().flatten().filter_map(to_item));
            match v["nextPageToken"].as_str() {
                Some(next) => page = Some(next.to_string()),
                None => return Ok(out),
            }
        }
    }

    async fn download(&self, item: &RemoteItem, _index: &dyn RemoteIndex, dest: &Path, progress: Progress) -> Result<()> {
        let url = format!("{}/files/{}", self.endpoints.api, http::encode_segment(item.id.as_str()));
        let resp = http::send("files.get media", &self.auth, || async { Ok(self.http.get(&url).query(&[("alt", "media"), ("supportsAllDrives", "true")])) })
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
        let size = tokio::fs::metadata(src).await?.len();
        let (url, method, metadata) = match replace {
            Some(old) => {
                // Drive has no conditional update, so look first.
                let now = self.get(&format!("/files/{}", http::encode_segment(old.id.as_str())), &[("fields", FILE_FIELDS.to_string()), ("supportsAllDrives", "true".to_string())]).await?;
                match to_item(&now) {
                    Some(current) if current.rev == old.rev && !now["trashed"].as_bool().unwrap_or(false) => {}
                    _ => return Err(BackendError::new(ErrorKind::Conflict, "the file changed on the server")),
                }
                (
                    format!("{}/files/{}", self.endpoints.upload, http::encode_segment(old.id.as_str())),
                    reqwest::Method::PATCH,
                    json!({"modifiedTime": http::format_rfc3339(mtime)}),
                )
            }
            None => {
                // Drive would happily keep two files of one name.
                if index.children(parent).iter().any(|k| k.name == name) {
                    return Err(BackendError::new(ErrorKind::Conflict, "a file with this name already exists"));
                }
                (
                    format!("{}/files", self.endpoints.upload),
                    reqwest::Method::POST,
                    json!({"name": name, "parents": [parent.as_str()], "modifiedTime": http::format_rfc3339(mtime)}),
                )
            }
        };
        let v = if size <= self.multipart_max {
            self.upload_multipart(&url, method, &metadata, src, &progress).await?
        } else {
            self.upload_resumable(&url, method, &metadata, src, size, &progress).await?
        };
        let mut item = to_item(&v).ok_or_else(|| BackendError::other("Google returned no metadata for the upload"))?;
        item.parent = parent.clone();
        Ok(item)
    }

    async fn create_folder(&self, parent: &RemoteId, name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        if let Some(existing) = index.children(parent).into_iter().find(|k| k.name == name) {
            return if existing.kind == Kind::Folder { Ok(existing) } else { Err(BackendError::new(ErrorKind::Conflict, "a file has this name")) };
        }
        let url = format!("{}/files", self.endpoints.api);
        let body = json!({"name": name, "mimeType": FOLDER_MIME, "parents": [parent.as_str()]});
        let resp = http::send("files.create folder", &self.auth, || async {
            Ok(self.http.post(&url).query(&[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)]).json(&body))
        })
        .await
        .map_err(refine)?;
        let mut item = to_item(&resp.json().await?).ok_or_else(|| BackendError::other("Google returned no metadata for the folder"))?;
        item.parent = parent.clone();
        Ok(item)
    }

    async fn move_item(&self, item: &RemoteItem, new_parent: &RemoteId, new_name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem> {
        if index.children(new_parent).iter().any(|k| k.name == new_name && k.id != item.id) {
            return Err(BackendError::new(ErrorKind::Conflict, "the target name is taken"));
        }
        let name = if item.link.is_some() { strip_link_suffix(new_name) } else { new_name };
        let mut query = Vec::new();
        if new_parent != &item.parent {
            query.push(("addParents", new_parent.0.clone()));
            query.push(("removeParents", item.parent.0.clone()));
        }
        let v = self.patch(&item.id, &query, &json!({"name": name})).await?;
        let mut moved = to_item(&v).ok_or_else(|| BackendError::other("Google returned no metadata for the move"))?;
        moved.parent = new_parent.clone();
        Ok(moved)
    }

    async fn delete(&self, item: &RemoteItem, _index: &dyn RemoteIndex) -> Result<()> {
        // To Drive's trash, where the user can get it back for 30 days.
        self.patch(&item.id, &[], &json!({"trashed": true})).await?;
        Ok(())
    }

    async fn share_link(&self, item: &RemoteItem, _index: &dyn RemoteIndex) -> Result<String> {
        let id = http::encode_segment(item.id.as_str());
        let url = format!("{}/files/{id}/permissions", self.endpoints.api);
        http::send("permissions.create", &self.auth, || async {
            Ok(self.http.post(&url).query(&[("supportsAllDrives", "true")]).json(&json!({"role": "reader", "type": "anyone"})))
        })
        .await
        .map_err(refine)?;
        let v = self.get(&format!("/files/{id}"), &[("fields", "webViewLink".to_string()), ("supportsAllDrives", "true".to_string())]).await?;
        v["webViewLink"].as_str().map(str::to_string).ok_or_else(|| BackendError::other("Google returned no link"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_google_doc_becomes_a_link_file() {
        let item = to_item(&json!({
            "id": "1", "name": "Plan", "parents": ["p"], "mimeType": "application/vnd.google-apps.document",
            "modifiedTime": "2027-01-01T09:35:47.000Z", "webViewLink": "https://docs.google.com/document/d/1/edit"
        }))
        .unwrap();
        assert_eq!(item.name, "Plan.gdoc.html");
        assert_eq!(item.link.as_deref(), Some("https://docs.google.com/document/d/1/edit"));
        assert_eq!(strip_link_suffix(&item.name), "Plan");
        assert_eq!(strip_link_suffix("notes.html"), "notes.html");
    }

    #[test]
    fn a_binary_file_keeps_size_hash_and_revision() {
        let item = to_item(&json!({
            "id": "2", "name": "a.bin", "parents": ["p"], "mimeType": "application/octet-stream", "size": "1234",
            "modifiedTime": "2027-01-01T09:35:47.000Z", "md5Checksum": "ABCDEF", "headRevisionId": "rev9"
        }))
        .unwrap();
        assert_eq!((item.size, item.rev.as_str(), item.mtime), (1234, "rev9", 1798796147));
        assert_eq!(item.hash, Some(ContentHash::new(HashKind::Md5, "abcdef")));
        let folder = to_item(&json!({"id": "3", "name": "F", "mimeType": FOLDER_MIME})).unwrap();
        assert_eq!((folder.kind, folder.parent.as_str()), (Kind::Folder, ""));
    }
}
