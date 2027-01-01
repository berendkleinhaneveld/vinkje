//! Tests against real services. Each one runs only when its environment
//! variables are set, and works inside a folder of its own that it
//! removes afterwards, so it can share an account with other runs.
//!
//! - Nextcloud: `VINKJE_LIVE_NEXTCLOUD_URL`, `_USER`, `_PASSWORD`
//! - Dropbox: `VINKJE_LIVE_DROPBOX_APP_KEY`, `_APP_SECRET` (optional),
//!   `_REFRESH_TOKEN`
//! - Google Drive: `VINKJE_LIVE_GOOGLE_CLIENT_ID`, `_CLIENT_SECRET`,
//!   `_REFRESH_TOKEN`

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use vinkje_backend::http::Limits;
use vinkje_backend::oauth::{TokenSet, TokenSource};
use vinkje_backend::{Backend, Kind, RemoteItem, no_progress};
use vinkje_core::{Db, Engine, Options};
use vinkje_store_folder::FolderStore;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn unique(prefix: &str) -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    format!("{prefix}-{}-{:09}", t.as_secs(), t.subsec_nanos())
}

/// Reads the remote changes into the database, as the engine does.
async fn pull(backend: &dyn Backend, db: &Db) {
    for _ in 0..200 {
        let set = backend.changes(db.cursor().unwrap().as_deref(), db).await.expect("the change feed answers");
        let more = set.more;
        db.apply_changes(&set).unwrap();
        if !more {
            return;
        }
    }
    panic!("the change feed never ends");
}

async fn child(backend: &dyn Backend, db: &Db, folder: &RemoteItem, name: &str) -> Option<RemoteItem> {
    backend.list_children(&folder.id, db).await.expect("the folder can be listed").into_iter().find(|i| i.name == name)
}

/// What every service must do, using nothing but the `Backend` trait.
async fn conformance(backend: Arc<dyn Backend>, big: usize) {
    let tmp = Arc::new(tempfile::tempdir().unwrap());
    let db = Arc::new(Db::open_in_memory().unwrap());
    let root = backend.root().await.expect("the account has a root");
    db.set_root(&root).unwrap();
    let who = backend.account().await.expect("the account answers");
    assert!(!who.name.is_empty() || !who.email.is_empty());

    let folder = backend.create_folder(&root, &unique("vinkje-live"), db.as_ref()).await.expect("a folder can be made");
    db.upsert_remote(&folder).unwrap();
    let (b2, db2, tmp2, folder2) = (backend.clone(), db.clone(), tmp.clone(), folder.clone());
    let outcome = async move {
        let (backend, db, tmp, folder) = (b2, db2.as_ref(), tmp2, folder2);
        // A small file, with a name that needs care in a URL.
        let small = tmp.path().join("small");
        std::fs::write(&small, b"hello from the live test").unwrap();
        let name = "a b & c #1 é.txt";
        let up = backend.upload(&folder.id, name, &small, 1_700_000_000, None, db, no_progress()).await.expect("a small file uploads");
        db.upsert_remote(&up).unwrap();
        assert_eq!((up.name.as_str(), up.size, up.kind), (name, 24, Kind::File));
        assert!((up.mtime - 1_700_000_000).abs() <= 1, "the modification time is kept: {}", up.mtime);

        // A large file, which goes up in pieces.
        let large = tmp.path().join("large");
        let data: Vec<u8> = (0..big).map(|i| (i % 251) as u8).collect();
        std::fs::write(&large, &data).unwrap();
        let up_large = backend.upload(&folder.id, "large.bin", &large, 1_700_000_100, None, db, no_progress()).await.expect("a large file uploads");
        db.upsert_remote(&up_large).unwrap();
        assert_eq!(up_large.size, big as u64);
        let back = tmp.path().join("back");
        backend.download(&up_large, db, &back, no_progress()).await.expect("the large file downloads");
        assert!(std::fs::read(&back).unwrap() == data, "the large file comes back as it went up");

        // Replacing changes the version.
        std::fs::write(&small, b"changed").unwrap();
        let replaced = backend.upload(&folder.id, name, &small, 1_700_000_200, Some(&up), db, no_progress()).await.expect("a file can be replaced");
        db.upsert_remote(&replaced).unwrap();
        assert_eq!(replaced.id, up.id, "replacing keeps the item");
        assert_ne!(replaced.rev, up.rev);

        // Replacing from a stale version is refused.
        let stale = backend.upload(&folder.id, name, &small, 1_700_000_300, Some(&up), db, no_progress()).await;
        assert!(stale.is_err(), "an upload based on an old version must not overwrite");

        // The change feed reports it all.
        pull(backend.as_ref(), db).await;
        assert!(child(backend.as_ref(), db, &folder, "large.bin").await.is_some());
        assert_eq!(db.remote_get(&replaced.id).unwrap().map(|i| i.rev), Some(replaced.rev.clone()));

        // Move and rename into a subfolder.
        let sub = backend.create_folder(&folder.id, "sub", db).await.expect("a subfolder can be made");
        db.upsert_remote(&sub).unwrap();
        let moved = backend.move_item(&replaced, &sub.id, "moved.txt", db).await.expect("a file can be moved");
        db.upsert_remote(&moved).unwrap();
        assert_eq!((moved.parent.clone(), moved.name.as_str()), (sub.id.clone(), "moved.txt"));
        assert!(child(backend.as_ref(), db, &folder, name).await.is_none());
        assert!(child(backend.as_ref(), db, &sub, "moved.txt").await.is_some());

        let link = backend.share_link(&moved, db).await.expect("a share link can be made");
        assert!(link.starts_with("http"), "{link}");

        backend.delete(&moved, db).await.expect("a file can be deleted");
        assert!(child(backend.as_ref(), db, &sub, "moved.txt").await.is_none());
    };
    // Clean up whether or not the checks held.
    let result = tokio::spawn(outcome).await;
    backend.delete(&folder, db.as_ref()).await.expect("the test folder can be removed");
    result.expect("the live checks hold");
}

fn oauth_backend_tokens(config: vinkje_backend::oauth::OAuthConfig, refresh: String) -> Arc<TokenSource> {
    let tokens = TokenSet { access_token: String::new(), refresh_token: Some(refresh), expires_at: 0 };
    Arc::new(TokenSource::new(vinkje_backend::http::client(), config, tokens, None))
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud_live() {
    let (Some(url), Some(user), Some(password)) = (env("VINKJE_LIVE_NEXTCLOUD_URL"), env("VINKJE_LIVE_NEXTCLOUD_USER"), env("VINKJE_LIVE_NEXTCLOUD_PASSWORD")) else {
        eprintln!("skipped: VINKJE_LIVE_NEXTCLOUD_* are not set");
        return;
    };
    let config = |remote_root: &str| vinkje_nextcloud::NextcloudConfig { server: url.clone(), user: user.clone(), app_password: password.clone(), remote_root: remote_root.to_string() };
    let whole: Arc<dyn Backend> = Arc::new(vinkje_nextcloud::Nextcloud::new(config(""), Limits::default()).with_chunking(3_000_000, 2_000_000));
    conformance(whole.clone(), 7_000_000).await;

    // Two devices that sync the same folder of the account.
    let db = Db::open_in_memory().unwrap();
    let root = whole.root().await.unwrap();
    let name = unique("vinkje-two-devices");
    db.set_root(&root).unwrap();
    let shared = whole.create_folder(&root, &name, &db).await.unwrap();
    db.upsert_remote(&shared).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let device = |n: &str| {
        let backend: Arc<dyn Backend> = Arc::new(vinkje_nextcloud::Nextcloud::new(config(&name), Limits::default()));
        let store = FolderStore::create(tmp.path().join(n)).unwrap();
        Engine::new(Arc::new(Db::open_in_memory().unwrap()), backend, Arc::new(store), Options { host: n.to_string(), ..Options::default() })
    };
    let (a, b) = (device("a"), device("b"));
    let (dir_a, dir_b) = (tmp.path().join("a"), tmp.path().join("b"));
    let outcome = async move {
        std::fs::create_dir_all(dir_a.join("Docs")).unwrap();
        std::fs::write(dir_a.join("Docs/one.txt"), b"one").unwrap();
        a.sync_once().await.unwrap();
        b.sync_once().await.unwrap();
        assert_eq!(std::fs::read(dir_b.join("Docs/one.txt")).unwrap(), b"one");

        // A rename on one device is a rename on the other.
        std::fs::rename(dir_b.join("Docs/one.txt"), dir_b.join("Docs/uno.txt")).unwrap();
        b.sync_once().await.unwrap();
        a.sync_once().await.unwrap();
        assert!(dir_a.join("Docs/uno.txt").exists() && !dir_a.join("Docs/one.txt").exists());

        // Both change the same file: both versions survive.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        std::fs::write(dir_a.join("Docs/uno.txt"), b"from a").unwrap();
        std::fs::write(dir_b.join("Docs/uno.txt"), b"from b, longer").unwrap();
        a.sync_once().await.unwrap();
        let report = b.sync_once().await.unwrap();
        assert_eq!(report.conflicts, 1, "{report:?}");
        a.sync_once().await.unwrap();
        let names: Vec<String> = std::fs::read_dir(dir_a.join("Docs")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "{names:?}");

        // A delete travels too.
        std::fs::remove_dir_all(dir_a.join("Docs")).unwrap();
        a.sync_once().await.unwrap();
        b.sync_once().await.unwrap();
        assert!(!dir_b.join("Docs").exists());
    };
    let result = tokio::spawn(outcome).await;
    whole.delete(&shared, &db).await.expect("the test folder can be removed");
    result.expect("two devices stay in step");
}

#[tokio::test(flavor = "multi_thread")]
async fn dropbox_live() {
    let (Some(key), Some(refresh)) = (env("VINKJE_LIVE_DROPBOX_APP_KEY"), env("VINKJE_LIVE_DROPBOX_REFRESH_TOKEN")) else {
        eprintln!("skipped: VINKJE_LIVE_DROPBOX_* are not set");
        return;
    };
    let endpoints = vinkje_dropbox::Endpoints::default();
    let config = vinkje_dropbox::oauth_config(&key, env("VINKJE_LIVE_DROPBOX_APP_SECRET").as_deref(), &endpoints);
    let backend = vinkje_dropbox::Dropbox::new(oauth_backend_tokens(config, refresh), endpoints, Limits::default()).with_chunking(3_000_000, 2_000_000);
    conformance(Arc::new(backend), 7_000_000).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn google_drive_live() {
    let (Some(id), Some(refresh)) = (env("VINKJE_LIVE_GOOGLE_CLIENT_ID"), env("VINKJE_LIVE_GOOGLE_REFRESH_TOKEN")) else {
        eprintln!("skipped: VINKJE_LIVE_GOOGLE_* are not set");
        return;
    };
    let endpoints = vinkje_gdrive::Endpoints::default();
    let config = vinkje_gdrive::oauth_config(&id, env("VINKJE_LIVE_GOOGLE_CLIENT_SECRET").as_deref(), &endpoints);
    let backend = vinkje_gdrive::GoogleDrive::new(oauth_backend_tokens(config, refresh), endpoints, Limits::default(), None).with_chunking(3_000_000, 2_097_152);
    conformance(Arc::new(backend), 7_000_000).await;
}
