//! The engine: observe, reconcile, execute, commit.
//!
//! One engine syncs one account with one local store. A pass pulls the
//! remote changes into the database, scans the local store, asks the
//! reconciler for a plan and carries it out. Each finished operation is
//! committed on its own, so a pass can be interrupted at any point: the
//! next one compares the three trees again and continues.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use vinkje_backend::hash::hash_file;
use vinkje_backend::{Backend, BackendError, ErrorKind, Kind, Progress, RemoteId, RemoteIndex, RemoteItem};

use crate::db::{Db, DbError, SyncedEntry};
use crate::ignore::IgnoreRules;
use crate::path;
use crate::reconcile::{Inputs, Op, covered, reconcile};
use crate::store::{LocalEntry, LocalStore, LocalTree};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error("local files: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] DbError),
    /// The item changed while it was being synced. The next pass handles it.
    #[error("changed during sync")]
    Changed,
    /// The request cannot be carried out, and the message says why.
    #[error("{0}")]
    Refused(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Options {
    pub ignore: IgnoreRules,
    /// File transfers that run at the same time.
    pub transfers: usize,
    /// This machine's name, used in the names of conflict copies.
    pub host: String,
    /// A pass that would delete more than this many items, and more than
    /// half of what is synced, stops and asks first.
    pub mass_delete_min: usize,
    /// A new top-level remote folder larger than this waits for the user's
    /// yes before it syncs. `None` syncs every new folder.
    pub big_folder_bytes: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Options { ignore: IgnoreRules::default(), transfers: 4, host: "this device".into(), mass_delete_min: 20, big_folder_bytes: None }
    }
}

/// What a file manager shows for one path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathState {
    Synced,
    OnlineOnly,
    Syncing,
    Excluded,
    Ignored,
    Error,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    Included,
    Excluded,
    /// Included, with something deselected further down.
    Partial,
    /// A new large folder that waits for the user's yes.
    Waiting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_folder: bool,
    pub size: u64,
    pub selection: Selection,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassReport {
    pub downloaded: u32,
    pub uploaded: u32,
    pub deleted_local: u32,
    pub deleted_remote: u32,
    pub moved: u32,
    pub conflicts: u32,
    pub other: u32,
    pub problems: u32,
    /// The pass stopped before deleting this many items and waits for
    /// [`Engine::confirm_deletes`].
    pub deletes_waiting: u32,
}

impl PassReport {
    pub fn changes(&self) -> u32 {
        self.downloaded + self.uploaded + self.deleted_local + self.deleted_remote + self.moved + self.conflicts + self.other
    }
}

#[derive(Default)]
struct Live {
    /// Paths with work planned or under way in the current pass.
    pending: BTreeSet<String>,
    /// Paths whose last attempt failed, with the reason.
    errors: BTreeMap<String, String>,
    excluded: BTreeSet<String>,
    deletes_waiting: u32,
}

pub struct Engine {
    db: Arc<Db>,
    backend: Arc<dyn Backend>,
    store: Arc<dyn LocalStore>,
    opts: Options,
    live: Mutex<Live>,
    running: AtomicBool,
    deletes_confirmed: AtomicBool,
    bytes_down: AtomicU64,
    bytes_up: AtomicU64,
    changed: tokio::sync::watch::Sender<u64>,
    pass_lock: tokio::sync::Mutex<()>,
}

fn entry(path: &str, l: &LocalEntry, r: &RemoteItem) -> SyncedEntry {
    SyncedEntry {
        path: path.to_string(),
        kind: r.kind,
        remote_id: r.id.clone(),
        rev: r.rev.clone(),
        size: l.size,
        mtime_ns: l.mtime_ns,
        file_id: l.file_id,
        hydrated: !l.placeholder,
    }
}

/// The content of the small file that stands in for a document without
/// bytes, such as a Google Doc. Opening it takes the browser there.
pub fn link_file_content(url: &str) -> String {
    let escaped = url.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<!doctype html>\n<meta charset=\"utf-8\">\n<meta http-equiv=\"refresh\" content=\"0; url={escaped}\">\n\
         <title>Open in browser</title>\n<a href=\"{escaped}\">Open this document in the browser</a>\n"
    )
}

/// Names no local filesystem can hold, and the extra ones Windows refuses.
fn invalid_local_name(name: &str) -> Option<&'static str> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Some("The name cannot be used for a file on this device.");
    }
    if cfg!(windows) {
        let bad_char = name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (c as u32) < 32);
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
        if bad_char || reserved || name.ends_with('.') || name.ends_with(' ') {
            return Some("Windows cannot hold a file with this name.");
        }
    }
    None
}

fn today() -> String {
    let d = time::OffsetDateTime::now_utc().date();
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

/// `report.pdf` becomes `report (conflict, host, 2027-01-01).pdf`.
pub fn conflict_name(name: &str, host: &str, date: &str, attempt: u32) -> String {
    let host: String = host.chars().filter(|c| !matches!(c, '/' | '\\' | ':' | '(' | ')')).collect();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let n = if attempt > 1 { format!(" {attempt}") } else { String::new() };
    format!("{stem} (conflict, {host}, {date}{n}){ext}")
}

struct Plan {
    ops: Vec<Op>,
    problems: Vec<(String, String)>,
    synced_count: usize,
    synced: BTreeMap<String, SyncedEntry>,
}

impl Engine {
    pub fn new(db: Arc<Db>, backend: Arc<dyn Backend>, store: Arc<dyn LocalStore>, opts: Options) -> Self {
        let (changed, _) = tokio::sync::watch::channel(0);
        Engine {
            db,
            backend,
            store,
            opts,
            live: Mutex::new(Live::default()),
            running: AtomicBool::new(false),
            deletes_confirmed: AtomicBool::new(false),
            bytes_down: AtomicU64::new(0),
            bytes_up: AtomicU64::new(0),
            changed,
            pass_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn db(&self) -> &Arc<Db> {
        &self.db
    }

    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    pub fn store(&self) -> &Arc<dyn LocalStore> {
        &self.store
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// A counter that moves whenever the status of some path may have
    /// changed. File manager adapters wait on it.
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn notify(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Bytes downloaded and uploaded since the engine started.
    pub fn transferred(&self) -> (u64, u64) {
        (self.bytes_down.load(Ordering::Relaxed), self.bytes_up.load(Ordering::Relaxed))
    }

    pub fn deletes_waiting(&self) -> u32 {
        self.live().deletes_waiting
    }

    /// Lets the next pass carry out the deletions it stopped for.
    pub fn confirm_deletes(&self) {
        self.deletes_confirmed.store(true, Ordering::Relaxed);
    }

    fn index(&self) -> &dyn RemoteIndex {
        &*self.db
    }

    // ------------------------------------------------------------------
    // Observe
    // ------------------------------------------------------------------

    /// Brings the remote tree in the database up to date.
    pub async fn pull_remote(&self) -> Result<()> {
        if self.db.root()?.is_none() {
            let root = self.backend.root().await?;
            self.db.set_root(&root)?;
        }
        let mut resets = 0;
        loop {
            let cursor = self.db.cursor()?;
            match self.backend.changes(cursor.as_deref(), self.index()).await {
                Ok(set) => {
                    let more = set.more;
                    self.db.apply_changes(&set)?;
                    if !more {
                        break;
                    }
                }
                Err(e) if e.kind == ErrorKind::CursorReset && resets < 2 => {
                    tracing::info!("the service asked for a fresh listing: {e}");
                    resets += 1;
                    self.db.reset_cursor()?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        self.hold_back_big_new_folders()?;
        self.db.trim_log(100_000)?;
        Ok(())
    }

    /// A new top-level folder above the size limit waits for the user.
    fn hold_back_big_new_folders(&self) -> Result<()> {
        let Some(root) = self.db.root()? else { return Ok(()) };
        let top: Vec<RemoteItem> = self.db.remote_children(&root)?.into_iter().filter(|i| i.kind == Kind::Folder).collect();
        let first_time = self.db.meta("seen_top")?.is_none();
        let mut seen: HashSet<String> = match self.db.meta("seen_top")? {
            Some(json) => serde_json::from_str(&json).unwrap_or_default(),
            None => HashSet::new(),
        };
        let mut pending = self.db.pending()?;
        let mut dirty = first_time;
        for folder in &top {
            if seen.insert(folder.id.0.clone()) {
                dirty = true;
                if let (false, Some(limit)) = (first_time, self.opts.big_folder_bytes) {
                    if self.subtree_size(&folder.id)? > limit {
                        pending.insert(folder.id.clone());
                        self.db.add_activity("waiting", &folder.name, "A new large folder waits for your choice before it syncs.")?;
                    }
                }
            }
        }
        if dirty {
            let mut list: Vec<&String> = seen.iter().collect();
            list.sort();
            self.db.set_meta("seen_top", &serde_json::to_string(&list).expect("strings serialise"))?;
            self.db.set_pending(&pending)?;
        }
        Ok(())
    }

    fn subtree_size(&self, id: &RemoteId) -> Result<u64> {
        let mut total = 0;
        let mut stack = vec![id.clone()];
        while let Some(at) = stack.pop() {
            for kid in self.db.remote_children(&at)? {
                match kid.kind {
                    Kind::File => total += kid.size,
                    Kind::Folder => stack.push(kid.id),
                }
            }
        }
        Ok(total)
    }

    fn excluded_paths(&self) -> Result<BTreeSet<String>> {
        let mut ids = self.db.excluded();
        ids.extend(self.db.pending()?);
        Ok(ids.iter().filter_map(|id| self.db.path_of(id)).filter(|p| !p.is_empty()).collect())
    }

    // ------------------------------------------------------------------
    // Reconcile
    // ------------------------------------------------------------------

    async fn plan(&self) -> Result<Plan> {
        let local = self.store.scan(&self.opts.ignore).await?;
        let (mut remote, duplicates) = self.db.remote_tree()?;
        let synced = self.db.synced_tree()?;
        let excluded = self.excluded_paths()?;
        let pins = self.db.pins()?;
        let caps = self.store.caps();

        let mut problems: Vec<(String, String)> = Vec::new();
        let mut unusable: BTreeSet<String> = BTreeSet::new();
        for (p, item) in &remote {
            if self.opts.ignore.is_ignored_name(&item.name) {
                unusable.insert(p.clone());
            } else if let Some(why) = invalid_local_name(&item.name) {
                if !covered(&excluded, p) {
                    problems.push((p.clone(), why.to_string()));
                }
                unusable.insert(p.clone());
            }
        }
        if !unusable.is_empty() {
            remote.retain(|p, _| !covered(&unusable, p));
        }
        for (p, _) in duplicates {
            if !covered(&excluded, &p) {
                problems.push((p, "The server has several items with this name in one folder. Only one of them syncs.".to_string()));
            }
        }

        let fold_case = caps.case_insensitive || self.backend.capabilities().case_insensitive;
        let ops = reconcile(&Inputs { local: &local, remote: &remote, synced: &synced, excluded: &excluded, pins: &pins, on_demand: caps.on_demand, fold_case });
        self.live().excluded = excluded;
        Ok(Plan { ops, problems, synced_count: synced.len(), synced })
    }

    // ------------------------------------------------------------------
    // One pass
    // ------------------------------------------------------------------

    /// Syncs until both sides agree or nothing more can be done right now.
    pub async fn sync_once(&self) -> Result<PassReport> {
        let _pass = self.pass_lock.lock().await;
        self.running.store(true, Ordering::Relaxed);
        self.notify();
        let result = self.sync_locked().await;
        self.running.store(false, Ordering::Relaxed);
        self.live().pending.clear();
        self.notify();
        result
    }

    async fn sync_locked(&self) -> Result<PassReport> {
        let mut report = PassReport::default();
        self.pull_remote().await?;
        self.finish_deselects().await?;
        // A plan can unblock the next one (a folder is created, then the file
        // moved into it), so plan again until a round changes nothing.
        for _round in 0..8 {
            let plan = self.plan().await?;
            let mut problems = plan.problems.clone();
            let mut ops: Vec<Op> = Vec::new();
            for op in plan.ops {
                match op {
                    Op::Problem { path, message } => problems.push((path, message)),
                    other => ops.push(other),
                }
            }

            // The guard against a mass deletion nobody meant.
            let deletes = count_deletes(&ops, &plan.synced);
            let threshold = self.opts.mass_delete_min.max(plan.synced_count / 2);
            if deletes > threshold && !self.deletes_confirmed.load(Ordering::Relaxed) {
                ops.retain(|op| !matches!(op, Op::DeleteLocal { .. } | Op::DeleteRemote { .. }));
                report.deletes_waiting = deletes as u32;
                let mut live = self.live();
                if live.deletes_waiting == 0 {
                    drop(live);
                    self.db.add_activity("waiting", "", &format!("Vinkje is about to delete {deletes} items and waits for your confirmation."))?;
                    live = self.live();
                }
                live.deletes_waiting = deletes as u32;
            } else {
                self.live().deletes_waiting = 0;
            }

            {
                let mut live = self.live();
                live.pending = ops.iter().map(|op| op.path().to_string()).collect();
                live.errors = problems.iter().cloned().collect();
            }
            self.notify();

            let before = report.changes();
            let failed = self.execute(ops, &mut report).await?;
            problems.extend(failed);
            report.problems = problems.len() as u32;
            self.db.set_problems(&problems)?;
            self.live().errors = problems.into_iter().collect();
            if report.changes() == before {
                break;
            }
        }
        if report.deletes_waiting == 0 {
            self.deletes_confirmed.store(false, Ordering::Relaxed);
        }
        Ok(report)
    }

    // ------------------------------------------------------------------
    // Execute
    // ------------------------------------------------------------------

    /// Carries out a plan. Returns the operations that failed, each with a
    /// message for the user. An expired sign-in stops the pass.
    async fn execute(&self, ops: Vec<Op>, report: &mut PassReport) -> Result<Vec<(String, String)>> {
        let mut moves = Vec::new();
        let mut dirs = Vec::new();
        let mut bookkeeping = Vec::new();
        let mut transfers = Vec::new();
        let mut deletes = Vec::new();
        for op in ops {
            match op {
                Op::MoveLocal { .. } | Op::MoveRemote { .. } => moves.push(op),
                Op::CreateLocalDir { .. } | Op::CreateRemoteDir { .. } => dirs.push(op),
                Op::Conflict { .. } | Op::Record { .. } | Op::Forget { .. } | Op::SetAside { .. } => bookkeeping.push(op),
                Op::Download { .. } | Op::Upload { .. } | Op::Placeholder { .. } => transfers.push(op),
                Op::DeleteLocal { .. } | Op::DeleteRemote { .. } => deletes.push(op),
                Op::Problem { .. } => {}
            }
        }
        dirs.sort_by_key(|op| path::depth(op.path()));
        // Files go before the folders that held them.
        deletes.sort_by_key(|op| std::cmp::Reverse(path::depth(op.path())));

        let mut failed: Vec<(String, String)> = Vec::new();
        // A folder that could not be created takes its content with it.
        let mut dead: BTreeSet<String> = BTreeSet::new();

        for op in moves.into_iter().chain(dirs).chain(bookkeeping) {
            let p = op.path().to_string();
            if covered(&dead, &p) {
                continue;
            }
            let outcome = self.run_op(&op).await;
            if self.settle(&p, outcome, &op, report, &mut failed)? {
                dead.insert(p);
            }
        }

        let transfers: Vec<Op> = transfers.into_iter().filter(|op| !covered(&dead, op.path())).collect();
        let mut stream = futures_util::stream::iter(transfers.into_iter().map(|op| async move {
            let outcome = self.run_op(&op).await;
            (op, outcome)
        }))
        .buffer_unordered(self.opts.transfers.max(1));
        let mut fatal = None;
        while let Some((op, outcome)) = stream.next().await {
            let p = op.path().to_string();
            if let Err(e) = self.settle(&p, outcome, &op, report, &mut failed) {
                fatal.get_or_insert(e);
            }
        }
        drop(stream);
        if let Some(e) = fatal {
            return Err(e);
        }

        for op in deletes {
            let p = op.path().to_string();
            let outcome = self.run_op(&op).await;
            self.settle(&p, outcome, &op, report, &mut failed)?;
        }
        Ok(failed)
    }

    /// Books the outcome of one operation. Returns whether it failed.
    fn settle(&self, p: &str, outcome: Result<()>, op: &Op, report: &mut PassReport, failed: &mut Vec<(String, String)>) -> Result<bool> {
        self.live().pending.remove(p);
        let is_err = outcome.is_err();
        match outcome {
            Ok(()) => {
                match op {
                    Op::Download { .. } => report.downloaded += 1,
                    Op::Upload { .. } => report.uploaded += 1,
                    Op::DeleteLocal { .. } => report.deleted_local += 1,
                    Op::DeleteRemote { .. } => report.deleted_remote += 1,
                    Op::MoveLocal { .. } | Op::MoveRemote { .. } => report.moved += 1,
                    Op::Conflict { .. } | Op::SetAside { .. } => report.conflicts += 1,
                    _ => report.other += 1,
                }
                self.notify();
            }
            // Someone touched the item mid-flight. Not a problem: the next
            // pass sees the new state.
            Err(Error::Changed) => tracing::debug!("{p}: changed during sync, left for the next pass"),
            Err(Error::Backend(e)) if e.kind == ErrorKind::Auth => return Err(Error::Backend(e)),
            Err(Error::Backend(e)) if e.kind == ErrorKind::Conflict => {
                tracing::debug!("{p}: the server has a newer state ({e}), left for the next pass");
            }
            Err(Error::Backend(e)) if e.kind == ErrorKind::QuotaExceeded => {
                failed.push((p.to_string(), "The account is out of storage space.".to_string()));
            }
            Err(Error::Backend(e)) if e.kind == ErrorKind::InvalidName => {
                failed.push((p.to_string(), "The service does not accept this name.".to_string()));
            }
            Err(e) => {
                tracing::warn!("{p}: {e}");
                failed.push((p.to_string(), e.to_string()));
            }
        }
        Ok(is_err)
    }

    fn parent_id(&self, p: &str) -> Result<RemoteId> {
        let parent = path::parent(p);
        if parent.is_empty() {
            return self.db.root()?.ok_or_else(|| Error::Refused("the account has not been listed yet".into()));
        }
        if let Some(s) = self.db.synced_get(parent)? {
            return Ok(s.remote_id);
        }
        self.db.by_path(parent, false).map(|i| i.id).ok_or(Error::Changed)
    }

    async fn run_op(&self, op: &Op) -> Result<()> {
        match op {
            Op::MoveLocal { from, to } => {
                self.store.rename(from, to).await?;
                self.db.move_synced(from, to, None)?;
                self.db.add_activity("moved", to, &format!("from {from}"))?;
                Ok(())
            }
            Op::MoveRemote { from, to, item } => {
                let parent = self.parent_id(to)?;
                let moved = self.backend.move_item(item, &parent, path::name(to), self.index()).await?;
                self.db.move_synced(from, to, Some(&moved))?;
                self.db.add_activity("moved", to, &format!("from {from}"))?;
                Ok(())
            }
            Op::CreateLocalDir { path: p, remote } => {
                let l = self.store.create_dir(p).await?;
                self.db.commit_synced(&entry(p, &l, remote), None)?;
                Ok(())
            }
            Op::CreateRemoteDir { path: p } => {
                let Some(l) = self.store.stat(p).await?.filter(|l| l.kind == Kind::Folder) else { return Err(Error::Changed) };
                let parent = self.parent_id(p)?;
                let item = self.backend.create_folder(&parent, path::name(p), self.index()).await?;
                self.db.commit_synced(&entry(p, &l, &item), Some(&item))?;
                Ok(())
            }
            Op::Download { path: p, remote, expect } => self.download(p, remote, expect.as_ref()).await,
            Op::Placeholder { path: p, remote, expect } => {
                if self.store.stat(p).await?.as_ref() != expect.as_ref() {
                    return Err(Error::Changed);
                }
                let l = self.store.create_placeholder(p, remote).await?;
                self.db.commit_synced(&entry(p, &l, remote), None)?;
                Ok(())
            }
            Op::Upload { path: p, local, replace } => self.upload(p, local, replace.as_ref()).await,
            Op::DeleteLocal { path: p, expect } => {
                match self.store.stat(p).await? {
                    None => {}
                    Some(now) => {
                        if now.kind != expect.kind || (now.kind == Kind::File && &now != expect) {
                            return Err(Error::Changed);
                        }
                        self.store.trash(p).await?;
                        self.db.add_activity("deleted", p, "moved to the trash, because it was deleted on the server")?;
                    }
                }
                self.db.forget_synced(p, None)?;
                Ok(())
            }
            Op::DeleteRemote { path: p, remote } => {
                match self.backend.delete(remote, self.index()).await {
                    Ok(()) => {}
                    Err(e) if e.kind == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                self.db.forget_synced(p, Some(&remote.id))?;
                self.db.add_activity("deleted", p, "deleted on the server, because it was deleted on this device")?;
                Ok(())
            }
            Op::Conflict { path: p, local, remote } => self.resolve_conflict(p, local, remote.as_ref()).await,
            Op::Record { path: p, local, remote } => {
                self.db.commit_synced(&entry(p, local, remote), None)?;
                Ok(())
            }
            Op::Forget { path: p } => {
                self.db.forget_synced(p, None)?;
                Ok(())
            }
            Op::SetAside { path: p } => {
                let kept = self.move_aside(p).await?;
                self.db.add_activity("conflict", p, &format!("A folder with this name is not synced to this device, so yours was renamed to {kept}."))?;
                Ok(())
            }
            Op::Problem { .. } => Ok(()),
        }
    }

    async fn download(&self, p: &str, remote: &RemoteItem, expect: Option<&LocalEntry>) -> Result<()> {
        let staged = self.store.staging_path().await?;
        let result = self.download_to(p, remote, expect, &staged).await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&staged).await;
        }
        result
    }

    async fn download_to(&self, p: &str, remote: &RemoteItem, expect: Option<&LocalEntry>, staged: &Path) -> Result<()> {
        self.fetch_content(remote, staged).await?;
        // The local file may have changed while the download ran. Never
        // overwrite something the plan did not know about.
        if self.store.stat(p).await?.as_ref() != expect {
            return Err(Error::Changed);
        }
        let l = self.store.install(staged, p, remote.mtime).await?;
        self.db.commit_synced(&entry(p, &l, remote), None)?;
        self.db.add_activity("downloaded", p, "")?;
        Ok(())
    }

    /// Writes the content of a remote file to `dest` and checks it.
    async fn fetch_content(&self, remote: &RemoteItem, dest: &Path) -> Result<()> {
        if let Some(url) = &remote.link {
            tokio::fs::write(dest, link_file_content(url)).await?;
            return Ok(());
        }
        let counter = Arc::new(AtomicU64::new(0));
        let c = counter.clone();
        let progress: Progress = Arc::new(move |n| {
            c.fetch_add(n, Ordering::Relaxed);
        });
        let outcome = self.backend.download(remote, self.index(), dest, progress).await;
        self.bytes_down.fetch_add(counter.load(Ordering::Relaxed), Ordering::Relaxed);
        outcome?;
        let size = tokio::fs::metadata(dest).await?.len();
        if size != remote.size {
            return Err(Error::Backend(BackendError::transient(format!("the download has {size} bytes, and the server announced {}", remote.size))));
        }
        if let Some(want) = &remote.hash {
            let got = hash_file(want.kind, dest).await?;
            if got.hex != want.hex {
                return Err(Error::Backend(BackendError::transient("the download does not match the server's checksum")));
            }
        }
        Ok(())
    }

    async fn upload(&self, p: &str, local: &LocalEntry, replace: Option<&RemoteItem>) -> Result<()> {
        // Re-check right before sending: the plan may be seconds old.
        if self.store.stat(p).await?.as_ref() != Some(local) {
            return Err(Error::Changed);
        }
        let src = self.store.source_path(p).await?;
        let parent = self.parent_id(p)?;
        let counter = Arc::new(AtomicU64::new(0));
        let c = counter.clone();
        let progress: Progress = Arc::new(move |n| {
            c.fetch_add(n, Ordering::Relaxed);
        });
        let mtime = local.mtime_ns.div_euclid(1_000_000_000);
        let outcome = self.backend.upload(&parent, path::name(p), &src, mtime, replace, self.index(), progress).await;
        self.bytes_up.fetch_add(counter.load(Ordering::Relaxed), Ordering::Relaxed);
        let item = outcome?;
        // If the file changed while it was read, the record still says what
        // the plan saw, so the next pass notices and sends it again.
        self.db.commit_synced(&entry(p, local, &item), Some(&item))?;
        self.db.add_activity("uploaded", p, "")?;
        Ok(())
    }

    async fn resolve_conflict(&self, p: &str, local: &LocalEntry, remote: Option<&RemoteItem>) -> Result<()> {
        if let Some(r) = remote {
            if local.kind == Kind::File && r.kind == Kind::File && r.link.is_none() && !local.placeholder && self.same_content(p, local, r).await? {
                // Both sides ended up with the same bytes: nothing to keep twice.
                self.db.commit_synced(&entry(p, local, r), None)?;
                return Ok(());
            }
        }
        if self.store.stat(p).await?.as_ref() != Some(local) {
            return Err(Error::Changed);
        }
        let kept = self.move_aside(p).await?;
        self.db.add_conflict(p, &kept)?;
        self.db.add_activity("conflict", p, &format!("Changed on both sides. The version from this device is kept as {kept}."))?;
        Ok(())
    }

    async fn same_content(&self, p: &str, local: &LocalEntry, remote: &RemoteItem) -> Result<bool> {
        if local.size != remote.size {
            return Ok(false);
        }
        match &remote.hash {
            Some(want) => {
                let src = self.store.source_path(p).await?;
                Ok(hash_file(want.kind, &src).await?.hex == want.hex)
            }
            // Without a checksum, the same size and the same second of
            // modification is the best evidence there is.
            None => Ok(local.mtime_ns.div_euclid(1_000_000_000) == remote.mtime),
        }
    }

    /// Renames a local item to a conflict name next to it, and forgets its
    /// synced state so that it counts as new.
    async fn move_aside(&self, p: &str) -> Result<String> {
        let dir = path::parent(p);
        let date = today();
        for attempt in 1..100 {
            let candidate = path::join(dir, &conflict_name(path::name(p), &self.opts.host, &date, attempt));
            if self.store.stat(&candidate).await?.is_none() {
                self.store.rename(p, &candidate).await?;
                self.db.forget_synced(p, None)?;
                return Ok(candidate);
            }
        }
        Err(Error::Refused(format!("too many conflict copies of {p}")))
    }

    // ------------------------------------------------------------------
    // Selective sync
    // ------------------------------------------------------------------

    /// The children of a remote folder for the selective sync picker. The
    /// empty path is the top of the account.
    pub async fn tree(&self, folder: &str) -> Result<Vec<TreeNode>> {
        let folder_id = if folder.is_empty() {
            match self.db.root()? {
                Some(r) => r,
                None => {
                    let r = self.backend.root().await?;
                    self.db.set_root(&r)?;
                    r
                }
            }
        } else {
            self.db.by_path(folder, false).ok_or_else(|| Error::Refused(format!("no such folder on the server: {folder}")))?.id
        };
        let excluded_paths = self.excluded_paths()?;
        let inherited = !folder.is_empty() && covered(&excluded_paths, folder);
        let mut kids = self.db.remote_children(&folder_id)?;
        // A deselected folder may never have been walked, or not since it
        // was deselected, so what the database holds below it can be
        // missing or stale. Ask the service instead.
        let live_listing = kids.is_empty() || inherited;
        if live_listing {
            kids = self.backend.list_children(&folder_id, self.index()).await?;
        }
        let excluded = self.db.excluded();
        let pending = self.db.pending()?;
        let mut out = Vec::new();
        for k in kids {
            let p = path::join(folder, &k.name);
            let selection = if pending.contains(&k.id) {
                Selection::Waiting
            } else if inherited || excluded.contains(&k.id) {
                Selection::Excluded
            } else {
                let (lo, hi) = path::below_range(&p);
                if excluded_paths.range(lo..hi).next().is_some() { Selection::Partial } else { Selection::Included }
            };
            let size = match k.kind {
                Kind::File => k.size,
                Kind::Folder if k.size > 0 => k.size,
                Kind::Folder => self.subtree_size(&k.id)?,
            };
            out.push(TreeNode { id: k.id.0.clone(), name: k.name.clone(), path: p, is_folder: k.kind == Kind::Folder, size, selection });
        }
        out.sort_by(|a, b| b.is_folder.cmp(&a.is_folder).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        Ok(out)
    }

    /// Finds a remote item by path, asking the service for folders that
    /// were never walked because something above them is deselected.
    async fn resolve_remote(&self, p: &str) -> Result<RemoteItem> {
        if let Some(item) = self.db.by_path(p, false) {
            return Ok(item);
        }
        let mut at = self.db.root()?.ok_or_else(|| Error::Refused("the account has not been listed yet".into()))?;
        let mut found = None;
        for part in p.split('/').filter(|s| !s.is_empty()) {
            let mut kids = self.db.remote_children(&at)?;
            if !kids.iter().any(|k| k.name == part) {
                kids = self.backend.list_children(&at, self.index()).await?;
                self.remember_unwalked(&kids)?;
            }
            let hit = kids.into_iter().find(|k| k.name == part).ok_or_else(|| Error::Refused(format!("no such item on the server: {p}")))?;
            at = hit.id.clone();
            found = Some(hit);
        }
        found.ok_or_else(|| Error::Refused("the top of the account is always selected".into()))
    }

    /// Stores items learned from a live listing, without overwriting what
    /// the change feed already delivered. Folders get an empty revision,
    /// which marks them as not walked yet.
    fn remember_unwalked(&self, items: &[RemoteItem]) -> Result<()> {
        for k in items {
            if self.db.remote_get(&k.id)?.is_none() {
                let mut k = k.clone();
                if k.kind == Kind::Folder {
                    k.rev = String::new();
                }
                self.db.upsert_remote(&k)?;
            }
        }
        Ok(())
    }

    /// Clears the recorded revision of a folder and of the folders above
    /// it, so that a backend that walks the tree walks them again.
    fn mark_unwalked(&self, item: &RemoteItem) -> Result<()> {
        let root = self.db.root()?;
        let mut at = Some(item.clone());
        while let Some(mut it) = at {
            if it.kind == Kind::Folder && !it.rev.is_empty() {
                it.rev = String::new();
                self.db.upsert_remote(&it)?;
            }
            at = if Some(&it.parent) == root.as_ref() { None } else { self.db.remote_get(&it.parent)? };
        }
        Ok(())
    }

    /// Selects or deselects a remote item for this device. Deselecting
    /// removes the local copy after checking that nothing in it is unsynced,
    /// and never deletes anything on the server.
    pub async fn set_selected(&self, p: &str, selected: bool) -> Result<()> {
        let _pass = self.pass_lock.lock().await;
        let item = self.resolve_remote(p).await?;
        let mut excluded = self.db.excluded();
        let mut pending = self.db.pending()?;
        pending.remove(&item.id);
        if selected {
            excluded.remove(&item.id);
            // Everything below becomes selected as well.
            let below: Vec<RemoteId> = excluded.iter().filter(|id| self.db.path_of(id).is_some_and(|q| path::is_below(&q, p))).cloned().collect();
            for id in below {
                excluded.remove(&id);
            }
            // If a folder above is deselected, select only the branch that
            // leads here: the folder above becomes selected, and its other
            // children become deselected in its place.
            let mut child = item.clone();
            for anc_path in path::ancestors(p).map(str::to_string).collect::<Vec<_>>() {
                let anc = self.resolve_remote(&anc_path).await?;
                if excluded.remove(&anc.id) {
                    let mut kids = self.db.remote_children(&anc.id)?;
                    if kids.len() <= 1 {
                        kids = self.backend.list_children(&anc.id, self.index()).await?;
                        self.remember_unwalked(&kids)?;
                    }
                    for k in kids {
                        if k.id != child.id {
                            excluded.insert(k.id);
                        }
                    }
                }
                pending.remove(&anc.id);
                child = anc;
            }
            self.db.set_excluded(excluded)?;
            self.db.set_pending(&pending)?;
            // What was skipped while deselected has to be looked at again.
            self.mark_unwalked(&item)?;
            if let Some(cursor) = self.db.cursor()? {
                self.db.set_meta("cursor", &self.backend.cursor_after_select(cursor))?;
            }
        } else {
            self.check_nothing_unsynced(p).await?;
            excluded.insert(item.id.clone());
            // The choice is stored first. If Vinkje stops before the local
            // copy is gone, the next pass finishes the job, and the missing
            // local files can never be mistaken for deletions.
            self.db.set_excluded(excluded)?;
            self.db.set_pending(&pending)?;
            self.remove_local_copy(p).await?;
            self.db.add_activity("deselected", p, "no longer on this device")?;
        }
        self.live().excluded = self.excluded_paths()?;
        self.db.log_touch_subtree(&item.id)?;
        self.notify();
        Ok(())
    }

    /// Refuses when something at or below `p` exists only on this device.
    async fn check_nothing_unsynced(&self, p: &str) -> Result<()> {
        let local = self.store.scan(&self.opts.ignore).await?;
        let synced = self.db.synced_tree()?;
        if let Some(bad) = first_unsynced(&local, &synced, p) {
            return Err(Error::Refused(format!(
                "{bad} has changes that are not on the server yet. Let Vinkje finish syncing, then deselect again."
            )));
        }
        Ok(())
    }

    async fn remove_local_copy(&self, p: &str) -> Result<()> {
        if self.store.stat(p).await?.is_some() {
            self.store.remove(p).await?;
        }
        self.db.forget_synced(p, None)?;
        Ok(())
    }

    /// Completes deselections that were interrupted half-way.
    async fn finish_deselects(&self) -> Result<()> {
        for p in self.excluded_paths()? {
            if !self.db.synced_any_under(&p)? {
                continue;
            }
            let local = self.store.scan(&self.opts.ignore).await?;
            let synced = self.db.synced_tree()?;
            if first_unsynced(&local, &synced, &p).is_none() {
                self.remove_local_copy(&p).await?;
            } else {
                // Something new appeared in the meantime. Keep the files;
                // the reconciler sets the folder aside under a new name.
                self.db.forget_synced(&p, None)?;
            }
        }
        Ok(())
    }

    /// Answers a folder that waits for the user's yes or no.
    pub async fn answer_waiting(&self, p: &str, sync_it: bool) -> Result<()> {
        let item = self.resolve_remote(p).await?;
        let mut pending = self.db.pending()?;
        if !pending.remove(&item.id) {
            return Err(Error::Refused(format!("{p} is not waiting for a choice")));
        }
        if !sync_it {
            let mut excluded = self.db.excluded();
            excluded.insert(item.id);
            self.db.set_excluded(excluded)?;
        }
        self.db.set_pending(&pending)?;
        self.notify();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Online-only files
    // ------------------------------------------------------------------

    /// "Always keep on this device".
    pub async fn pin(&self, p: &str) -> Result<()> {
        if !self.store.caps().on_demand {
            return Err(Error::Refused("Every synced file is already kept on this device here.".into()));
        }
        let mut pins = self.db.pins()?;
        pins.retain(|q| !path::is_below(q, p));
        pins.insert(p.to_string());
        self.db.set_pins(&pins)?;
        Ok(())
    }

    /// "Free up space": drops the local content of synced files at or below
    /// `p`. Files with unsynced changes keep their content.
    pub async fn free(&self, p: &str) -> Result<u32> {
        if !self.store.caps().on_demand {
            return Err(Error::Refused("This device has no online-only files, so space cannot be freed this way.".into()));
        }
        let _pass = self.pass_lock.lock().await;
        let mut pins = self.db.pins()?;
        pins.retain(|q| !path::is_under(q, p) && !path::is_under(p, q));
        self.db.set_pins(&pins)?;
        let synced = self.db.synced_tree()?;
        let mut freed = 0;
        for (q, s) in synced.iter().filter(|(q, _)| path::is_under(q, p)) {
            if s.kind != Kind::File || !s.hydrated {
                continue;
            }
            let Some(l) = self.store.stat(q).await? else { continue };
            let unchanged = l.kind == Kind::File && !l.placeholder && l.size == s.size && l.mtime_ns == s.mtime_ns;
            let Some(r) = self.db.remote_get(&s.remote_id)? else { continue };
            if !unchanged || r.rev != s.rev || r.link.is_some() {
                continue;
            }
            let l = self.store.evict(q, &r).await?;
            self.db.commit_synced(&entry(q, &l, &r), None)?;
            freed += 1;
        }
        self.notify();
        Ok(freed)
    }

    /// Fetches the content of an online-only file for the store, which
    /// calls this when the user opens one.
    pub async fn hydrate(&self, p: &str, dest: &Path) -> Result<RemoteItem> {
        let s = self.db.synced_get(p)?.ok_or_else(|| Error::Refused(format!("{p} is not a synced file")))?;
        let r = self.db.remote_get(&s.remote_id)?.ok_or_else(|| Error::Refused(format!("{p} is gone from the server")))?;
        self.fetch_content(&r, dest).await?;
        Ok(r)
    }

    // ------------------------------------------------------------------
    // Questions from file managers
    // ------------------------------------------------------------------

    pub fn status(&self, p: &str) -> PathState {
        if self.opts.ignore.is_ignored(p) {
            return PathState::Ignored;
        }
        let live = self.live();
        if !p.is_empty() && covered(&live.excluded, p) {
            return PathState::Excluded;
        }
        let below = |set: &mut dyn Iterator<Item = &String>| set.next().is_some();
        let (lo, hi) = if p.is_empty() { (String::new(), "\u{10ffff}".to_string()) } else { path::below_range(p) };
        if live.errors.contains_key(p) || below(&mut live.errors.range(lo.clone()..hi.clone()).map(|(k, _)| k)) {
            return PathState::Error;
        }
        if live.pending.contains(p) || below(&mut live.pending.range(lo..hi)) {
            return PathState::Syncing;
        }
        if p.is_empty() {
            return if self.is_running() { PathState::Syncing } else { PathState::Synced };
        }
        drop(live);
        match self.db.synced_get(p) {
            Ok(Some(s)) if s.kind == Kind::File && !s.hydrated => PathState::OnlineOnly,
            Ok(Some(_)) => PathState::Synced,
            _ => PathState::Unknown,
        }
    }

    pub async fn share_link(&self, p: &str) -> Result<String> {
        let item = match self.db.synced_get(p)? {
            Some(s) => self.db.remote_get(&s.remote_id)?,
            None => self.db.by_path(p, false),
        }
        .ok_or_else(|| Error::Refused(format!("{p} is not on the server yet")))?;
        Ok(self.backend.share_link(&item, self.index()).await?)
    }
}

/// The first path at or below `dir` that exists locally and is not exactly
/// as it was last synced.
fn first_unsynced(local: &LocalTree, synced: &BTreeMap<String, SyncedEntry>, dir: &str) -> Option<String> {
    local
        .iter()
        .filter(|(q, _)| path::is_under(q, dir))
        .find(|(q, l)| match synced.get(*q) {
            None => true,
            Some(s) => l.kind != s.kind || (l.kind == Kind::File && !l.placeholder && (l.size != s.size || l.mtime_ns != s.mtime_ns)),
        })
        .map(|(q, _)| q.clone())
}

/// How many synced items a plan would delete, counting what is below each
/// deleted folder.
fn count_deletes(ops: &[Op], synced: &BTreeMap<String, SyncedEntry>) -> usize {
    ops.iter()
        .filter_map(|op| match op {
            Op::DeleteLocal { path, .. } | Op::DeleteRemote { path, .. } => Some(path),
            _ => None,
        })
        .map(|p| {
            let (lo, hi) = path::below_range(p);
            1 + synced.range(lo..hi).count()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names_keep_the_extension() {
        assert_eq!(conflict_name("report.pdf", "laptop", "2027-01-01", 1), "report (conflict, laptop, 2027-01-01).pdf");
        assert_eq!(conflict_name("report.pdf", "laptop", "2027-01-01", 2), "report (conflict, laptop, 2027-01-01 2).pdf");
        assert_eq!(conflict_name("Makefile", "a/b:c", "2027-01-01", 1), "Makefile (conflict, abc, 2027-01-01)");
        assert_eq!(conflict_name(".bashrc", "h", "d", 1), ".bashrc (conflict, h, d)");
    }

    #[test]
    fn link_files_escape_the_address() {
        let html = link_file_content("https://docs.example/d/1?a=1&b=\"x\"");
        assert!(html.contains("url=https://docs.example/d/1?a=1&amp;b=&quot;x&quot;"));
    }

    #[test]
    fn names_with_a_slash_cannot_be_local_files() {
        assert!(invalid_local_name("a/b").is_some());
        assert!(invalid_local_name("..").is_some());
        assert!(invalid_local_name("ok name.txt").is_none());
    }
}
