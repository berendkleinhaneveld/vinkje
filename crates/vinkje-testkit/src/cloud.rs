//! The one in-memory tree behind all three mock servers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Debug)]
pub struct Node {
    pub id: u64,
    pub parent: u64,
    pub name: String,
    pub is_dir: bool,
    pub data: Vec<u8>,
    pub mtime: i64,
    /// Changes when the content changes. For a folder, when anything below
    /// it changes.
    pub rev: u64,
    /// A document without bytes, at this address.
    pub link: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub id: u64,
    pub deleted: bool,
    /// Where the item was when it was deleted or moved away.
    pub old_path: Option<String>,
}

pub const ROOT: u64 = 1;

pub struct Tree {
    pub nodes: BTreeMap<u64, Node>,
    pub log: Vec<LogEntry>,
    next_id: u64,
    next_rev: u64,
    pub clock: i64,
    /// Requests seen, for tests that count them.
    pub requests: u64,
    /// Answer this many coming requests with HTTP 503.
    pub fail_next: u32,
    /// The address the mock server listens on.
    pub base: String,
    /// Chunked and resumable uploads in progress.
    pub uploads: BTreeMap<String, Upload>,
    pub shares: BTreeMap<u64, String>,
    /// How many items a listing page holds.
    pub page_size: usize,
    /// How often the Nextcloud sign-in poll answers "not yet".
    pub login_polls: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Upload {
    pub chunks: BTreeMap<u32, Vec<u8>>,
    pub data: Vec<u8>,
    pub total: u64,
    pub meta: String,
    pub target: Option<u64>,
}

#[derive(Clone)]
pub struct Cloud(Arc<Mutex<Tree>>);

impl Default for Cloud {
    fn default() -> Self {
        Self::new()
    }
}

impl Cloud {
    pub fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(ROOT, Node { id: ROOT, parent: 0, name: String::new(), is_dir: true, data: vec![], mtime: 1_700_000_000, rev: 1, link: None });
        Cloud(Arc::new(Mutex::new(Tree {
            nodes,
            log: vec![],
            next_id: 100,
            next_rev: 1,
            clock: 1_700_000_000,
            requests: 0,
            fail_next: 0,
            base: String::new(),
            uploads: BTreeMap::new(),
            shares: BTreeMap::new(),
            page_size: 1000,
            login_polls: 1,
        })))
    }

    pub fn lock(&self) -> MutexGuard<'_, Tree> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    // --- what "someone else" does to the account ---

    pub fn put(&self, path: &str, data: &[u8]) -> u64 {
        let mut t = self.lock();
        let (dir, name) = split(path);
        let parent = t.ensure_dirs(dir);
        let clock = t.clock + 1;
        t.write(parent, name, data.to_vec(), clock)
    }

    pub fn put_link(&self, path: &str, url: &str) -> u64 {
        let mut t = self.lock();
        let (dir, name) = split(path);
        let parent = t.ensure_dirs(dir);
        let clock = t.clock + 1;
        let id = t.write(parent, name, vec![], clock);
        t.nodes.get_mut(&id).unwrap().link = Some(url.to_string());
        id
    }

    pub fn mkdir(&self, path: &str) -> u64 {
        self.lock().ensure_dirs(path)
    }

    pub fn remove(&self, path: &str) -> bool {
        let mut t = self.lock();
        match t.lookup(path) {
            Some(id) if id != ROOT => {
                t.remove(id);
                true
            }
            _ => false,
        }
    }

    pub fn rename(&self, from: &str, to: &str) -> bool {
        let mut t = self.lock();
        let Some(id) = t.lookup(from) else { return false };
        let (dir, name) = split(to);
        let parent = t.ensure_dirs(dir);
        t.mv(id, parent, name);
        true
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        let t = self.lock();
        let id = t.lookup(path)?;
        t.nodes.get(&id).filter(|n| !n.is_dir).map(|n| n.data.clone())
    }

    /// Every path with its content, `None` for folders.
    pub fn snapshot(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let t = self.lock();
        t.nodes.values().filter(|n| n.id != ROOT).map(|n| (t.path(n.id), if n.is_dir { None } else { Some(n.data.clone()) })).collect()
    }

    pub fn fail_next(&self, n: u32) {
        self.lock().fail_next = n;
    }

    pub fn requests(&self) -> u64 {
        self.lock().requests
    }
}

pub fn split(path: &str) -> (&str, &str) {
    let path = path.trim_matches('/');
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

impl Tree {
    pub fn child(&self, parent: u64, name: &str) -> Option<u64> {
        self.nodes.values().find(|n| n.parent == parent && n.name == name).map(|n| n.id)
    }

    pub fn child_nocase(&self, parent: u64, name: &str) -> Option<u64> {
        self.nodes.values().find(|n| n.parent == parent && n.name.to_lowercase() == name.to_lowercase()).map(|n| n.id)
    }

    pub fn children(&self, parent: u64) -> Vec<&Node> {
        let mut kids: Vec<&Node> = self.nodes.values().filter(|n| n.parent == parent).collect();
        kids.sort_by(|a, b| a.name.cmp(&b.name));
        kids
    }

    pub fn lookup(&self, path: &str) -> Option<u64> {
        let mut at = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = self.child(at, part)?;
        }
        Some(at)
    }

    /// Like [`lookup`](Self::lookup), ignoring case, as Dropbox does.
    pub fn lookup_nocase(&self, path: &str) -> Option<u64> {
        let mut at = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = self.child_nocase(at, part)?;
        }
        Some(at)
    }

    pub fn path(&self, id: u64) -> String {
        let mut parts = Vec::new();
        let mut at = id;
        while at != ROOT {
            let Some(n) = self.nodes.get(&at) else { break };
            parts.push(n.name.clone());
            at = n.parent;
        }
        parts.reverse();
        parts.join("/")
    }

    fn bump(&mut self, id: u64) {
        self.next_rev += 1;
        let rev = self.next_rev;
        let mut at = id;
        while let Some(n) = self.nodes.get_mut(&at) {
            if at == id || n.is_dir {
                n.rev = rev;
            }
            if at == ROOT {
                break;
            }
            at = n.parent;
        }
    }

    pub fn ensure_dirs(&mut self, path: &str) -> u64 {
        let mut at = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = match self.child(at, part) {
                Some(id) => id,
                None => self.mkdir(at, part),
            };
        }
        at
    }

    pub fn mkdir(&mut self, parent: u64, name: &str) -> u64 {
        self.next_id += 1;
        self.clock += 1;
        let id = self.next_id;
        self.nodes.insert(id, Node { id, parent, name: name.to_string(), is_dir: true, data: vec![], mtime: self.clock, rev: 0, link: None });
        self.bump(id);
        self.log.push(LogEntry { id, deleted: false, old_path: None });
        id
    }

    /// Creates or overwrites the file `name` in `parent`.
    pub fn write(&mut self, parent: u64, name: &str, data: Vec<u8>, mtime: i64) -> u64 {
        self.clock += 1;
        let id = match self.child(parent, name) {
            Some(id) => id,
            None => {
                self.next_id += 1;
                self.next_id
            }
        };
        self.nodes.insert(id, Node { id, parent, name: name.to_string(), is_dir: false, data, mtime, rev: 0, link: None });
        self.bump(id);
        self.log.push(LogEntry { id, deleted: false, old_path: None });
        id
    }

    pub fn remove(&mut self, id: u64) {
        let kids: Vec<u64> = self.nodes.values().filter(|n| n.parent == id).map(|n| n.id).collect();
        for k in kids {
            self.remove(k);
        }
        let path = self.path(id);
        if let Some(n) = self.nodes.get(&id) {
            let parent = n.parent;
            self.nodes.remove(&id);
            self.bump(parent);
            self.log.push(LogEntry { id, deleted: true, old_path: Some(path) });
        }
    }

    pub fn mv(&mut self, id: u64, parent: u64, name: &str) {
        let old_path = self.path(id);
        let old_parent = self.nodes[&id].parent;
        {
            let n = self.nodes.get_mut(&id).unwrap();
            n.parent = parent;
            n.name = name.to_string();
        }
        self.bump(old_parent);
        self.bump(parent);
        // Path-based feeds see a move as "gone there, appeared here", with
        // everything below it appearing again.
        self.log.push(LogEntry { id, deleted: true, old_path: Some(old_path) });
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            self.log.push(LogEntry { id: at, deleted: false, old_path: None });
            stack.extend(self.nodes.values().filter(|n| n.parent == at).map(|n| n.id));
        }
    }

    pub fn is_below(&self, id: u64, ancestor: u64) -> bool {
        let mut at = id;
        loop {
            if at == ancestor {
                return true;
            }
            match self.nodes.get(&at) {
                Some(n) if at != ROOT => at = n.parent,
                _ => return false,
            }
        }
    }

    pub fn used(&self) -> u64 {
        self.nodes.values().map(|n| n.data.len() as u64).sum()
    }
}
