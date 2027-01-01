//! Tells the daemon that something in the sync folder changed.

use std::io;
use std::time::Duration;

use notify::{RecursiveMode, Watcher as _};
use tokio::sync::mpsc;
use vinkje_core::ignore::IgnoreRules;

use crate::FolderStore;

/// Keeps watching for as long as it lives.
pub struct Watcher {
    _inner: notify::RecommendedWatcher,
    rx: mpsc::UnboundedReceiver<()>,
}

impl Watcher {
    pub(crate) fn start(store: FolderStore, ignore: IgnoreRules) -> io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let root = store.root.clone();
        let filter_store = store.clone();
        let mut inner = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let relevant = match event {
                Ok(ev) => {
                    !matches!(ev.kind, notify::EventKind::Access(_))
                        && ev.paths.iter().any(|p| match filter_store.relative(p) {
                            Some(rel) => !ignore.is_ignored(&rel),
                            None => true,
                        })
                }
                // An overflow or an error means changes may have been
                // missed: a scan is due.
                Err(_) => true,
            };
            if relevant {
                let _ = tx.send(());
            }
        })
        .map_err(io::Error::other)?;
        inner.watch(&root, RecursiveMode::Recursive).map_err(io::Error::other)?;
        Ok(Watcher { _inner: inner, rx })
    }

    /// Waits for a change, then for `quiet` without further changes, so
    /// that a burst of writes counts once.
    pub async fn changed(&mut self, quiet: Duration) {
        if self.rx.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
        loop {
            match tokio::time::timeout(quiet, self.rx.recv()).await {
                Ok(Some(())) => continue,
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_wakes_the_watcher_and_clutter_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = FolderStore::create(dir.path().join("Sync")).unwrap();
        let mut w = store.watch(IgnoreRules::default()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        std::fs::write(store.root.join(".DS_Store"), b"x").unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(400), w.changed(Duration::from_millis(50))).await.is_err());

        std::fs::create_dir(store.root.join("sub")).unwrap();
        std::fs::write(store.root.join("sub/f.txt"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(5), w.changed(Duration::from_millis(50))).await.expect("the watcher reports the write");
    }
}
