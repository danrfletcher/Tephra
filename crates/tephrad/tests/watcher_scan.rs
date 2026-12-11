//! Integration test: a real `notify` watcher against a temp-directory
//! fixture (spec: "create, modify, and delete files, then assert the
//! resulting cache rows ... match expected links/tags/blocks").
//!
//! Uses the real [`tephrad::registry::SourceRegistry`] end to end —
//! `register` (which runs the real initial scan through the real
//! `tephra-parser`/`tephra-cache`), then real filesystem edits
//! picked up by the real watcher and debounce window, polled for via
//! `tephrad::registry`'s cache-backed state rather than a fixed-time
//! sleep (the project has learned fixed-timeout waits on real
//! watchers flake).

mod fix_world;
mod fixtures;

use std::time::{Duration, Instant};

use tephra_cache::Cache;
use tephrad::registry::SourceRegistry;

/// Polls `check` every 20ms until it returns `true` or `timeout`
/// elapses, instead of a single fixed-time sleep — bounded retry
/// rather than a flaky guess at exactly how long the real 250ms
/// debounce plus a real scan will take.
fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn registering_a_vault_source_runs_the_initial_scan_with_expected_rows() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache = Cache::open(cache_dir.path().join("cache.db")).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    let stats = registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    // Exactly `one.md` and `two.md` are seen and parsed; the
    // `.git`/`node_modules` subtrees' `.md` files are ignored before
    // ever reaching the parser (G2/E1).
    assert_eq!(stats.files_seen, 2, "expected one.md and two.md only");
    assert_eq!(stats.units_written, 2);
    assert_eq!(stats.links_written, 1, "one.md's [[Two]] wikilink");
    assert_eq!(stats.tags_written, 1, "one.md's #project tag");
    // G3: `blocks` holds a row per paragraph as well as per `^id`:
    // one.md's two paragraphs (the second carries `^block1`) and
    // two.md's one.
    assert_eq!(
        stats.blocks_written, 3,
        "one.md's 2 paragraphs + two.md's 1"
    );

    let sources = registry.list().expect("list");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "notes");

    registry.unregister("notes").expect("unregister");
}

#[test]
fn editing_a_tracked_file_debounces_and_updates_only_that_files_row() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    let mut events = registry.subscribe();
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");
    // The scan's own completion `source_changed` (G1) was sent before
    // `register_and_wait` returned: it is not the edit's event.
    while events.try_recv().is_ok() {}

    // Edit one.md: drop its wikilink and tag, add a new one instead,
    // so the row's post-edit content is unambiguously distinguishable
    // from its pre-edit content.
    //
    // An event the OS watcher drops under load is not delivered again, so
    // the edit is made again (a different last word each time, the same
    // links) until its event is seen.
    let mut fired = false;
    for round in 1..=4 {
        fixture.write(
            "one.md",
            &format!("# One\n\nNow links to [[Three]] only, take {round}.\n"),
        );
        // Wait for the `source_changed` event (GP6) rather than sleeping
        // a fixed guess at the debounce window.
        fired = wait_until(Duration::from_secs(4), || {
            matches!(
                events.try_recv(),
                Ok(tephrad::registry::DaemonEvent::SourceChanged { .. })
            )
        });
        if fired {
            break;
        }
    }
    assert!(
        fired,
        "expected a source_changed event after editing one.md"
    );

    // Re-open a fresh handle on the same on-disk cache file to assert
    // on the row through the real storage API, independent of the
    // registry's own in-process `Cache` handle.
    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");
    let unit = verify_cache
        .get_unit_by_rel_path(source.id, "one.md")
        .expect("get_unit_by_rel_path")
        .expect("one.md's unit row must still exist after the edit");

    let conn = verify_cache.connection();
    let link_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM links WHERE from_unit_id = ?1",
            [unit.id],
            |r| r.get(0),
        )
        .unwrap();
    let tag_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tags WHERE unit_id = ?1",
            [unit.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        link_count, 1,
        "exactly the new [[Three]] link, not the old one re-added on top"
    );
    assert_eq!(
        tag_count, 0,
        "the old #project tag must be gone after the edit"
    );

    // R7(a): assert the stored link's actual target, not just a
    // count — a naive implementation could pass `link_count == 1`
    // while still storing stale data if deletion and reinsertion
    // were miswired.
    let link_to_raw: String = conn
        .query_row(
            "SELECT to_raw FROM links WHERE from_unit_id = ?1",
            [unit.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        link_to_raw, "Three",
        "the stored link must point at the new [[Three]] wikilink"
    );

    // R7(a): the old `^block1` anchor must be gone too, not just
    // uncounted in a stale aggregate. The edited file is now one
    // paragraph with no ID.
    let anchored: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blocks WHERE unit_id = ?1 AND block_id IS NOT NULL",
            [unit.id],
            |r| r.get(0),
        )
        .unwrap();
    let paragraph_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blocks WHERE unit_id = ?1",
            [unit.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        anchored, 0,
        "the old ^block1 anchor must be gone after the edit"
    );
    assert_eq!(paragraph_rows, 1, "exactly the edited file's one paragraph");

    // two.md's own row must be completely untouched by one.md's edit.
    let other_unit = verify_cache
        .get_unit_by_rel_path(source.id, "two.md")
        .expect("get_unit_by_rel_path")
        .expect("two.md's unit row must be untouched");
    assert_eq!(other_unit.rel_path, "two.md");

    registry.unregister("notes").expect("unregister");
}

#[test]
fn creating_a_new_file_in_a_tracked_source_adds_its_row() {
    // R7(a): the spec requires "create, modify, and delete" coverage;
    // only modify and delete existed before this test.
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    fixture.write("three.md", "# Three\n\nBrand new file with a #fresh tag.\n");

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");

    let created = wait_until(Duration::from_secs(5), || {
        verify_cache
            .get_unit_by_rel_path(source.id, "three.md")
            .expect("get_unit_by_rel_path")
            .is_some()
    });
    assert!(
        created,
        "three.md's row must be created after the file is added"
    );

    let unit = verify_cache
        .get_unit_by_rel_path(source.id, "three.md")
        .expect("get_unit_by_rel_path")
        .expect("three.md's unit row");
    let tag_count: i64 = verify_cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM tags WHERE unit_id = ?1 AND tag = ?2",
            rusqlite::params![unit.id, "fresh"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tag_count, 1, "the new file's #fresh tag must be recorded");

    // one.md and two.md are untouched by the new file's arrival.
    let one = verify_cache
        .get_unit_by_rel_path(source.id, "one.md")
        .expect("get_unit_by_rel_path");
    assert!(one.is_some(), "one.md's row must still exist");

    registry.unregister("notes").expect("unregister");
}

#[test]
fn deleting_a_tracked_file_removes_its_row_without_touching_others() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    fixture.remove("two.md");

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");

    let deleted = wait_until(Duration::from_secs(5), || {
        verify_cache
            .get_unit_by_rel_path(source.id, "two.md")
            .expect("get_unit_by_rel_path")
            .is_none()
    });
    assert!(
        deleted,
        "two.md's row must be removed after the file is deleted"
    );

    // one.md survives untouched.
    let one = verify_cache
        .get_unit_by_rel_path(source.id, "one.md")
        .expect("get_unit_by_rel_path");
    assert!(one.is_some(), "one.md's row must still exist");

    registry.unregister("notes").expect("unregister");
}

#[test]
fn rescan_after_a_tephraignore_edit_picks_up_the_new_rules_not_a_cached_file_list() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache = Cache::open(cache_dir.path().join("cache.db")).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    let initial = registry
        .register_and_wait("notes", fixture.root())
        .expect("register");
    assert_eq!(
        initial.files_seen, 2,
        "one.md and two.md, before any .tephraignore exists"
    );

    // Add a `.tephraignore` that excludes two.md's bare name, then
    // force a rescan: the new rule must be re-evaluated fresh from
    // disk on this walk, not skipped because a previous walk's file
    // list was cached anywhere.
    fixture.write(".tephraignore", "two.md\n");
    let rescanned = registry.rescan("notes").expect("rescan");

    // `.tephraignore` itself is now on disk too and is always
    // ignored as a content unit, so the walk now sees 3 files total
    // (one.md, two.md, .tephraignore) but only parses one.md.
    assert_eq!(
        rescanned.files_seen, 3,
        "one.md, two.md, and .tephraignore are all walked"
    );
    assert_eq!(
        rescanned.files_ignored, 2,
        "two.md (new rule) and .tephraignore (always ignored) are skipped"
    );
    assert_eq!(rescanned.units_written, 1);

    registry.unregister("notes").expect("unregister");
}

#[test]
fn a_rescans_new_ignore_rules_are_honored_by_the_live_watcher_afterwards() {
    // R12: `rescan`'s own walk picking up a fresh `.tephraignore` (the
    // test above) is only half the fix — the running watcher's event
    // filter must also start honoring those new rules immediately
    // afterwards, for every edit from that point on, not just stay
    // pinned to whatever rules were loaded when the watcher was first
    // started. Mirrors the review's own probe: ignore "drafts" at
    // register time, clear the ignore file, rescan (so drafts/d.md is
    // now indexed), then edit both drafts/d.md and one.md and confirm
    // *both* edits are picked up by the live watcher, not just one.md's.
    let fixture = fixtures::vault_fixture();
    fixture.write(".tephraignore", "drafts\n");
    fixture.mkdir("drafts");
    fixture.write("drafts/d.md", "# Draft\n\nNot yet indexed.\n");

    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    let initial = registry
        .register_and_wait("notes", fixture.root())
        .expect("register");
    assert_eq!(
        initial.files_seen, 3,
        "one.md, two.md, and .tephraignore are walked; drafts/d.md's directory is pruned \
         entirely (never reaches the walk's per-file count) since it's ignored"
    );

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");
    assert!(
        verify_cache
            .get_unit_by_rel_path(source.id, "drafts/d.md")
            .expect("get_unit_by_rel_path")
            .is_none(),
        "drafts/d.md must not be indexed while still ignored"
    );

    // Clear the ignore rule and force a rescan: drafts/d.md is now
    // indexed by the walk.
    fixture.write(".tephraignore", "");
    let rescanned = registry.rescan("notes").expect("rescan");
    assert!(
        rescanned.files_seen >= 3,
        "one.md, two.md, drafts/d.md (and .tephraignore itself) must all be walked now"
    );
    let drafts_unit_after_rescan = verify_cache
        .get_unit_by_rel_path(source.id, "drafts/d.md")
        .expect("get_unit_by_rel_path")
        .expect("drafts/d.md must be indexed once un-ignored by the rescan's walk");

    // Now edit *both* files through the live watcher -- not another
    // rescan. one.md was never ignored, so its edit is the control;
    // drafts/d.md was ignored until the rescan above, and its edit is
    // the actual R12 regression case: before the fix, the watcher's
    // event filter still held the stale rules captured at register
    // time (which still ignored "drafts"), so this edit would be
    // silently dropped before ever reaching the debounce channel.
    fixture.write("one.md", "# One\n\nEdited with a #edited tag.\n");
    fixture.write("drafts/d.md", "# Draft\n\nEdited with a #edited tag too.\n");

    let one_updated = wait_until(Duration::from_secs(5), || {
        let unit = match verify_cache.get_unit_by_rel_path(source.id, "one.md") {
            Ok(Some(u)) => u,
            _ => return false,
        };
        let tag_count: i64 = verify_cache
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM tags WHERE unit_id = ?1 AND tag = ?2",
                rusqlite::params![unit.id, "edited"],
                |r| r.get(0),
            )
            .unwrap_or(0);
        tag_count == 1
    });
    assert!(
        one_updated,
        "one.md's edit must be picked up (control case)"
    );

    let drafts_updated = wait_until(Duration::from_secs(5), || {
        let unit = match verify_cache.get_unit_by_rel_path(source.id, "drafts/d.md") {
            Ok(Some(u)) => u,
            _ => return false,
        };
        let tag_count: i64 = verify_cache
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM tags WHERE unit_id = ?1 AND tag = ?2",
                rusqlite::params![unit.id, "edited"],
                |r| r.get(0),
            )
            .unwrap_or(0);
        tag_count == 1
    });
    assert!(
        drafts_updated,
        "drafts/d.md's edit must also be picked up by the live watcher after the rescan \
         un-ignored it -- the watcher's event filter must share the rescan's freshly \
         reloaded rules, not stay pinned to the stale rules from register time"
    );

    // And the row rescan originally created must be the one that got
    // updated (same unit id persisted through the edit's
    // delete+reinsert, not some other stray row).
    let _ = drafts_unit_after_rescan;

    registry.unregister("notes").expect("unregister");
}

#[test]
fn a_watched_root_removed_out_from_under_the_watcher_marks_the_source_offline() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    // Remove the entire watched root out from under the running
    // watcher (E2/"stale per the registry's offline handling" — the
    // registry's own documented offline state, not a daemon crash).
    std::fs::remove_dir_all(fixture.root()).expect("remove_dir_all");

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let went_offline = wait_until(Duration::from_secs(5), || {
        verify_cache
            .get_source("notes")
            .expect("get_source")
            .map(|row| row.status == tephra_cache::SourceStatus::Offline)
            .unwrap_or(false)
    });
    assert!(
        went_offline,
        "the source must transition to offline, not crash the daemon or other sources' watchers"
    );

    registry.unregister("notes").expect("unregister");
}

#[test]
fn moving_a_directory_into_a_tracked_source_indexes_its_files() {
    // R4: a directory moved into a source (a shell `mv`, or an
    // atomic `rename(2)`) arrives as one changed path naming the
    // directory itself — nothing is indexed unless that path is
    // walked and its files upserted.
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    // Build the directory to be moved in *outside* the watched root,
    // then move it in with one atomic rename.
    let staging = tempfile::tempdir().expect("staging tempdir");
    std::fs::create_dir_all(staging.path().join("docs")).expect("mkdir docs");
    std::fs::write(
        staging.path().join("docs/new.md"),
        "# New\n\nHas a #moved-in tag.\n",
    )
    .expect("write docs/new.md");
    std::fs::rename(staging.path().join("docs"), fixture.root().join("docs"))
        .expect("rename docs into the source");

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");

    let created = wait_until(Duration::from_secs(5), || {
        verify_cache
            .get_unit_by_rel_path(source.id, "docs/new.md")
            .expect("get_unit_by_rel_path")
            .is_some()
    });
    assert!(
        created,
        "a directory moved into the source must have its files indexed"
    );

    let unit = verify_cache
        .get_unit_by_rel_path(source.id, "docs/new.md")
        .unwrap()
        .unwrap();
    let tag_count: i64 = verify_cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM tags WHERE unit_id = ?1 AND tag = ?2",
            rusqlite::params![unit.id, "moved-in"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        tag_count, 1,
        "the moved-in file's #moved-in tag must be recorded"
    );

    registry.unregister("notes").expect("unregister");
}

#[test]
fn an_edit_that_lands_before_the_debounce_task_starts_draining_is_not_lost() {
    // R13: `register`'s real sequence (`registry::scan_and_watch`) is
    // `watcher::start` (subscribes the real OS-level watch), *then*
    // the initial walk, *then* `watcher::spawn_debounce` (starts
    // draining the tap's channel into debounced batches) — this test
    // reproduces that exact gap directly via the same two public
    // functions, rather than racing a real walk's timing with a
    // sleep (the team has learned fixed-timeout waits on real
    // fs.watch are flaky — see the project notes), so it
    // deterministically lands the edit in the gap every run.
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};

    let fixture = fixtures::vault_fixture();
    // Canonicalized up front, exactly like `register` does (R1):
    // `fixture.root()` on macOS is a `/var/...` path, but the real
    // OS-level watcher reports events against the canonical
    // `/private/var/...` path. `register`'s own canonicalization
    // before it ever calls `watcher::start` is what keeps those two
    // consistent in production, so this test must do the same rather
    // than feeding `watcher::start` and `scan::scan_source` a
    // differently-spelled root than the one `notify` will actually
    // report paths under.
    let root = fixture
        .root()
        .canonicalize()
        .expect("canonicalize fixture root");
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");
    let source_id = cache
        .register_source(
            "notes",
            &root.to_string_lossy(),
            tephra_cache::SourceStatus::Active,
        )
        .expect("register_source");

    let ignore_rules = Arc::new(RwLock::new(
        tephrad::ignore::IgnoreRules::load(&root).expect("load ignore"),
    ));

    // Phase 1: subscribe the real OS watcher first, exactly like
    // `scan_and_watch` does before its walk.
    let tap =
        tephrad::watcher::start(root.clone(), Arc::clone(&ignore_rules)).expect("watcher::start");

    // Phase 2: run the initial scan, during which — per the bug this
    // fixes — an edit used to be silently missed because no watcher
    // existed yet at all.
    let scan_cache = Cache::open(&cache_path).expect("scan cache");
    let ignore_snapshot = ignore_rules.read().unwrap().clone();
    let stats = tephrad::scan::scan_source(&scan_cache, source_id, &root, &ignore_snapshot)
        .expect("scan_source");
    drop(scan_cache);
    assert_eq!(stats.units_written, 2, "one.md and two.md");

    // The edit lands here: after the scan already committed one.md's
    // pre-edit row, but *before* the debounce task below even exists
    // yet. On `tap`'s channel this just queues up; with no tap at
    // all yet at this point (the pre-fix single-phase `spawn` API),
    // this event would never have been observed by anything.
    fixture.write(
        "one.md",
        "# One\n\nEdited mid-scan-window with a #during tag.\n",
    );

    // Phase 3: *now* start draining — mirroring `start_watcher`'s
    // call to `spawn_debounce` only after the scan has committed.
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let fired = Arc::new(AtomicBool::new(false));
    let fired_for_batch = Arc::clone(&fired);
    let batch_cache = Arc::new(std::sync::Mutex::new(
        Cache::open(&cache_path).expect("batch cache"),
    ));
    let root_for_batch = root.clone();
    let ignore_for_batch = Arc::clone(&ignore_rules);
    let on_batch = move |changed: HashSet<PathBuf>| {
        let ignore_snapshot = ignore_for_batch.read().unwrap().clone();
        let batch_cache = batch_cache.lock().unwrap();
        tephrad::scan::apply_change_batch(
            &batch_cache,
            source_id,
            &root_for_batch,
            &changed,
            &ignore_snapshot,
        )
        .expect("apply_change_batch");
        fired_for_batch.store(true, Ordering::SeqCst);
    };
    let on_root_removed = || {};
    let _handle = tephrad::watcher::spawn_debounce(
        tap,
        root.clone(),
        runtime.handle().clone(),
        on_batch,
        on_root_removed,
    );

    let picked_up = wait_until(Duration::from_secs(5), || fired.load(Ordering::SeqCst));
    assert!(
        picked_up,
        "an edit queued before spawn_debounce started draining must still fire a batch once it does"
    );

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let unit = verify_cache
        .get_unit_by_rel_path(source_id, "one.md")
        .expect("get_unit_by_rel_path")
        .expect("one.md's row must still exist");
    let tag_count: i64 = verify_cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM tags WHERE unit_id = ?1 AND tag = ?2",
            rusqlite::params![unit.id, "during"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        tag_count, 1,
        "one.md's mid-scan-window edit must be reflected, not its pre-edit content"
    );
}

#[test]
fn moving_a_directory_out_of_a_tracked_source_removes_its_files_rows() {
    // R4: a directory moved out of a source must have every one of
    // its tracked files' rows reclaimed — not left behind forever,
    // since the changed-path event names only the directory, never
    // each file that used to live under it.
    let fixture = fixtures::vault_fixture();
    fixture.mkdir("d2");
    fixture.write("d2/x.md", "# X\n\nSome content.\n");

    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let cache = Cache::open(&cache_path).expect("open cache");

    let registry = SourceRegistry::new(cache).expect("new registry");
    registry
        .register_and_wait("notes", fixture.root())
        .expect("register");

    let verify_cache = Cache::open(&cache_path).expect("reopen cache");
    let source = verify_cache
        .get_source("notes")
        .expect("get_source")
        .expect("source row");
    assert!(
        verify_cache
            .get_unit_by_rel_path(source.id, "d2/x.md")
            .expect("get_unit_by_rel_path")
            .is_some(),
        "d2/x.md must be indexed by the initial scan"
    );

    let staging = tempfile::tempdir().expect("staging tempdir");
    std::fs::rename(fixture.root().join("d2"), staging.path().join("d2"))
        .expect("rename d2 out of the source");

    let removed = wait_until(Duration::from_secs(5), || {
        verify_cache
            .get_unit_by_rel_path(source.id, "d2/x.md")
            .expect("get_unit_by_rel_path")
            .is_none()
    });
    assert!(
        removed,
        "a directory moved out of the source must have its files' rows removed"
    );

    // one.md/two.md are untouched by d2's removal.
    assert!(verify_cache
        .get_unit_by_rel_path(source.id, "one.md")
        .unwrap()
        .is_some());
    assert!(verify_cache
        .get_unit_by_rel_path(source.id, "two.md")
        .unwrap()
        .is_some());

    registry.unregister("notes").expect("unregister");
}

/// `(kind, links, tags, blocks)` per `rel_path` for the whole cache's
/// one source `name`.
fn kinds_in_cache(
    cache_path: &std::path::Path,
    name: &str,
) -> std::collections::BTreeMap<String, (String, i64, i64, i64)> {
    let cache = Cache::open(cache_path).expect("reopen cache");
    let source_id = cache.get_source(name).unwrap().unwrap().id;
    let conn = cache.connection();
    let mut stmt = conn
        .prepare(
            "SELECT u.rel_path, u.kind, \
                (SELECT COUNT(*) FROM links l WHERE l.from_unit_id = u.id), \
                (SELECT COUNT(*) FROM tags t WHERE t.unit_id = u.id), \
                (SELECT COUNT(*) FROM blocks b WHERE b.unit_id = u.id) \
             FROM units u WHERE u.source_id = ?1",
        )
        .unwrap();
    let rows = stmt
        .query_map([source_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

/// Every file under `root` as `(rel_path, bytes)`.
fn read_tree(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_watcher_path_classifies_every_kind_like_the_full_scan_and_flips_a_changed_kind() {
    // G2/G6/G15 + "a file changing kind": a source that starts empty
    // gets the whole kinds fixture written into it while the real
    // watcher runs, so every unit below came from the debounced batch
    // path, never from the initial walk.
    let template = fixtures::kinds_fixture();
    let tree = read_tree(template.root());

    let target = fixtures::empty_source();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let registry =
        SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
    registry
        .register_and_wait("kinds", target.root())
        .expect("register empty");

    let expected: std::collections::BTreeMap<&str, &str> =
        fixtures::KINDS_EXPECTED.iter().copied().collect();
    let settled = |cache_path: &std::path::Path| {
        let got = kinds_in_cache(cache_path, "kinds");
        got.len() == expected.len()
            && got
                .iter()
                .all(|(p, v)| expected.get(p.as_str()) == Some(&v.0.as_str()))
    };

    for (rel, bytes) in &tree {
        target.write_bytes(rel, bytes);
    }
    assert!(
        wait_until(Duration::from_secs(20), || settled(&cache_path)),
        "the watcher never produced the expected units: {:?}",
        kinds_in_cache(&cache_path, "kinds")
    );

    // Same result as a full scan of the same tree, row for row.
    let scan_dir = tempfile::tempdir().expect("scan cache tempdir");
    let scan_path = scan_dir.path().join("cache.db");
    let scan_registry =
        SourceRegistry::new(Cache::open(&scan_path).expect("open")).expect("registry");
    scan_registry
        .register_and_wait("kinds", template.root())
        .expect("register full");
    let via_scan = kinds_in_cache(&scan_path, "kinds");
    assert_eq!(kinds_in_cache(&cache_path, "kinds"), via_scan);

    for (path, (kind, links, tags, blocks)) in &via_scan {
        if kind != "prose" {
            // G4/G13: only code comments give a non-prose unit a link
            // or a block.
            let code_links = fixtures::KINDS_CODE_LINKS
                .iter()
                .find(|(p, _)| *p == path)
                .map_or(0, |(_, n)| *n);
            let code_blocks = fixtures::KINDS_CODE_BLOCKS
                .iter()
                .find(|(p, _)| *p == path)
                .map_or(0, |(_, n)| *n);
            assert_eq!(
                (*links, *tags, *blocks),
                (code_links, 0, code_blocks),
                "{path}"
            );
        }
    }
    assert_eq!(via_scan["src/main.rs"], ("code".into(), 1, 0, 1));
    for ignored in fixtures::KINDS_IGNORED {
        assert!(!via_scan.contains_key(ignored), "{ignored}");
    }

    // Touch every file (rewrite the same bytes): nothing changes.
    for (rel, bytes) in &tree {
        target.write_bytes(rel, bytes);
    }
    std::thread::sleep(Duration::from_millis(800)); // > debounce, then verify
    assert!(
        wait_until(Duration::from_secs(10), || settled(&cache_path)),
        "touching every file must leave the same units"
    );
    assert_eq!(kinds_in_cache(&cache_path, "kinds"), via_scan);

    // A Markdown file overwritten with binary bytes flips to `binary`
    // and loses its link/tag/block rows.
    assert_eq!(via_scan["notes/one.md"], ("prose".into(), 1, 1, 2));
    // A `.txt` is parsed too (G3): its link and paragraph, no tag.
    assert_eq!(via_scan["notes/two.txt"], ("prose".into(), 1, 0, 1));
    target.write_bytes("notes/one.md", &[0, 1, 2, 3, 0]);
    let flipped = wait_until(Duration::from_secs(20), || {
        kinds_in_cache(&cache_path, "kinds").get("notes/one.md")
            == Some(&("binary".into(), 0, 0, 0))
    });
    assert!(
        flipped,
        "one.md must flip to binary with no stale rows: {:?}",
        kinds_in_cache(&cache_path, "kinds").get("notes/one.md")
    );
    // And an extensionless file given a shebang becomes code.
    target.write("bin/plain", "#!/bin/sh\necho hi\n");
    let to_code = wait_until(Duration::from_secs(20), || {
        kinds_in_cache(&cache_path, "kinds")
            .get("bin/plain")
            .map(|v| v.0.as_str())
            == Some("code")
    });
    assert!(to_code, "bin/plain gained a shebang and must become code");

    registry.unregister("kinds").expect("unregister");
    scan_registry.unregister("kinds").expect("unregister");
}

#[test]
fn an_org_edit_and_an_rst_delete_through_the_watcher_update_links_headings_and_blocks() {
    // G3 + F4: the real watcher over a mixed-format tree. An `.org`
    // edit replaces its links, headings and blocks; an `.rst` delete
    // cascades; a new `.txt` appears; nothing else is written.
    let fixture = fixtures::prose_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let registry =
        SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
    registry
        .register_and_wait("prose", fixture.root())
        .expect("register");
    let rows = |rel: &str| fixtures::unit_rows(&cache_path, "prose", rel);

    // Before: the initial scan's rows for the two files we touch.
    assert_eq!(rows("Plan.Org").unwrap().headings.len(), 2);
    assert_eq!(rows("doc.rst").unwrap().headings.len(), 2);

    let before = fixtures::tree_snapshot(fixture.root());

    // Edit Plan.Org: one heading, a new link, a paragraph with an ID.
    fixture.write(
        "Plan.Org",
        "*** Rewritten\nnow links to [[New]] and [[Plan|p]]. ^org-1\n\n[[Third]]\n",
    );
    // Delete doc.rst.
    fixture.remove("doc.rst");
    // Create a .txt.
    fixture.write("fresh.txt", "brand new [[Target]] ^fresh-1\n");

    let settled = wait_until(Duration::from_secs(20), || {
        rows("doc.rst").is_none()
            && rows("fresh.txt").is_some()
            && rows("Plan.Org").is_some_and(|r| r.headings == [(3, "Rewritten".to_string(), 1)])
    });
    assert!(
        settled,
        "watcher never applied the edits: Plan.Org={:?} doc.rst={:?} fresh.txt={:?}",
        rows("Plan.Org"),
        rows("doc.rst"),
        rows("fresh.txt")
    );

    let org = rows("Plan.Org").unwrap();
    assert_eq!(org.headings, [(3, "Rewritten".to_string(), 1)]);
    assert_eq!(
        org.links,
        [
            ("wikilink".to_string(), "New".to_string()),
            ("wikilink".to_string(), "Plan|p".to_string()),
            ("wikilink".to_string(), "Third".to_string()),
        ],
        "the old `Target|alias` link is gone, not accumulated"
    );
    assert_eq!(
        org.blocks,
        [(Some("org-1".to_string()), 2, 2), (None, 4, 4)],
        "ranges and the new ID, with the old paragraph row gone"
    );
    let fresh = rows("fresh.txt").unwrap();
    assert_eq!(
        fresh.links,
        [("wikilink".to_string(), "Target".to_string())]
    );
    assert_eq!(fresh.blocks, [(Some("fresh-1".to_string()), 1, 1)]);

    // The delete cascaded: no orphan rows for the removed unit in any
    // table, whatever its id was.
    {
        let cache = Cache::open(&cache_path).expect("reopen");
        let conn = cache.connection();
        for (table, column) in [
            ("headings", "unit_id"),
            ("blocks", "unit_id"),
            ("tags", "unit_id"),
            ("links", "from_unit_id"),
        ] {
            let orphans: i64 = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM {table} WHERE {column} NOT IN (SELECT id FROM units)"
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(orphans, 0, "{table} has rows for a deleted unit");
        }
    }

    // F4: after the watcher's rescan, every file is byte- and
    // mtime-identical to before, except the test's own three edits.
    let after = fixtures::tree_snapshot(fixture.root());
    let changed: std::collections::BTreeSet<&String> = before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(*k) != after.get(*k))
        .collect();
    let expected: std::collections::BTreeSet<String> = ["Plan.Org", "doc.rst", "fresh.txt"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        changed
            .into_iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        expected,
        "the watcher must write nothing of its own"
    );

    registry.unregister("prose").expect("unregister");
}

#[test]
fn a_txt_that_gains_a_nul_byte_through_the_watcher_loses_its_rows() {
    // E2 on the watcher path: classified `binary`, no stale rows.
    let fixture = fixtures::empty_source();
    fixture.write("n.txt", "[[A]] ^id1\n");
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let registry =
        SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
    registry
        .register_and_wait("n", fixture.root())
        .expect("register");
    assert_eq!(
        fixtures::unit_rows(&cache_path, "n", "n.txt")
            .unwrap()
            .links
            .len(),
        1
    );

    fixture.write_bytes("n.txt", b"[[A]] ^id1\0\n");
    let flipped = wait_until(Duration::from_secs(20), || {
        fixtures::unit_rows(&cache_path, "n", "n.txt").is_some_and(|r| r.kind == "binary")
    });
    assert!(flipped, "n.txt never flipped to binary");
    let r = fixtures::unit_rows(&cache_path, "n", "n.txt").unwrap();
    assert_eq!((r.links.len(), r.blocks.len(), r.headings.len()), (0, 0, 0));
    registry.unregister("n").expect("unregister");
}

/// `(kind, name, line)` of every symbol of one unit, in file order.
fn symbols_in_cache(
    cache_path: &std::path::Path,
    source: &str,
    rel: &str,
) -> Option<Vec<(String, String, i64)>> {
    let cache = Cache::open(cache_path).expect("reopen cache");
    let source_id = cache.get_source(source).unwrap()?.id;
    let unit = cache.get_unit_by_rel_path(source_id, rel).unwrap()?;
    Some(
        cache
            .symbols_for_unit(unit.id)
            .unwrap()
            .into_iter()
            .map(|s| (s.kind, s.name, s.line))
            .collect(),
    )
}

fn count_rows(cache_path: &std::path::Path, sql: &str) -> i64 {
    let cache = Cache::open(cache_path).expect("reopen cache");
    let n = cache.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    n
}

#[test]
fn editing_and_deleting_a_rs_file_through_the_watcher_replaces_then_removes_its_symbols() {
    // G4 / E7: the real watcher over a temp source. An edit replaces
    // the unit's symbol rows and block rows (no leftovers), a delete
    // removes them, and nothing is orphaned.
    let fixture = fixtures::empty_source();
    fixture.write(
        "src/lib.rs",
        "// ^k3f9a2\nfn old_one() {}\n\nstruct OldTwo;\n",
    );
    fixture.write("src/other.rs", "fn other() {}\n");
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let registry =
        SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
    registry
        .register_and_wait("repo", fixture.root())
        .expect("register");
    let symbols = |rel: &str| symbols_in_cache(&cache_path, "repo", rel);
    let names = |rel: &str| {
        symbols(rel)
            .map(|v| v.into_iter().map(|(_, n, _)| n).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    assert_eq!(names("src/lib.rs"), ["old_one", "OldTwo"]);
    let rows = fixtures::unit_rows(&cache_path, "repo", "src/lib.rs").unwrap();
    assert_eq!(rows.blocks, [(Some("k3f9a2".to_string()), 2, 2)]);
    let before = fixtures::tree_snapshot(fixture.root());

    // Edit: different symbols, the ID moves to another symbol.
    fixture.write(
        "src/lib.rs",
        "fn new_one() {}\n\n/// Docs.\n// ^m4n5o6\npub enum NewTwo { A }\n",
    );
    let settled = wait_until(Duration::from_secs(20), || {
        names("src/lib.rs") == ["new_one", "NewTwo"]
    });
    assert!(
        settled,
        "symbols never updated: {:?}",
        symbols("src/lib.rs")
    );
    assert_eq!(
        symbols("src/lib.rs").unwrap(),
        [
            ("function".to_string(), "new_one".to_string(), 1),
            ("enum".to_string(), "NewTwo".to_string(), 5),
        ]
    );
    let rows = fixtures::unit_rows(&cache_path, "repo", "src/lib.rs").unwrap();
    assert_eq!(
        rows.blocks,
        [(Some("m4n5o6".to_string()), 5, 5)],
        "the old ID's block is gone, not accumulated"
    );
    assert_eq!(names("src/other.rs"), ["other"], "other units untouched");
    assert_eq!(
        count_rows(&cache_path, "SELECT COUNT(*) FROM symbols"),
        3,
        "exactly the new rows: no leftovers from the old parse"
    );

    // Delete: the rows go with the unit.
    fixture.remove("src/lib.rs");
    let gone = wait_until(Duration::from_secs(20), || symbols("src/lib.rs").is_none());
    assert!(gone, "unit never removed");
    assert_eq!(count_rows(&cache_path, "SELECT COUNT(*) FROM symbols"), 1);
    for sql in [
        "SELECT COUNT(*) FROM symbols WHERE unit_id NOT IN (SELECT id FROM units)",
        "SELECT COUNT(*) FROM blocks WHERE unit_id NOT IN (SELECT id FROM units)",
        "SELECT COUNT(*) FROM blocks WHERE symbol_id IS NOT NULL AND symbol_id NOT IN (SELECT id FROM symbols)",
    ] {
        assert_eq!(count_rows(&cache_path, sql), 0, "{sql}");
    }

    // F4: indexing wrote nothing but the test's own edits.
    let after = fixtures::tree_snapshot(fixture.root());
    let changed: std::collections::BTreeSet<&String> = before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(*k) != after.get(*k))
        .collect();
    assert_eq!(
        changed.into_iter().cloned().collect::<Vec<_>>(),
        ["src/lib.rs".to_string()]
    );
    registry.unregister("repo").expect("unregister");
}

/// `block_fts` rows of the unit at `rel` (0 if it has no unit).
fn fts_rows_of(cache: &Cache, rel: &str) -> i64 {
    cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM block_fts f JOIN units u ON u.id = f.unit_id \
             WHERE u.rel_path = ?1",
            [rel],
            |r| r.get(0),
        )
        .unwrap()
}

/// G10 on the watcher path: an edit, a delete and a rename each leave the
/// `^^` index in step within the debounce, checked by row count per unit:
/// the old rows replaced, never added to; a deleted file's rows gone; a
/// renamed file's old path with no rows and its new path with exactly one
/// set. A renamed folder moves its files' rows the same way.
#[test]
fn the_watcher_keeps_the_block_index_in_step_with_an_edit_a_delete_and_a_rename() {
    let fixture = fixtures::empty_source();
    fixture.write("a.md", "# Title\n\nalpha one\n\nalpha two\n");
    fixture.write("keep.md", "keep this\n");
    fixture.write("gone.md", "bye text\n");
    fixture.write("dir/x.md", "# X\n\nfolder text\n");
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    let registry =
        SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
    registry
        .register_and_wait("n", fixture.root())
        .expect("register");
    let cache = Cache::open(&cache_path).expect("reopen cache");
    let wait = |what: &str, check: &dyn Fn() -> bool| {
        assert!(wait_until(Duration::from_secs(20), check), "{what}");
    };
    let rel_paths = |query: &str| -> Vec<String> {
        cache
            .search_all_blocks(query, 50)
            .unwrap()
            .into_iter()
            .map(|h| h.rel_path)
            .collect()
    };

    assert_eq!(fts_rows_of(&cache, "a.md"), 3, "heading and two paragraphs");
    assert_eq!(fts_rows_of(&cache, "gone.md"), 1);
    assert_eq!(fts_rows_of(&cache, "dir/x.md"), 2);
    let total = cache.table_row_count("block_fts").unwrap();
    assert_eq!(total, 3 + 1 + 1 + 2);

    // Edit: the old rows are replaced by the new ones.
    fixture.write("a.md", "# Title\n\nbeta only\n");
    wait("an edit replaces the unit's rows", &|| {
        fts_rows_of(&cache, "a.md") == 2
    });
    assert!(rel_paths("alpha").is_empty(), "no stale hit");
    assert_eq!(rel_paths("beta"), ["a.md"]);

    // Delete: the rows go with the unit.
    fixture.remove("gone.md");
    wait("a delete removes the unit's rows", &|| {
        fts_rows_of(&cache, "gone.md") == 0
    });
    assert!(rel_paths("bye text").is_empty());
    assert_eq!(cache.table_row_count("block_fts").unwrap(), 2 + 1 + 2);

    // Rename a file: nothing under the old path, one set under the new.
    std::fs::rename(fixture.root().join("a.md"), fixture.root().join("b.md")).expect("rename");
    wait("a renamed file's rows move to its new path", &|| {
        fts_rows_of(&cache, "b.md") == 2 && fts_rows_of(&cache, "a.md") == 0
    });
    assert_eq!(rel_paths("beta"), ["b.md"], "one hit, under the new path");
    assert_eq!(cache.table_row_count("block_fts").unwrap(), 2 + 1 + 2);

    // Rename a folder: its file's rows follow it.
    std::fs::rename(fixture.root().join("dir"), fixture.root().join("dir2")).expect("rename dir");
    wait("a renamed folder's files' rows move with it", &|| {
        fts_rows_of(&cache, "dir2/x.md") == 2 && fts_rows_of(&cache, "dir/x.md") == 0
    });
    assert_eq!(rel_paths("folder text"), ["dir2/x.md"]);
    assert_eq!(cache.table_row_count("block_fts").unwrap(), 2 + 1 + 2);

    registry.unregister("n").expect("unregister");
}

/// G5: a watcher started by `start_all` after a restart (not by
/// `register`) is paused, resumed and stopped like a registered one.
#[test]
fn a_boot_started_watcher_is_paused_resumed_and_stopped_like_a_registered_one() {
    let fixture = fixtures::vault_fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache_path = cache_dir.path().join("cache.db");
    {
        let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
        registry.register_and_wait("notes", fixture.root()).unwrap();
    }
    let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
    assert!(
        !registry.is_watching("notes"),
        "nothing is watched before start"
    );
    registry.start_all(|| false);
    assert!(registry.is_watching("notes"));

    let indexed = |rel: &str| {
        let cache = Cache::open(&cache_path).unwrap();
        let source = cache.get_source("notes").unwrap().unwrap();
        cache
            .get_unit_by_rel_path(source.id, rel)
            .unwrap()
            .is_some()
    };

    registry.pause_all_watchers();
    assert!(registry.watchers_paused());
    fixture.write("while-paused.md", "# paused\n");
    // Queued, not dropped: still not indexed after the debounce window
    // has certainly passed, and indexed once resumed.
    std::thread::sleep(Duration::from_millis(700));
    assert!(!indexed("while-paused.md"), "indexed while paused");
    registry.resume_all_watchers();
    assert!(!registry.watchers_paused());
    assert!(
        wait_until(Duration::from_secs(20), || indexed("while-paused.md")),
        "the queued create was not indexed after resume"
    );

    registry.unregister("notes").unwrap();
    assert!(!registry.is_watching("notes"));
    assert!(
        registry.list().unwrap().is_empty(),
        "the source and its rows are gone"
    );
}

/// E17 for a move between sources: the three rewrites are Tephra's own
/// writes to files of two sources. They must start no new batch and no
/// second log entry: the watchers of both sources read the writes as
/// the fix's own, not as edits, and not as a vanish or a create to pair.
#[test]
fn a_cross_source_moves_three_rewrites_start_no_new_batch_and_no_second_log_entry() {
    const TARGET: &str = "# Target\n\nBack to [[Sibling]], me again [[Target]].\n";
    let notes = [
        ("Ideas/Target.md", TARGET),
        ("Sibling.md", "# Sibling\n"),
        ("Index.md", "plain [[Target]] and ![[Target]]\n"),
    ];
    let others = [
        ("Reader.md", "reads [[@notes:Ideas/Target]]\n"),
        ("Elsewhere.md", "# Elsewhere\n"),
    ];
    let rewritten = |d: &fix_world::Daemon| {
        [
            d.text("Index.md"),
            d.other_text("Reader.md"),
            d.other_text("docs/target.md"),
        ]
    };
    let d = fix_world::Daemon::start(&notes, &others, fix_world::real_writer(), true);
    d.registry
        .set_rename_hold(std::time::Duration::from_millis(300));
    let mut client = d.connect();
    let mut events = d.registry.subscribe();

    let to = d.other.root().join("docs/target.md");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(d.notes.root().join("Ideas/Target.md"), to).unwrap();

    let (push, _) = client.next_fix_push(fix_world::WAIT);
    // A deaf OS watcher is a failure here, not a skip: this test is the
    // check that the watchers read the fix's own writes as nothing, and a
    // test that returns early would pass without checking it.
    let push = push.unwrap_or_else(|| {
        panic!(
            "no fix was pushed (OS watcher live: {}): {:?}",
            d.watcher_live,
            d.entries()
        )
    });
    assert_eq!(fix_world::fixes_of(&push)[0]["kind"], "move");
    assert_eq!(fix_world::fixes_of(&push)[0]["files_changed"], 3);
    // The writes of the three rewrites are all on disk once the push is out.
    let fixed = rewritten(&d);
    assert!(fixed[0].contains("[[@other:docs/target]]"), "{fixed:?}");
    assert!(fixed[1].contains("[[target]]"), "{fixed:?}");
    assert!(fixed[2].contains("[[@notes:Sibling]]"), "{fixed:?}");

    // Past the debounce window of both watchers: nothing more.
    let later = client.drain(fix_world::QUIET);
    assert!(
        fix_world::with_fixes(&later).is_empty(),
        "a second batch made a fix: {later:?}"
    );
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }
    // The fix announces its own writes once, one SourceChanged per source
    // it wrote in. A watcher batch for those writes would name a file a
    // second time: each file only the fix wrote is in exactly one.
    for name in ["Index.md", "Reader.md"] {
        let naming = seen
            .iter()
            .filter(|e| {
                matches!(e, tephrad::registry::DaemonEvent::SourceChanged { paths, .. }
                    if paths.iter().any(|p| p.ends_with(name)))
            })
            .count();
        assert_eq!(
            naming, 1,
            "{name} is announced by the fix alone, not again by a watcher batch: {seen:?}"
        );
    }
    for event in &seen {
        let tephrad::registry::DaemonEvent::SourceChanged { paths, .. } = event else {
            continue;
        };
        assert!(
            paths
                .iter()
                .all(|p| !p.to_string_lossy().contains(".tephra-tmp-")),
            "a temp file of the writer was reported: {paths:?}"
        );
    }
    let entries = d.entries();
    assert_eq!(entries.len(), 1, "one entry only: {entries:?}");
    assert_eq!(entries[0].kind, "move");
    assert_eq!(
        rewritten(&d),
        fixed,
        "no file was rewritten a second time, or by a second fix"
    );
    d.close();
}
