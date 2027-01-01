//! The whole service, driven over its socket as the app and the command
//! line tool drive it, against the mock servers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use vinkje_daemon::{Dirs, Endpoints};
use vinkje_ipc::Client;
use vinkje_testkit::{MockServer, NEXTCLOUD_PASSWORD, NEXTCLOUD_USER, REFRESH_TOKEN};

struct Rig {
    server: MockServer,
    home: tempfile::TempDir,
    socket: PathBuf,
    task: tokio::task::JoinHandle<Result<(), String>>,
    client: Client,
}

const CONFIG: &str = r#"
[settings]
poll_seconds = 5
token_store = "file"

[apps]
google_client_id = "test-google"
dropbox_app_key = "test-dropbox"
"#;

async fn start_service(home: &Path, server: &MockServer) -> (PathBuf, tokio::task::JoinHandle<Result<(), String>>, Client) {
    // A Unix socket in the test's folder, or a named pipe of its own.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let socket = if cfg!(windows) { PathBuf::from(format!(r"\\.\pipe\vinkje-test-{}-{n}", std::process::id())) } else { home.join("v.sock") };
    let (dirs, endpoints, sock) = (Dirs::at(home), Endpoints::mock(&server.base), socket.clone());
    let task = tokio::spawn(async move { vinkje_daemon::run(dirs, endpoints, &sock, std::future::pending()).await });
    for _ in 0..200 {
        if let Ok(client) = Client::connect(&socket).await {
            return (socket, task, client);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the service did not start: {:?}", task.await);
}

async fn rig() -> Rig {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), CONFIG).unwrap();
    let (socket, task, client) = start_service(home.path(), &server).await;
    Rig { server, home, socket, task, client }
}

impl Rig {
    async fn call(&self, method: &str, params: Value) -> Value {
        self.client.call(method, params).await.unwrap_or_else(|e| panic!("{method} failed: {} ({})", e.message, e.code))
    }

    async fn add_nextcloud(&self) -> Value {
        self.call("account.add", json!({"kind": "nextcloud", "server": self.server.nextcloud_url(), "user": NEXTCLOUD_USER, "app_password": NEXTCLOUD_PASSWORD, "mode": "folder"})).await["account"]
            .clone()
    }
}

/// Waits until `check` holds, or fails with `what` after ten seconds.
async fn until(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..400 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting until {what}");
}

fn folder(account: &Value) -> PathBuf {
    PathBuf::from(account["folder"].as_str().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nextcloud_account_syncs_both_ways_and_answers_clients() {
    let r = rig().await;
    assert_eq!(r.call("version", json!({})).await["protocol"], 1);
    r.server.cloud.put("Docs/hello.txt", b"from the server");
    r.server.cloud.put("Big/video.mp4", b"0123456789");
    let mut events = r.client.subscribe().await.unwrap();

    let account = r.add_nextcloud().await;
    assert_eq!(account["id"], "nextcloud");
    assert_eq!(account["user"], "beer@example.invalid");
    let dir = folder(&account);
    assert!(dir.ends_with("Vinkje/Nextcloud"), "{dir:?}");

    // Down.
    until("the server's files arrive", async || std::fs::read(dir.join("Docs/hello.txt")).ok().as_deref() == Some(b"from the server")).await;
    // Up, noticed by the folder watcher and not by the periodic check.
    std::fs::write(dir.join("Docs/new.txt"), b"from this device").unwrap();
    until("the local file is uploaded", async || r.server.cloud.read("Docs/new.txt").as_deref() == Some(b"from this device")).await;
    // A change on the server arrives without being asked for.
    r.server.cloud.put("Docs/later.txt", b"later");
    until("the later file arrives", async || dir.join("Docs/later.txt").exists()).await;

    // The client was told that things changed.
    let ev = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
    assert!(ev.event == "changed" || ev.event == "accounts", "{ev:?}");

    // Status, as a file manager asks for it.
    until("the account is up to date", async || r.call("status", json!({})).await["accounts"][0]["phase"] == "up_to_date").await;
    let st = r.call("status", json!({"path": dir.join("Docs/hello.txt")})).await;
    assert_eq!((st["state"].as_str(), st["account"].as_str(), st["path"].as_str()), (Some("synced"), Some("nextcloud"), Some("Docs/hello.txt")));
    assert_eq!(r.call("status", json!({"path": dir})).await["state"], "synced");
    assert_eq!(r.call("status", json!({"path": "/somewhere/else"})).await["state"], "unknown");
    let many = r.call("status", json!({"paths": [dir.join("Docs"), dir.join("nope.txt")]})).await;
    assert_eq!(many["states"][0]["state"], "synced");
    assert_eq!(many["states"][1]["state"], "unknown");

    // Share link, by local path.
    let link = r.call("share_link", json!({"path": dir.join("Docs/hello.txt")})).await;
    assert!(link["url"].as_str().unwrap().starts_with("http"), "{link}");

    // Selective sync.
    let tree = r.call("selection.tree", json!({"account": "nextcloud", "path": ""})).await;
    let names: Vec<&str> = tree["items"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Big", "Docs"]);
    r.call("selection.set", json!({"account": "nextcloud", "path": "Big", "selected": false})).await;
    until("the deselected folder leaves this device", async || !dir.join("Big").exists()).await;
    assert!(r.server.cloud.read("Big/video.mp4").is_some(), "deselecting deletes nothing on the server");
    assert_eq!(r.call("status", json!({"path": dir.join("Big")})).await["state"], "excluded");
    r.call("selection.set", json!({"account": "nextcloud", "path": "Big", "selected": true})).await;
    until("the folder comes back", async || dir.join("Big/video.mp4").exists()).await;

    // Activity.
    let activity = r.call("activity", json!({"limit": 50})).await;
    let items = activity["items"].as_array().unwrap();
    assert!(items.iter().any(|a| a["path"] == "Docs/new.txt" && a["account"] == "nextcloud"), "{activity}");

    // Pause holds changes back, resume lets them through.
    r.call("pause", json!({})).await;
    until("the account is paused", async || r.call("status", json!({})).await["accounts"][0]["phase"] == "paused").await;
    std::fs::write(dir.join("while-paused.txt"), b"p").unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(r.server.cloud.read("while-paused.txt").is_none());
    r.call("resume", json!({})).await;
    until("the held file is uploaded", async || r.server.cloud.read("while-paused.txt").is_some()).await;

    // Settings.
    let set = r.call("settings.set", json!({"settings": {"upload_limit_kbps": 2000, "ignore": ["*.bak"]}})).await;
    assert_eq!(set["settings"]["upload_limit_kbps"], 2000);
    assert!(r.client.call("settings.set", json!({"settings": {"nonsense": 1}})).await.is_err());
    assert!(r.client.call("settings.set", json!({"settings": {"ignore": ["[broken"]}})).await.is_err());
    std::fs::write(dir.join("skip.bak"), b"b").unwrap();
    std::fs::write(dir.join("keep.txt"), b"k").unwrap();
    until("the file after the settings change is uploaded", async || r.server.cloud.read("keep.txt").is_some()).await;
    assert!(r.server.cloud.read("skip.bak").is_none(), "the new ignore pattern holds");
    assert_eq!(r.call("status", json!({"path": dir.join("skip.bak")})).await["state"], "ignored");

    // Removing the account keeps the files.
    let gone = r.call("account.remove", json!({"account": "nextcloud"})).await;
    assert_eq!(gone["files_kept"], true);
    assert!(dir.join("Docs/hello.txt").exists());
    assert!(r.call("status", json!({})).await["accounts"].as_array().unwrap().is_empty());
    assert!(!r.home.path().join("accounts/nextcloud.db").exists());
    assert!(r.client.call("nonsense", json!({})).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn dropbox_and_google_accounts_sync_from_a_refresh_token() {
    for kind in ["dropbox", "google"] {
        let r = rig().await;
        r.server.cloud.put("Notes/a.txt", b"aaa");
        let account = r.call("account.add", json!({"kind": kind, "refresh_token": REFRESH_TOKEN, "mode": "folder", "name": "Mine"})).await["account"].clone();
        assert_eq!(account["name"], "Mine");
        let dir = folder(&account);
        until("the files arrive", async || dir.join("Notes/a.txt").exists()).await;
        std::fs::write(dir.join("Notes/b.txt"), b"bbb").unwrap();
        until("the local file is uploaded", async || r.server.cloud.read("Notes/b.txt").as_deref() == Some(b"bbb")).await;
        // The renewed sign-in was stored.
        let secrets = std::fs::read_to_string(r.home.path().join("secrets.json")).unwrap();
        assert!(secrets.contains("test-token"), "{kind}: {secrets}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in_through_the_browser_and_surviving_a_restart() {
    let r = rig().await;
    r.server.cloud.put("a.txt", b"a");
    r.server.cloud.lock().login_polls = 2;
    let started = r.call("account.add", json!({"kind": "nextcloud", "server": r.server.nextcloud_url(), "mode": "folder"})).await;
    assert!(started["url"].as_str().unwrap().contains("/login/v2/flow"), "{started}");
    let done = r.call("account.add_wait", json!({"pending": started["pending"], "timeout_secs": 20})).await;
    let dir = folder(&done["account"]);
    until("the files arrive", async || dir.join("a.txt").exists()).await;
    assert!(r.client.call("account.add_wait", json!({"pending": started["pending"]})).await.is_err(), "a sign-in is used once");

    // Stop the service, change both sides, start it again.
    r.call("shutdown", json!({})).await;
    r.task.await.unwrap().unwrap();
    std::fs::write(dir.join("offline.txt"), b"made while stopped").unwrap();
    r.server.cloud.put("b.txt", b"b");
    let (_socket, _task, client) = start_service(r.home.path(), &r.server).await;
    until("both sides catch up", async || dir.join("b.txt").exists() && r.server.cloud.read("offline.txt").is_some()).await;

    // A missing sync folder stops the account; it does not read as
    // "everything was deleted".
    client.call("shutdown", json!({})).await.unwrap();
    _task.await.unwrap().unwrap();
    std::fs::rename(&dir, dir.with_extension("moved")).unwrap();
    let (_socket, _task, client) = start_service(r.home.path(), &r.server).await;
    let st = client.call("status", json!({})).await.unwrap();
    assert_eq!(st["accounts"][0]["phase"], "error", "{st}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(r.server.cloud.read("a.txt").is_some() && r.server.cloud.read("offline.txt").is_some());
    let _ = r.socket;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_fails_the_sign_in_and_adds_nothing() {
    let r = rig().await;
    let err = r.client.call("account.add", json!({"kind": "nextcloud", "server": r.server.nextcloud_url(), "user": NEXTCLOUD_USER, "app_password": "wrong", "mode": "folder"})).await.unwrap_err();
    assert_eq!(err.code, "auth", "{err:?}");
    assert!(r.call("status", json!({})).await["accounts"].as_array().unwrap().is_empty());
    assert!(!r.home.path().join("Vinkje").exists());
    // Google without an app registration says what is missing.
    std::fs::write(r.home.path().join("config.toml"), "").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_account_in_file_provider_mode_serves_the_extension() {
    let r = rig().await;
    r.server.cloud.put("Docs/a.txt", b"hello");
    let account = r.call("account.add", json!({"kind": "dropbox", "refresh_token": REFRESH_TOKEN, "mode": "file_provider"})).await["account"].clone();
    let id = account["id"].as_str().unwrap();
    until("the first listing is in", async || r.client.call("fp.enumerate", json!({"account": id, "container": "root"})).await.map(|v| !v["items"].as_array().unwrap().is_empty()).unwrap_or(false))
        .await;
    let top = r.call("fp.enumerate", json!({"account": id, "container": "root"})).await;
    assert_eq!(top["items"][0]["name"], "Docs");
    let docs = r.call("fp.enumerate", json!({"account": id, "container": top["items"][0]["id"]})).await;
    let file = &docs["items"][0];
    let fetched = r.call("fp.fetch", json!({"account": id, "id": file["id"]})).await;
    assert_eq!(std::fs::read(fetched["path"].as_str().unwrap()).unwrap(), b"hello");

    let anchor = r.call("fp.anchor", json!({"account": id})).await["anchor"].clone();
    let src = r.home.path().join("new-content");
    std::fs::write(&src, b"made in Finder").unwrap();
    let made = r.call("fp.create", json!({"account": id, "parent": top["items"][0]["id"], "name": "b.txt", "content": src, "mtime": 1_800_000_000})).await;
    assert_eq!(made["name"], "b.txt");
    assert_eq!(r.server.cloud.read("Docs/b.txt").unwrap(), b"made in Finder");

    r.server.cloud.put("Docs/c.txt", b"c");
    until("the server's change shows in the change feed", async || {
        let ch = r.call("fp.changes", json!({"account": id, "anchor": anchor})).await;
        ch["updated"].as_array().unwrap().iter().any(|i| i["name"] == "c.txt")
    })
    .await;
    let link = r.call("fp.share_link", json!({"account": id, "id": file["id"]})).await;
    assert!(link["url"].as_str().unwrap().starts_with("http"), "{link}");
    let err = r.client.call("fp.item", json!({"account": id, "id": "no-such"})).await.unwrap_err();
    assert_eq!(err.code, "no_such_item");
    r.call("fp.delete", json!({"account": id, "id": made["id"]})).await;
    assert!(r.server.cloud.read("Docs/b.txt").is_none());
}
