//! The service side of the macOS File Provider extension.
//!
//! On macOS the system owns the local files. It asks the extension to list
//! a folder, to report what changed, to fetch a file's content, and to
//! carry out what the user did: create, modify, move, delete. The Swift
//! extension holds no logic. It forwards each of those requests over the
//! socket, and this crate answers them from the state database and the
//! backend. So there is no local tree to reconcile here: the system does
//! that part, and tells us the version each change was based on.
//!
//! Nothing in this crate is specific to macOS, which is why it can be
//! tested anywhere.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use vinkje_backend::{Backend, BackendError, ErrorKind, Kind, RemoteId, RemoteIndex, RemoteItem, no_progress};
use vinkje_core::engine::link_file_content;
use vinkje_core::ignore::IgnoreRules;
use vinkje_core::store::{LocalEntry, LocalStore, LocalTree, StoreCaps};
use vinkje_core::{Db, Engine, Options};

/// The id the extension uses for the top of the account. The Swift side
/// maps it to `NSFileProviderItemIdentifier.rootContainer`.
pub const ROOT: &str = "root";

/// One item as the extension hands it to the system.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FpItem {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: i64,
    /// Changes when the content changes.
    pub content_version: String,
    /// Changes when the name or the folder changes.
    pub metadata_version: String,
    /// A document without bytes: the content is a small link file.
    pub is_link: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub items: Vec<FpItem>,
    /// Pass this back to get the next page. Absent on the last page.
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePage {
    pub updated: Vec<FpItem>,
    pub deleted: Vec<String>,
    /// The anchor to continue from.
    pub anchor: i64,
    pub more: bool,
    /// The given anchor is too old. The system must enumerate afresh.
    pub expired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetched {
    pub item: FpItem,
    /// Where the content was written. The extension hands this file to the
    /// system, which moves it away.
    pub path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum FpError {
    #[error("no such item")]
    NoSuchItem,
    /// The item changed on the server since the version the change was
    /// based on. The system keeps both.
    #[error("the item changed on the server")]
    VersionConflict,
    #[error("an item with this name already exists")]
    NameTaken,
    #[error("the sign-in has expired")]
    NotSignedIn,
    #[error("the server cannot be reached right now: {0}")]
    Unreachable(String),
    #[error("the account is out of storage space")]
    QuotaExceeded,
    #[error("{0}")]
    Other(String),
}

impl FpError {
    /// The word the Swift side maps to an `NSFileProviderError` code.
    pub fn code(&self) -> &'static str {
        match self {
            FpError::NoSuchItem => "no_such_item",
            FpError::VersionConflict => "version_conflict",
            FpError::NameTaken => "name_taken",
            FpError::NotSignedIn => "not_signed_in",
            FpError::Unreachable(_) => "unreachable",
            FpError::QuotaExceeded => "quota_exceeded",
            FpError::Other(_) => "other",
        }
    }
}

impl From<BackendError> for FpError {
    fn from(e: BackendError) -> Self {
        match e.kind {
            ErrorKind::Auth => FpError::NotSignedIn,
            ErrorKind::NotFound => FpError::NoSuchItem,
            ErrorKind::Conflict => FpError::VersionConflict,
            ErrorKind::QuotaExceeded => FpError::QuotaExceeded,
            ErrorKind::Transient | ErrorKind::RateLimited => FpError::Unreachable(e.message),
            _ => FpError::Other(e.message),
        }
    }
}

impl From<vinkje_core::db::DbError> for FpError {
    fn from(e: vinkje_core::db::DbError) -> Self {
        FpError::Other(e.to_string())
    }
}

impl From<vinkje_core::Error> for FpError {
    fn from(e: vinkje_core::Error) -> Self {
        match e {
            vinkje_core::Error::Backend(b) => b.into(),
            other => FpError::Other(other.to_string()),
        }
    }
}

impl From<std::io::Error> for FpError {
    fn from(e: std::io::Error) -> Self {
        FpError::Other(e.to_string())
    }
}

type Result<T> = std::result::Result<T, FpError>;

/// A store without files, for accounts whose local files belong to the
/// system. It lets the engine's selective sync and remote bookkeeping be
/// reused as they are.
pub struct NoStore {
    root: PathBuf,
}

#[async_trait]
impl LocalStore for NoStore {
    fn caps(&self) -> StoreCaps {
        StoreCaps { on_demand: true, case_insensitive: true }
    }
    fn root(&self) -> PathBuf {
        self.root.clone()
    }
    async fn scan(&self, _ignore: &IgnoreRules) -> std::io::Result<LocalTree> {
        Ok(LocalTree::new())
    }
    async fn stat(&self, _path: &str) -> std::io::Result<Option<LocalEntry>> {
        Ok(None)
    }
    async fn create_dir(&self, _path: &str) -> std::io::Result<LocalEntry> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "the system owns these files"))
    }
    async fn staging_path(&self) -> std::io::Result<PathBuf> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "the system owns these files"))
    }
    async fn install(&self, _staged: &Path, _path: &str, _mtime: i64) -> std::io::Result<LocalEntry> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "the system owns these files"))
    }
    async fn source_path(&self, _path: &str) -> std::io::Result<PathBuf> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "the system owns these files"))
    }
    async fn rename(&self, _from: &str, _to: &str) -> std::io::Result<()> {
        Ok(())
    }
    async fn trash(&self, _path: &str) -> std::io::Result<()> {
        Ok(())
    }
    async fn remove(&self, _path: &str) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct FileProviderService {
    engine: Arc<Engine>,
    /// Where fetched content is written: a folder the sandboxed extension
    /// can read, inside the app group container.
    staging: PathBuf,
}

const PAGE: usize = 500;

impl FileProviderService {
    /// `shown_root` is where the system shows the account, for messages.
    pub fn new(db: Arc<Db>, backend: Arc<dyn Backend>, opts: Options, staging: PathBuf, shown_root: PathBuf) -> Self {
        let engine = Arc::new(Engine::new(db, backend, Arc::new(NoStore { root: shown_root }), opts));
        FileProviderService { engine, staging }
    }

    /// The engine behind the service, for selective sync and share links.
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    fn db(&self) -> &Db {
        self.engine.db()
    }

    fn backend(&self) -> &Arc<dyn Backend> {
        self.engine.backend()
    }

    fn root(&self) -> Result<RemoteId> {
        self.db().root()?.ok_or_else(|| FpError::Unreachable("the account has not been listed yet".into()))
    }

    fn remote_id(&self, id: &str) -> Result<RemoteId> {
        if id == ROOT { self.root() } else { Ok(RemoteId::new(id)) }
    }

    fn public_id(&self, id: &RemoteId, root: &RemoteId) -> String {
        if id == root { ROOT.to_string() } else { id.0.clone() }
    }

    fn to_fp(&self, item: &RemoteItem, root: &RemoteId) -> FpItem {
        let size = match &item.link {
            Some(url) => link_file_content(url).len() as u64,
            None => item.size,
        };
        FpItem {
            id: item.id.0.clone(),
            parent: self.public_id(&item.parent, root),
            name: item.name.clone(),
            is_folder: item.kind == Kind::Folder,
            size,
            mtime: item.mtime,
            content_version: if item.rev.is_empty() { "-".into() } else { item.rev.clone() },
            metadata_version: format!("{}/{}", item.parent.0, item.name),
            is_link: item.link.is_some(),
        }
    }

    /// Whether the item shows on this Mac: reachable from the root, not
    /// deselected, not waiting for a choice, and not an ignored name.
    fn visible(&self, item: &RemoteItem, root: &RemoteId) -> Result<bool> {
        let excluded = self.db().excluded();
        let pending = self.db().pending()?;
        let ignore = &self.engine.options().ignore;
        let mut at = item.clone();
        for _ in 0..4096 {
            if excluded.contains(&at.id) || pending.contains(&at.id) || ignore.is_ignored_name(&at.name) || at.name.contains('/') {
                return Ok(false);
            }
            if &at.parent == root {
                return Ok(true);
            }
            match self.db().remote_get(&at.parent)? {
                Some(parent) => at = parent,
                None => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Brings the remote tree up to date. Returns whether anything changed,
    /// in which case the system should be told to ask for changes.
    pub async fn refresh(&self) -> Result<bool> {
        let before = self.db().log_head()?;
        self.engine.pull_remote().await?;
        Ok(self.db().log_head()? != before)
    }

    pub fn item(&self, id: &str) -> Result<FpItem> {
        let root = self.root()?;
        let item = self.db().remote_get(&RemoteId::new(id))?.ok_or(FpError::NoSuchItem)?;
        if !self.visible(&item, &root)? {
            return Err(FpError::NoSuchItem);
        }
        Ok(self.to_fp(&item, &root))
    }

    /// The children of a folder, a page at a time.
    pub fn enumerate(&self, container: &str, page: Option<u64>) -> Result<Page> {
        let root = self.root()?;
        let folder = self.remote_id(container)?;
        if folder != root {
            let item = self.db().remote_get(&folder)?.ok_or(FpError::NoSuchItem)?;
            if !self.visible(&item, &root)? {
                return Err(FpError::NoSuchItem);
            }
        }
        let mut kids = Vec::new();
        let mut seen_names = std::collections::HashSet::new();
        for k in self.db().remote_children(&folder)? {
            // Where the server has several items of one name, show one.
            if self.visible(&k, &root)? && seen_names.insert(k.name.clone()) {
                kids.push(k);
            }
        }
        let from = page.unwrap_or(0) as usize;
        let to = (from + PAGE).min(kids.len());
        let items = kids[from.min(to)..to].iter().map(|k| self.to_fp(k, &root)).collect();
        Ok(Page { items, next: if to < kids.len() { Some(to as u64) } else { None } })
    }

    /// The anchor that stands for "now".
    pub fn anchor(&self) -> Result<i64> {
        Ok(self.db().log_head()?)
    }

    /// What changed since `anchor`.
    pub fn changes(&self, anchor: i64) -> Result<ChangePage> {
        let head = self.db().log_head()?;
        let floor = self.db().log_floor()?;
        if anchor > head || (anchor + 1 < floor && floor > 1) {
            return Ok(ChangePage { anchor: head, expired: true, ..ChangePage::default() });
        }
        let root = self.root()?;
        let entries = self.db().log_since(anchor, PAGE as u32)?;
        let mut page = ChangePage { anchor, ..ChangePage::default() };
        for e in &entries {
            page.anchor = e.seq;
            let live = if e.deleted { None } else { self.db().remote_get(&e.id)? };
            match live {
                Some(item) if self.visible(&item, &root)? => page.updated.push(self.to_fp(&item, &root)),
                // Gone, moved out of reach, or deselected: it leaves the Mac.
                _ => page.deleted.push(e.id.0.clone()),
            }
        }
        page.more = entries.len() == PAGE;
        if !page.more {
            page.anchor = head;
        }
        Ok(page)
    }

    async fn staging_file(&self) -> Result<PathBuf> {
        tokio::fs::create_dir_all(&self.staging).await?;
        Ok(self.staging.join(format!("{:032x}", rand::random::<u128>())))
    }

    /// Downloads the content of a file for the system.
    pub async fn fetch(&self, id: &str) -> Result<Fetched> {
        let root = self.root()?;
        let item = self.db().remote_get(&RemoteId::new(id))?.ok_or(FpError::NoSuchItem)?;
        if item.kind != Kind::File {
            return Err(FpError::Other("a folder has no content".into()));
        }
        let dest = self.staging_file().await?;
        let outcome: Result<()> = async {
            match &item.link {
                Some(url) => tokio::fs::write(&dest, link_file_content(url)).await?,
                None => self.backend().download(&item, self.db(), &dest, no_progress()).await?,
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(e);
        }
        Ok(Fetched { item: self.to_fp(&item, &root), path: dest })
    }

    fn name_free(&self, parent: &RemoteId, name: &str, except: Option<&RemoteId>) -> Result<bool> {
        let fold = self.backend().capabilities().case_insensitive;
        let same = |a: &str| if fold { a.to_lowercase() == name.to_lowercase() } else { a == name };
        Ok(!self.db().remote_children(parent)?.iter().any(|k| same(&k.name) && Some(&k.id) != except))
    }

    /// The user created a file or a folder.
    pub async fn create(&self, parent: &str, name: &str, is_folder: bool, content: Option<&Path>, mtime: i64) -> Result<FpItem> {
        let root = self.root()?;
        let parent = self.remote_id(parent)?;
        if self.engine.options().ignore.is_ignored_name(name) {
            return Err(FpError::Other(format!("{name} is on the ignore list and stays on this Mac")));
        }
        let item = if is_folder {
            // An existing folder of that name is the same folder.
            self.backend().create_folder(&parent, name, self.db()).await?
        } else {
            if !self.name_free(&parent, name, None)? {
                return Err(FpError::NameTaken);
            }
            let empty;
            let src = match content {
                Some(p) => p,
                None => {
                    empty = self.staging_file().await?;
                    tokio::fs::write(&empty, b"").await?;
                    &empty
                }
            };
            let uploaded = self.backend().upload(&parent, name, src, mtime, None, self.db(), no_progress()).await;
            if content.is_none() {
                let _ = tokio::fs::remove_file(src).await;
            }
            match uploaded {
                Ok(item) => item,
                Err(e) if e.kind == ErrorKind::Conflict => return Err(FpError::NameTaken),
                Err(e) => return Err(e.into()),
            }
        };
        self.db().upsert_remote(&item)?;
        Ok(self.to_fp(&item, &root))
    }

    /// The user changed a file's content, renamed an item, or moved it.
    /// `base_version` is the content version the change was based on.
    pub async fn modify(
        &self,
        id: &str,
        base_version: Option<&str>,
        new_parent: Option<&str>,
        new_name: Option<&str>,
        content: Option<&Path>,
        mtime: i64,
    ) -> Result<FpItem> {
        let root = self.root()?;
        let mut item = self.db().remote_get(&RemoteId::new(id))?.ok_or(FpError::NoSuchItem)?;
        let target_parent = match new_parent {
            Some(p) => self.remote_id(p)?,
            None => item.parent.clone(),
        };
        let target_name = new_name.unwrap_or(&item.name).to_string();
        if target_parent != item.parent || target_name != item.name {
            if !self.name_free(&target_parent, &target_name, Some(&item.id))? {
                return Err(FpError::NameTaken);
            }
            item = self.backend().move_item(&item, &target_parent, &target_name, self.db()).await?;
            self.db().upsert_remote(&item)?;
        }
        if let Some(src) = content {
            if item.link.is_some() {
                return Err(FpError::Other("this document lives in the browser and cannot be overwritten".into()));
            }
            if base_version.is_some_and(|v| v != item.rev) {
                return Err(FpError::VersionConflict);
            }
            item = self.backend().upload(&item.parent.clone(), &item.name.clone(), src, mtime, Some(&item), self.db(), no_progress()).await?;
            self.db().upsert_remote(&item)?;
        }
        Ok(self.to_fp(&item, &root))
    }

    /// The user deleted an item. With `base_version`, a file that changed
    /// on the server in the meantime is kept.
    pub async fn delete(&self, id: &str, base_version: Option<&str>) -> Result<()> {
        let Some(item) = self.db().remote_get(&RemoteId::new(id))? else { return Ok(()) };
        if item.kind == Kind::File && base_version.is_some_and(|v| v != item.rev) {
            return Err(FpError::VersionConflict);
        }
        match self.backend().delete(&item, self.db()).await {
            Ok(()) => {}
            Err(e) if e.kind == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.db().remove_remote(&item.id)?;
        Ok(())
    }

    /// Removes fetched files the extension never picked up.
    pub async fn clean_staging(&self) {
        if let Ok(mut dir) = tokio::fs::read_dir(&self.staging).await {
            while let Ok(Some(entry)) = dir.next_entry().await {
                let old = entry.metadata().await.ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 3600);
                if old {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vinkje_backend::fake::FakeBackend;

    struct Rig {
        remote: FakeBackend,
        fp: FileProviderService,
        dir: tempfile::TempDir,
    }

    async fn rig() -> Rig {
        let remote = FakeBackend::new();
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let fp = FileProviderService::new(db, Arc::new(remote.clone()), Options::default(), dir.path().join("staging"), PathBuf::from("/shown"));
        Rig { remote, fp, dir }
    }

    fn names(page: &Page) -> Vec<&str> {
        page.items.iter().map(|i| i.name.as_str()).collect()
    }

    #[tokio::test]
    async fn the_system_can_list_fetch_and_follow_changes() {
        let r = rig().await;
        r.remote.put("Docs/a.txt", b"hello");
        r.remote.put("top.txt", b"t");
        r.remote.put(".DS_Store", b"clutter");
        assert!(r.fp.refresh().await.unwrap());
        assert!(!r.fp.refresh().await.unwrap(), "nothing new the second time");

        let top = r.fp.enumerate(ROOT, None).unwrap();
        assert_eq!(names(&top), vec!["Docs", "top.txt"]);
        assert_eq!(top.items[0].parent, ROOT);
        let docs = r.fp.enumerate(&top.items[0].id, None).unwrap();
        assert_eq!(names(&docs), vec!["a.txt"]);
        assert_eq!(docs.items[0].parent, top.items[0].id);

        let fetched = r.fp.fetch(&docs.items[0].id).await.unwrap();
        assert_eq!(std::fs::read(&fetched.path).unwrap(), b"hello");
        assert!(fetched.path.starts_with(r.dir.path()));

        let anchor = r.fp.anchor().unwrap();
        r.remote.put("Docs/a.txt", b"hello again");
        r.remote.remove("top.txt");
        r.remote.put("new.txt", b"n");
        r.fp.refresh().await.unwrap();
        let ch = r.fp.changes(anchor).unwrap();
        let mut updated: Vec<&str> = ch.updated.iter().map(|i| i.name.as_str()).collect();
        updated.sort();
        assert_eq!(updated, vec!["a.txt", "new.txt"]);
        assert_eq!(ch.deleted, vec![top.items[1].id.clone()]);
        assert!(!ch.more && !ch.expired);
        assert!(r.fp.changes(ch.anchor).unwrap().updated.is_empty());
        assert!(r.fp.changes(ch.anchor + 1000).unwrap().expired);
    }

    #[tokio::test]
    async fn what_the_user_does_reaches_the_server() {
        let r = rig().await;
        r.remote.put("Docs/a.txt", b"v1");
        r.fp.refresh().await.unwrap();
        let docs = r.fp.enumerate(ROOT, None).unwrap().items.remove(0);
        let a = r.fp.enumerate(&docs.id, None).unwrap().items.remove(0);

        // A new file and a new folder.
        let src = r.dir.path().join("upload");
        std::fs::write(&src, b"made on the Mac").unwrap();
        let made = r.fp.create(&docs.id, "b.txt", false, Some(&src), 1_800_000_000).await.unwrap();
        assert_eq!(r.remote.read("Docs/b.txt").unwrap(), b"made on the Mac");
        assert_eq!(made.mtime, 1_800_000_000);
        let folder = r.fp.create(ROOT, "New Folder", true, None, 0).await.unwrap();
        assert!(folder.is_folder);
        assert!(matches!(r.fp.create(&docs.id, "b.txt", false, Some(&src), 0).await, Err(FpError::NameTaken)));

        // An edit based on the current version goes through.
        std::fs::write(&src, b"v2 from the Mac").unwrap();
        let edited = r.fp.modify(&a.id, Some(&a.content_version), None, None, Some(&src), 5).await.unwrap();
        assert_eq!(r.remote.read("Docs/a.txt").unwrap(), b"v2 from the Mac");
        assert_ne!(edited.content_version, a.content_version);

        // An edit based on an old version is refused, and so is a delete.
        assert!(matches!(r.fp.modify(&a.id, Some(&a.content_version), None, None, Some(&src), 5).await, Err(FpError::VersionConflict)));
        assert!(matches!(r.fp.delete(&a.id, Some(&a.content_version)).await, Err(FpError::VersionConflict)));

        // Rename and move in one step.
        let moved = r.fp.modify(&a.id, None, Some(&folder.id), Some("renamed.txt"), None, 0).await.unwrap();
        assert_eq!((moved.parent.as_str(), moved.name.as_str()), (folder.id.as_str(), "renamed.txt"));
        assert_eq!(r.remote.read("New Folder/renamed.txt").unwrap(), b"v2 from the Mac");
        assert!(matches!(r.fp.modify(&made.id, None, Some(&folder.id), Some("renamed.txt"), None, 0).await, Err(FpError::NameTaken)));

        r.fp.delete(&moved.id, Some(&edited.content_version)).await.unwrap();
        assert!(r.remote.read("New Folder/renamed.txt").is_none());
        r.fp.delete(&moved.id, None).await.unwrap();

        // The server's echo of our own changes reports nothing surprising.
        r.fp.refresh().await.unwrap();
        assert_eq!(names(&r.fp.enumerate(&docs.id, None).unwrap()), vec!["b.txt"]);
    }

    #[tokio::test]
    async fn deselected_folders_leave_the_mac_and_come_back() {
        let r = rig().await;
        r.remote.put("Big/Sub/video.mp4", b"vvv");
        r.remote.put("Small/doc.txt", b"d");
        r.fp.refresh().await.unwrap();
        let anchor = r.fp.anchor().unwrap();

        r.fp.engine().set_selected("Big", false).await.unwrap();
        assert_eq!(names(&r.fp.enumerate(ROOT, None).unwrap()), vec!["Small"]);
        let ch = r.fp.changes(anchor).unwrap();
        assert_eq!(ch.deleted.len(), 3, "the folder and everything in it is withdrawn");
        assert!(ch.updated.is_empty());
        assert!(r.remote.read("Big/Sub/video.mp4").is_some(), "nothing is deleted on the server");

        r.fp.engine().set_selected("Big", true).await.unwrap();
        let ch = r.fp.changes(ch.anchor).unwrap();
        assert_eq!(ch.updated.len(), 3);
        assert_eq!(names(&r.fp.enumerate(ROOT, None).unwrap()), vec!["Big", "Small"]);
    }

    #[tokio::test]
    async fn documents_without_bytes_are_served_as_link_files() {
        let r = rig().await;
        r.remote.put_link("Plan.gdoc.html", "https://docs.example/d/1");
        r.fp.refresh().await.unwrap();
        let item = r.fp.enumerate(ROOT, None).unwrap().items.remove(0);
        assert!(item.is_link && item.size > 0);
        let fetched = r.fp.fetch(&item.id).await.unwrap();
        let html = std::fs::read_to_string(&fetched.path).unwrap();
        assert!(html.contains("https://docs.example/d/1"));
        assert_eq!(html.len() as u64, item.size);
        let src = r.dir.path().join("x");
        std::fs::write(&src, b"x").unwrap();
        assert!(r.fp.modify(&item.id, None, None, None, Some(&src), 0).await.is_err());
    }

    #[tokio::test]
    async fn long_folders_come_in_pages() {
        let r = rig().await;
        for i in 0..(PAGE + 20) {
            r.remote.put(&format!("f{i:04}.txt"), b"x");
        }
        r.fp.refresh().await.unwrap();
        let first = r.fp.enumerate(ROOT, None).unwrap();
        assert_eq!(first.items.len(), PAGE);
        let second = r.fp.enumerate(ROOT, first.next).unwrap();
        assert_eq!((second.items.len(), second.next), (20, None));
    }
}
