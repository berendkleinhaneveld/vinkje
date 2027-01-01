//! The plain-folder local store: the sync folder is an ordinary directory.
//!
//! This is the store for Linux, where there is no system mechanism for
//! online-only files, and the fallback elsewhere. Downloads are written to a
//! temporary file inside the folder and renamed into place, deletions go to
//! the system trash, and a watcher reports when something changed.

mod trash;
mod watch;

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use vinkje_backend::Kind;
use vinkje_core::ignore::IgnoreRules;
use vinkje_core::store::{LocalEntry, LocalStore, LocalTree, StoreCaps};

pub use watch::Watcher;

/// Marks a directory as a Vinkje sync folder. If it is missing, the folder
/// is not what it was (an unmounted disk, a deleted directory), and Vinkje
/// must not conclude that the user deleted everything.
pub const MARKER: &str = ".vinkje-folder";
const STAGING: &str = ".vinkje-tmp-staging";

#[derive(Clone, Debug)]
pub struct FolderStore {
    root: PathBuf,
}

fn entry_from(path: &Path, meta: &std::fs::Metadata) -> Option<LocalEntry> {
    let kind = if meta.is_dir() {
        Kind::Folder
    } else if meta.is_file() {
        Kind::File
    } else {
        return None;
    };
    let mtime_ns: i128 = match meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    Some(LocalEntry { kind, size: if kind == Kind::File { meta.len() } else { 0 }, mtime_ns: if kind == Kind::File { mtime_ns as i64 } else { 0 }, file_id: file_id(path, meta), placeholder: false })
}

/// A number that stays with a file when it is renamed, which is how a
/// rename is told apart from a delete and a new file. Zero when the
/// system cannot say.
#[cfg(unix)]
fn file_id(_path: &Path, meta: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

#[cfg(windows)]
fn file_id(path: &Path, _meta: &std::fs::Metadata) -> u64 {
    match file_id::get_file_id(path) {
        Ok(file_id::FileId::LowRes { file_index, .. }) => file_index,
        // The sync folder is on one volume, so the low half is enough.
        Ok(file_id::FileId::HighRes { file_id, .. }) => file_id as u64,
        Ok(file_id::FileId::Inode { inode_number, .. }) => inode_number,
        Err(_) => 0,
    }
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path, _meta: &std::fs::Metadata) -> u64 {
    0
}

/// Flushes a directory, so that a rename inside it survives a power cut.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

impl FolderStore {
    /// Sets up `root` as a sync folder, creating it if needed.
    pub fn create(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        let marker = root.join(MARKER);
        if !marker.exists() {
            std::fs::write(&marker, "This folder is kept in sync by Vinkje. Do not delete this file.\n")?;
        }
        Self::open(root)
    }

    /// Opens an existing sync folder.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into().canonicalize()?;
        let store = FolderStore { root };
        store.check_marker()?;
        Ok(store)
    }

    fn check_marker(&self) -> io::Result<()> {
        if self.root.join(MARKER).is_file() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, format!("{} is not available as a Vinkje folder: its marker file {MARKER} is missing", self.root.display())))
        }
    }

    /// The real path of a path inside the sync folder. Refuses anything
    /// that would step outside it.
    pub fn real(&self, path: &str) -> io::Result<PathBuf> {
        let mut out = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if part == "." || part == ".." || part.contains('\\') && cfg!(windows) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unsafe path {path:?}")));
            }
            out.push(part);
        }
        Ok(out)
    }

    /// The path inside the sync folder of a real path, if it is in it.
    pub fn relative(&self, real: &Path) -> Option<String> {
        let rest = real.strip_prefix(&self.root).ok()?;
        let parts: Option<Vec<&str>> = rest.components().map(|c| c.as_os_str().to_str()).collect();
        Some(parts?.join("/"))
    }

    pub fn watch(&self, ignore: IgnoreRules) -> io::Result<Watcher> {
        Watcher::start(self.clone(), ignore)
    }

    fn scan_blocking(&self, ignore: &IgnoreRules) -> io::Result<LocalTree> {
        self.check_marker()?;
        let mut tree = LocalTree::new();
        let mut stack: Vec<(PathBuf, String)> = vec![(self.root.clone(), String::new())];
        while let Some((dir, rel)) = stack.pop() {
            let read = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                // A folder that vanished between listing and reading is
                // simply gone. Any other failure must stop the scan: a
                // folder that cannot be read must not look empty.
                Err(e) if e.kind() == io::ErrorKind::NotFound && !rel.is_empty() => continue,
                Err(e) => return Err(io::Error::new(e.kind(), format!("cannot read {}: {e}", dir.display()))),
            };
            for item in read {
                let item = item?;
                let Some(name) = item.file_name().to_str().map(str::to_string) else {
                    tracing::warn!("skipping a name that is not valid Unicode in {}", dir.display());
                    continue;
                };
                let child_rel = vinkje_core::path::join(&rel, &name);
                if ignore.is_ignored(&child_rel) {
                    continue;
                }
                // symlink_metadata: links are not followed, and not synced.
                let meta = match std::fs::symlink_metadata(item.path()) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                let Some(entry) = entry_from(&item.path(), &meta) else { continue };
                if entry.kind == Kind::Folder {
                    stack.push((item.path(), child_rel.clone()));
                }
                tree.insert(child_rel, entry);
            }
        }
        Ok(tree)
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(io::Error::other)?
}

#[async_trait]
impl LocalStore for FolderStore {
    fn caps(&self) -> StoreCaps {
        StoreCaps { on_demand: false, case_insensitive: cfg!(any(target_os = "macos", windows)) }
    }

    fn root(&self) -> PathBuf {
        self.root.clone()
    }

    async fn scan(&self, ignore: &IgnoreRules) -> io::Result<LocalTree> {
        let (me, ignore) = (self.clone(), ignore.clone());
        blocking(move || me.scan_blocking(&ignore)).await
    }

    async fn stat(&self, path: &str) -> io::Result<Option<LocalEntry>> {
        let real = self.real(path)?;
        blocking(move || match std::fs::symlink_metadata(&real) {
            Ok(meta) => Ok(entry_from(&real, &meta)),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
            Err(e) => Err(e),
        })
        .await
    }

    async fn create_dir(&self, path: &str) -> io::Result<LocalEntry> {
        let real = self.real(path)?;
        blocking(move || {
            std::fs::create_dir_all(&real)?;
            entry_from(&real, &std::fs::symlink_metadata(&real)?).ok_or_else(|| io::Error::other("not a folder"))
        })
        .await
    }

    async fn staging_path(&self) -> io::Result<PathBuf> {
        let dir = self.root.join(STAGING);
        blocking(move || {
            std::fs::create_dir_all(&dir)?;
            Ok(dir.join(format!("{:016x}", rand::random::<u64>())))
        })
        .await
    }

    async fn install(&self, staged: &Path, path: &str, mtime: i64) -> io::Result<LocalEntry> {
        let real = self.real(path)?;
        let staged = staged.to_owned();
        blocking(move || {
            if let Some(parent) = real.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_dir()) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("a folder is in the way at {}", real.display())));
            }
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime.max(0) as u64);
            std::fs::OpenOptions::new().write(true).open(&staged)?.set_modified(when)?;
            std::fs::rename(&staged, &real)?;
            if let Some(parent) = real.parent() {
                sync_dir(parent);
            }
            entry_from(&real, &std::fs::symlink_metadata(&real)?).ok_or_else(|| io::Error::other("not a file"))
        })
        .await
    }

    async fn source_path(&self, path: &str) -> io::Result<PathBuf> {
        self.real(path)
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.real(from)?, self.real(to)?);
        blocking(move || {
            if std::fs::symlink_metadata(&b).is_ok() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists", b.display())));
            }
            if let Some(parent) = b.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&a, &b)?;
            if let Some(parent) = b.parent() {
                sync_dir(parent);
            }
            Ok(())
        })
        .await
    }

    async fn trash(&self, path: &str) -> io::Result<()> {
        if path.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the sync folder itself is never trashed"));
        }
        let (real, root) = (self.real(path)?, self.root.clone());
        blocking(move || trash::trash(&real, &root)).await
    }

    async fn remove(&self, path: &str) -> io::Result<()> {
        if path.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the sync folder itself is never removed"));
        }
        let real = self.real(path)?;
        blocking(move || {
            let meta = std::fs::symlink_metadata(&real)?;
            if meta.is_dir() { std::fs::remove_dir_all(&real) } else { std::fs::remove_file(&real) }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, FolderStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FolderStore::create(dir.path().join("Sync")).unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn scan_sees_files_and_folders_but_not_clutter_or_links() {
        let (_dir, s) = store();
        std::fs::create_dir_all(s.root().join("a/b")).unwrap();
        std::fs::write(s.root().join("a/b/f.txt"), b"hello").unwrap();
        std::fs::write(s.root().join("a/.DS_Store"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", s.root().join("link")).unwrap();
        let tree = s.scan(&IgnoreRules::default()).await.unwrap();
        assert_eq!(tree.keys().cloned().collect::<Vec<_>>(), vec!["a", "a/b", "a/b/f.txt"]);
        assert_eq!(tree["a/b/f.txt"].size, 5);
        assert_eq!(s.stat("a/b/f.txt").await.unwrap().unwrap(), tree["a/b/f.txt"]);
        assert!(s.stat("a/b/f.txt/below").await.unwrap().is_none());
        assert!(s.stat("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_missing_marker_stops_the_scan() {
        let (_dir, s) = store();
        std::fs::remove_file(s.root().join(MARKER)).unwrap();
        assert!(s.scan(&IgnoreRules::default()).await.is_err());
        assert!(FolderStore::open(s.root()).is_err());
    }

    #[tokio::test]
    async fn install_replaces_in_one_step_and_sets_the_time() {
        let (_dir, s) = store();
        std::fs::write(s.root().join("f.txt"), b"old").unwrap();
        let staged = s.staging_path().await.unwrap();
        std::fs::write(&staged, b"new content").unwrap();
        let e = s.install(&staged, "f.txt", 1_600_000_000).await.unwrap();
        assert_eq!(e.size, 11);
        assert_eq!(e.mtime_ns, 1_600_000_000 * 1_000_000_000);
        assert_eq!(std::fs::read(s.root().join("f.txt")).unwrap(), b"new content");
        assert!(!staged.exists());
        // Staging files never show up in a scan.
        let staged = s.staging_path().await.unwrap();
        std::fs::write(&staged, b"half").unwrap();
        assert_eq!(s.scan(&IgnoreRules::default()).await.unwrap().len(), 1);
        // Installing below a missing folder creates it.
        let e = s.install(&staged, "new/dir/g.txt", 5).await.unwrap();
        assert_eq!(e.kind, Kind::File);
    }

    #[tokio::test]
    async fn rename_keeps_the_file_id_and_refuses_to_overwrite() {
        let (_dir, s) = store();
        std::fs::write(s.root().join("a.txt"), b"a").unwrap();
        std::fs::write(s.root().join("b.txt"), b"b").unwrap();
        let before = s.stat("a.txt").await.unwrap().unwrap();
        assert!(s.rename("a.txt", "b.txt").await.is_err());
        s.rename("a.txt", "sub/c.txt").await.unwrap();
        let after = s.stat("sub/c.txt").await.unwrap().unwrap();
        assert_eq!(before, after);
        assert_ne!(after.file_id, 0);
    }

    #[tokio::test]
    async fn paths_cannot_leave_the_folder() {
        let (_dir, s) = store();
        assert!(s.real("../outside").is_err());
        assert!(s.real("a/../../outside").is_err());
        assert!(s.trash("").await.is_err());
        assert!(s.remove("").await.is_err());
        assert_eq!(s.relative(&s.root().join("a").join("b")).unwrap(), "a/b");
        assert!(s.relative(Path::new("/somewhere/else")).is_none());
    }

    #[tokio::test]
    async fn remove_deletes_for_good() {
        let (_dir, s) = store();
        std::fs::create_dir_all(s.root().join("d/e")).unwrap();
        std::fs::write(s.root().join("d/e/f"), b"x").unwrap();
        s.remove("d").await.unwrap();
        assert!(!s.root().join("d").exists());
    }
}
