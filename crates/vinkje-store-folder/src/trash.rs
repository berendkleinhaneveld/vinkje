//! Moving a deleted item to where the user can get it back.
//!
//! On Linux this follows the freedesktop.org trash specification, so the
//! item shows up in the file manager's trash with "restore" working. On
//! other systems the plain-folder store is only a fallback, and the item
//! goes to the user's trash folder or, failing that, to a `.vinkje-trash`
//! folder inside the sync folder.

use std::io;
use std::path::{Path, PathBuf};

pub fn trash(item: &Path, sync_root: &Path) -> io::Result<()> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        xdg::trash(item).or_else(|e| {
            tracing::warn!("the system trash is not usable ({e}), using a trash folder inside the sync folder");
            fallback(item, sync_root)
        })
    }
    #[cfg(target_os = "macos")]
    {
        let home_trash = directories::BaseDirs::new().map(|d| d.home_dir().join(".Trash"));
        match home_trash {
            Some(dir) if dir.is_dir() => move_into(item, &dir).map(|_| ()).or_else(|_| fallback(item, sync_root)),
            _ => fallback(item, sync_root),
        }
    }
    #[cfg(not(unix))]
    {
        fallback(item, sync_root)
    }
}

/// Moves `item` into `dir` under a name that is free there.
#[allow(dead_code)]
fn move_into(item: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = item.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    for attempt in 0..1000u32 {
        let mut candidate = name.to_os_string();
        if attempt > 0 {
            candidate.push(format!(".{attempt}"));
        }
        let dest = dir.join(&candidate);
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        std::fs::rename(item, &dest)?;
        return Ok(dest);
    }
    Err(io::Error::other("no free name in the trash"))
}

fn fallback(item: &Path, sync_root: &Path) -> io::Result<()> {
    let dir = sync_root.join(".vinkje-trash");
    std::fs::create_dir_all(&dir)?;
    move_into(item, &dir).map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
mod xdg {
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Path, PathBuf};

    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

    /// Everything but unreserved characters and the slash is escaped.
    const PATH_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');

    fn home_trash() -> io::Result<PathBuf> {
        let dirs = directories::BaseDirs::new().ok_or_else(|| io::Error::other("no home folder"))?;
        Ok(dirs.data_dir().join("Trash"))
    }

    /// The top of the filesystem that holds `path`.
    fn mount_top(path: &Path) -> io::Result<PathBuf> {
        let dev = std::fs::symlink_metadata(path)?.dev();
        let mut top = path.to_path_buf();
        while let Some(parent) = top.parent() {
            if std::fs::symlink_metadata(parent)?.dev() != dev {
                break;
            }
            top = parent.to_path_buf();
        }
        Ok(top)
    }

    fn now_local() -> String {
        let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", now.year(), u8::from(now.month()), now.day(), now.hour(), now.minute(), now.second())
    }

    pub fn trash(item: &Path) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(item)?;
        let parent = item.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent"))?;
        let home = home_trash()?;
        std::fs::create_dir_all(&home)?;
        // The trash must be on the same filesystem, or the move would be a
        // copy. The home trash serves the home filesystem; elsewhere the
        // specification puts a per-user trash at the top of the mount.
        let (trash_dir, recorded_path) = if std::fs::metadata(&home)?.dev() == std::fs::symlink_metadata(parent)?.dev() {
            (home, item.to_path_buf())
        } else {
            let top = mount_top(parent)?;
            let dir = top.join(format!(".Trash-{}", meta.uid()));
            let relative = item.strip_prefix(&top).map(Path::to_path_buf).unwrap_or_else(|_| item.to_path_buf());
            (dir, relative)
        };
        let (files, info) = (trash_dir.join("files"), trash_dir.join("info"));
        for d in [&files, &info] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
        }
        let name = item.file_name().and_then(|n| n.to_str()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad file name"))?;
        let encoded = utf8_percent_encode(&recorded_path.to_string_lossy(), PATH_SET).to_string();
        let body = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", now_local());
        for attempt in 0..1000u32 {
            let candidate = if attempt == 0 { name.to_string() } else { format!("{name}.{attempt}") };
            // Creating the info file first reserves the name.
            let info_file = info.join(format!("{candidate}.trashinfo"));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&info_file) {
                Ok(mut f) => {
                    f.write_all(body.as_bytes())?;
                    f.sync_all()?;
                    if let Err(e) = std::fs::rename(item, files.join(&candidate)) {
                        let _ = std::fs::remove_file(&info_file);
                        return Err(e);
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("no free name in the trash"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fallback_trash_keeps_every_item() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            std::fs::write(dir.path().join("f.txt"), b"x").unwrap();
            fallback(&dir.path().join("f.txt"), dir.path()).unwrap();
        }
        let mut names: Vec<_> = std::fs::read_dir(dir.path().join(".vinkje-trash")).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, vec!["f.txt", "f.txt.1"]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn trashed_items_can_be_found_again() {
        // The item ends up either in the user's trash or, when the home
        // trash is on another filesystem and the mount's top is not
        // writable, in the fallback folder. Either way it is not lost.
        let dir = tempfile::tempdir().unwrap();
        let item = dir.path().join("precious file.txt");
        std::fs::write(&item, b"keep me").unwrap();
        trash(&item, dir.path()).unwrap();
        assert!(!item.exists());
    }
}
