//! A Google Drive look-alike: the parts of the Drive API v3 that Vinkje uses.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use vinkje_backend::hash::{HashKind, hash_reader};

use crate::cloud::{Cloud, Node, ROOT, Tree, Upload};
use crate::{Call, bearer_ok, rfc3339};

const FOLDER: &str = "application/vnd.google-apps.folder";

fn gid(id: u64) -> String {
    format!("g{id}")
}

fn parse_gid(s: &str) -> Option<u64> {
    s.strip_prefix('g')?.parse().ok()
}

fn file(n: &Node) -> Value {
    let mut v = json!({
        "id": gid(n.id), "name": n.name, "parents": [gid(n.parent)],
        "modifiedTime": rfc3339(n.mtime), "trashed": false,
        "webViewLink": n.link.clone().unwrap_or_else(|| format!("https://drive.example.invalid/file/{}", gid(n.id))),
    });
    if n.is_dir {
        v["mimeType"] = json!(FOLDER);
    } else if n.link.is_some() {
        v["mimeType"] = json!("application/vnd.google-apps.document");
    } else {
        v["mimeType"] = json!("application/octet-stream");
        v["size"] = json!(n.data.len().to_string());
        v["md5Checksum"] = json!(hash_reader(HashKind::Md5, &n.data[..]).map(|h| h.hex).unwrap_or_default());
        v["headRevisionId"] = json!(format!("h{}", n.rev));
    }
    v
}

fn not_found() -> Response {
    crate::json(StatusCode::NOT_FOUND, json!({"error": {"code": 404, "message": "File not found", "errors": [{"reason": "notFound"}]}}))
}

/// Splits a `multipart/related` body into its JSON part and its media part.
fn split_related(call: &Call) -> Option<(Value, Vec<u8>)> {
    let ctype = call.header("content-type")?;
    let boundary = ctype.split("boundary=").nth(1)?.trim_matches('"');
    let delim = format!("--{boundary}");
    let body = &call.body[..];
    let find = |hay: &[u8], needle: &[u8], from: usize| hay[from..].windows(needle.len()).position(|w| w == needle).map(|i| i + from);
    let first = find(body, delim.as_bytes(), 0)?;
    let second = find(body, delim.as_bytes(), first + delim.len())?;
    let third = find(body, format!("\r\n{delim}--").as_bytes(), second + delim.len())?;
    let part = |chunk: &[u8]| -> Option<Vec<u8>> {
        let head_end = find(chunk, b"\r\n\r\n", 0)?;
        Some(chunk[head_end + 4..].to_vec())
    };
    let meta_part = part(&body[first + delim.len()..second])?;
    let meta_text = String::from_utf8_lossy(&meta_part);
    let media = part(&body[second + delim.len()..third])?;
    Some((serde_json::from_str(meta_text.trim()).ok()?, media))
}

/// Stores uploaded content as a new file, or over an existing one.
fn store(t: &mut Tree, target: Option<u64>, meta: &Value, data: Vec<u8>) -> Response {
    let mtime = meta["modifiedTime"].as_str().and_then(vinkje_backend::http::parse_rfc3339).unwrap_or(t.clock);
    let id = match target {
        Some(id) => {
            let Some(n) = t.nodes.get(&id).cloned() else { return not_found() };
            t.write(n.parent, &n.name, data, mtime)
        }
        None => {
            let Some(parent) = meta["parents"][0].as_str().and_then(parse_gid).filter(|p| t.nodes.get(p).is_some_and(|n| n.is_dir)) else { return not_found() };
            t.write(parent, meta["name"].as_str().unwrap_or("unnamed"), data, mtime)
        }
    };
    crate::json(StatusCode::OK, file(&t.nodes[&id]))
}

pub async fn handle(cloud: &Cloud, call: Call) -> Response {
    if !bearer_ok(&call) {
        return crate::json(StatusCode::UNAUTHORIZED, json!({"error": {"code": 401, "message": "Invalid Credentials"}}));
    }
    let mut t = cloud.lock();
    let path = call.path.clone();
    let method = call.method.as_str();

    // --- uploads ---
    if let Some(rest) = path.strip_prefix("/upload/files") {
        let target = rest.trim_matches('/');
        let target = if target.is_empty() { None } else { parse_gid(target) };
        return match call.param("uploadType") {
            Some("multipart") => match split_related(&call) {
                Some((meta, data)) => store(&mut t, target, &meta, data),
                None => (StatusCode::BAD_REQUEST, "bad multipart body").into_response(),
            },
            Some("resumable") => {
                let sid = format!("u{}", t.uploads.len() + 1);
                let total = call.header("x-upload-content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                t.uploads.insert(sid.clone(), Upload { total, meta: String::from_utf8_lossy(&call.body).into_owned(), target, ..Upload::default() });
                let location = format!("{}/gd/upload/session/{sid}", t.base);
                (StatusCode::OK, [("location", location)], "").into_response()
            }
            _ => (StatusCode::BAD_REQUEST, "unknown uploadType").into_response(),
        };
    }
    if let Some(sid) = path.strip_prefix("/upload/session/") {
        let range = call.header("content-range").unwrap_or("").to_string();
        let start: u64 = range.trim_start_matches("bytes ").split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let Some(up) = t.uploads.get_mut(sid) else { return not_found() };
        if start != up.data.len() as u64 {
            return (StatusCode::BAD_REQUEST, "chunk out of order").into_response();
        }
        up.data.extend_from_slice(&call.body);
        if (up.data.len() as u64) < up.total {
            return (StatusCode::PERMANENT_REDIRECT, [("range", format!("bytes=0-{}", up.data.len() - 1))], "").into_response();
        }
        let up = t.uploads.remove(sid).expect("checked above");
        let meta: Value = serde_json::from_str(&up.meta).unwrap_or(Value::Null);
        return store(&mut t, up.target, &meta, up.data);
    }

    // --- metadata ---
    let Some(api) = path.strip_prefix("/api") else { return not_found() };
    match (method, api) {
        ("GET", "/about") => crate::json(
            StatusCode::OK,
            json!({"user": {"displayName": "Beer", "emailAddress": "beer@example.invalid"}, "storageQuota": {"limit": "3000000", "usage": t.used().to_string()}}),
        ),
        ("GET", "/changes/startPageToken") => crate::json(StatusCode::OK, json!({"startPageToken": t.log.len().to_string()})),
        ("GET", "/changes") => {
            let Some(from) = call.param("pageToken").and_then(|p| p.parse::<usize>().ok()).filter(|n| *n <= t.log.len()) else {
                return (StatusCode::BAD_REQUEST, "bad page token").into_response();
            };
            let to = (from + t.page_size).min(t.log.len());
            let changes: Vec<Value> = t.log[from..to]
                .iter()
                .map(|e| match t.nodes.get(&e.id) {
                    Some(n) if !e.deleted => json!({"fileId": gid(e.id), "removed": false, "file": file(n)}),
                    // A move is logged as "gone, then back": the first half
                    // must not read as a removal of a file that exists.
                    Some(n) => json!({"fileId": gid(e.id), "removed": false, "file": file(n)}),
                    None => json!({"fileId": gid(e.id), "removed": true}),
                })
                .collect();
            if to < t.log.len() {
                crate::json(StatusCode::OK, json!({"changes": changes, "nextPageToken": to.to_string()}))
            } else {
                crate::json(StatusCode::OK, json!({"changes": changes, "newStartPageToken": to.to_string()}))
            }
        }
        ("GET", "/files") => {
            let q = call.param("q").unwrap_or("");
            let parent = q.split('\'').nth(1).filter(|_| q.contains("in parents")).and_then(parse_gid);
            let all: Vec<&Node> = t.nodes.values().filter(|n| n.id != ROOT && parent.is_none_or(|p| n.parent == p)).collect();
            let from: usize = call.param("pageToken").and_then(|p| p.parse().ok()).unwrap_or(0);
            let to = (from + t.page_size).min(all.len());
            let files: Vec<Value> = all[from.min(to)..to].iter().map(|n| file(n)).collect();
            let mut out = json!({"files": files});
            if to < all.len() {
                out["nextPageToken"] = json!(to.to_string());
            }
            crate::json(StatusCode::OK, out)
        }
        ("POST", "/files") => {
            let body = call.json();
            let Some(parent) = body["parents"][0].as_str().and_then(parse_gid).filter(|p| t.nodes.get(p).is_some_and(|n| n.is_dir)) else { return not_found() };
            let id = t.mkdir(parent, body["name"].as_str().unwrap_or("unnamed"));
            crate::json(StatusCode::OK, file(&t.nodes[&id]))
        }
        _ => {
            let Some(rest) = api.strip_prefix("/files/") else { return not_found() };
            let (id_part, tail) = rest.split_once('/').unwrap_or((rest, ""));
            let id = if id_part == "root" { Some(ROOT) } else { parse_gid(id_part) };
            let Some(id) = id.filter(|id| t.nodes.contains_key(id)) else { return not_found() };
            match (method, tail) {
                ("GET", "") if call.param("alt") == Some("media") => (StatusCode::OK, t.nodes[&id].data.clone()).into_response(),
                ("GET", "") => crate::json(StatusCode::OK, file(&t.nodes[&id])),
                ("PATCH", "") => {
                    let body = call.json();
                    if body["trashed"] == true {
                        t.remove(id);
                        return crate::json(StatusCode::OK, json!({"id": gid(id), "trashed": true}));
                    }
                    let n = t.nodes[&id].clone();
                    let parent = call.param("addParents").and_then(parse_gid).unwrap_or(n.parent);
                    let name = body["name"].as_str().unwrap_or(&n.name).to_string();
                    if parent != n.parent || name != n.name {
                        t.mv(id, parent, &name);
                    }
                    crate::json(StatusCode::OK, file(&t.nodes[&id]))
                }
                ("POST", "permissions") => {
                    t.shares.insert(id, "anyone".into());
                    crate::json(StatusCode::OK, json!({"id": "anyoneWithLink"}))
                }
                _ => not_found(),
            }
        }
    }
}
