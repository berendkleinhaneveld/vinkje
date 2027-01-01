//! A local store that lives in memory, for tests. It can play a store with
//! online-only files, which lets the engine's handling of them be tested on
//! any machine.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vinkje_backend::{Kind, RemoteItem};

use crate::ignore::IgnoreRules;
use crate::path;
use crate::store::{LocalEntry, LocalStore, LocalTree, StoreCaps};

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    data: Vec<u8>,
    size: u64,
    mtime_ns: i64,
    file_id: u64,
    placeholder: bool,
}

impl Node {
    fn entry(&self) -> LocalEntry {
        LocalEntry { kind: self.kind, size: self.size, mtime_ns: self.mtime_ns, file_id: self.file_id, placeholder: self.placeholder }
    }
}

struct State {
    nodes: BTreeMap<String, Node>,
    trash: Vec<String>,
    next_id: u64,
    clock: i64,
    staged: u64,
}

#[derive(Clone)]
pub struct MemStore {
    state: Arc<Mutex<State>>,
    scratch: Arc<PathBuf>,
    on_demand: bool,
    case_insensitive: bool,
}

fn not_found(p: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no such item: {p}"))
}

impl MemStore {
    pub fn new() -> io::Result<Self> {
        let scratch = std::env::temp_dir().join(format!("vinkje-mem-{}-{:x}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&scratch)?;
        Ok(MemStore {
            state: Arc::new(Mutex::new(State { nodes: BTreeMap::new(), trash: Vec::new(), next_id: 100, clock: 2_000_000_000, staged: 0 })),
            scratch: Arc::new(scratch),
            on_demand: false,
            case_insensitive: false,
        })
    }

    pub fn on_demand(mut self, yes: bool) -> Self {
        self.on_demand = yes;
        self
    }

    pub fn case_insensitive(mut self, yes: bool) -> Self {
        self.case_insensitive = yes;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    // --- what "the user" does to the folder ---

    pub fn write(&self, p: &str, data: &[u8]) {
        let mut s = self.lock();
        s.ensure_dirs(path::parent(p));
        s.clock += 1;
        let mtime_ns = s.clock * 1_000_000_000;
        let file_id = match s.nodes.get(p) {
            Some(n) => n.file_id,
            None => s.fresh_id(),
        };
        s.nodes.insert(p.to_string(), Node { kind: Kind::File, data: data.to_vec(), size: data.len() as u64, mtime_ns, file_id, placeholder: false });
    }

    pub fn mkdir(&self, p: &str) {
        self.lock().ensure_dirs(p);
    }

    pub fn delete(&self, p: &str) -> bool {
        self.lock().remove(p)
    }

    pub fn mv(&self, from: &str, to: &str) -> bool {
        let mut s = self.lock();
        if !s.nodes.contains_key(from) || s.nodes.contains_key(to) || path::is_under(to, from) {
            return false;
        }
        s.ensure_dirs(path::parent(to));
        s.rename(from, to);
        true
    }

    pub fn read(&self, p: &str) -> Option<Vec<u8>> {
        self.lock().nodes.get(p).filter(|n| n.kind == Kind::File).map(|n| n.data.clone())
    }

    pub fn is_placeholder(&self, p: &str) -> bool {
        self.lock().nodes.get(p).is_some_and(|n| n.placeholder)
    }

    pub fn exists(&self, p: &str) -> bool {
        self.lock().nodes.contains_key(p)
    }

    /// Every path with its content, `None` for folders.
    pub fn snapshot(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        self.lock().nodes.iter().map(|(p, n)| (p.clone(), if n.kind == Kind::File { Some(n.data.clone()) } else { None })).collect()
    }

    pub fn trashed(&self) -> Vec<String> {
        self.lock().trash.clone()
    }

    pub fn paths(&self) -> Vec<String> {
        self.lock().nodes.keys().cloned().collect()
    }
}

impl State {
    fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn ensure_dirs(&mut self, p: &str) {
        if p.is_empty() {
            return;
        }
        let mut at = String::new();
        for part in p.split('/') {
            at = path::join(&at, part);
            if !self.nodes.contains_key(&at) {
                let file_id = self.fresh_id();
                self.nodes.insert(at.clone(), Node { kind: Kind::Folder, data: Vec::new(), size: 0, mtime_ns: 0, file_id, placeholder: false });
            }
        }
    }

    fn remove(&mut self, p: &str) -> bool {
        let (lo, hi) = path::below_range(p);
        let below: Vec<String> = self.nodes.range(lo..hi).map(|(k, _)| k.clone()).collect();
        for k in below {
            self.nodes.remove(&k);
        }
        self.nodes.remove(p).is_some()
    }

    fn rename(&mut self, from: &str, to: &str) {
        let (lo, hi) = path::below_range(from);
        let mut moved: Vec<(String, Node)> = Vec::new();
        let keys: Vec<String> = std::iter::once(from.to_string()).chain(self.nodes.range(lo..hi).map(|(k, _)| k.clone())).collect();
        for k in keys {
            if let Some(n) = self.nodes.remove(&k) {
                moved.push((path::rebase(&k, from, to), n));
            }
        }
        self.nodes.extend(moved);
    }
}

#[async_trait]
impl LocalStore for MemStore {
    fn caps(&self) -> StoreCaps {
        StoreCaps { on_demand: self.on_demand, case_insensitive: self.case_insensitive }
    }

    fn root(&self) -> PathBuf {
        PathBuf::from("/memory")
    }

    async fn scan(&self, ignore: &IgnoreRules) -> io::Result<LocalTree> {
        Ok(self.lock().nodes.iter().filter(|(p, _)| !ignore.is_ignored(p)).map(|(p, n)| (p.clone(), n.entry())).collect())
    }

    async fn stat(&self, p: &str) -> io::Result<Option<LocalEntry>> {
        Ok(self.lock().nodes.get(p).map(Node::entry))
    }

    async fn create_dir(&self, p: &str) -> io::Result<LocalEntry> {
        let mut s = self.lock();
        if s.nodes.get(p).is_some_and(|n| n.kind == Kind::File) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a file is in the way"));
        }
        s.ensure_dirs(p);
        Ok(s.nodes[p].entry())
    }

    async fn staging_path(&self) -> io::Result<PathBuf> {
        let mut s = self.lock();
        s.staged += 1;
        Ok(self.scratch.join(format!("stage-{}", s.staged)))
    }

    async fn install(&self, staged: &Path, p: &str, mtime: i64) -> io::Result<LocalEntry> {
        let data = std::fs::read(staged)?;
        std::fs::remove_file(staged)?;
        let mut s = self.lock();
        if s.nodes.get(p).is_some_and(|n| n.kind == Kind::Folder) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a folder is in the way"));
        }
        s.ensure_dirs(path::parent(p));
        let file_id = match s.nodes.get(p) {
            Some(n) => n.file_id,
            None => s.fresh_id(),
        };
        let node = Node { kind: Kind::File, size: data.len() as u64, data, mtime_ns: mtime * 1_000_000_000, file_id, placeholder: false };
        let e = node.entry();
        s.nodes.insert(p.to_string(), node);
        Ok(e)
    }

    async fn source_path(&self, p: &str) -> io::Result<PathBuf> {
        let (data, n) = {
            let mut s = self.lock();
            let node = s.nodes.get(p).ok_or_else(|| not_found(p))?;
            if node.placeholder {
                return Err(io::Error::other("an online-only file has no local content"));
            }
            let data = node.data.clone();
            s.staged += 1;
            (data, s.staged)
        };
        let file = self.scratch.join(format!("src-{n}"));
        std::fs::write(&file, data)?;
        Ok(file)
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut s = self.lock();
        if !s.nodes.contains_key(from) {
            return Err(not_found(from));
        }
        if s.nodes.contains_key(to) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{to} exists")));
        }
        s.ensure_dirs(path::parent(to));
        s.rename(from, to);
        Ok(())
    }

    async fn trash(&self, p: &str) -> io::Result<()> {
        let mut s = self.lock();
        if !s.remove(p) {
            return Err(not_found(p));
        }
        s.trash.push(p.to_string());
        Ok(())
    }

    async fn remove(&self, p: &str) -> io::Result<()> {
        if self.lock().remove(p) { Ok(()) } else { Err(not_found(p)) }
    }

    async fn create_placeholder(&self, p: &str, item: &RemoteItem) -> io::Result<LocalEntry> {
        if !self.on_demand {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "this store has no online-only files"));
        }
        let mut s = self.lock();
        s.ensure_dirs(path::parent(p));
        let file_id = match s.nodes.get(p) {
            Some(n) => n.file_id,
            None => s.fresh_id(),
        };
        let node = Node { kind: Kind::File, data: Vec::new(), size: item.size, mtime_ns: item.mtime * 1_000_000_000, file_id, placeholder: true };
        let e = node.entry();
        s.nodes.insert(p.to_string(), node);
        Ok(e)
    }
}
