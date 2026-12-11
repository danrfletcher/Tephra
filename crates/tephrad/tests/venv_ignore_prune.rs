//! G5 / E8 / F1 / F4 through the real scan, rescan and startup catch-up
//! paths: `venv/` (no dot) is skipped like `.venv/` on a fresh scan, rows
//! of it indexed before the rule existed are pruned by `rescan` and by the
//! startup catch-up, `venv.md` and `myvenv/` are ordinary files,
//! `.obsidian/` and `.trash/` stay indexed, and no file on disk is ever
//! created, changed or removed by any of it.
//!
//! "Indexed before the rule existed" is real: the stale rows are written
//! straight into the cache, as an older build's scan wrote them, before
//! the registry under test ever sees the source. No mocks.

mod fixtures;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use fixtures::TempSource;
use tephra_cache::{Cache, NewFtsRow, NewUnit, SourceStatus};
use tephrad::registry::{BootOutcome, SourceRegistry};

const KEPT: [&str; 6] = [
    "real.md",
    "venv.md",
    "myvenv/a.md",
    "venv_tools/a.md",
    ".obsidian/app.json",
    ".trash/old.md",
];
const PRUNED: [&str; 4] = [
    "venv/lib/site.py",
    "venv/pyvenv.cfg",
    "nested/venv/note.md",
    "a/b/venv/lib/x.py",
];
/// What an older build had indexed under `venv/` and nothing else.
const STALE_VENV: [&str; 3] = ["venv/lib/pkg.py", "nested/venv/note.md", "venv/pyvenv.cfg"];

fn fixture() -> TempSource {
    let src = fixtures::empty_source();
    src.write("real.md", "# Real\n\nSee [[venv]] and #tag ^blk1\n");
    src.write("venv.md", "# venv notes\n");
    src.write("myvenv/a.md", "# a\n");
    src.write("venv_tools/a.md", "# tools\n");
    src.write(".obsidian/app.json", "{\"a\":1}\n");
    src.write(".trash/old.md", "# trashed\n");
    src.write("venv/lib/site.py", "print('site')\n");
    src.write("venv/lib/pkg.py", "VALUE = 2\n");
    src.write("venv/pyvenv.cfg", "home = /usr/bin\n");
    src.write("nested/venv/note.md", "# should be skipped\n");
    src.write("a/b/venv/lib/x.py", "x = 1\n");
    src
}

/// Every entry under `root` (directories too) with its length, mtime and
/// bytes: what F4 compares before and after.
type DiskState = BTreeMap<String, (bool, u64, Option<SystemTime>, Vec<u8>)>;

fn disk_state(root: &Path) -> DiskState {
    fn walk(root: &Path, dir: &Path, out: &mut DiskState) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            if meta.is_dir() {
                out.insert(rel, (true, 0, None, Vec::new()));
                walk(root, &path, out);
            } else {
                out.insert(
                    rel,
                    (
                        false,
                        meta.len(),
                        meta.modified().ok(),
                        fs::read(&path).unwrap(),
                    ),
                );
            }
        }
    }
    let mut out = DiskState::new();
    walk(root, root, &mut out);
    out
}

fn cached_paths(cache_path: &Path, source: &str) -> Vec<String> {
    let cache = Cache::open_read_only(cache_path).expect("open read-only");
    let id = cache.get_source(source).unwrap().expect("source").id;
    let mut paths: Vec<String> = cache
        .units_of_source(id)
        .unwrap()
        .into_iter()
        .map(|u| u.rel_path)
        .collect();
    paths.sort();
    paths
}

/// Registers `name` at `root` straight in the cache and writes `stale`
/// rows plus the real rows of every file the new rules keep, with a
/// finished scan: the cache an older daemon left behind.
fn seed_old_cache(cache_path: &Path, name: &str, root: &Path, stale: &[&str]) {
    let cache = Cache::open(cache_path).expect("open cache");
    let id = cache
        .register_source(name, root.to_str().unwrap(), SourceStatus::Active)
        .unwrap();
    for rel in KEPT.iter().chain(stale.iter()) {
        let meta = fs::metadata(root.join(rel)).ok();
        let kind = if rel.ends_with(".md") {
            "prose"
        } else if rel.ends_with(".py") {
            "code"
        } else {
            "text-other"
        };
        let unit_id = cache
            .insert_unit(&NewUnit {
                source_id: id,
                rel_path: rel,
                mtime: meta.as_ref().and_then(|m| {
                    m.modified()
                        .ok()?
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_secs() as i64)
                }),
                frontmatter_json: None,
                kind,
                size: meta.as_ref().map(|m| m.len() as i64),
                too_large: false,
                hash: None,
                inode: None,
                device: None,
            })
            .unwrap();
        // A cache that has indexed rows has their `^^` index rows too;
        // without them the next open would see an index that needs
        // backfilling and rebuild, flagging the source for a full rescan
        // instead of leaving the finished scan a catch-up compares with.
        cache
            .insert_fts_rows(
                unit_id,
                &[NewFtsRow {
                    kind: "paragraph",
                    line: Some(1),
                    text: rel,
                    ..Default::default()
                }],
            )
            .unwrap();
    }
    cache.mark_scan_started(id).unwrap();
    cache.mark_scan_finished(id).unwrap();
}

fn assert_venv_free(paths: &[String]) {
    for rel in PRUNED.iter().chain(STALE_VENV.iter()) {
        assert!(
            !paths.iter().any(|p| p == rel),
            "{rel} must not be indexed; got {paths:?}"
        );
    }
    assert!(
        !paths
            .iter()
            .any(|p| p.split('/').any(|c| c == "venv" || c == ".venv")),
        "no row may sit under a venv folder: {paths:?}"
    );
}

fn assert_kept(paths: &[String]) {
    for rel in KEPT {
        assert!(
            paths.iter().any(|p| p == rel),
            "{rel} must stay indexed (E8/F1); got {paths:?}"
        );
    }
}

#[test]
fn a_fresh_scan_skips_venv_at_any_depth_and_keeps_the_look_alikes() {
    let src = fixture();
    let before = disk_state(src.root());
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();

    let stats = registry
        .register_and_wait("fresh", src.root())
        .expect("register");

    let paths = cached_paths(&cache_path, "fresh");
    assert_venv_free(&paths);
    assert_kept(&paths);
    assert_eq!(
        paths.len(),
        KEPT.len(),
        "exactly the kept files, nothing else: {paths:?}"
    );
    // The walk pruned the folders: their files were never even seen.
    assert_eq!(stats.files_seen, KEPT.len());
    assert_eq!(disk_state(src.root()), before, "F4: disk unchanged");
}

#[test]
fn rescan_prunes_rows_indexed_under_venv_before_the_rule_existed() {
    let src = fixture();
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    seed_old_cache(&cache_path, "old", src.root(), &STALE_VENV);
    let stale_before = cached_paths(&cache_path, "old");
    for rel in STALE_VENV {
        assert!(stale_before.iter().any(|p| p == rel), "seed {rel}");
    }
    let before = disk_state(src.root());

    let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
    let stats = registry.rescan("old").expect("rescan");

    let paths = cached_paths(&cache_path, "old");
    assert_venv_free(&paths);
    assert_kept(&paths);
    assert_eq!(paths.len(), KEPT.len(), "{paths:?}");
    assert_eq!(stats.files_seen, KEPT.len());
    assert_eq!(disk_state(src.root()), before, "F4: disk unchanged");
    // The stale rows' children went with them.
    let cache = Cache::open_read_only(&cache_path).unwrap();
    let orphans: i64 = cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM links WHERE from_unit_id NOT IN (SELECT id FROM units)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphans, 0);
}

#[test]
fn startup_catch_up_prunes_rows_indexed_under_venv_before_the_rule_existed() {
    let src = fixture();
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    seed_old_cache(&cache_path, "old", src.root(), &STALE_VENV);
    let before = disk_state(src.root());

    let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
    let outcomes = registry.start_all(|| false);

    let outcome = outcomes
        .iter()
        .find(|(n, _)| n == "old")
        .map(|(_, o)| o)
        .expect("the source was started");
    assert!(
        matches!(outcome, BootOutcome::CaughtUp { .. }),
        "expected a catch-up, got {outcome:?}"
    );
    let paths = cached_paths(&cache_path, "old");
    assert_venv_free(&paths);
    assert_kept(&paths);
    assert_eq!(paths.len(), KEPT.len(), "{paths:?}");
    drop(registry);
    assert_eq!(disk_state(src.root()), before, "F4: disk unchanged");
}

#[test]
fn tombstoning_and_batch_deleting_a_scanned_source_leaves_its_files_alone() {
    let src = fixture();
    let before = disk_state(src.root());
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
    registry
        .register_and_wait("gone", src.root())
        .expect("register");
    drop(registry);

    let cache = Cache::open(&cache_path).unwrap();
    let id = cache.tombstone_source("gone").unwrap().expect("tombstoned");
    while cache.delete_source_batch(id, 2).unwrap() > 0 {}
    assert!(cache.finalize_tombstoned_source(id).unwrap());

    assert!(cache.list_sources().unwrap().is_empty());
    assert_eq!(disk_state(src.root()), before, "F4: disk unchanged");
}
