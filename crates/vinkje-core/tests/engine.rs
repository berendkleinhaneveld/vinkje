//! The engine against an in-memory service and an in-memory local store.

use std::collections::BTreeMap;
use std::sync::Arc;

use vinkje_backend::fake::FakeBackend;
use vinkje_core::memstore::MemStore;
use vinkje_core::{Db, Engine, Error, Options, PathState, Selection};

struct Rig {
    remote: FakeBackend,
    local: MemStore,
    engine: Engine,
}

fn rig_with(remote: FakeBackend, local: MemStore, opts: Options) -> Rig {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let engine = Engine::new(db, Arc::new(remote.clone()), Arc::new(local.clone()), opts);
    Rig { remote, local, engine }
}

fn rig() -> Rig {
    rig_with(FakeBackend::new(), MemStore::new().unwrap(), Options { host: "test".into(), ..Options::default() })
}

impl Rig {
    async fn sync(&self) -> vinkje_core::PassReport {
        self.engine.sync_once().await.unwrap()
    }

    /// Syncs until a pass finds nothing to do, and checks both sides agree.
    async fn settle(&self) {
        for _ in 0..10 {
            if self.sync().await.changes() == 0 {
                assert_eq!(self.local.snapshot(), self.remote.snapshot(), "both sides must hold the same tree");
                return;
            }
        }
        panic!("the engine did not settle");
    }
}

fn tree(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<Vec<u8>>> {
    pairs.iter().map(|(p, d)| (p.to_string(), d.map(|s| s.as_bytes().to_vec()))).collect()
}

#[tokio::test]
async fn first_sync_merges_both_sides() {
    let r = rig();
    r.remote.put("Docs/a.txt", b"remote a");
    r.remote.mkdir("Empty");
    r.local.write("Photos/p.jpg", b"local p");
    let report = r.sync().await;
    assert_eq!((report.downloaded, report.uploaded), (1, 1));
    assert_eq!(
        r.local.snapshot(),
        tree(&[("Docs", None), ("Docs/a.txt", Some("remote a")), ("Empty", None), ("Photos", None), ("Photos/p.jpg", Some("local p"))])
    );
    r.settle().await;
    assert_eq!(r.engine.status("Docs/a.txt"), PathState::Synced);
    assert_eq!(r.engine.status(""), PathState::Synced);
    assert_eq!(r.engine.status("nope"), PathState::Unknown);
    assert_eq!(r.engine.status("Docs/.DS_Store"), PathState::Ignored);
}

#[tokio::test]
async fn edits_and_deletes_travel_both_ways() {
    let r = rig();
    r.remote.put("a.txt", b"1");
    r.local.write("b.txt", b"1");
    r.settle().await;

    r.remote.put("a.txt", b"22");
    r.local.write("b.txt", b"333");
    r.settle().await;
    assert_eq!(r.local.read("a.txt").unwrap(), b"22");
    assert_eq!(r.remote.read("b.txt").unwrap(), b"333");

    r.remote.remove("a.txt");
    r.local.delete("b.txt");
    let report = r.sync().await;
    assert_eq!((report.deleted_local, report.deleted_remote), (1, 1));
    assert_eq!(r.local.trashed(), vec!["a.txt"], "a remote delete goes to the trash, not away");
    assert!(r.local.snapshot().is_empty() && r.remote.snapshot().is_empty());
}

#[tokio::test]
async fn a_conflict_keeps_both_versions() {
    let r = rig();
    r.local.write("notes.txt", b"base");
    r.settle().await;
    r.local.write("notes.txt", b"mine");
    r.remote.put("notes.txt", b"theirs");
    r.settle().await;
    let snap = r.local.snapshot();
    assert_eq!(snap["notes.txt"].as_deref(), Some(&b"theirs"[..]));
    let copy = snap.keys().find(|k| k.starts_with("notes (conflict, test, ")).expect("a conflict copy");
    assert!(copy.ends_with(".txt"));
    assert_eq!(snap[copy].as_deref(), Some(&b"mine"[..]));
    assert_eq!(r.engine.db().conflicts().unwrap().len(), 1);
}

#[tokio::test]
async fn the_same_edit_on_both_sides_is_not_a_conflict() {
    let r = rig();
    r.local.write("same.txt", b"identical");
    r.remote.put("same.txt", b"identical");
    r.settle().await;
    assert_eq!(r.local.paths(), vec!["same.txt"]);
    assert!(r.engine.db().conflicts().unwrap().is_empty());
}

#[tokio::test]
async fn moves_are_moves_on_the_other_side() {
    let r = rig();
    r.local.write("a/deep/f.txt", b"payload");
    r.settle().await;
    let id_before = r.remote.item("a/deep/f.txt").unwrap().id;
    let ops_before = r.remote.op_count();

    assert!(r.local.mv("a", "b"));
    let report = r.sync().await;
    assert_eq!((report.moved, report.uploaded, report.deleted_remote), (1, 0, 0));
    assert_eq!(r.remote.item("b/deep/f.txt").unwrap().id, id_before, "the file kept its identity");
    assert!(r.remote.op_count() - ops_before <= 3, "one move, not a re-upload of the tree");

    assert!(r.remote.rename("b/deep", "c"));
    let report = r.sync().await;
    assert_eq!((report.moved, report.downloaded, report.deleted_local), (1, 0, 0));
    assert!(r.local.trashed().is_empty());
    r.settle().await;
    assert_eq!(r.local.read("c/f.txt").unwrap(), b"payload");
}

#[tokio::test]
async fn a_move_into_a_new_folder_takes_two_rounds_and_no_upload() {
    let r = rig();
    r.local.write("f.txt", b"payload");
    r.settle().await;
    let id = r.remote.item("f.txt").unwrap().id;
    assert!(r.local.mv("f.txt", "new/f.txt"));
    let report = r.sync().await;
    assert_eq!((report.moved, report.uploaded), (1, 0));
    assert_eq!(r.remote.item("new/f.txt").unwrap().id, id);
    r.settle().await;
}

#[tokio::test]
async fn a_folder_deleted_remotely_keeps_new_local_work() {
    let r = rig();
    r.local.write("proj/old.txt", b"old");
    r.settle().await;
    r.remote.remove("proj");
    r.local.write("proj/new.txt", b"new");
    r.settle().await;
    assert_eq!(r.local.snapshot(), tree(&[("proj", None), ("proj/new.txt", Some("new"))]));
}

#[tokio::test]
async fn a_mass_delete_waits_for_confirmation() {
    let r = rig();
    for i in 0..30 {
        r.local.write(&format!("f{i:02}.txt"), b"x");
    }
    r.settle().await;
    for p in r.local.paths() {
        r.local.delete(&p);
    }
    let report = r.sync().await;
    assert_eq!(report.deletes_waiting, 30);
    assert_eq!(report.deleted_remote, 0);
    assert_eq!(r.remote.snapshot().len(), 30, "nothing was deleted on the server");
    assert_eq!(r.engine.deletes_waiting(), 30);

    r.engine.confirm_deletes();
    let report = r.sync().await;
    assert_eq!(report.deleted_remote, 30);
    assert!(r.remote.snapshot().is_empty());
}

#[tokio::test]
async fn deselecting_removes_the_local_copy_and_nothing_on_the_server() {
    let r = rig();
    r.remote.put("Big/video.mp4", b"vvvv");
    r.remote.put("Big/Sub/x.bin", b"xx");
    r.remote.put("Small/doc.txt", b"d");
    r.settle().await;

    r.engine.set_selected("Big", false).await.unwrap();
    assert_eq!(r.local.snapshot(), tree(&[("Small", None), ("Small/doc.txt", Some("d"))]));
    assert!(r.local.trashed().is_empty(), "deselected content is removed, not trashed");
    let report = r.sync().await;
    assert_eq!(report.changes(), 0);
    assert_eq!(r.remote.snapshot().len(), 6, "the server still has everything");
    assert_eq!(r.engine.status("Big/video.mp4"), PathState::Excluded);

    let top = r.engine.tree("").await.unwrap();
    assert_eq!(top.iter().map(|n| (n.name.as_str(), n.selection.clone(), n.size)).collect::<Vec<_>>(), vec![
        ("Big", Selection::Excluded, 6),
        ("Small", Selection::Included, 1)
    ]);

    // Select only Big/Sub: Big becomes partial, and the video stays away.
    r.engine.set_selected("Big/Sub", true).await.unwrap();
    r.sync().await;
    assert_eq!(r.local.read("Big/Sub/x.bin").unwrap(), b"xx");
    assert!(!r.local.exists("Big/video.mp4"));
    let top = r.engine.tree("").await.unwrap();
    assert_eq!(top[0].selection, Selection::Partial);
    let big = r.engine.tree("Big").await.unwrap();
    assert_eq!(big.iter().map(|n| (n.name.as_str(), n.selection.clone())).collect::<Vec<_>>(), vec![
        ("Sub", Selection::Included),
        ("video.mp4", Selection::Excluded)
    ]);

    r.engine.set_selected("Big", true).await.unwrap();
    r.settle().await;
}

#[tokio::test]
async fn deselecting_refuses_while_something_is_not_uploaded() {
    let r = rig();
    r.remote.put("Work/a.txt", b"a");
    r.settle().await;
    r.local.write("Work/draft.txt", b"not uploaded yet");
    let err = r.engine.set_selected("Work", false).await.unwrap_err();
    assert!(matches!(err, Error::Refused(ref m) if m.contains("Work/draft.txt")), "{err}");
    assert!(r.local.exists("Work/a.txt"));
}

#[tokio::test]
async fn a_local_folder_named_like_a_deselected_one_is_set_aside() {
    let r = rig();
    r.remote.put("Archive/old.txt", b"o");
    r.settle().await;
    r.engine.set_selected("Archive", false).await.unwrap();
    r.local.write("Archive/mine.txt", b"m");
    r.sync().await;
    r.sync().await;
    assert!(!r.local.exists("Archive"));
    let aside = r.local.paths().into_iter().find(|p| p.starts_with("Archive (conflict")).unwrap();
    assert!(r.remote.read(&format!("{aside}/mine.txt")).is_some(), "the renamed folder syncs as a new one");
    assert_eq!(r.remote.read("Archive/old.txt").unwrap(), b"o");
}

#[tokio::test]
async fn a_big_new_folder_waits_for_a_choice() {
    let r = rig_with(FakeBackend::new(), MemStore::new().unwrap(), Options { big_folder_bytes: Some(10), ..Options::default() });
    r.remote.put("Existing/huge.bin", &[0u8; 100]);
    r.settle().await;
    assert!(r.local.exists("Existing/huge.bin"), "what is there at setup is not held back");

    r.remote.put("Shared with you/huge.bin", &[0u8; 100]);
    r.remote.put("Tiny/t.txt", b"t");
    r.sync().await;
    assert!(r.local.exists("Tiny/t.txt"));
    assert!(!r.local.exists("Shared with you"));
    let top = r.engine.tree("").await.unwrap();
    assert_eq!(top.iter().find(|n| n.name == "Shared with you").unwrap().selection, Selection::Waiting);
    r.engine.answer_waiting("Shared with you", true).await.unwrap();
    r.settle().await;
}

#[tokio::test]
async fn online_only_files_are_fetched_pinned_and_freed() {
    let r = rig_with(FakeBackend::new(), MemStore::new().unwrap().on_demand(true), Options::default());
    r.remote.put("Docs/big.bin", b"0123456789");
    r.remote.put("Docs/other.bin", b"abc");
    r.sync().await;
    assert!(r.local.is_placeholder("Docs/big.bin"));
    assert_eq!(r.engine.status("Docs/big.bin"), PathState::OnlineOnly);
    assert_eq!(r.engine.transferred().0, 0, "nothing was downloaded");

    // The server changes an online-only file: the placeholder follows.
    r.remote.put("Docs/big.bin", b"0123456789ab");
    r.sync().await;
    assert!(r.local.is_placeholder("Docs/big.bin"));

    r.engine.pin("Docs").await.unwrap();
    r.sync().await;
    assert_eq!(r.local.read("Docs/big.bin").unwrap(), b"0123456789ab");
    assert_eq!(r.engine.status("Docs/big.bin"), PathState::Synced);

    // A local edit to a fetched file is uploaded like anywhere else.
    r.local.write("Docs/other.bin", b"edited");
    r.sync().await;
    assert_eq!(r.remote.read("Docs/other.bin").unwrap(), b"edited");

    assert_eq!(r.engine.free("Docs").await.unwrap(), 2);
    assert!(r.local.is_placeholder("Docs/big.bin") && r.local.is_placeholder("Docs/other.bin"));
    assert_eq!(r.sync().await.changes(), 0, "freed files stay online-only");
    assert_eq!(r.remote.read("Docs/other.bin").unwrap(), b"edited", "freeing space deletes nothing");

    // Deleting a placeholder deletes the file on the server, as in Finder.
    r.local.delete("Docs/big.bin");
    r.sync().await;
    assert!(r.remote.read("Docs/big.bin").is_none());

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("fetched");
    r.engine.hydrate("Docs/other.bin", &dest).await.unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"edited");
}

#[tokio::test]
async fn documents_without_bytes_become_link_files() {
    let r = rig();
    r.remote.put_link("Plan.gdoc.html", "https://docs.example/d/1");
    r.sync().await;
    let html = String::from_utf8(r.local.read("Plan.gdoc.html").unwrap()).unwrap();
    assert!(html.contains("https://docs.example/d/1"));
    // Editing the link file does not upload anything: it is put back.
    r.local.write("Plan.gdoc.html", b"scribble");
    let report = r.sync().await;
    assert_eq!((report.uploaded, report.downloaded), (0, 1));
    assert!(r.remote.read("Plan.gdoc.html").unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_operation_is_retried_on_the_next_pass() {
    let r = rig();
    for i in 0..5 {
        r.local.write(&format!("f{i}.txt"), b"data");
    }
    // The listing succeeds, then two of the five uploads fail. The pass
    // plans again and sends the two that are missing.
    r.remote.fail_at(&[3, 5]);
    let report = r.sync().await;
    assert_eq!(report.uploaded, 5);
    assert_eq!(report.problems, 0);
    assert_eq!(r.remote.snapshot().len(), 5);
    assert_eq!(r.engine.status(""), PathState::Synced);
    assert!(r.engine.db().problems().unwrap().is_empty());
}

#[tokio::test]
async fn the_change_feed_is_read_page_by_page() {
    let r = rig_with(FakeBackend::new().page_size(3), MemStore::new().unwrap(), Options::default());
    r.settle().await;
    for i in 0..10 {
        r.remote.put(&format!("f{i}.txt"), b"x");
    }
    r.settle().await;
    assert_eq!(r.local.paths().len(), 10);
}

#[tokio::test]
async fn case_clashes_are_reported_and_the_rest_syncs() {
    let r = rig_with(FakeBackend::new(), MemStore::new().unwrap().case_insensitive(true), Options::default());
    r.remote.put("Report.pdf", b"A");
    r.remote.put("report.pdf", b"B");
    r.remote.put("other.txt", b"o");
    let report = r.sync().await;
    assert_eq!(report.problems, 1);
    assert_eq!(r.local.paths(), vec!["Report.pdf", "other.txt"]);
    assert_eq!(r.engine.db().problems().unwrap()[0].path, "report.pdf");
}

/// A small deterministic generator, so a failing seed can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const DIRS: &[&str] = &["", "a", "b", "a/x", "b/y", "c"];
const NAMES: &[&str] = &["one", "two", "three.txt", "four.bin"];

fn random_path(rng: &mut Rng) -> String {
    let dir = rng.pick(DIRS);
    let name = rng.pick(NAMES);
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn mutate_local(rng: &mut Rng, local: &MemStore, step: u64) {
    let p = random_path(rng);
    match rng.below(10) {
        0..=4 => {
            // Never write a file where a folder is, or below a file.
            if !local.paths().iter().any(|q| q.starts_with(&format!("{p}/"))) && parents_are_folders(&local.snapshot(), &p) {
                local.write(&p, format!("local {step}").as_bytes());
            }
        }
        5 | 6 => {
            local.delete(&p);
        }
        7 => {
            local.delete(rng.pick(&DIRS[1..]));
        }
        _ => {
            let to = random_path(rng);
            if parents_are_folders(&local.snapshot(), &to) {
                local.mv(&p, &to);
            }
        }
    }
}

fn mutate_remote(rng: &mut Rng, remote: &FakeBackend, step: u64) {
    let p = random_path(rng);
    let snap = remote.snapshot();
    match rng.below(10) {
        0..=4 => {
            if !snap.keys().any(|q| q.starts_with(&format!("{p}/"))) && parents_are_folders(&snap, &p) {
                remote.put(&p, format!("remote {step}").as_bytes());
            }
        }
        5 | 6 => {
            remote.remove(&p);
        }
        7 => {
            remote.remove(rng.pick(&DIRS[1..]));
        }
        _ => {
            let to = random_path(rng);
            if !snap.contains_key(&to) && snap.contains_key(&p) && parents_are_folders(&snap, &to) {
                remote.rename(&p, &to);
            }
        }
    }
}

fn parents_are_folders(snap: &BTreeMap<String, Option<Vec<u8>>>, p: &str) -> bool {
    vinkje_core::path::ancestors(p).all(|a| !matches!(snap.get(a), Some(Some(_))))
}

/// Random edits on both sides, with failures injected into the service,
/// must always end with both sides holding the same tree. The run must
/// also have met conflicts and moves, or it proves too little.
#[tokio::test]
async fn random_edits_on_both_sides_always_converge() {
    let (mut conflicts, mut moves) = (0, 0);
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let r = rig_with(FakeBackend::new(), MemStore::new().unwrap(), Options { mass_delete_min: 100_000, host: "t".into(), ..Options::default() });
        for round in 0..12u64 {
            for i in 0..rng.below(5) {
                mutate_local(&mut rng, &r.local, round * 100 + i);
            }
            for i in 0..rng.below(5) {
                mutate_remote(&mut rng, &r.remote, round * 100 + i);
            }
            if rng.below(3) == 0 {
                // Break some of the coming service calls. A pass may fail
                // as a whole or in part. Either is fine.
                let n = 1 + rng.below(6);
                r.remote.fail_at(&[n, n + 2]);
                let _ = r.engine.sync_once().await;
            }
            if rng.below(2) == 0 {
                if let Ok(report) = r.engine.sync_once().await {
                    conflicts += report.conflicts;
                    moves += report.moved;
                }
            }
        }
        r.remote.fail_at(&[]);
        let mut settled = false;
        for _ in 0..12 {
            match r.engine.sync_once().await {
                Ok(report) if report.changes() == 0 && report.problems == 0 => {
                    settled = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(settled, "seed {seed}: the engine did not settle");
        assert_eq!(r.local.snapshot(), r.remote.snapshot(), "seed {seed}: the two sides differ");
    }
    assert!(conflicts > 10 && moves > 10, "the random run met {conflicts} conflicts and {moves} moves");
}
