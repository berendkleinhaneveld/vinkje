//! The command line tool, run as a program against a service in this
//! process and the mock servers.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use vinkje_daemon::{Dirs, Endpoints};
use vinkje_testkit::{MockServer, NEXTCLOUD_PASSWORD, NEXTCLOUD_USER};

/// A Unix socket in the test's folder, or a named pipe of its own.
fn socket(home: &Path) -> std::path::PathBuf {
    if cfg!(windows) { std::path::PathBuf::from(format!(r"\\.\pipe\vinkje-cli-test-{}", std::process::id())) } else { home.join("v.sock") }
}

fn vinkje(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_vinkje"))
        .args(args)
        .env("VINKJE_HOME", home)
        .env("VINKJE_SOCKET", socket(home))
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .output()
        .expect("the vinkje binary runs");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn ok(home: &Path, args: &[&str]) -> String {
    let (success, stdout, stderr) = vinkje(home, args);
    assert!(success, "vinkje {args:?} failed: {stderr}");
    stdout
}

fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting until {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tool_drives_the_service() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    std::fs::write(home.join("config.toml"), "[settings]\ntoken_store = \"file\"\npoll_seconds = 5\n").unwrap();
    let (dirs, endpoints, sock) = (Dirs::at(&home), Endpoints::mock(&server.base), socket(&home));
    tokio::spawn(async move { vinkje_daemon::run(dirs, endpoints, &sock, std::future::pending()).await });
    for _ in 0..400 {
        if vinkje_ipc::Client::connect(&socket(&home)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    server.cloud.put("Docs/a.txt", b"aaa");
    server.cloud.put("Photos/p.jpg", b"ppp");

    let h = home.clone();
    let cloud = server.cloud.clone();
    let url = server.nextcloud_url();
    tokio::task::spawn_blocking(move || {
        let h = h.as_path();
        assert!(ok(h, &["status"]).contains("No accounts yet"));
        let folder = h.join("Sync");
        let added = ok(h, &["account", "add", "nextcloud", "--server", &url, "--user", NEXTCLOUD_USER, "--app-password", NEXTCLOUD_PASSWORD, "--folder", folder.to_str().unwrap(), "--mode", "folder"]);
        assert!(added.contains("Signed in as beer@example.invalid"), "{added}");
        let folder = folder.canonicalize().unwrap();
        until("the files arrive", || folder.join("Docs/a.txt").exists() && folder.join("Photos/p.jpg").exists());
        until("the account is up to date", || ok(h, &["status"]).contains("up to date"));

        let file = folder.join("Docs/a.txt");
        assert_eq!(ok(h, &["status", file.to_str().unwrap()]).trim(), "up to date");
        assert!(ok(h, &["status", "--json", file.to_str().unwrap()]).contains("\"synced\""));
        assert!(ok(h, &["share-link", file.to_str().unwrap()]).trim().starts_with("http"));

        let tree = ok(h, &["tree", "nextcloud"]);
        assert!(tree.contains("[x] Docs/") && tree.contains("[x] Photos/"), "{tree}");
        ok(h, &["deselect", folder.join("Photos").to_str().unwrap()]);
        until("the folder leaves this device", || !folder.join("Photos").exists());
        assert!(ok(h, &["tree", "nextcloud"]).contains("[ ] Photos/"));
        assert!(cloud.read("Photos/p.jpg").is_some());
        ok(h, &["select", "--account", "nextcloud", "Photos"]);
        until("the folder comes back", || folder.join("Photos/p.jpg").exists());

        ok(h, &["pause"]);
        until("paused shows", || ok(h, &["status"]).contains("paused"));
        ok(h, &["resume"]);
        ok(h, &["config", "set", "upload_limit_kbps", "250"]);
        ok(h, &["config", "ignore", "*.tmp"]);
        let shown = ok(h, &["config", "show"]);
        assert!(shown.contains("upload_limit_kbps = 250") && shown.contains("*.tmp"), "{shown}");
        let (success, _, stderr) = vinkje(h, &["config", "set", "no_such_setting", "1"]);
        assert!(!success && stderr.contains("no setting"), "{stderr}");
        assert!(ok(h, &["activity"]).contains("a.txt"));
        assert!(ok(h, &["conflicts"]).contains("No conflicts"));
        assert!(ok(h, &["account", "info", "nextcloud"]).contains("used"));

        // The Folio plugin.
        let installed = ok(h, &["folio", "install"]);
        assert!(installed.contains("folio/plugins/vinkje"), "{installed}");
        let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(h.join("data/folio/plugins/vinkje/manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["details"]["under"][0], format!("{}/", folder.display()));
        let poll: serde_json::Value = serde_json::from_str(&ok(h, &["folio", "poll"])).unwrap();
        assert_eq!(poll["places"][0]["path"], folder.to_str().unwrap());
        let details: serde_json::Value = serde_json::from_str(&ok(h, &["folio", "details", file.to_str().unwrap()])).unwrap();
        assert_eq!(details, serde_json::json!([["Vinkje", "up to date"]]));
        let link: serde_json::Value = serde_json::from_str(&ok(h, &["folio", "link", file.to_str().unwrap()])).unwrap();
        assert!(link["copy"].as_str().unwrap().starts_with("http") && link.get("error").is_none());
        let bad: serde_json::Value = serde_json::from_str(&ok(h, &["folio", "link", "/not/synced"])).unwrap();
        assert!(bad.get("error").is_some());

        let removed = ok(h, &["account", "remove", "nextcloud"]);
        assert!(removed.contains("stay on this device"), "{removed}");
        assert!(file.exists());
        let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(h.join("data/folio/plugins/vinkje/manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["details"]["under"], serde_json::json!([]), "the plugin follows the accounts");
        ok(h, &["service", "stop"]);
    })
    .await
    .unwrap();

    // Without the service, the poll prints an empty answer and succeeds.
    let (success, stdout, _) = vinkje(&home, &["folio", "poll"]);
    assert!(success && stdout.contains("\"places\":[]"), "{stdout}");
}
