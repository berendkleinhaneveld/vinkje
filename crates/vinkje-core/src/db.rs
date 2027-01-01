//! The state database: one SQLite file per account.
//!
//! It holds the remote tree as last reported by the service, the tree as it
//! was after the last successful sync of each item, the selective sync
//! choices, cursors, and the log the user sees as activity. Every operation
//! the engine finishes is committed here in one transaction, so a crash
//! leaves the database at most one step behind reality and the next run
//! reconciles again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, RwLock};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use vinkje_backend::{Change, ChangeSet, ContentHash, HashKind, Kind, RemoteId, RemoteIndex, RemoteItem};

use crate::path;

/// An item as it was on both sides when it was last in sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncedEntry {
    pub path: String,
    pub kind: Kind,
    pub remote_id: RemoteId,
    pub rev: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub file_id: u64,
    /// The content is on this machine. False for online-only files.
    pub hydrated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub id: i64,
    /// Seconds since the Unix epoch.
    pub time: i64,
    /// `downloaded`, `uploaded`, `deleted`, `moved`, `conflict`, and so on.
    pub kind: String,
    pub path: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub path: String,
    pub message: String,
    pub time: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRecord {
    pub id: i64,
    pub time: i64,
    /// The path both sides changed.
    pub path: String,
    /// Where this machine's version was kept.
    pub kept_as: String,
}

/// One entry of the change log the File Provider extension reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: i64,
    pub id: RemoteId,
    pub deleted: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database holds invalid data: {0}")]
    Corrupt(String),
}

type Result<T> = std::result::Result<T, DbError>;

pub struct Db {
    conn: Mutex<Connection>,
    excluded: RwLock<HashSet<RemoteId>>,
}

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE remote (
    id        TEXT PRIMARY KEY,
    parent    TEXT NOT NULL,
    name      TEXT NOT NULL,
    kind      INTEGER NOT NULL,
    size      INTEGER NOT NULL,
    mtime     INTEGER NOT NULL,
    rev       TEXT NOT NULL,
    hash_kind TEXT,
    hash_hex  TEXT,
    link      TEXT,
    gen       INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX remote_parent ON remote(parent);
CREATE TABLE synced (
    path      TEXT PRIMARY KEY,
    kind      INTEGER NOT NULL,
    remote_id TEXT NOT NULL,
    rev       TEXT NOT NULL,
    size      INTEGER NOT NULL,
    mtime_ns  INTEGER NOT NULL,
    file_id   INTEGER NOT NULL,
    hydrated  INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE activity (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    time INTEGER NOT NULL, kind TEXT NOT NULL, path TEXT NOT NULL, detail TEXT NOT NULL
);
CREATE TABLE problems (path TEXT PRIMARY KEY, message TEXT NOT NULL, time INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE conflicts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    time INTEGER NOT NULL, path TEXT NOT NULL, kept_as TEXT NOT NULL
);
CREATE TABLE remote_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL, deleted INTEGER NOT NULL
);
";

fn kind_to_int(k: Kind) -> i64 {
    match k {
        Kind::File => 0,
        Kind::Folder => 1,
    }
}

fn kind_from_int(i: i64) -> Kind {
    if i == 1 { Kind::Folder } else { Kind::File }
}

fn hash_kind_name(k: HashKind) -> &'static str {
    match k {
        HashKind::Md5 => "md5",
        HashKind::Sha1 => "sha1",
        HashKind::Sha256 => "sha256",
        HashKind::Dropbox => "dropbox",
    }
}

fn hash_kind_from(s: &str) -> Option<HashKind> {
    Some(match s {
        "md5" => HashKind::Md5,
        "sha1" => HashKind::Sha1,
        "sha256" => HashKind::Sha256,
        "dropbox" => HashKind::Dropbox,
        _ => return None,
    })
}

const REMOTE_COLS: &str = "id, parent, name, kind, size, mtime, rev, hash_kind, hash_hex, link";

fn remote_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteItem> {
    let hash_kind: Option<String> = row.get(7)?;
    let hash_hex: Option<String> = row.get(8)?;
    let hash = match (hash_kind.as_deref().and_then(hash_kind_from), hash_hex) {
        (Some(kind), Some(hex)) => Some(ContentHash { kind, hex }),
        _ => None,
    };
    Ok(RemoteItem {
        id: RemoteId(row.get(0)?),
        parent: RemoteId(row.get(1)?),
        name: row.get(2)?,
        kind: kind_from_int(row.get(3)?),
        size: row.get::<_, i64>(4)? as u64,
        mtime: row.get(5)?,
        rev: row.get(6)?,
        hash,
        link: row.get(9)?,
    })
}

fn synced_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncedEntry> {
    Ok(SyncedEntry {
        path: row.get(0)?,
        kind: kind_from_int(row.get(1)?),
        remote_id: RemoteId(row.get(2)?),
        rev: row.get(3)?,
        size: row.get::<_, i64>(4)? as u64,
        mtime_ns: row.get(5)?,
        file_id: row.get::<_, i64>(6)? as u64,
        hydrated: row.get::<_, i64>(7)? != 0,
    })
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn upsert_remote_tx(tx: &Connection, item: &RemoteItem, generation: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO remote (id, parent, name, kind, size, mtime, rev, hash_kind, hash_hex, link, gen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET parent=?2, name=?3, kind=?4, size=?5, mtime=?6, rev=?7,
             hash_kind=?8, hash_hex=?9, link=?10, gen=?11",
        params![
            item.id.0,
            item.parent.0,
            item.name,
            kind_to_int(item.kind),
            item.size as i64,
            item.mtime,
            item.rev,
            item.hash.as_ref().map(|h| hash_kind_name(h.kind)),
            item.hash.as_ref().map(|h| h.hex.as_str()),
            item.link,
            generation,
        ],
    )?;
    tx.execute("INSERT INTO remote_log (id, deleted) VALUES (?1, 0)", params![item.id.0])?;
    Ok(())
}

/// Removes an item and everything below it from the remote tree.
fn delete_remote_tx(tx: &Connection, id: &RemoteId) -> rusqlite::Result<()> {
    tx.execute(
        "WITH RECURSIVE sub(id) AS (
             SELECT ?1 UNION ALL SELECT r.id FROM remote r JOIN sub ON r.parent = sub.id)
         INSERT INTO remote_log (id, deleted) SELECT id, 1 FROM sub WHERE id IN (SELECT id FROM remote)",
        params![id.0],
    )?;
    tx.execute(
        "WITH RECURSIVE sub(id) AS (
             SELECT ?1 UNION ALL SELECT r.id FROM remote r JOIN sub ON r.parent = sub.id)
         DELETE FROM remote WHERE id IN (SELECT id FROM sub)",
        params![id.0],
    )?;
    Ok(())
}

fn meta_get_tx(tx: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    tx.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0)).optional()
}

fn meta_set_tx(tx: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    tx.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2", params![key, value])?;
    Ok(())
}

impl Db {
    pub fn open(file: &Path) -> Result<Self> {
        Self::init(Connection::open(file)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {
                conn.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"))?;
            }
            SCHEMA_VERSION => {}
            other => {
                return Err(DbError::Corrupt(format!(
                    "the state database is version {other}, and this Vinkje understands version {SCHEMA_VERSION}"
                )));
            }
        }
        let db = Db { conn: Mutex::new(conn), excluded: RwLock::new(HashSet::new()) };
        let excluded = db.load_id_set("excluded")?;
        *db.excluded.write().unwrap() = excluded;
        Ok(db)
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    // --- meta ---

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(meta_get_tx(&self.conn(), key)?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        Ok(meta_set_tx(&self.conn(), key, value)?)
    }

    pub fn clear_meta(&self, key: &str) -> Result<()> {
        self.conn().execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn root(&self) -> Result<Option<RemoteId>> {
        Ok(self.meta("root")?.map(RemoteId))
    }

    pub fn set_root(&self, id: &RemoteId) -> Result<()> {
        self.set_meta("root", &id.0)
    }

    pub fn cursor(&self) -> Result<Option<String>> {
        self.meta("cursor")
    }

    fn load_id_set(&self, key: &str) -> Result<HashSet<RemoteId>> {
        match self.meta(key)? {
            None => Ok(HashSet::new()),
            Some(json) => {
                let ids: Vec<String> = serde_json::from_str(&json).map_err(|e| DbError::Corrupt(format!("{key}: {e}")))?;
                Ok(ids.into_iter().map(RemoteId).collect())
            }
        }
    }

    fn save_id_set(&self, key: &str, ids: &HashSet<RemoteId>) -> Result<()> {
        let mut list: Vec<&str> = ids.iter().map(|i| i.as_str()).collect();
        list.sort_unstable();
        self.set_meta(key, &serde_json::to_string(&list).expect("strings serialise"))
    }

    // --- selective sync ---

    /// The folders, and files, the user chose not to have on this machine.
    pub fn excluded(&self) -> HashSet<RemoteId> {
        self.excluded.read().unwrap().clone()
    }

    pub fn set_excluded(&self, ids: HashSet<RemoteId>) -> Result<()> {
        self.save_id_set("excluded", &ids)?;
        *self.excluded.write().unwrap() = ids;
        Ok(())
    }

    /// New large top-level folders that wait for the user's yes.
    pub fn pending(&self) -> Result<HashSet<RemoteId>> {
        self.load_id_set("pending")
    }

    pub fn set_pending(&self, ids: &HashSet<RemoteId>) -> Result<()> {
        self.save_id_set("pending", ids)
    }

    /// Paths the user marked "always keep on this device".
    pub fn pins(&self) -> Result<BTreeSet<String>> {
        match self.meta("pins")? {
            None => Ok(BTreeSet::new()),
            Some(json) => serde_json::from_str(&json).map_err(|e| DbError::Corrupt(format!("pins: {e}"))),
        }
    }

    pub fn set_pins(&self, pins: &BTreeSet<String>) -> Result<()> {
        self.set_meta("pins", &serde_json::to_string(pins).expect("strings serialise"))
    }

    // --- the remote tree ---

    /// Applies one page of the change feed and stores its cursor, in one
    /// transaction.
    pub fn apply_changes(&self, set: &ChangeSet) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut generation: i64 = meta_get_tx(&tx, "gen")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        if set.reset {
            generation += 1;
            meta_set_tx(&tx, "gen", &generation.to_string())?;
            meta_set_tx(&tx, "listing", "1")?;
        }
        for change in &set.changes {
            match change {
                Change::Upsert(item) => upsert_remote_tx(&tx, item, generation)?,
                Change::Deleted(id) => delete_remote_tx(&tx, id)?,
            }
        }
        if !set.more && meta_get_tx(&tx, "listing")?.is_some() {
            // The complete listing has ended: what it did not mention is gone.
            tx.execute("INSERT INTO remote_log (id, deleted) SELECT id, 1 FROM remote WHERE gen < ?1", params![generation])?;
            tx.execute("DELETE FROM remote WHERE gen < ?1", params![generation])?;
            tx.execute("DELETE FROM meta WHERE key = 'listing'", [])?;
        }
        meta_set_tx(&tx, "cursor", &set.cursor)?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets the cursor, so the next pull lists everything afresh.
    pub fn reset_cursor(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM meta WHERE key IN ('cursor', 'listing')", [])?;
        Ok(())
    }

    pub fn upsert_remote(&self, item: &RemoteItem) -> Result<()> {
        let conn = self.conn();
        let generation: i64 = meta_get_tx(&conn, "gen")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok(upsert_remote_tx(&conn, item, generation)?)
    }

    pub fn remove_remote(&self, id: &RemoteId) -> Result<()> {
        Ok(delete_remote_tx(&self.conn(), id)?)
    }

    pub fn remote_get(&self, id: &RemoteId) -> Result<Option<RemoteItem>> {
        let conn = self.conn();
        Ok(conn
            .query_row(&format!("SELECT {REMOTE_COLS} FROM remote WHERE id = ?1"), params![id.0], remote_from_row)
            .optional()?)
    }

    pub fn remote_children(&self, parent: &RemoteId) -> Result<Vec<RemoteItem>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!("SELECT {REMOTE_COLS} FROM remote WHERE parent = ?1 ORDER BY name, id"))?;
        let rows = stmt.query_map(params![parent.0], remote_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remote_count(&self) -> Result<u64> {
        Ok(self.conn().query_row("SELECT count(*) FROM remote", [], |r| r.get::<_, i64>(0))? as u64)
    }

    /// The whole remote tree keyed by path. Items that cannot be reached
    /// from the root are left out. Where several items claim one path, as
    /// Google Drive allows, the one already synced there wins, then the
    /// oldest id, and the others are returned as duplicates.
    pub fn remote_tree(&self) -> Result<(BTreeMap<String, RemoteItem>, Vec<(String, RemoteItem)>)> {
        let Some(root) = self.root()? else { return Ok((BTreeMap::new(), Vec::new())) };
        let items: Vec<RemoteItem> = {
            let conn = self.conn();
            let mut stmt = conn.prepare(&format!("SELECT {REMOTE_COLS} FROM remote"))?;
            stmt.query_map([], remote_from_row)?.collect::<rusqlite::Result<_>>()?
        };
        let synced_ids: HashMap<String, RemoteId> = {
            let conn = self.conn();
            let mut stmt = conn.prepare("SELECT path, remote_id FROM synced")?;
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, RemoteId(r.get(1)?))))?.collect::<rusqlite::Result<_>>()?
        };
        let mut by_parent: HashMap<&RemoteId, Vec<&RemoteItem>> = HashMap::new();
        for it in &items {
            by_parent.entry(&it.parent).or_default().push(it);
        }
        let mut tree = BTreeMap::new();
        let mut duplicates = Vec::new();
        let mut stack: Vec<(&RemoteId, String)> = vec![(&root, String::new())];
        while let Some((folder, folder_path)) = stack.pop() {
            let Some(kids) = by_parent.get(folder) else { continue };
            let mut by_name: BTreeMap<&str, Vec<&RemoteItem>> = BTreeMap::new();
            for k in kids {
                by_name.entry(k.name.as_str()).or_default().push(k);
            }
            for (name, mut same) in by_name {
                let p = path::join(&folder_path, name);
                same.sort_by(|a, b| {
                    let a_synced = synced_ids.get(&p) == Some(&a.id);
                    let b_synced = synced_ids.get(&p) == Some(&b.id);
                    b_synced.cmp(&a_synced).then_with(|| a.id.cmp(&b.id))
                });
                let winner = same[0];
                for loser in &same[1..] {
                    duplicates.push((p.clone(), (*loser).clone()));
                }
                if winner.kind == Kind::Folder {
                    stack.push((&winner.id, p.clone()));
                }
                tree.insert(p, winner.clone());
            }
        }
        Ok((tree, duplicates))
    }

    // --- the synced tree ---

    pub fn synced_tree(&self) -> Result<BTreeMap<String, SyncedEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, kind, remote_id, rev, size, mtime_ns, file_id, hydrated FROM synced")?;
        let rows = stmt.query_map([], synced_from_row)?;
        let mut out = BTreeMap::new();
        for r in rows {
            let e = r?;
            out.insert(e.path.clone(), e);
        }
        Ok(out)
    }

    pub fn synced_get(&self, path: &str) -> Result<Option<SyncedEntry>> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT path, kind, remote_id, rev, size, mtime_ns, file_id, hydrated FROM synced WHERE path = ?1",
                params![path],
                synced_from_row,
            )
            .optional()?)
    }

    pub fn synced_count(&self) -> Result<u64> {
        Ok(self.conn().query_row("SELECT count(*) FROM synced", [], |r| r.get::<_, i64>(0))? as u64)
    }

    /// Whether anything at or below `path` has been synced.
    pub fn synced_any_under(&self, path: &str) -> Result<bool> {
        let (lo, hi) = path::below_range(path);
        let n: i64 = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM synced WHERE path = ?1 OR (path >= ?2 AND path < ?3))",
            params![path, lo, hi],
            |r| r.get(0),
        )?;
        Ok(n != 0)
    }

    /// Records an item as in sync, together with the remote item it matches.
    pub fn commit_synced(&self, entry: &SyncedEntry, remote: Option<&RemoteItem>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(item) = remote {
            let generation: i64 = meta_get_tx(&tx, "gen")?.and_then(|v| v.parse().ok()).unwrap_or(0);
            upsert_remote_tx(&tx, item, generation)?;
        }
        tx.execute(
            "INSERT INTO synced (path, kind, remote_id, rev, size, mtime_ns, file_id, hydrated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET kind=?2, remote_id=?3, rev=?4, size=?5, mtime_ns=?6, file_id=?7, hydrated=?8",
            params![
                entry.path,
                kind_to_int(entry.kind),
                entry.remote_id.0,
                entry.rev,
                entry.size as i64,
                entry.mtime_ns,
                entry.file_id as i64,
                entry.hydrated as i64
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets the synced state of `path` and everything below it. With
    /// `remote`, that item and everything below it leaves the remote tree
    /// in the same transaction.
    pub fn forget_synced(&self, path: &str, remote: Option<&RemoteId>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let (lo, hi) = path::below_range(path);
        tx.execute("DELETE FROM synced WHERE path = ?1 OR (path >= ?2 AND path < ?3)", params![path, lo, hi])?;
        if let Some(id) = remote {
            delete_remote_tx(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Moves the synced state of `from`, and everything below it, to `to`.
    /// With `remote`, the moved remote item is stored in the same
    /// transaction.
    pub fn move_synced(&self, from: &str, to: &str, remote: Option<&RemoteItem>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let (lo, hi) = path::below_range(from);
        // Anything recorded at the target is stale by definition.
        let (tlo, thi) = path::below_range(to);
        tx.execute("DELETE FROM synced WHERE path = ?1 OR (path >= ?2 AND path < ?3)", params![to, tlo, thi])?;
        tx.execute(
            "UPDATE synced SET path = ?2 || substr(path, length(?1) + 1) WHERE path = ?1 OR (path >= ?3 AND path < ?4)",
            params![from, to, lo, hi],
        )?;
        if let Some(item) = remote {
            let generation: i64 = meta_get_tx(&tx, "gen")?.and_then(|v| v.parse().ok()).unwrap_or(0);
            upsert_remote_tx(&tx, item, generation)?;
            tx.execute("UPDATE synced SET rev = ?2 WHERE path = ?1", params![to, item.rev])?;
        }
        tx.commit()?;
        Ok(())
    }

    // --- activity, problems, conflicts ---

    pub fn add_activity(&self, kind: &str, path: &str, detail: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("INSERT INTO activity (time, kind, path, detail) VALUES (?1, ?2, ?3, ?4)", params![now(), kind, path, detail])?;
        // Keep the log bounded.
        conn.execute("DELETE FROM activity WHERE id <= (SELECT max(id) FROM activity) - 5000", [])?;
        Ok(())
    }

    /// The most recent activity, newest first.
    pub fn activity(&self, limit: u32) -> Result<Vec<Activity>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, time, kind, path, detail FROM activity ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(Activity { id: r.get(0)?, time: r.get(1)?, kind: r.get(2)?, path: r.get(3)?, detail: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces the list of things that could not be synced.
    pub fn set_problems(&self, problems: &[(String, String)]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM problems", [])?;
        let t = now();
        for (path, message) in problems {
            tx.execute("INSERT OR REPLACE INTO problems (path, message, time) VALUES (?1, ?2, ?3)", params![path, message, t])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn problems(&self) -> Result<Vec<Problem>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, message, time FROM problems ORDER BY path")?;
        let rows = stmt.query_map([], |r| Ok(Problem { path: r.get(0)?, message: r.get(1)?, time: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_conflict(&self, path: &str, kept_as: &str) -> Result<()> {
        self.conn().execute("INSERT INTO conflicts (time, path, kept_as) VALUES (?1, ?2, ?3)", params![now(), path, kept_as])?;
        Ok(())
    }

    pub fn conflicts(&self) -> Result<Vec<ConflictRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, time, path, kept_as FROM conflicts ORDER BY id DESC")?;
        let rows = stmt.query_map([], |r| Ok(ConflictRecord { id: r.get(0)?, time: r.get(1)?, path: r.get(2)?, kept_as: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn dismiss_conflict(&self, id: i64) -> Result<bool> {
        Ok(self.conn().execute("DELETE FROM conflicts WHERE id = ?1", params![id])? > 0)
    }

    // --- the change log for the File Provider extension ---

    pub fn log_head(&self) -> Result<i64> {
        Ok(self.conn().query_row("SELECT coalesce(max(seq), 0) FROM remote_log", [], |r| r.get(0))?)
    }

    /// Log entries after `seq`, oldest first, each id at most once with its
    /// latest state.
    pub fn log_since(&self, seq: i64, limit: u32) -> Result<Vec<LogEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT l.seq, l.id, l.deleted FROM remote_log l
             WHERE l.seq > ?1 AND l.seq = (SELECT max(seq) FROM remote_log WHERE id = l.id)
             ORDER BY l.seq LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![seq, limit], |r| {
            Ok(LogEntry { seq: r.get(0)?, id: RemoteId(r.get(1)?), deleted: r.get::<_, i64>(2)? != 0 })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The oldest sequence number still in the log, for telling a reader
    /// that its anchor is too old.
    pub fn log_floor(&self) -> Result<i64> {
        Ok(self.conn().query_row("SELECT coalesce(min(seq), 0) FROM remote_log", [], |r| r.get(0))?)
    }

    /// Adds a log entry for an item and everything below it, so that a
    /// reader of the log looks at them again. Used when the selection
    /// changes: the items did not change, but whether they show did.
    pub fn log_touch_subtree(&self, id: &RemoteId) -> Result<()> {
        self.conn().execute(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?1 UNION ALL SELECT r.id FROM remote r JOIN sub ON r.parent = sub.id)
             INSERT INTO remote_log (id, deleted) SELECT id, 0 FROM sub WHERE id IN (SELECT id FROM remote)",
            params![id.0],
        )?;
        Ok(())
    }

    pub fn trim_log(&self, keep: i64) -> Result<()> {
        self.conn().execute("DELETE FROM remote_log WHERE seq <= (SELECT max(seq) FROM remote_log) - ?1", params![keep])?;
        Ok(())
    }
}

impl RemoteIndex for Db {
    fn get(&self, id: &RemoteId) -> Option<RemoteItem> {
        self.remote_get(id).ok().flatten()
    }

    fn children(&self, parent: &RemoteId) -> Vec<RemoteItem> {
        self.remote_children(parent).unwrap_or_default()
    }

    fn path_of(&self, id: &RemoteId) -> Option<String> {
        let root = self.root().ok().flatten()?;
        let mut parts = Vec::new();
        let mut at = id.clone();
        // A bound on the depth guards against a cycle in bad data.
        for _ in 0..4096 {
            if at == root {
                parts.reverse();
                return Some(parts.join("/"));
            }
            let item = self.remote_get(&at).ok().flatten()?;
            parts.push(item.name);
            at = item.parent;
        }
        None
    }

    fn by_path(&self, path: &str, case_insensitive: bool) -> Option<RemoteItem> {
        let mut at = self.root().ok().flatten()?;
        let mut found = None;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let kids = self.remote_children(&at).ok()?;
            let hit = kids
                .iter()
                .find(|k| k.name == part)
                .or_else(|| if case_insensitive { kids.iter().find(|k| k.name.to_lowercase() == part.to_lowercase()) } else { None })?
                .clone();
            at = hit.id.clone();
            found = Some(hit);
        }
        found
    }

    fn skip_folder(&self, id: &RemoteId) -> bool {
        self.excluded.read().unwrap().contains(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, parent: &str, name: &str, kind: Kind) -> RemoteItem {
        RemoteItem { id: RemoteId::new(id), parent: RemoteId::new(parent), name: name.into(), kind, size: 3, mtime: 10, rev: "1".into(), hash: None, link: None }
    }

    fn db() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.set_root(&RemoteId::new("root")).unwrap();
        db
    }

    #[test]
    fn changes_build_a_tree_and_deletes_take_the_subtree() {
        let db = db();
        db.apply_changes(&ChangeSet {
            changes: vec![
                Change::Upsert(item("a", "root", "Docs", Kind::Folder)),
                Change::Upsert(item("b", "a", "x.txt", Kind::File)),
                Change::Upsert(item("c", "a", "Sub", Kind::Folder)),
                Change::Upsert(item("d", "c", "y.txt", Kind::File)),
                Change::Upsert(item("orphan", "nowhere", "lost", Kind::File)),
            ],
            cursor: "1".into(),
            reset: true,
            more: false,
        })
        .unwrap();
        let (tree, dups) = db.remote_tree().unwrap();
        assert_eq!(tree.keys().cloned().collect::<Vec<_>>(), vec!["Docs", "Docs/Sub", "Docs/Sub/y.txt", "Docs/x.txt"]);
        assert!(dups.is_empty());
        assert_eq!(db.path_of(&RemoteId::new("d")).unwrap(), "Docs/Sub/y.txt");
        assert_eq!(db.by_path("docs/sub", true).unwrap().id.0, "c");
        assert!(db.by_path("docs/sub", false).is_none());
        assert_eq!(db.cursor().unwrap().unwrap(), "1");

        db.apply_changes(&ChangeSet { changes: vec![Change::Deleted(RemoteId::new("a"))], cursor: "2".into(), reset: false, more: false }).unwrap();
        assert_eq!(db.remote_count().unwrap(), 1, "only the orphan is left");
    }

    #[test]
    fn a_complete_listing_sweeps_what_it_did_not_mention() {
        let db = db();
        db.apply_changes(&ChangeSet {
            changes: vec![Change::Upsert(item("a", "root", "old", Kind::File)), Change::Upsert(item("b", "root", "stays", Kind::File))],
            cursor: "1".into(),
            reset: true,
            more: false,
        })
        .unwrap();
        // A new listing in two pages. Nothing is swept before the last page.
        db.apply_changes(&ChangeSet { changes: vec![Change::Upsert(item("b", "root", "stays", Kind::File))], cursor: "2".into(), reset: true, more: true })
            .unwrap();
        assert_eq!(db.remote_count().unwrap(), 2);
        db.apply_changes(&ChangeSet { changes: vec![Change::Upsert(item("c", "root", "new", Kind::File))], cursor: "3".into(), reset: false, more: false })
            .unwrap();
        let (tree, _) = db.remote_tree().unwrap();
        assert_eq!(tree.keys().cloned().collect::<Vec<_>>(), vec!["new", "stays"]);
    }

    #[test]
    fn duplicate_names_prefer_the_synced_item() {
        let db = db();
        db.upsert_remote(&item("1", "root", "same", Kind::File)).unwrap();
        db.upsert_remote(&item("2", "root", "same", Kind::File)).unwrap();
        let (tree, dups) = db.remote_tree().unwrap();
        assert_eq!(tree["same"].id.0, "1");
        assert_eq!(dups.len(), 1);
        db.commit_synced(
            &SyncedEntry { path: "same".into(), kind: Kind::File, remote_id: RemoteId::new("2"), rev: "1".into(), size: 3, mtime_ns: 0, file_id: 0, hydrated: true },
            None,
        )
        .unwrap();
        let (tree, _) = db.remote_tree().unwrap();
        assert_eq!(tree["same"].id.0, "2");
    }

    #[test]
    fn synced_entries_move_and_vanish_by_prefix() {
        let db = db();
        for p in ["a", "a/b", "a/b/c.txt", "a b", "ab"] {
            db.commit_synced(
                &SyncedEntry { path: p.into(), kind: Kind::File, remote_id: RemoteId::new(p), rev: "1".into(), size: 0, mtime_ns: 0, file_id: 0, hydrated: true },
                None,
            )
            .unwrap();
        }
        db.move_synced("a", "z/é", None).unwrap();
        let keys: Vec<String> = db.synced_tree().unwrap().into_keys().collect();
        assert_eq!(keys, vec!["a b", "ab", "z/é", "z/é/b", "z/é/b/c.txt"]);
        assert!(db.synced_any_under("z").unwrap());
        db.forget_synced("z/é", None).unwrap();
        let keys: Vec<String> = db.synced_tree().unwrap().into_keys().collect();
        assert_eq!(keys, vec!["a b", "ab"]);
        assert!(!db.synced_any_under("z").unwrap());
    }

    #[test]
    fn the_log_reports_each_id_once_with_its_latest_state() {
        let db = db();
        db.upsert_remote(&item("1", "root", "a", Kind::File)).unwrap();
        db.upsert_remote(&item("2", "root", "b", Kind::File)).unwrap();
        db.upsert_remote(&item("1", "root", "a2", Kind::File)).unwrap();
        db.remove_remote(&RemoteId::new("2")).unwrap();
        let log = db.log_since(0, 100).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].id.0.as_str(), log[0].deleted), ("1", false));
        assert_eq!((log[1].id.0.as_str(), log[1].deleted), ("2", true));
        assert_eq!(db.log_since(db.log_head().unwrap(), 100).unwrap().len(), 0);
    }

    #[test]
    fn selection_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.db");
        {
            let db = Db::open(&file).unwrap();
            db.set_excluded([RemoteId::new("x")].into_iter().collect()).unwrap();
        }
        let db = Db::open(&file).unwrap();
        assert!(db.skip_folder(&RemoteId::new("x")));
        assert!(!db.skip_folder(&RemoteId::new("y")));
    }
}
