//! An in-memory service for tests. It behaves like a real one where the
//! engine can tell the difference: stable ids, a change feed with cursors,
//! revision checks on overwrite, and failures on demand.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::hash::{ContentHash, HashKind, hash_reader};
use crate::{
    AccountInfo, Backend, BackendError, Capabilities, Change, ChangeSet, ErrorKind, Kind, Progress, RemoteId, RemoteIndex,
    RemoteItem, Result,
};

#[derive(Default)]
struct State {
    items: HashMap<RemoteId, RemoteItem>,
    content: HashMap<RemoteId, Vec<u8>>,
    log: Vec<Change>,
    next_id: u64,
    next_rev: u64,
    clock: i64,
    /// Fail this many of the coming operations with a transient error.
    fail_next: u32,
    /// Fail every operation whose 1-based count is in this list.
    fail_at: Vec<u64>,
    ops: u64,
    case_insensitive: bool,
    page_size: usize,
}

/// Cheap to clone: every clone is the same service.
#[derive(Clone)]
pub struct FakeBackend {
    state: Arc<Mutex<State>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

const ROOT: &str = "root";

impl FakeBackend {
    pub fn new() -> Self {
        let state = State { clock: 1_700_000_000, page_size: 1000, ..State::default() };
        FakeBackend { state: Arc::new(Mutex::new(state)) }
    }

    pub fn case_insensitive(self, yes: bool) -> Self {
        self.state.lock().unwrap().case_insensitive = yes;
        self
    }

    /// How many changes one `changes` call returns at most.
    pub fn page_size(self, n: usize) -> Self {
        self.state.lock().unwrap().page_size = n.max(1);
        self
    }

    pub fn fail_next(&self, n: u32) {
        self.state.lock().unwrap().fail_next = n;
    }

    /// Fails the operations with these 1-based counts, counted from now.
    pub fn fail_at(&self, counts: &[u64]) {
        let mut s = self.state.lock().unwrap();
        let base = s.ops;
        s.fail_at = counts.iter().map(|c| base + c).collect();
    }

    pub fn op_count(&self) -> u64 {
        self.state.lock().unwrap().ops
    }

    fn step(&self) -> Result<std::sync::MutexGuard<'_, State>> {
        let mut s = self.state.lock().unwrap();
        s.ops += 1;
        if s.fail_next > 0 {
            s.fail_next -= 1;
            return Err(BackendError::transient("injected failure"));
        }
        let n = s.ops;
        if s.fail_at.contains(&n) {
            return Err(BackendError::transient("injected failure"));
        }
        Ok(s)
    }

    // --- direct access for tests: what "someone else" does to the account ---

    /// Creates or overwrites a file, creating the folders above it.
    pub fn put(&self, path: &str, data: &[u8]) -> RemoteItem {
        let mut s = self.state.lock().unwrap();
        let (dir, name) = split(path);
        let parent = s.ensure_dirs(dir);
        let existing = s.child(&parent, name);
        s.write(existing, parent, name, data, None)
    }

    pub fn mkdir(&self, path: &str) -> RemoteId {
        self.state.lock().unwrap().ensure_dirs(path)
    }

    pub fn remove(&self, path: &str) -> bool {
        let mut s = self.state.lock().unwrap();
        match s.lookup(path) {
            Some(id) => {
                s.remove(&id);
                true
            }
            None => false,
        }
    }

    pub fn rename(&self, from: &str, to: &str) -> bool {
        let mut s = self.state.lock().unwrap();
        let Some(id) = s.lookup(from) else { return false };
        let (dir, name) = split(to);
        let parent = s.ensure_dirs(dir);
        s.relocate(&id, parent, name);
        true
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        let s = self.state.lock().unwrap();
        let id = s.lookup(path)?;
        s.content.get(&id).cloned()
    }

    pub fn item(&self, path: &str) -> Option<RemoteItem> {
        let s = self.state.lock().unwrap();
        let id = s.lookup(path)?;
        s.items.get(&id).cloned()
    }

    /// Every path with its content, `None` for folders.
    pub fn snapshot(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let s = self.state.lock().unwrap();
        s.items
            .values()
            .map(|it| {
                let path = s.path(&it.id);
                let data = if it.kind == Kind::File { Some(s.content.get(&it.id).cloned().unwrap_or_default()) } else { None };
                (path, data)
            })
            .collect()
    }

    /// Adds an item without bytes, like a Google Doc.
    pub fn put_link(&self, path: &str, url: &str) -> RemoteItem {
        let mut s = self.state.lock().unwrap();
        let (dir, name) = split(path);
        let parent = s.ensure_dirs(dir);
        let existing = s.child(&parent, name);
        s.write(existing, parent, name, b"", Some(url.to_string()))
    }
}

fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

impl State {
    fn root() -> RemoteId {
        RemoteId::new(ROOT)
    }

    fn same(&self, a: &str, b: &str) -> bool {
        if self.case_insensitive { a.to_lowercase() == b.to_lowercase() } else { a == b }
    }

    fn child(&self, parent: &RemoteId, name: &str) -> Option<RemoteId> {
        self.items.values().find(|i| &i.parent == parent && self.same(&i.name, name)).map(|i| i.id.clone())
    }

    fn lookup(&self, path: &str) -> Option<RemoteId> {
        let mut at = Self::root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = self.child(&at, part)?;
        }
        if at == Self::root() { None } else { Some(at) }
    }

    fn path(&self, id: &RemoteId) -> String {
        let mut parts = Vec::new();
        let mut at = id.clone();
        while at != Self::root() {
            let Some(it) = self.items.get(&at) else { break };
            parts.push(it.name.clone());
            at = it.parent.clone();
        }
        parts.reverse();
        parts.join("/")
    }

    fn tick(&mut self) -> (String, i64) {
        self.next_rev += 1;
        self.clock += 1;
        (format!("r{}", self.next_rev), self.clock)
    }

    fn new_id(&mut self) -> RemoteId {
        self.next_id += 1;
        RemoteId::new(format!("id{}", self.next_id))
    }

    fn ensure_dirs(&mut self, path: &str) -> RemoteId {
        let mut at = Self::root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = match self.child(&at, part) {
                Some(id) => id,
                None => self.make_dir(at.clone(), part).id,
            };
        }
        at
    }

    fn make_dir(&mut self, parent: RemoteId, name: &str) -> RemoteItem {
        let id = self.new_id();
        let (rev, mtime) = self.tick();
        let item = RemoteItem { id: id.clone(), parent, name: name.to_string(), kind: Kind::Folder, size: 0, mtime, rev, hash: None, link: None };
        self.items.insert(id, item.clone());
        self.log.push(Change::Upsert(item.clone()));
        item
    }

    fn write(&mut self, existing: Option<RemoteId>, parent: RemoteId, name: &str, data: &[u8], link: Option<String>) -> RemoteItem {
        let id = existing.unwrap_or_else(|| self.new_id());
        let (rev, mtime) = self.tick();
        let hash = hash_reader(HashKind::Sha256, data).ok();
        let item = RemoteItem {
            id: id.clone(),
            parent,
            name: name.to_string(),
            kind: Kind::File,
            size: data.len() as u64,
            mtime,
            rev,
            hash: if link.is_some() { None } else { hash },
            link,
        };
        self.items.insert(id.clone(), item.clone());
        self.content.insert(id, data.to_vec());
        self.log.push(Change::Upsert(item.clone()));
        item
    }

    fn remove(&mut self, id: &RemoteId) {
        let kids: Vec<RemoteId> = self.items.values().filter(|i| &i.parent == id).map(|i| i.id.clone()).collect();
        for k in kids {
            self.remove(&k);
        }
        if self.items.remove(id).is_some() {
            self.content.remove(id);
            self.log.push(Change::Deleted(id.clone()));
        }
    }

    fn relocate(&mut self, id: &RemoteId, parent: RemoteId, name: &str) -> Option<RemoteItem> {
        let item = self.items.get_mut(id)?;
        item.parent = parent;
        item.name = name.to_string();
        let item = item.clone();
        self.log.push(Change::Upsert(item.clone()));
        Some(item)
    }

    fn is_below(&self, id: &RemoteId, ancestor: &RemoteId) -> bool {
        let mut at = id.clone();
        loop {
            if &at == ancestor {
                return true;
            }
            match self.items.get(&at) {
                Some(it) => at = it.parent.clone(),
                None => return false,
            }
        }
    }
}

#[async_trait]
impl Backend for FakeBackend {
    fn capabilities(&self) -> Capabilities {
        let s = self.state.lock().unwrap();
        Capabilities { case_insensitive: s.case_insensitive, hash: Some(HashKind::Sha256), push: false }
    }

    async fn root(&self) -> Result<RemoteId> {
        Ok(State::root())
    }

    async fn account(&self) -> Result<AccountInfo> {
        let s = self.step()?;
        let used = s.content.values().map(|c| c.len() as u64).sum();
        Ok(AccountInfo { name: "Fake".into(), email: "fake@example.invalid".into(), used: Some(used), total: None })
    }

    async fn changes(&self, cursor: Option<&str>, _index: &dyn RemoteIndex) -> Result<ChangeSet> {
        let s = self.step()?;
        match cursor {
            None => {
                // A full listing, parents before children.
                let mut all: Vec<RemoteItem> = s.items.values().cloned().collect();
                all.sort_by_key(|i| s.path(&i.id).matches('/').count());
                Ok(ChangeSet { changes: all.into_iter().map(Change::Upsert).collect(), cursor: s.log.len().to_string(), reset: true, more: false })
            }
            Some(c) => {
                let from: usize = c.parse().map_err(|_| BackendError::new(ErrorKind::CursorReset, "bad cursor"))?;
                if from > s.log.len() {
                    return Err(BackendError::new(ErrorKind::CursorReset, "cursor from the future"));
                }
                let to = (from + s.page_size).min(s.log.len());
                Ok(ChangeSet { changes: s.log[from..to].to_vec(), cursor: to.to_string(), reset: false, more: to < s.log.len() })
            }
        }
    }

    async fn wait_for_change(&self, cursor: &str, timeout: std::time::Duration) -> Result<bool> {
        let from: usize = cursor.parse().unwrap_or(0);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.state.lock().unwrap().log.len() > from {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    async fn list_children(&self, folder: &RemoteId, _index: &dyn RemoteIndex) -> Result<Vec<RemoteItem>> {
        let s = self.step()?;
        let mut kids: Vec<RemoteItem> = s.items.values().filter(|i| &i.parent == folder).cloned().collect();
        kids.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(kids)
    }

    async fn download(&self, item: &RemoteItem, _index: &dyn RemoteIndex, dest: &Path, progress: Progress) -> Result<()> {
        let data = {
            let s = self.step()?;
            let current = s.items.get(&item.id).ok_or_else(|| BackendError::not_found("no such item"))?;
            if current.rev != item.rev {
                return Err(BackendError::new(ErrorKind::Conflict, "the file changed on the server"));
            }
            s.content.get(&item.id).cloned().unwrap_or_default()
        };
        tokio::fs::write(dest, &data).await?;
        progress(data.len() as u64);
        Ok(())
    }

    async fn upload(
        &self,
        parent: &RemoteId,
        name: &str,
        src: &Path,
        mtime: i64,
        replace: Option<&RemoteItem>,
        _index: &dyn RemoteIndex,
        progress: Progress,
    ) -> Result<RemoteItem> {
        let data = tokio::fs::read(src).await?;
        let mut s = self.step()?;
        if parent != &State::root() && !s.items.get(parent).is_some_and(|p| p.kind == Kind::Folder) {
            return Err(BackendError::not_found("the parent folder is gone"));
        }
        if name.is_empty() || name.contains('/') {
            return Err(BackendError::new(ErrorKind::InvalidName, format!("bad name {name:?}")));
        }
        let existing = s.child(parent, name);
        match (replace, &existing) {
            (Some(old), Some(id)) if id == &old.id => {
                if s.items[id].rev != old.rev {
                    return Err(BackendError::new(ErrorKind::Conflict, "the file changed on the server"));
                }
            }
            (Some(_), _) => return Err(BackendError::new(ErrorKind::Conflict, "the file to replace is gone or was moved")),
            (None, Some(_)) => return Err(BackendError::new(ErrorKind::Conflict, "a file with this name already exists")),
            (None, None) => {}
        }
        let mut item = s.write(existing, parent.clone(), name, &data, None);
        item.mtime = mtime;
        s.items.insert(item.id.clone(), item.clone());
        if let Some(Change::Upsert(last)) = s.log.last_mut() {
            last.mtime = mtime;
        }
        progress(data.len() as u64);
        Ok(item)
    }

    async fn create_folder(&self, parent: &RemoteId, name: &str, _index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let mut s = self.step()?;
        if parent != &State::root() && !s.items.contains_key(parent) {
            return Err(BackendError::not_found("the parent folder is gone"));
        }
        if let Some(id) = s.child(parent, name) {
            let it = s.items[&id].clone();
            return if it.kind == Kind::Folder { Ok(it) } else { Err(BackendError::new(ErrorKind::Conflict, "a file has this name")) };
        }
        Ok(s.make_dir(parent.clone(), name))
    }

    async fn move_item(&self, item: &RemoteItem, new_parent: &RemoteId, new_name: &str, _index: &dyn RemoteIndex) -> Result<RemoteItem> {
        let mut s = self.step()?;
        if !s.items.contains_key(&item.id) {
            return Err(BackendError::not_found("no such item"));
        }
        if new_parent != &State::root() && !s.items.contains_key(new_parent) {
            return Err(BackendError::not_found("the target folder is gone"));
        }
        if s.is_below(new_parent, &item.id) {
            return Err(BackendError::new(ErrorKind::Conflict, "cannot move a folder into itself"));
        }
        if let Some(other) = s.child(new_parent, new_name) {
            if other != item.id {
                return Err(BackendError::new(ErrorKind::Conflict, "the target name is taken"));
            }
        }
        Ok(s.relocate(&item.id, new_parent.clone(), new_name).expect("checked above"))
    }

    async fn delete(&self, item: &RemoteItem, _index: &dyn RemoteIndex) -> Result<()> {
        let mut s = self.step()?;
        if !s.items.contains_key(&item.id) {
            return Err(BackendError::not_found("no such item"));
        }
        s.remove(&item.id);
        Ok(())
    }

    async fn share_link(&self, item: &RemoteItem, _index: &dyn RemoteIndex) -> Result<String> {
        let s = self.step()?;
        if !s.items.contains_key(&item.id) {
            return Err(BackendError::not_found("no such item"));
        }
        Ok(format!("https://fake.example.invalid/s/{}", item.id))
    }
}

/// The hash the fake reports for some bytes.
pub fn fake_hash(data: &[u8]) -> ContentHash {
    hash_reader(HashKind::Sha256, data).expect("hashing memory cannot fail")
}
