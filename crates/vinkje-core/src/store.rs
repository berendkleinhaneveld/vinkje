//! The local store: where synced items live on this machine.
//!
//! The engine asks a store to create, fetch, evict or remove an item and
//! never touches the disk itself. There is one implementation per platform
//! mechanism, and nothing above this trait knows which one it has.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use vinkje_backend::{Kind, RemoteItem};

use crate::ignore::IgnoreRules;

/// One file or folder as it is on this machine right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalEntry {
    pub kind: Kind,
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// The filesystem's own identity for the item (an inode number), which
    /// survives a rename. Zero when the store has none.
    pub file_id: u64,
    /// The item is visible, but its content is not on this machine.
    pub placeholder: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreCaps {
    /// The store can show files whose content is fetched when opened.
    pub on_demand: bool,
    /// `Report.pdf` and `report.pdf` cannot both exist here.
    pub case_insensitive: bool,
}

pub type LocalTree = BTreeMap<String, LocalEntry>;

#[async_trait]
pub trait LocalStore: Send + Sync {
    fn caps(&self) -> StoreCaps;

    /// The folder the user sees.
    fn root(&self) -> PathBuf;

    /// Everything below the root that is not ignored.
    async fn scan(&self, ignore: &IgnoreRules) -> io::Result<LocalTree>;

    async fn stat(&self, path: &str) -> io::Result<Option<LocalEntry>>;

    /// Creates the folder, and any missing folders above it.
    async fn create_dir(&self, path: &str) -> io::Result<LocalEntry>;

    /// A fresh path for a download in progress, on the same filesystem as
    /// the root so that [`install`](Self::install) is a rename.
    async fn staging_path(&self) -> io::Result<PathBuf>;

    /// Moves a finished download into place in one step and gives it the
    /// remote modification time.
    async fn install(&self, staged: &Path, path: &str, mtime: i64) -> io::Result<LocalEntry>;

    /// A real path from which the file's content can be read for upload.
    async fn source_path(&self, path: &str) -> io::Result<PathBuf>;

    async fn rename(&self, from: &str, to: &str) -> io::Result<()>;

    /// Moves the item to the system trash.
    async fn trash(&self, path: &str) -> io::Result<()>;

    /// Removes the item for good. Used only for content that is known to be
    /// safe on the server, when the user deselects a folder.
    async fn remove(&self, path: &str) -> io::Result<()>;

    /// Creates or refreshes an online-only item.
    async fn create_placeholder(&self, path: &str, item: &RemoteItem) -> io::Result<LocalEntry> {
        let _ = (path, item);
        Err(io::Error::new(io::ErrorKind::Unsupported, "this store has no online-only files"))
    }

    /// Drops the local content of a synced file and leaves it online-only.
    async fn evict(&self, path: &str, item: &RemoteItem) -> io::Result<LocalEntry> {
        self.create_placeholder(path, item).await
    }
}
