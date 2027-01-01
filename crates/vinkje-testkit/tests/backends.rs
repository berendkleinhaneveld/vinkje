//! The three real backends, each driving the engine and a real folder
//! against its mock server. One suite runs for all of them.

use std::collections::BTreeMap;
use std::sync::Arc;

use vinkje_backend::Backend;
use vinkje_backend::http::Limits;
use vinkje_backend::oauth::{OAuthConfig, TokenSet, TokenSource};
use vinkje_core::store::LocalStore;
use vinkje_core::{Db, Engine, IgnoreRules, Options, PathState, Selection};
use vinkje_store_folder::FolderStore;
use vinkje_testkit::{MockServer, NEXTCLOUD_PASSWORD, NEXTCLOUD_USER, REFRESH_TOKEN};

struct Rig {
    server: MockServer,
    store: FolderStore,
    engine: Engine,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(server: MockServer, backend: Arc<dyn Backend>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = FolderStore::create(dir.path().join("Sync")).unwrap();
        let db = Arc::new(Db::open(&dir.path().join("state.db")).unwrap());
        let engine = Engine::new(db, backend, Arc::new(store.clone()), Options { host: "test".into(), ..Options::default() });
        Rig { server, store, engine, _dir: dir }
    }

    fn write(&self, path: &str, data: &[u8]) {
        let real = self.store.real(path).unwrap();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(real, data).unwrap();
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        std::fs::read(self.store.real(path).unwrap()).ok()
    }

    async fn local(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let tree = self.store.scan(&IgnoreRules::default()).await.unwrap();
        tree.keys().map(|p| (p.clone(), self.read(p))).collect()
    }

    async fn sync(&self) -> vinkje_core::PassReport {
        self.engine.sync_once().await.expect("a pass without errors")
    }

    async fn settle(&self) {
        for _ in 0..8 {
            let report = self.sync().await;
            if report.changes() == 0 {
                assert_eq!(report.problems, 0, "{:?}", self.engine.db().problems().unwrap());
                return;
            }
        }
        panic!("the engine did not settle");
    }
}

fn tokens(server: &MockServer, authorize: &str) -> Arc<TokenSource> {
    let config = OAuthConfig {
        auth_url: authorize.to_string(),
        token_url: server.token_url(),
        client_id: "client".into(),
        client_secret: None,
        scopes: vec![],
        extra_auth_params: vec![],
        redirect_port: None,
        redirect_host: "127.0.0.1".into(),
        redirect_path: "/callback".into(),
    };
    // Start with a token the mock rejects, so the refresh path is used.
    let stale = TokenSet { access_token: "stale".into(), refresh_token: Some(REFRESH_TOKEN.into()), expires_at: i64::MAX };
    Arc::new(TokenSource::new(vinkje_backend::http::client(), config, stale, None))
}

/// `link` is the local name of a document without bytes, where the service
/// has such documents.
async fn suite(r: &Rig, link: Option<(&str, &str)>) {
    let cloud = &r.server.cloud;

    // First sync merges both sides.
    cloud.put("Docs/a.txt", b"remote a");
    cloud.mkdir("Empty");
    r.write("Photos/p.jpg", b"local p");
    r.write("Photos/Ünï cödé & #1 (x).txt", "spëcial".as_bytes());
    let report = r.sync().await;
    assert_eq!((report.downloaded, report.uploaded), (1, 2), "{report:?}");
    assert_eq!(r.read("Docs/a.txt").unwrap(), b"remote a");
    assert_eq!(cloud.read("Photos/p.jpg").unwrap(), b"local p");
    assert_eq!(cloud.read("Photos/Ünï cödé & #1 (x).txt").unwrap(), "spëcial".as_bytes());
    assert!(r.store.real("Empty").unwrap().is_dir());
    r.settle().await;
    assert_eq!(r.local().await, cloud.snapshot());
    assert_eq!(r.engine.status("Docs/a.txt"), PathState::Synced);

    // Edits travel both ways.
    cloud.put("Docs/a.txt", b"remote a, second edition");
    r.write("Photos/p.jpg", b"local p, retouched");
    let report = r.sync().await;
    assert_eq!((report.downloaded, report.uploaded, report.conflicts), (1, 1, 0), "{report:?}");
    assert_eq!(r.read("Docs/a.txt").unwrap(), b"remote a, second edition");
    assert_eq!(cloud.read("Photos/p.jpg").unwrap(), b"local p, retouched");
    r.settle().await;

    // A local folder rename is one move on the server, not an upload.
    let id_before = cloud.lock().lookup("Photos/p.jpg").unwrap();
    std::fs::rename(r.store.real("Photos").unwrap(), r.store.real("Pictures").unwrap()).unwrap();
    let report = r.sync().await;
    assert_eq!((report.moved, report.uploaded, report.deleted_remote), (1, 0, 0), "{report:?}");
    assert_eq!(cloud.lock().lookup("Pictures/p.jpg").unwrap(), id_before, "the file kept its identity");
    r.settle().await;

    // A remote rename is one local move, not a download.
    assert!(cloud.rename("Docs/a.txt", "Docs/Sub/b.txt"));
    let report = r.sync().await;
    assert_eq!((report.moved, report.downloaded, report.deleted_local), (1, 0, 0), "{report:?}");
    assert_eq!(r.read("Docs/Sub/b.txt").unwrap(), b"remote a, second edition");
    assert!(r.read("Docs/a.txt").is_none());
    r.settle().await;

    // A remote folder rename moves the whole local folder.
    assert!(cloud.rename("Docs", "Papers"));
    let report = r.sync().await;
    assert_eq!((report.moved, report.downloaded), (1, 0), "{report:?}");
    assert!(r.read("Papers/Sub/b.txt").is_some());
    r.settle().await;
    assert_eq!(r.local().await, cloud.snapshot());

    // Edits on both sides keep both versions.
    cloud.put("Papers/Sub/b.txt", b"theirs");
    r.write("Papers/Sub/b.txt", b"mine, and longer");
    r.settle().await;
    assert_eq!(r.read("Papers/Sub/b.txt").unwrap(), b"theirs");
    let snap = cloud.snapshot();
    let copy = snap.keys().find(|k| k.starts_with("Papers/Sub/b (conflict, test, ")).expect("the conflict copy was uploaded");
    assert_eq!(snap[copy].as_deref(), Some(&b"mine, and longer"[..]));

    // A large file goes up in chunks and comes back intact.
    let big: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    r.write("big.bin", &big);
    r.sync().await;
    assert_eq!(cloud.read("big.bin").unwrap(), big);
    let bigger: Vec<u8> = big.iter().rev().chain(big.iter()).copied().collect();
    r.write("big.bin", &bigger);
    r.sync().await;
    assert_eq!(cloud.read("big.bin").unwrap(), bigger, "a chunked overwrite");
    cloud.put("big2.bin", &big);
    r.sync().await;
    assert_eq!(r.read("big2.bin").unwrap(), big);

    // Deletes travel both ways.
    std::fs::remove_file(r.store.real("big.bin").unwrap()).unwrap();
    assert!(cloud.remove("big2.bin"));
    let report = r.sync().await;
    assert_eq!((report.deleted_remote, report.deleted_local), (1, 1), "{report:?}");
    assert!(cloud.read("big.bin").is_none() && r.read("big2.bin").is_none());

    // The service recovers from a hiccup without the user noticing.
    r.write("after-hiccup.txt", b"x");
    cloud.fail_next(2);
    r.settle().await;
    assert_eq!(cloud.read("after-hiccup.txt").unwrap(), b"x");

    // Share links and account details.
    let url = r.engine.share_link("Pictures/p.jpg").await.unwrap();
    assert!(url.starts_with("https://"), "{url}");
    assert_eq!(r.engine.share_link("Pictures/p.jpg").await.unwrap(), url, "asking twice gives the same link");
    let account = r.engine.backend().account().await.unwrap();
    assert_eq!((account.name.as_str(), account.email.as_str()), ("Beer", "beer@example.invalid"));
    assert!(account.used.unwrap() > 0 && account.total.unwrap() > 0);

    // Selective sync: a deselected folder leaves this device and stays on
    // the server, whatever happens in it there.
    r.engine.set_selected("Papers", false).await.unwrap();
    assert!(!r.store.real("Papers").unwrap().exists());
    cloud.put("Papers/Sub/new-while-away.txt", b"n");
    cloud.put("Papers/Deep/er/file.txt", b"d");
    r.settle().await;
    assert!(!r.store.real("Papers").unwrap().exists());
    assert!(cloud.read("Papers/Sub/b.txt").is_some());
    let top = r.engine.tree("").await.unwrap();
    let papers = top.iter().find(|n| n.name == "Papers").unwrap();
    assert_eq!(papers.selection, Selection::Excluded);
    assert!(papers.size > 0, "the picker shows the size of a folder that is not synced");
    let inside = r.engine.tree("Papers").await.unwrap();
    assert_eq!(inside.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(), vec!["Deep", "Sub"]);

    // Selecting one folder inside it brings back just that branch.
    r.engine.set_selected("Papers/Deep", true).await.unwrap();
    r.settle().await;
    assert_eq!(r.read("Papers/Deep/er/file.txt").unwrap(), b"d");
    assert!(!r.store.real("Papers/Sub").unwrap().exists());
    r.engine.set_selected("Papers", true).await.unwrap();
    r.settle().await;
    assert_eq!(r.read("Papers/Sub/new-while-away.txt").unwrap(), b"n");

    // Documents without bytes become link files.
    if let Some((remote_name, local_name)) = link {
        cloud.put_link(remote_name, "https://docs.example.invalid/d/1");
        r.settle().await;
        let html = String::from_utf8(r.read(local_name).unwrap()).unwrap();
        assert!(html.contains("https://docs.example.invalid/d/1"));
        cloud.remove(remote_name);
        r.settle().await;
        assert!(r.read(local_name).is_none());
    }

    r.settle().await;
    assert_eq!(r.local().await, cloud.snapshot(), "both sides end up the same");
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud() {
    let server = MockServer::start().await;
    let config = vinkje_nextcloud::NextcloudConfig {
        server: server.nextcloud_url(),
        user: NEXTCLOUD_USER.into(),
        app_password: NEXTCLOUD_PASSWORD.into(),
        remote_root: String::new(),
    };
    let backend = vinkje_nextcloud::Nextcloud::new(config, Limits::default()).with_chunking(100_000, 70_000);
    let r = Rig::new(server, Arc::new(backend));
    suite(&r, None).await;

    // An idle poll costs two small requests, however large the account is.
    let before = r.server.cloud.requests();
    assert_eq!(r.sync().await.changes(), 0);
    assert!(r.server.cloud.requests() - before <= 2, "an idle poll made {} requests", r.server.cloud.requests() - before);
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud_does_not_walk_deselected_folders() {
    let server = MockServer::start().await;
    let config = vinkje_nextcloud::NextcloudConfig {
        server: server.nextcloud_url(),
        user: NEXTCLOUD_USER.into(),
        app_password: NEXTCLOUD_PASSWORD.into(),
        remote_root: String::new(),
    };
    let r = Rig::new(server, Arc::new(vinkje_nextcloud::Nextcloud::new(config, Limits::default())));
    for i in 0..20 {
        r.server.cloud.put(&format!("Archive/year{i}/file.txt"), b"x");
    }
    r.server.cloud.put("Keep/k.txt", b"k");
    r.settle().await;
    r.engine.set_selected("Archive", false).await.unwrap();
    r.settle().await;

    r.server.cloud.put("Archive/year3/new.txt", b"n");
    let before = r.server.cloud.requests();
    r.settle().await;
    let used = r.server.cloud.requests() - before;
    assert!(used <= 6, "a change inside a deselected folder cost {used} requests");
    assert!(!r.store.real("Archive").unwrap().exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud_subfolder_as_root() {
    let server = MockServer::start().await;
    server.cloud.put("Outside/o.txt", b"o");
    server.cloud.put("Synced Folder/in.txt", b"i");
    let config = vinkje_nextcloud::NextcloudConfig {
        server: server.nextcloud_url(),
        user: NEXTCLOUD_USER.into(),
        app_password: NEXTCLOUD_PASSWORD.into(),
        remote_root: "/Synced Folder/".into(),
    };
    let r = Rig::new(server, Arc::new(vinkje_nextcloud::Nextcloud::new(config, Limits::default())));
    r.write("up.txt", b"u");
    r.settle().await;
    assert_eq!(r.read("in.txt").unwrap(), b"i");
    assert!(r.read("Outside/o.txt").is_none() && r.read("o.txt").is_none());
    assert_eq!(r.server.cloud.read("Synced Folder/up.txt").unwrap(), b"u");
    assert!(r.engine.share_link("in.txt").await.unwrap().starts_with("https://"));
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud_login_flow() {
    let server = MockServer::start().await;
    let flow = vinkje_nextcloud::login::LoginFlow::begin(&server.nextcloud_url()).await.unwrap();
    assert!(flow.url.ends_with("/login/v2/flow"));
    let creds = flow.finish(std::time::Duration::from_secs(20)).await.unwrap();
    assert_eq!((creds.login_name.as_str(), creds.app_password.as_str()), (NEXTCLOUD_USER, NEXTCLOUD_PASSWORD));
    assert_eq!(creds.server, server.nextcloud_url());
}

#[tokio::test(flavor = "multi_thread")]
async fn dropbox() {
    let server = MockServer::start().await;
    let endpoints = vinkje_dropbox::Endpoints {
        api: format!("{}/dbx/api", server.base),
        content: format!("{}/dbx/content", server.base),
        notify: format!("{}/dbx/notify", server.base),
        authorize: format!("{}/authorize", server.base),
        token: server.token_url(),
    };
    let backend = vinkje_dropbox::Dropbox::new(tokens(&server, &endpoints.authorize), endpoints, Limits::default()).with_chunking(100_000, 70_000);
    let backend = Arc::new(backend);
    let r = Rig::new(server, backend.clone());
    suite(&r, None).await;

    // The long poll reports a change made elsewhere.
    let cursor = r.engine.db().cursor().unwrap().unwrap();
    assert!(!backend.wait_for_change(&cursor, std::time::Duration::from_secs(30)).await.unwrap());
    r.server.cloud.put("pushed.txt", b"p");
    assert!(backend.wait_for_change(&cursor, std::time::Duration::from_secs(30)).await.unwrap());

    // A cursor the service no longer accepts leads to a fresh listing.
    r.engine.db().set_meta("cursor", "expired").unwrap();
    r.settle().await;
    assert_eq!(r.read("pushed.txt").unwrap(), b"p");
    assert_eq!(r.local().await, r.server.cloud.snapshot());
}

#[tokio::test(flavor = "multi_thread")]
async fn google_drive() {
    let server = MockServer::start().await;
    let endpoints = vinkje_gdrive::Endpoints {
        api: format!("{}/gd/api", server.base),
        upload: format!("{}/gd/upload", server.base),
        authorize: format!("{}/authorize", server.base),
        token: server.token_url(),
    };
    let backend = vinkje_gdrive::GoogleDrive::new(tokens(&server, &endpoints.authorize), endpoints, Limits::default(), None).with_chunking(100_000, 70_000);
    let r = Rig::new(server, Arc::new(backend));
    // The mock stores a Google Doc under its Drive name. Locally it gets
    // the link file ending, so the two snapshots differ while it exists.
    suite(&r, Some(("Plan", "Plan.gdoc.html"))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listings_and_feeds_are_read_page_by_page() {
    for service in ["dropbox", "gdrive"] {
        let server = MockServer::start().await;
        server.cloud.lock().page_size = 7;
        for i in 0..30 {
            server.cloud.put(&format!("dir{}/f{i}.txt", i % 4), b"x");
        }
        let backend: Arc<dyn Backend> = if service == "dropbox" {
            let e = vinkje_dropbox::Endpoints {
                api: format!("{}/dbx/api", server.base),
                content: format!("{}/dbx/content", server.base),
                notify: format!("{}/dbx/notify", server.base),
                authorize: String::new(),
                token: server.token_url(),
            };
            Arc::new(vinkje_dropbox::Dropbox::new(tokens(&server, "http://x/"), e, Limits::default()))
        } else {
            let e = vinkje_gdrive::Endpoints { api: format!("{}/gd/api", server.base), upload: format!("{}/gd/upload", server.base), authorize: String::new(), token: server.token_url() };
            Arc::new(vinkje_gdrive::GoogleDrive::new(tokens(&server, "http://x/"), e, Limits::default(), None))
        };
        let r = Rig::new(server, backend);
        r.settle().await;
        assert_eq!(r.local().await, r.server.cloud.snapshot(), "{service}: first listing");
        for i in 0..25 {
            r.server.cloud.put(&format!("later/g{i}.txt"), b"y");
        }
        r.server.cloud.remove("dir1");
        r.settle().await;
        assert_eq!(r.local().await, r.server.cloud.snapshot(), "{service}: change feed");
    }
}
