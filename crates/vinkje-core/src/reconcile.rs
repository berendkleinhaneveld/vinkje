//! The reconciler: a pure function from three trees to a plan.
//!
//! It compares the local tree, the remote tree, and the tree as it was when
//! each item was last in sync. Because the third tree says what both sides
//! started from, the reconciler never has to guess which side changed. It
//! does no I/O, so every rule here is tested directly.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use vinkje_backend::{Kind, RemoteId, RemoteItem};

use crate::db::SyncedEntry;
use crate::path;
use crate::store::{LocalEntry, LocalTree};

pub struct Inputs<'a> {
    pub local: &'a LocalTree,
    pub remote: &'a BTreeMap<String, RemoteItem>,
    pub synced: &'a BTreeMap<String, SyncedEntry>,
    /// Remote paths the user deselected. Nothing at or below them syncs.
    pub excluded: &'a BTreeSet<String>,
    /// Paths the user wants kept on this device, on stores with
    /// online-only files.
    pub pins: &'a BTreeSet<String>,
    /// New remote files become online-only instead of being downloaded.
    pub on_demand: bool,
    /// Names that differ only in case cannot coexist on one of the sides.
    pub fold_case: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// The item moved on the server: move it here too.
    MoveLocal { from: String, to: String },
    /// The item moved here: move it on the server too.
    MoveRemote { from: String, to: String, item: RemoteItem },
    CreateLocalDir { path: String, remote: RemoteItem },
    CreateRemoteDir { path: String },
    /// Fetch the remote file. `expect` is the local state the decision was
    /// based on: `None` means nothing may be there.
    Download { path: String, remote: RemoteItem, expect: Option<LocalEntry> },
    /// Show the remote file as online-only, or refresh what is shown.
    Placeholder { path: String, remote: RemoteItem, expect: Option<LocalEntry> },
    /// Send the local file. `replace` is the remote item the decision was
    /// based on: `None` means nothing may be there.
    Upload { path: String, local: LocalEntry, replace: Option<RemoteItem> },
    /// Move the local item, with everything below it, to the trash.
    DeleteLocal { path: String, expect: LocalEntry },
    /// Delete the remote item, with everything below it.
    DeleteRemote { path: String, remote: RemoteItem },
    /// Both sides have something new here. The executor keeps both, unless
    /// the two turn out to be the same bytes.
    Conflict { path: String, local: LocalEntry, remote: Option<RemoteItem> },
    /// Both sides already agree: only the record is missing or outdated.
    Record { path: String, local: LocalEntry, remote: RemoteItem },
    /// The item is gone from both sides: drop the record.
    Forget { path: String },
    /// A local folder sits where a deselected remote folder would be. It is
    /// renamed so that nothing is merged silently.
    SetAside { path: String },
    /// Something that cannot sync until the user does something about it.
    Problem { path: String, message: String },
}

impl Op {
    pub fn path(&self) -> &str {
        match self {
            Op::MoveLocal { to, .. } | Op::MoveRemote { to, .. } => to,
            Op::CreateLocalDir { path, .. }
            | Op::CreateRemoteDir { path }
            | Op::Download { path, .. }
            | Op::Placeholder { path, .. }
            | Op::Upload { path, .. }
            | Op::DeleteLocal { path, .. }
            | Op::DeleteRemote { path, .. }
            | Op::Conflict { path, .. }
            | Op::Record { path, .. }
            | Op::Forget { path }
            | Op::SetAside { path }
            | Op::Problem { path, .. } => path,
        }
    }
}

/// Whether `path`, or a folder above it, is in `set`.
pub fn covered(set: &BTreeSet<String>, path: &str) -> bool {
    if set.is_empty() {
        return false;
    }
    set.contains(path) || path::ancestors(path).any(|a| set.contains(a))
}

fn local_changed(s: &SyncedEntry, l: &LocalEntry) -> bool {
    if l.kind != s.kind {
        return true;
    }
    if l.kind == Kind::Folder || l.placeholder {
        return false;
    }
    l.size != s.size || l.mtime_ns != s.mtime_ns
}

fn remote_changed(s: &SyncedEntry, r: &RemoteItem) -> bool {
    r.id != s.remote_id || r.kind != s.kind || (r.kind == Kind::File && r.rev != s.rev)
}

/// Finds siblings whose names differ only in case, keeps the first of each
/// group, and returns the paths of the others.
fn case_collisions<V>(tree: &BTreeMap<String, V>) -> Vec<String> {
    let mut seen: HashMap<String, &str> = HashMap::new();
    let mut losers = Vec::new();
    for p in tree.keys() {
        let key = p.to_lowercase();
        match seen.get(&key) {
            Some(first) if *first != p.as_str() => losers.push(p.clone()),
            _ => {
                seen.insert(key, p);
            }
        }
    }
    losers
}

pub fn reconcile(inp: &Inputs<'_>) -> Vec<Op> {
    let mut ops = Vec::new();
    // Paths left alone for this pass, with everything below them.
    let mut blocked: BTreeSet<String> = BTreeSet::new();

    if inp.fold_case {
        for (side, losers) in [("on the server", case_collisions(inp.remote)), ("on this device", case_collisions(inp.local))] {
            for p in losers {
                if covered(&blocked, &p) || covered(inp.excluded, &p) {
                    continue;
                }
                ops.push(Op::Problem {
                    path: p.clone(),
                    message: format!("Another item {side} has the same name apart from upper and lower case. Rename one of them."),
                });
                blocked.insert(p);
            }
        }
    }

    detect_remote_moves(inp, &mut ops, &mut blocked);
    detect_local_moves(inp, &mut ops, &mut blocked);

    let mut paths: BTreeSet<&str> = BTreeSet::new();
    paths.extend(inp.local.keys().map(String::as_str));
    paths.extend(inp.remote.keys().map(String::as_str));
    paths.extend(inp.synced.keys().map(String::as_str));

    for p in paths {
        if covered(&blocked, p) {
            continue;
        }
        if covered(inp.excluded, p) {
            // A deselected folder has no local presence. If the user made a
            // folder of that name, it must not be mistaken for the remote one.
            if inp.excluded.contains(p) && inp.local.contains_key(p) && !inp.synced.contains_key(p) {
                ops.push(Op::SetAside { path: p.to_string() });
            }
            continue;
        }
        let l = inp.local.get(p);
        let r = inp.remote.get(p);
        let s = inp.synced.get(p);
        decide(inp, p, l, r, s, &mut ops, &mut blocked);
    }
    ops
}

fn detect_remote_moves(inp: &Inputs<'_>, ops: &mut Vec<Op>, blocked: &mut BTreeSet<String>) {
    let by_id: HashMap<&RemoteId, &str> = inp.remote.iter().map(|(p, r)| (&r.id, p.as_str())).collect();
    for (p, s) in inp.synced {
        if covered(blocked, p) || covered(inp.excluded, p) {
            continue;
        }
        if inp.remote.get(p).is_some_and(|r| r.id == s.remote_id) {
            continue;
        }
        let Some(&to) = by_id.get(&s.remote_id) else { continue };
        if covered(blocked, to) || covered(inp.excluded, to) {
            continue;
        }
        let local_here = inp.local.get(p).is_some_and(|l| l.kind == s.kind);
        if !local_here || inp.local.contains_key(to) || inp.synced.contains_key(to) || path::is_under(to, p) {
            continue;
        }
        ops.push(Op::MoveLocal { from: p.clone(), to: to.to_string() });
        blocked.insert(p.clone());
        blocked.insert(to.to_string());
    }
}

fn detect_local_moves(inp: &Inputs<'_>, ops: &mut Vec<Op>, blocked: &mut BTreeSet<String>) {
    let mut by_file_id: HashMap<u64, &str> = HashMap::new();
    for (p, l) in inp.local {
        if l.file_id != 0 && !inp.synced.contains_key(p) {
            by_file_id.insert(l.file_id, p);
        }
    }
    if by_file_id.is_empty() {
        return;
    }
    for (p, s) in inp.synced {
        if s.file_id == 0 || inp.local.contains_key(p) || covered(blocked, p) || covered(inp.excluded, p) {
            continue;
        }
        let Some(&to) = by_file_id.get(&s.file_id) else { continue };
        let l = &inp.local[to];
        // An inode number can be reused by an unrelated new file, so a file
        // must also look exactly as it did when it was last in sync.
        let same_item = l.kind == s.kind && (l.kind == Kind::Folder || l.placeholder || (l.size == s.size && l.mtime_ns == s.mtime_ns));
        if !same_item || covered(blocked, to) || covered(inp.excluded, to) || path::is_under(to, p) {
            continue;
        }
        let Some(r) = inp.remote.get(p) else { continue };
        if r.id != s.remote_id || inp.remote.contains_key(to) {
            continue;
        }
        let parent = path::parent(to);
        let parent_ready = parent.is_empty() || inp.remote.get(parent).is_some_and(|f| f.kind == Kind::Folder);
        if parent_ready {
            ops.push(Op::MoveRemote { from: p.clone(), to: to.to_string(), item: r.clone() });
        }
        // Without its new parent on the server yet, the move waits for the
        // next pass. Either way nothing else touches these paths now.
        blocked.insert(p.clone());
        blocked.insert(to.to_string());
    }
}

fn pinned(inp: &Inputs<'_>, p: &str) -> bool {
    covered(inp.pins, p)
}

/// The op that brings a remote file here: online-only where the store and
/// the user's choices allow it, a download otherwise.
fn fetch(inp: &Inputs<'_>, p: &str, r: &RemoteItem, expect: Option<&LocalEntry>) -> Op {
    let online_only = inp.on_demand && !pinned(inp, p) && r.link.is_none() && expect.is_none_or(|l| l.placeholder);
    if online_only {
        Op::Placeholder { path: p.to_string(), remote: r.clone(), expect: expect.cloned() }
    } else {
        Op::Download { path: p.to_string(), remote: r.clone(), expect: expect.cloned() }
    }
}

fn decide(
    inp: &Inputs<'_>,
    p: &str,
    l: Option<&LocalEntry>,
    r: Option<&RemoteItem>,
    s: Option<&SyncedEntry>,
    ops: &mut Vec<Op>,
    blocked: &mut BTreeSet<String>,
) {
    let path = || p.to_string();
    match (l, r, s) {
        (None, None, None) => {}
        (None, None, Some(_)) => ops.push(Op::Forget { path: path() }),

        // --- never synced ---
        (Some(l), None, None) => match l.kind {
            Kind::Folder => ops.push(Op::CreateRemoteDir { path: path() }),
            Kind::File => ops.push(Op::Upload { path: path(), local: l.clone(), replace: None }),
        },
        (None, Some(r), None) => match r.kind {
            Kind::Folder => ops.push(Op::CreateLocalDir { path: path(), remote: r.clone() }),
            Kind::File => ops.push(fetch(inp, p, r, None)),
        },
        (Some(l), Some(r), None) => {
            if l.kind == Kind::Folder && r.kind == Kind::Folder {
                ops.push(Op::Record { path: path(), local: l.clone(), remote: r.clone() });
            } else {
                ops.push(Op::Conflict { path: path(), local: l.clone(), remote: Some(r.clone()) });
                blocked.insert(path());
            }
        }

        // --- synced before, still on both sides ---
        (Some(l), Some(r), Some(s)) => {
            let lc = local_changed(s, l);
            let rc = remote_changed(s, r);
            match (lc, rc) {
                (false, false) => {
                    if l.kind == Kind::File {
                        if inp.on_demand && l.placeholder && pinned(inp, p) {
                            ops.push(Op::Download { path: path(), remote: r.clone(), expect: Some(l.clone()) });
                        } else if s.hydrated == l.placeholder {
                            // The system fetched or evicted the content itself.
                            ops.push(Op::Record { path: path(), local: l.clone(), remote: r.clone() });
                        }
                    }
                }
                (true, false) => {
                    if l.kind != r.kind {
                        // A file became a folder here, or the reverse. The
                        // old remote item goes, and the next pass sends the
                        // new one.
                        if kind_swap_is_clean(inp, p, s) {
                            ops.push(Op::DeleteRemote { path: path(), remote: r.clone() });
                        } else {
                            ops.push(Op::Conflict { path: path(), local: l.clone(), remote: Some(r.clone()) });
                        }
                        blocked.insert(path());
                    } else if r.link.is_some() {
                        // A link file has no content to send: put it back.
                        ops.push(Op::Download { path: path(), remote: r.clone(), expect: Some(l.clone()) });
                    } else {
                        ops.push(Op::Upload { path: path(), local: l.clone(), replace: Some(r.clone()) });
                    }
                }
                (false, true) => {
                    if l.kind != r.kind {
                        if l.kind == Kind::Folder && !local_subtree_clean(inp, p) {
                            ops.push(Op::Conflict { path: path(), local: l.clone(), remote: Some(r.clone()) });
                        } else {
                            ops.push(Op::DeleteLocal { path: path(), expect: l.clone() });
                        }
                        blocked.insert(path());
                    } else if l.kind == Kind::Folder {
                        // The folder was replaced by another one of the same
                        // name. The children sort themselves out.
                        ops.push(Op::Record { path: path(), local: l.clone(), remote: r.clone() });
                    } else {
                        ops.push(fetch(inp, p, r, Some(l)));
                    }
                }
                (true, true) => {
                    ops.push(Op::Conflict { path: path(), local: l.clone(), remote: Some(r.clone()) });
                    blocked.insert(path());
                }
            }
        }

        // --- synced before, gone from this device ---
        (None, Some(r), Some(s)) => {
            let rc = remote_changed(s, r);
            match r.kind {
                Kind::File => {
                    if rc {
                        // Deleted here, changed there: the change wins, so
                        // that nothing is lost.
                        ops.push(fetch(inp, p, r, None));
                    } else {
                        ops.push(Op::DeleteRemote { path: path(), remote: r.clone() });
                    }
                }
                Kind::Folder => {
                    if !rc && remote_subtree_clean(inp, p) {
                        ops.push(Op::DeleteRemote { path: path(), remote: r.clone() });
                        blocked.insert(path());
                    } else {
                        // Something below it is new on the server: the
                        // folder comes back, and the children are decided
                        // one by one.
                        ops.push(Op::CreateLocalDir { path: path(), remote: r.clone() });
                    }
                }
            }
        }

        // --- synced before, gone from the server ---
        (Some(l), None, Some(s)) => {
            let lc = local_changed(s, l);
            match l.kind {
                Kind::File => {
                    if lc && !l.placeholder {
                        // Deleted there, changed here: keep the change.
                        ops.push(Op::Upload { path: path(), local: l.clone(), replace: None });
                    } else {
                        ops.push(Op::DeleteLocal { path: path(), expect: l.clone() });
                    }
                }
                Kind::Folder => {
                    if !lc && local_subtree_clean(inp, p) {
                        ops.push(Op::DeleteLocal { path: path(), expect: l.clone() });
                        blocked.insert(path());
                    } else {
                        ops.push(Op::CreateRemoteDir { path: path() });
                    }
                }
            }
        }
    }
}

/// Every local item below `dir` is exactly as it was last synced, so the
/// folder can go to the trash without losing anything new.
fn local_subtree_clean(inp: &Inputs<'_>, dir: &str) -> bool {
    let (lo, hi) = path::below_range(dir);
    inp.local.range(lo..hi).all(|(p, l)| inp.synced.get(p).is_some_and(|s| !local_changed(s, l)) && !inp.remote.contains_key(p))
}

/// Every remote item below `dir` is exactly as it was last synced, so the
/// folder can be deleted on the server without losing anything new.
fn remote_subtree_clean(inp: &Inputs<'_>, dir: &str) -> bool {
    let (lo, hi) = path::below_range(dir);
    inp.remote.range(lo..hi).all(|(p, r)| inp.synced.get(p).is_some_and(|s| !remote_changed(s, r)))
}

/// A remote item may be replaced by a local item of the other kind when the
/// remote side has nothing the local side has not seen.
fn kind_swap_is_clean(inp: &Inputs<'_>, p: &str, s: &SyncedEntry) -> bool {
    match s.kind {
        Kind::File => true,
        Kind::Folder => remote_subtree_clean(inp, p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct World {
        local: LocalTree,
        remote: BTreeMap<String, RemoteItem>,
        synced: BTreeMap<String, SyncedEntry>,
        excluded: BTreeSet<String>,
        pins: BTreeSet<String>,
        on_demand: bool,
        fold_case: bool,
    }

    fn lfile(size: u64, mtime: i64, file_id: u64) -> LocalEntry {
        LocalEntry { kind: Kind::File, size, mtime_ns: mtime, file_id, placeholder: false }
    }
    fn ldir(file_id: u64) -> LocalEntry {
        LocalEntry { kind: Kind::Folder, size: 0, mtime_ns: 0, file_id, placeholder: false }
    }
    fn rfile(id: &str, rev: &str) -> RemoteItem {
        RemoteItem { id: RemoteId::new(id), parent: RemoteId::new("root"), name: String::new(), kind: Kind::File, size: 1, mtime: 1, rev: rev.into(), hash: None, link: None }
    }
    fn rdir(id: &str) -> RemoteItem {
        RemoteItem { kind: Kind::Folder, ..rfile(id, "") }
    }

    impl World {
        fn l(mut self, p: &str, e: LocalEntry) -> Self {
            self.local.insert(p.into(), e);
            self
        }
        fn r(mut self, p: &str, e: RemoteItem) -> Self {
            self.remote.insert(p.into(), e);
            self
        }
        /// Records `p` as synced with the given local and remote state.
        fn s(mut self, p: &str, l: &LocalEntry, r: &RemoteItem) -> Self {
            self.synced.insert(
                p.into(),
                SyncedEntry {
                    path: p.into(),
                    kind: r.kind,
                    remote_id: r.id.clone(),
                    rev: r.rev.clone(),
                    size: l.size,
                    mtime_ns: l.mtime_ns,
                    file_id: l.file_id,
                    hydrated: !l.placeholder,
                },
            );
            self
        }
        /// An item in sync on all three trees.
        fn insync(self, p: &str, l: LocalEntry, r: RemoteItem) -> Self {
            self.s(p, &l, &r).l(p, l).r(p, r)
        }
        fn run(&self) -> Vec<Op> {
            reconcile(&Inputs {
                local: &self.local,
                remote: &self.remote,
                synced: &self.synced,
                excluded: &self.excluded,
                pins: &self.pins,
                on_demand: self.on_demand,
                fold_case: self.fold_case,
            })
        }
    }

    fn w() -> World {
        World::default()
    }

    #[test]
    fn nothing_to_do_when_all_three_agree() {
        let ops = w().insync("a", ldir(1), rdir("A")).insync("a/f", lfile(1, 1, 2), rfile("F", "1")).run();
        assert!(ops.is_empty(), "{ops:?}");
    }

    #[test]
    fn new_items_travel_to_the_other_side() {
        let ops = w().l("new-dir", ldir(1)).l("new-dir/f", lfile(1, 1, 2)).r("there", rdir("T")).r("there/g", rfile("G", "1")).run();
        assert_eq!(
            ops,
            vec![
                Op::CreateRemoteDir { path: "new-dir".into() },
                Op::Upload { path: "new-dir/f".into(), local: lfile(1, 1, 2), replace: None },
                Op::CreateLocalDir { path: "there".into(), remote: rdir("T") },
                Op::Download { path: "there/g".into(), remote: rfile("G", "1"), expect: None },
            ]
        );
    }

    #[test]
    fn one_sided_edits_travel_and_two_sided_edits_conflict() {
        let base = || w().s("f", &lfile(1, 1, 2), &rfile("F", "1"));
        assert_eq!(
            base().l("f", lfile(2, 5, 2)).r("f", rfile("F", "1")).run(),
            vec![Op::Upload { path: "f".into(), local: lfile(2, 5, 2), replace: Some(rfile("F", "1")) }]
        );
        assert_eq!(
            base().l("f", lfile(1, 1, 2)).r("f", rfile("F", "2")).run(),
            vec![Op::Download { path: "f".into(), remote: rfile("F", "2"), expect: Some(lfile(1, 1, 2)) }]
        );
        assert_eq!(
            base().l("f", lfile(2, 5, 2)).r("f", rfile("F", "2")).run(),
            vec![Op::Conflict { path: "f".into(), local: lfile(2, 5, 2), remote: Some(rfile("F", "2")) }]
        );
    }

    #[test]
    fn a_delete_travels_but_never_beats_an_edit() {
        let base = || w().s("f", &lfile(1, 1, 2), &rfile("F", "1"));
        assert_eq!(base().r("f", rfile("F", "1")).run(), vec![Op::DeleteRemote { path: "f".into(), remote: rfile("F", "1") }]);
        assert_eq!(base().l("f", lfile(1, 1, 2)).run(), vec![Op::DeleteLocal { path: "f".into(), expect: lfile(1, 1, 2) }]);
        // Deleted here, edited there: the edit comes back.
        assert_eq!(base().r("f", rfile("F", "2")).run(), vec![Op::Download { path: "f".into(), remote: rfile("F", "2"), expect: None }]);
        // Deleted there, edited here: the edit goes up as a new file.
        assert_eq!(base().l("f", lfile(9, 9, 2)).run(), vec![Op::Upload { path: "f".into(), local: lfile(9, 9, 2), replace: None }]);
        assert_eq!(base().run(), vec![Op::Forget { path: "f".into() }]);
    }

    #[test]
    fn a_clean_folder_is_deleted_as_one_item() {
        let tree = || w().insync("d", ldir(1), rdir("D")).insync("d/f", lfile(1, 1, 2), rfile("F", "1")).insync("d/sub", ldir(3), rdir("S"));
        let mut gone_remote = tree();
        gone_remote.remote.clear();
        assert_eq!(gone_remote.run(), vec![Op::DeleteLocal { path: "d".into(), expect: ldir(1) }]);
        let mut gone_local = tree();
        gone_local.local.clear();
        assert_eq!(gone_local.run(), vec![Op::DeleteRemote { path: "d".into(), remote: rdir("D") }]);
    }

    #[test]
    fn a_folder_deleted_on_one_side_survives_new_work_on_the_other() {
        // The server deleted d, but a new local file sits inside it.
        let mut world = w().insync("d", ldir(1), rdir("D")).insync("d/f", lfile(1, 1, 2), rfile("F", "1")).l("d/new", lfile(4, 4, 9));
        world.remote.clear();
        assert_eq!(
            world.run(),
            vec![
                Op::CreateRemoteDir { path: "d".into() },
                Op::DeleteLocal { path: "d/f".into(), expect: lfile(1, 1, 2) },
                Op::Upload { path: "d/new".into(), local: lfile(4, 4, 9), replace: None },
            ]
        );
        // This device deleted d, but the server has a new file inside it.
        let mut world = w().insync("d", ldir(1), rdir("D")).insync("d/f", lfile(1, 1, 2), rfile("F", "1")).r("d/new", rfile("N", "1"));
        world.local.clear();
        assert_eq!(
            world.run(),
            vec![
                Op::CreateLocalDir { path: "d".into(), remote: rdir("D") },
                Op::DeleteRemote { path: "d/f".into(), remote: rfile("F", "1") },
                Op::Download { path: "d/new".into(), remote: rfile("N", "1"), expect: None },
            ]
        );
    }

    #[test]
    fn a_remote_move_becomes_one_local_move() {
        let mut world = w().insync("a", ldir(1), rdir("A")).insync("a/f", lfile(1, 1, 2), rfile("F", "1"));
        world.remote.clear();
        let world = world.r("b", rdir("A")).r("b/f", rfile("F", "1"));
        assert_eq!(world.run(), vec![Op::MoveLocal { from: "a".into(), to: "b".into() }]);
    }

    #[test]
    fn a_local_move_becomes_one_remote_move() {
        let mut world = w().insync("a", ldir(1), rdir("A")).insync("a/f", lfile(1, 1, 2), rfile("F", "1"));
        world.local.clear();
        let world = world.l("b", ldir(1)).l("b/f", lfile(1, 1, 2));
        assert_eq!(world.run(), vec![Op::MoveRemote { from: "a".into(), to: "b".into(), item: rdir("A") }]);
    }

    #[test]
    fn a_local_move_into_a_new_folder_waits_for_the_folder() {
        let mut world = w().insync("f", lfile(1, 1, 2), rfile("F", "1"));
        world.local.clear();
        let world = world.l("new", ldir(7)).l("new/f", lfile(1, 1, 2));
        // The folder is created now. The file is left alone, not deleted and
        // re-uploaded, and moves on the next pass.
        assert_eq!(world.run(), vec![Op::CreateRemoteDir { path: "new".into() }]);
    }

    #[test]
    fn a_reused_inode_is_not_a_move() {
        let mut world = w().insync("f", lfile(1, 1, 2), rfile("F", "1"));
        world.local.clear();
        let world = world.l("other", lfile(50, 99, 2));
        assert_eq!(
            world.run(),
            vec![
                Op::DeleteRemote { path: "f".into(), remote: rfile("F", "1") },
                Op::Upload { path: "other".into(), local: lfile(50, 99, 2), replace: None },
            ]
        );
    }

    #[test]
    fn unrecorded_twins_conflict_but_folders_merge() {
        let ops = w().l("d", ldir(1)).r("d", rdir("D")).l("d/f", lfile(1, 1, 2)).r("d/f", rfile("F", "1")).run();
        assert_eq!(
            ops,
            vec![
                Op::Record { path: "d".into(), local: ldir(1), remote: rdir("D") },
                Op::Conflict { path: "d/f".into(), local: lfile(1, 1, 2), remote: Some(rfile("F", "1")) },
            ]
        );
    }

    #[test]
    fn deselected_folders_are_invisible_and_a_local_namesake_is_set_aside() {
        let mut world = w().r("big", rdir("B")).r("big/f", rfile("F", "1")).r("keep", rdir("K"));
        world.excluded.insert("big".into());
        assert_eq!(world.run(), vec![Op::CreateLocalDir { path: "keep".into(), remote: rdir("K") }]);
        let world = world.l("big", ldir(5)).l("big/mine", lfile(1, 1, 6));
        assert_eq!(world.run()[0], Op::SetAside { path: "big".into() });
        assert_eq!(world.run().len(), 2);
    }

    #[test]
    fn on_demand_stores_get_placeholders_unless_pinned() {
        let mut world = w().r("f", rfile("F", "1")).r("keep", rdir("K")).r("keep/g", rfile("G", "1"));
        world.on_demand = true;
        world.pins.insert("keep".into());
        assert_eq!(
            world.run(),
            vec![
                Op::Placeholder { path: "f".into(), remote: rfile("F", "1"), expect: None },
                Op::CreateLocalDir { path: "keep".into(), remote: rdir("K") },
                Op::Download { path: "keep/g".into(), remote: rfile("G", "1"), expect: None },
            ]
        );
    }

    #[test]
    fn placeholders_follow_the_server_and_never_upload() {
        let ph = LocalEntry { placeholder: true, ..lfile(1, 1, 2) };
        let mut world = w().s("f", &ph, &rfile("F", "1")).l("f", ph.clone()).r("f", rfile("F", "2"));
        world.on_demand = true;
        assert_eq!(world.run(), vec![Op::Placeholder { path: "f".into(), remote: rfile("F", "2"), expect: Some(ph.clone()) }]);
        // Opened by the user, so the system fetched it: only the record changes.
        let mut world = w().s("f", &ph, &rfile("F", "1")).l("f", lfile(1, 1, 2)).r("f", rfile("F", "1"));
        world.on_demand = true;
        assert_eq!(world.run(), vec![Op::Record { path: "f".into(), local: lfile(1, 1, 2), remote: rfile("F", "1") }]);
        // Pinned afterwards: the content is fetched.
        let mut world = w().s("f", &ph, &rfile("F", "1")).l("f", ph.clone()).r("f", rfile("F", "1"));
        world.on_demand = true;
        world.pins.insert("f".into());
        assert_eq!(world.run(), vec![Op::Download { path: "f".into(), remote: rfile("F", "1"), expect: Some(ph) }]);
    }

    #[test]
    fn link_files_are_restored_instead_of_uploaded() {
        let link = RemoteItem { link: Some("https://docs.example/1".into()), ..rfile("F", "1") };
        let world = w().s("doc", &lfile(1, 1, 2), &link).l("doc", lfile(5, 5, 2)).r("doc", link.clone());
        assert_eq!(world.run(), vec![Op::Download { path: "doc".into(), remote: link, expect: Some(lfile(5, 5, 2)) }]);
    }

    #[test]
    fn names_that_differ_only_in_case_are_reported_not_merged() {
        let mut world = w().r("Report.pdf", rfile("A", "1")).r("report.pdf", rfile("B", "1"));
        world.fold_case = true;
        let ops = world.run();
        assert_eq!(ops.len(), 2);
        assert!(matches!(&ops[0], Op::Problem { path, .. } if path == "report.pdf"));
        assert_eq!(ops[1], Op::Download { path: "Report.pdf".into(), remote: rfile("A", "1"), expect: None });
    }

    #[test]
    fn a_file_turned_folder_replaces_the_remote_file() {
        let world = w().s("x", &lfile(1, 1, 2), &rfile("F", "1")).l("x", ldir(8)).l("x/inner", lfile(1, 1, 9)).r("x", rfile("F", "1"));
        assert_eq!(world.run(), vec![Op::DeleteRemote { path: "x".into(), remote: rfile("F", "1") }]);
    }
}
