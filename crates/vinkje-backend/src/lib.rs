//! The `Backend` trait that every cloud service implements.
//!
//! The sync engine knows nothing about a service beyond this trait. A backend
//! reports the remote tree as items with stable ids, and carries out single
//! operations on it. It holds no sync state of its own: whatever it needs to
//! remember between calls travels in the cursor or comes from the
//! [`RemoteIndex`] the engine hands it.

pub mod fake;
pub mod hash;
pub mod http;
pub mod oauth;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use hash::{ContentHash, HashKind};

/// A service's stable identifier for a file or folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RemoteId(pub String);

impl RemoteId {
    pub fn new(s: impl Into<String>) -> Self {
        RemoteId(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RemoteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Folder,
}

/// One file or folder as the service describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteItem {
    pub id: RemoteId,
    /// The containing folder. The root of the synced tree is not an item, so
    /// every item has a parent.
    pub parent: RemoteId,
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    /// Modification time in whole seconds since the Unix epoch.
    pub mtime: i64,
    /// Changes whenever the content of a file changes. Opaque to the engine.
    pub rev: String,
    pub hash: Option<ContentHash>,
    /// Set for items without bytes, such as Google Docs. The engine writes a
    /// small link file pointing here and never uploads it back.
    pub link: Option<String>,
}

impl RemoteItem {
    pub fn is_folder(&self) -> bool {
        self.kind == Kind::Folder
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Upsert(RemoteItem),
    Deleted(RemoteId),
}

#[derive(Clone, Debug, Default)]
pub struct ChangeSet {
    pub changes: Vec<Change>,
    /// The cursor to pass to the next call.
    pub cursor: String,
    /// This set starts a complete listing: everything the engine knew and
    /// that is not listed again by the time `more` is false no longer exists.
    pub reset: bool,
    /// More changes are waiting: call again with `cursor` right away.
    pub more: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// `Report.pdf` and `report.pdf` are the same name to this service.
    pub case_insensitive: bool,
    pub hash: Option<HashKind>,
    /// The service can tell us cheaply that something changed.
    pub push: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub name: String,
    pub email: String,
    pub used: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Credentials are missing, expired or revoked. Needs the user.
    Auth,
    NotFound,
    /// The item changed on the server since we last saw it.
    Conflict,
    RateLimited,
    /// Worth retrying: network trouble, a 5xx, a timeout.
    Transient,
    QuotaExceeded,
    /// The service refuses this name.
    InvalidName,
    /// The cursor is no longer valid, so the tree has to be listed afresh.
    CursorReset,
    Other,
}

#[derive(Debug, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct BackendError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl BackendError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        BackendError { kind, message: message.into(), retry_after: None }
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, message)
    }
    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Transient, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }
    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, ErrorKind::Transient | ErrorKind::RateLimited)
    }
}

impl From<std::io::Error> for BackendError {
    fn from(e: std::io::Error) -> Self {
        BackendError::other(format!("local I/O: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, BackendError>;

/// What the engine already knows about the remote tree. Backends whose API is
/// addressed by path, or that find changes by walking, look things up here
/// instead of keeping a second copy.
pub trait RemoteIndex: Send + Sync {
    fn get(&self, id: &RemoteId) -> Option<RemoteItem>;
    fn children(&self, parent: &RemoteId) -> Vec<RemoteItem>;
    /// Slash-separated path below the root, without a leading slash.
    fn path_of(&self, id: &RemoteId) -> Option<String>;
    fn by_path(&self, path: &str, case_insensitive: bool) -> Option<RemoteItem>;
    /// The user deselected this folder: a backend that walks the tree may
    /// skip what is below it.
    fn skip_folder(&self, id: &RemoteId) -> bool;
}

/// Called with the number of bytes moved since the last call.
pub type Progress = Arc<dyn Fn(u64) + Send + Sync>;

pub fn no_progress() -> Progress {
    Arc::new(|_| {})
}

#[async_trait]
pub trait Backend: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// The id of the folder that is the top of the synced tree.
    async fn root(&self) -> Result<RemoteId>;

    async fn account(&self) -> Result<AccountInfo>;

    /// Remote changes since `cursor`. Without a cursor this is a complete
    /// listing with `reset` set.
    async fn changes(&self, cursor: Option<&str>, index: &dyn RemoteIndex) -> Result<ChangeSet>;

    /// Returns once something may have changed, or after `timeout`. `true`
    /// means it is worth calling `changes` now.
    async fn wait_for_change(&self, cursor: &str, timeout: Duration) -> Result<bool> {
        let _ = cursor;
        tokio::time::sleep(timeout).await;
        Ok(true)
    }

    /// Called when the user selects a folder that was deselected. Returns
    /// the cursor to continue from. A backend that finds changes by walking
    /// returns one that makes the next call look again at folders it had
    /// skipped.
    fn cursor_after_select(&self, cursor: String) -> String {
        cursor
    }

    /// The direct children of a folder, straight from the service. Used by
    /// the selective sync picker for folders the engine has not walked.
    async fn list_children(&self, folder: &RemoteId, index: &dyn RemoteIndex) -> Result<Vec<RemoteItem>>;

    /// Writes the item's content to `dest`, replacing what is there.
    async fn download(&self, item: &RemoteItem, index: &dyn RemoteIndex, dest: &Path, progress: Progress) -> Result<()>;

    /// Uploads `src` as `name` in `parent`. With `replace`, the upload
    /// overwrites that item and fails with `Conflict` if it changed on the
    /// server since the given revision.
    async fn upload(
        &self,
        parent: &RemoteId,
        name: &str,
        src: &Path,
        mtime: i64,
        replace: Option<&RemoteItem>,
        index: &dyn RemoteIndex,
        progress: Progress,
    ) -> Result<RemoteItem>;

    async fn create_folder(&self, parent: &RemoteId, name: &str, index: &dyn RemoteIndex) -> Result<RemoteItem>;

    async fn move_item(
        &self,
        item: &RemoteItem,
        new_parent: &RemoteId,
        new_name: &str,
        index: &dyn RemoteIndex,
    ) -> Result<RemoteItem>;

    /// Deletes the item, into the service's trash where it has one.
    async fn delete(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<()>;

    async fn share_link(&self, item: &RemoteItem, index: &dyn RemoteIndex) -> Result<String>;
}

/// The path of `name` inside the folder `parent`, for path-addressed services.
pub fn child_path(index: &dyn RemoteIndex, root: &RemoteId, parent: &RemoteId, name: &str) -> Result<String> {
    if parent == root {
        return Ok(name.to_string());
    }
    let base = index
        .path_of(parent)
        .ok_or_else(|| BackendError::not_found(format!("unknown parent folder {parent}")))?;
    Ok(format!("{base}/{name}"))
}
