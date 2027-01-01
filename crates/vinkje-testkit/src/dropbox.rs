//! A Dropbox look-alike: the parts of the HTTP API v2 that Vinkje uses.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use vinkje_backend::hash::{HashKind, hash_reader};

use crate::cloud::{Cloud, Node, ROOT, Tree, Upload, split};
use crate::{Call, bearer_ok, rfc3339};

fn meta(t: &Tree, n: &Node) -> Value {
    let path = format!("/{}", t.path(n.id));
    if n.is_dir {
        json!({".tag": "folder", "name": n.name, "id": format!("id:{}", n.id), "path_lower": path.to_lowercase(), "path_display": path})
    } else {
        json!({
            ".tag": "file", "name": n.name, "id": format!("id:{}", n.id),
            "path_lower": path.to_lowercase(), "path_display": path,
            "rev": format!("rev{}", n.rev), "size": n.data.len(),
            "client_modified": rfc3339(n.mtime), "server_modified": rfc3339(n.mtime),
            "content_hash": hash_reader(HashKind::Dropbox, &n.data[..]).map(|h| h.hex).unwrap_or_default(),
        })
    }
}

fn refuse(summary: &str) -> Response {
    crate::json(StatusCode::CONFLICT, json!({"error_summary": summary, "error": {".tag": summary.split('/').next().unwrap_or("")}}))
}

/// Finds a node by `/path`, `id:…` or `rev:…`.
fn resolve(t: &Tree, spec: &str) -> Option<u64> {
    if let Some(id) = spec.strip_prefix("id:") {
        return id.parse().ok().filter(|id| t.nodes.contains_key(id));
    }
    if let Some(rev) = spec.strip_prefix("rev:rev") {
        let rev: u64 = rev.parse().ok()?;
        return t.nodes.values().find(|n| !n.is_dir && n.rev == rev).map(|n| n.id);
    }
    t.lookup_nocase(spec)
}

fn arg(call: &Call) -> Value {
    call.header("dropbox-api-arg").and_then(|v| serde_json::from_str(v).ok()).unwrap_or(Value::Null)
}

fn commit(t: &mut Tree, commit: &Value, data: Vec<u8>) -> Response {
    let path = commit["path"].as_str().unwrap_or("");
    let (dir, name) = split(path);
    let Some(parent) = t.lookup_nocase(dir).filter(|p| t.nodes[p].is_dir) else { return refuse("path/not_found/") };
    let existing = t.child_nocase(parent, name);
    match (&commit["mode"], existing) {
        (Value::String(add), Some(_)) if add == "add" => return refuse("path/conflict/file/"),
        (mode, existing) if mode[".tag"] == "update" => {
            let want = mode["update"].as_str().unwrap_or("");
            match existing.map(|id| format!("rev{}", t.nodes[&id].rev)) {
                Some(rev) if rev == want => {}
                _ => return refuse("path/conflict/file/"),
            }
        }
        _ => {}
    }
    // An overwrite keeps the name as it is stored.
    let name = existing.map(|id| t.nodes[&id].name.clone()).unwrap_or_else(|| name.to_string());
    let mtime = commit["client_modified"].as_str().and_then(vinkje_backend::http::parse_rfc3339).unwrap_or(t.clock);
    let id = t.write(parent, &name, data, mtime);
    let mut m = meta(t, &t.nodes[&id]);
    // Like the real upload, the answer has no tag.
    m.as_object_mut().map(|o| o.remove(".tag"));
    crate::json(StatusCode::OK, m)
}

pub async fn handle(cloud: &Cloud, call: Call) -> Response {
    let path = call.path.clone();
    if path == "/notify/files/list_folder/longpoll" {
        let from: usize = call.json()["cursor"].as_str().and_then(|c| c.trim_start_matches('c').split(':').next().map(str::to_string)).and_then(|n| n.parse().ok()).unwrap_or(0);
        for _ in 0..10 {
            if cloud.lock().log.len() > from {
                return crate::json(StatusCode::OK, json!({"changes": true}));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        return crate::json(StatusCode::OK, json!({"changes": false}));
    }
    if !bearer_ok(&call) {
        return crate::json(StatusCode::UNAUTHORIZED, json!({"error_summary": "invalid_access_token/"}));
    }
    let mut t = cloud.lock();
    let body = call.json();
    match path.as_str() {
        "/api/users/get_current_account" => crate::json(StatusCode::OK, json!({"name": {"display_name": "Beer"}, "email": "beer@example.invalid"})),
        "/api/users/get_space_usage" => crate::json(StatusCode::OK, json!({"used": t.used(), "allocation": {".tag": "individual", "allocated": 2_000_000}})),
        "/api/files/list_folder" => {
            let base = body["path"].as_str().unwrap_or("");
            let Some(top) = t.lookup_nocase(base) else { return refuse("path/not_found/") };
            let recursive = body["recursive"].as_bool().unwrap_or(false);
            let entries: Vec<Value> = t.nodes.values().filter(|n| n.id != ROOT && if recursive { t.is_below(n.id, top) && n.id != top } else { n.parent == top }).map(|n| meta(&t, n)).collect();
            crate::json(StatusCode::OK, json!({"entries": entries, "cursor": format!("c{}", t.log.len()), "has_more": false}))
        }
        "/api/files/list_folder/continue" => {
            let cursor = body["cursor"].as_str().unwrap_or("");
            let Some(from) = cursor.strip_prefix('c').and_then(|n| n.parse::<usize>().ok()).filter(|n| *n <= t.log.len()) else {
                return refuse("reset/");
            };
            let to = (from + t.page_size).min(t.log.len());
            let mut entries = Vec::new();
            for e in &t.log[from..to] {
                if e.deleted {
                    let p = format!("/{}", e.old_path.clone().unwrap_or_default());
                    entries.push(json!({".tag": "deleted", "name": split(&p).1, "path_lower": p.to_lowercase(), "path_display": p}));
                } else if let Some(n) = t.nodes.get(&e.id) {
                    entries.push(meta(&t, n));
                }
            }
            crate::json(StatusCode::OK, json!({"entries": entries, "cursor": format!("c{to}"), "has_more": to < t.log.len()}))
        }
        "/content/files/download" => match resolve(&t, arg(&call)["path"].as_str().unwrap_or("")).and_then(|id| t.nodes.get(&id)).filter(|n| !n.is_dir) {
            Some(n) => (StatusCode::OK, n.data.clone()).into_response(),
            None => refuse("path/not_found/"),
        },
        "/content/files/upload" => commit(&mut t, &arg(&call), call.body.to_vec()),
        "/content/files/upload_session/start" => {
            let id = format!("s{}", t.uploads.len() + 1);
            t.uploads.insert(id.clone(), Upload { data: call.body.to_vec(), ..Upload::default() });
            crate::json(StatusCode::OK, json!({"session_id": id}))
        }
        "/content/files/upload_session/append_v2" | "/content/files/upload_session/finish" => {
            let a = arg(&call);
            let session = a["cursor"]["session_id"].as_str().unwrap_or("").to_string();
            let offset = a["cursor"]["offset"].as_u64().unwrap_or(0);
            let Some(up) = t.uploads.get_mut(&session) else { return refuse("lookup_failed/not_found/") };
            if up.data.len() as u64 != offset {
                return refuse("lookup_failed/incorrect_offset/");
            }
            up.data.extend_from_slice(&call.body);
            if path.ends_with("append_v2") {
                return crate::json(StatusCode::OK, Value::Null);
            }
            let data = t.uploads.remove(&session).map(|u| u.data).unwrap_or_default();
            commit(&mut t, &a["commit"], data)
        }
        "/api/files/create_folder_v2" => {
            let p = body["path"].as_str().unwrap_or("");
            if t.lookup_nocase(p).is_some() {
                return refuse("path/conflict/folder/");
            }
            let (dir, name) = split(p);
            let Some(parent) = t.lookup_nocase(dir).filter(|q| t.nodes[q].is_dir) else { return refuse("path/not_found/") };
            let id = t.mkdir(parent, name);
            let mut m = meta(&t, &t.nodes[&id]);
            m.as_object_mut().map(|o| o.remove(".tag"));
            crate::json(StatusCode::OK, json!({"metadata": m}))
        }
        "/api/files/get_metadata" => match resolve(&t, body["path"].as_str().unwrap_or("")).and_then(|id| t.nodes.get(&id)) {
            Some(n) => crate::json(StatusCode::OK, meta(&t, n)),
            None => refuse("path/not_found/"),
        },
        "/api/files/move_v2" => {
            let Some(id) = resolve(&t, body["from_path"].as_str().unwrap_or("")).filter(|id| *id != ROOT) else { return refuse("from_lookup/not_found/") };
            let to = body["to_path"].as_str().unwrap_or("");
            if t.lookup_nocase(to).is_some() {
                return refuse("to/conflict/file/");
            }
            let (dir, name) = split(to);
            let Some(parent) = t.lookup_nocase(dir).filter(|q| t.nodes[q].is_dir) else { return refuse("to/not_found/") };
            t.mv(id, parent, name);
            crate::json(StatusCode::OK, json!({"metadata": meta(&t, &t.nodes[&id])}))
        }
        "/api/files/delete_v2" => match resolve(&t, body["path"].as_str().unwrap_or("")).filter(|id| *id != ROOT) {
            Some(id) => {
                let m = meta(&t, &t.nodes[&id]);
                t.remove(id);
                crate::json(StatusCode::OK, json!({"metadata": m}))
            }
            None => refuse("path_lookup/not_found/"),
        },
        "/api/sharing/create_shared_link_with_settings" => {
            let Some(id) = resolve(&t, body["path"].as_str().unwrap_or("")) else { return refuse("path/not_found/") };
            if t.shares.contains_key(&id) {
                return refuse("shared_link_already_exists/metadata/");
            }
            let url = format!("https://dbx.example.invalid/s/{id}");
            t.shares.insert(id, url.clone());
            crate::json(StatusCode::OK, json!({"url": url}))
        }
        "/api/sharing/list_shared_links" => {
            let links: Vec<Value> = resolve(&t, body["path"].as_str().unwrap_or("")).and_then(|id| t.shares.get(&id)).map(|u| json!({"url": u})).into_iter().collect();
            crate::json(StatusCode::OK, json!({"links": links, "has_more": false}))
        }
        _ => (StatusCode::NOT_FOUND, "no such Dropbox mock endpoint").into_response(),
    }
}
