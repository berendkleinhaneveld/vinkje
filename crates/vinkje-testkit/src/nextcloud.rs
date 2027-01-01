//! A Nextcloud look-alike: WebDAV, chunked upload v2, a little OCS, and
//! Login flow v2.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::json;
use vinkje_backend::hash::{HashKind, hash_reader};
use vinkje_backend::http::encode_path;

use crate::cloud::{Cloud, ROOT, Tree, Upload, split};
use crate::{Call, NEXTCLOUD_PASSWORD, NEXTCLOUD_USER};

const FILES: &str = "/remote.php/dav/files/beer";
const UPLOADS: &str = "/remote.php/dav/uploads/beer";

fn http_date(secs: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    t.format(&time::format_description::well_known::Rfc2822).unwrap_or_default()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn subtree_size(t: &Tree, id: u64) -> u64 {
    t.nodes.values().filter(|n| !n.is_dir && t.is_below(n.id, id)).map(|n| n.data.len() as u64).sum()
}

fn response_xml(t: &Tree, id: u64) -> String {
    let n = &t.nodes[&id];
    let path = t.path(id);
    let mut href = format!("/nc{FILES}/{}", encode_path(&path));
    if n.is_dir && !href.ends_with('/') {
        href.push('/');
    }
    let kind = if n.is_dir {
        format!("<d:resourcetype><d:collection/></d:resourcetype><oc:size>{}</oc:size>", subtree_size(t, id))
    } else {
        let sha1 = hash_reader(HashKind::Sha1, &n.data[..]).map(|h| h.hex).unwrap_or_default();
        format!(
            "<d:resourcetype/><d:getcontentlength>{0}</d:getcontentlength><oc:size>{0}</oc:size><oc:checksums><oc:checksum>SHA1:{sha1}</oc:checksum></oc:checksums>",
            n.data.len()
        )
    };
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:getlastmodified>{}</d:getlastmodified><d:getetag>&quot;r{}&quot;</d:getetag><oc:fileid>{}</oc:fileid>{kind}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(&href),
        http_date(n.mtime),
        n.rev,
        n.id
    )
}

/// The path below the user's files that a `Destination` header names.
fn destination(call: &Call) -> Option<String> {
    let dest = call.header("destination")?;
    let path = url::Url::parse(dest).ok()?.path().to_string();
    let rest = path.strip_prefix(&format!("/nc{FILES}"))?;
    let decoded: Vec<String> = rest.split('/').map(|seg| url::form_urlencoded::parse(format!("p={}", seg.replace('+', "%2B")).as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()).collect();
    Some(decoded.join("/").trim_matches('/').to_string())
}

fn status(code: u16) -> Response {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR).into_response()
}

pub async fn handle(cloud: &Cloud, call: Call) -> Response {
    let path = call.path.clone();
    if path == "/index.php/login/v2" {
        let base = cloud.lock().base.clone();
        return crate::json(StatusCode::OK, json!({"poll": {"token": "poll-token", "endpoint": format!("{base}/nc/login/v2/poll")}, "login": format!("{base}/nc/login/v2/flow")}));
    }
    if path == "/login/v2/poll" {
        let mut t = cloud.lock();
        if t.login_polls > 0 {
            t.login_polls -= 1;
            return status(404);
        }
        let server = format!("{}/nc", t.base);
        return crate::json(StatusCode::OK, json!({"server": server, "loginName": NEXTCLOUD_USER, "appPassword": NEXTCLOUD_PASSWORD}));
    }
    let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{NEXTCLOUD_USER}:{NEXTCLOUD_PASSWORD}")));
    if call.header("authorization") != Some(expected.as_str()) {
        return status(401);
    }
    if let Some(rest) = path.strip_prefix(FILES) {
        return files(cloud, &call, rest.trim_matches('/'));
    }
    if let Some(rest) = path.strip_prefix(UPLOADS) {
        return uploads(cloud, &call, rest.trim_matches('/'));
    }
    if path == "/ocs/v2.php/cloud/user" {
        let used = cloud.lock().used();
        return crate::json(StatusCode::OK, json!({"ocs": {"data": {"id": NEXTCLOUD_USER, "display-name": "Beer", "email": "beer@example.invalid", "quota": {"used": used, "total": 1_000_000}}}}));
    }
    if path == "/ocs/v2.php/apps/files_sharing/api/v1/shares" {
        let mut t = cloud.lock();
        if call.method == "GET" {
            let target = call.param("path").and_then(|p| t.lookup(p));
            let data: Vec<_> = target.and_then(|id| t.shares.get(&id)).map(|url| json!({"share_type": 3, "url": url})).into_iter().collect();
            return crate::json(StatusCode::OK, json!({"ocs": {"data": data}}));
        }
        let form: Vec<(String, String)> = url::form_urlencoded::parse(&call.body).into_owned().collect();
        let p = form.iter().find(|(k, _)| k == "path").map(|(_, v)| v.clone()).unwrap_or_default();
        let Some(id) = t.lookup(&p) else { return status(404) };
        let url = format!("https://nc.example.invalid/s/{id}");
        t.shares.insert(id, url.clone());
        return crate::json(StatusCode::OK, json!({"ocs": {"data": {"share_type": 3, "url": url}}}));
    }
    status(404)
}

fn files(cloud: &Cloud, call: &Call, rel: &str) -> Response {
    let mut t = cloud.lock();
    let found = t.lookup(rel);
    match call.method.as_str() {
        "PROPFIND" => {
            let Some(id) = found else { return status(404) };
            let mut body = String::from("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">");
            body.push_str(&response_xml(&t, id));
            if call.header("depth") == Some("1") {
                for kid in t.children(id) {
                    body.push_str(&response_xml(&t, kid.id));
                }
            }
            body.push_str("</d:multistatus>");
            (StatusCode::MULTI_STATUS, [("content-type", "application/xml; charset=utf-8")], body).into_response()
        }
        "GET" => match found.and_then(|id| t.nodes.get(&id)).filter(|n| !n.is_dir) {
            Some(n) => (StatusCode::OK, [("etag", format!("\"r{}\"", n.rev))], n.data.clone()).into_response(),
            None => status(404),
        },
        "PUT" => {
            let current = found.and_then(|id| t.nodes.get(&id)).map(|n| format!("\"r{}\"", n.rev));
            if let Some(want) = call.header("if-match") {
                if current.as_deref() != Some(want) {
                    return status(412);
                }
            }
            if call.header("if-none-match") == Some("*") && current.is_some() {
                return status(412);
            }
            let (dir, name) = split(rel);
            let Some(parent) = t.lookup(dir).filter(|id| t.nodes[id].is_dir) else { return status(409) };
            let mtime = call.header("x-oc-mtime").and_then(|v| v.parse().ok()).unwrap_or(t.clock);
            t.write(parent, name, call.body.to_vec(), mtime);
            status(if current.is_some() { 204 } else { 201 })
        }
        "MKCOL" => {
            if found.is_some() {
                return status(405);
            }
            let (dir, name) = split(rel);
            let Some(parent) = t.lookup(dir).filter(|id| t.nodes[id].is_dir) else { return status(409) };
            t.mkdir(parent, name);
            status(201)
        }
        "MOVE" => {
            let (Some(id), Some(dest)) = (found, destination(call)) else { return status(404) };
            if id == ROOT {
                return status(403);
            }
            if t.lookup(&dest).is_some() && call.header("overwrite") == Some("F") {
                return status(412);
            }
            let (dir, name) = split(&dest);
            let Some(parent) = t.lookup(dir).filter(|p| t.nodes[p].is_dir) else { return status(409) };
            t.mv(id, parent, name);
            status(201)
        }
        "DELETE" => match found {
            Some(id) if id != ROOT => {
                t.remove(id);
                status(204)
            }
            _ => status(404),
        },
        _ => status(405),
    }
}

fn uploads(cloud: &Cloud, call: &Call, rel: &str) -> Response {
    let mut t = cloud.lock();
    let (session, part) = match rel.split_once('/') {
        Some((s, p)) => (s.to_string(), Some(p.to_string())),
        None => (rel.to_string(), None),
    };
    match (call.method.as_str(), part.as_deref()) {
        ("MKCOL", None) => {
            if destination(call).is_none() {
                return status(400);
            }
            t.uploads.insert(session, Upload::default());
            status(201)
        }
        ("PUT", Some(chunk)) => {
            let Ok(n) = chunk.parse::<u32>() else { return status(400) };
            if !(1..=10000).contains(&n) || destination(call).is_none() {
                return status(400);
            }
            let Some(up) = t.uploads.get_mut(&session) else { return status(404) };
            up.chunks.insert(n, call.body.to_vec());
            status(201)
        }
        ("MOVE", Some(".file")) => {
            let Some(dest) = destination(call) else { return status(400) };
            let Some(up) = t.uploads.remove(&session) else { return status(404) };
            let data: Vec<u8> = up.chunks.into_values().flatten().collect();
            if call.header("oc-total-length").and_then(|v| v.parse::<usize>().ok()).is_some_and(|total| total != data.len()) {
                return status(400);
            }
            let (dir, name) = split(&dest);
            let Some(parent) = t.lookup(dir).filter(|p| t.nodes[p].is_dir) else { return status(409) };
            let mtime = call.header("x-oc-mtime").and_then(|v| v.parse().ok()).unwrap_or(t.clock);
            t.write(parent, name, data, mtime);
            status(201)
        }
        ("DELETE", None) => {
            t.uploads.remove(&session);
            status(204)
        }
        _ => status(405),
    }
}
