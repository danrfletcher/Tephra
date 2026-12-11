//! PR-3 (G3, E1, E5, F3, GP3): `source.unregister` of a local source is
//! instant and logical; its rows are deleted afterwards, in small batches,
//! by the background purge worker.
//!
//! Everything runs through the real code path: a real `SourceRegistry`, scan
//! pool and purge worker over a real SQLite cache file, and (where the RPC
//! is the thing under test) the real server, forwarder and a WebSocket
//! client from `fix_world`. Nothing is mocked. The purge is observed and, where
//! a state "while the purge runs" is needed, held between two batches with
//! the registry's `set_purge_batch_hook` seam; every wait ends as soon as its
//! condition holds, with a bounded timeout, never a bare sleep for a result.

#![allow(dead_code)]

mod fix_world;
mod fixtures;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fix_world::{real_writer, wait_until, Daemon};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephrad::purge::PurgeLimits;
use tephrad::registry::{DaemonEvent, SourceChangeKind, SourceRegistry};

use fixtures::{empty_source, TempSource};

const WAIT: Duration = Duration::from_secs(60);
/// The spec's large source.
const BIG: usize = 5_000;

/// `n` small notes spread over folders of 100, plus a `venv/` tree that the
/// default ignore keeps out of the index.
fn big_source(n: usize) -> TempSource {
    let src = empty_source();
    for i in 0..n {
        src.write(
            &format!("d{}/n{i}.md", i / 100),
            &format!("# N{i}\n\nSee [[n0]] #t{}\n", i % 10),
        );
    }
    for i in 0..20 {
        src.write(&format!("venv/lib/v{i}.md"), "# not indexed\n");
    }
    src
}

fn registry_in(dir: &Path) -> Arc<SourceRegistry> {
    Arc::new(SourceRegistry::new(Cache::open(dir.join("cache.db")).unwrap()).unwrap())
}

fn count(cache_path: &Path, sql: &str) -> i64 {
    Cache::open_read_only(cache_path)
        .unwrap()
        .connection()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn units_of(cache_path: &Path, source_id: i64) -> i64 {
    count(
        cache_path,
        &format!("SELECT COUNT(*) FROM units WHERE source_id = {source_id}"),
    )
}

fn source_id(registry: &SourceRegistry, name: &str) -> i64 {
    registry
        .list()
        .unwrap()
        .into_iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("{name} is not registered"))
        .id
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

fn disk_files(root: &Path) -> usize {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .count()
}

/// Records the size of every purge batch and how many there were.
fn record_batches(registry: &SourceRegistry) -> Arc<Mutex<Vec<usize>>> {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let seen = sizes.clone();
    registry.set_purge_batch_hook(Some(Arc::new(move |_id, n| {
        seen.lock().unwrap().push(n);
    })));
    sizes
}

fn daemon() -> Daemon {
    Daemon::start(
        &[("a.md", "# A\n"), ("proj/P.md", "# P\n\n[[a]]\n")],
        &[],
        real_writer(),
        false,
    )
}

// ---------------------------------------------------------------
// GP3, G3, F3: a 5,000-file source, over the RPC
// ---------------------------------------------------------------

/// `source.unregister` of an indexed 5,000-file source replies in under a
/// second, hides the source from `source.list` at once, sends ONE
/// `removed` push, and the purge then deletes every row in batches of at
/// most the configured limit, while `source.list` and `unit.list` keep
/// answering in under a second, without an error. Nothing on disk changes.
#[test]
fn gp3_unregister_of_a_large_source_is_instant_and_the_purge_drains_in_bounded_batches() {
    const BATCH: usize = 200;
    let d = daemon();
    let src = big_source(BIG);
    d.registry.register_and_wait("big", src.root()).unwrap();
    let id = source_id(&d.registry, "big");
    assert_eq!(units_of(&d.cache_path, id), BIG as i64, "venv/ is ignored");
    let on_disk = disk_files(src.root());

    let sizes = record_batches(&d.registry);
    d.registry.set_purge_limits(PurgeLimits {
        batch: BATCH,
        pause: Duration::from_millis(15),
    });
    let mut client = d.connect();
    let mut reader = d.connect();
    let _ = client.drain(Duration::from_millis(300));

    let began = Instant::now();
    let reply = client.call("source.unregister", json!({ "name": "big" }));
    let took = began.elapsed();
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(took < Duration::from_secs(1), "unregister took {took:?}");

    // Hidden at once, from the very next call.
    let list = reader.request("source.list", json!({}));
    assert!(!names(&list).contains(&"big".to_string()), "{list}");

    // Reads keep their latency while the purge deletes.
    let mut samples = 0;
    let mut slowest = Duration::ZERO;
    while d.registry.purges_pending() > 0 {
        for (method, params) in [
            ("source.list", json!({})),
            ("unit.list", json!({ "source": "notes" })),
        ] {
            let t = Instant::now();
            let reply = reader.call(method, params);
            slowest = slowest.max(t.elapsed());
            assert!(reply.get("error").is_none(), "{method}: {reply}");
        }
        samples += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(samples > 0, "the purge was over before a read could run");
    assert!(
        slowest < Duration::from_secs(1),
        "a read took {slowest:?} during the purge"
    );

    assert!(d.registry.wait_for_purges(WAIT));
    let sizes = sizes.lock().unwrap().clone();
    assert_eq!(sizes.iter().sum::<usize>(), BIG);
    assert!(sizes.iter().all(|n| *n > 0 && *n <= BATCH), "{sizes:?}");
    assert!(sizes.len() >= BIG / BATCH, "{} batches", sizes.len());
    assert_eq!(units_of(&d.cache_path, id), 0);
    assert_eq!(
        count(
            &d.cache_path,
            &format!("SELECT COUNT(*) FROM sources WHERE id = {id}")
        ),
        0
    );
    assert_eq!(
        count(&d.cache_path, "SELECT COUNT(*) FROM deleting_sources"),
        0
    );
    assert_eq!(disk_files(src.root()), on_disk, "no user file touched");

    // One `removed` push, and the graph no longer has the source.
    let pushes = client.drain(Duration::from_millis(800));
    let removed: Vec<&Value> = pushes
        .iter()
        .filter(|p| p["params"]["sources_changed"] == json!([{"kind": "removed", "name": "big"}]))
        .collect();
    assert_eq!(removed.len(), 1, "{pushes:?}");
    d.close();
}

/// GP3 mid-scan: the same call while the 5,000-file source is still being
/// indexed returns in under a second, cancels the scan, and the purge
/// leaves no row of the source behind.
#[test]
fn gp3_unregister_mid_scan_cancels_the_scan_and_leaves_no_row() {
    let d = daemon();
    let src = big_source(BIG);
    // Each chunk boundary takes a moment, so the scan is certainly still
    // running when the call arrives.
    let chunks = Arc::new(AtomicUsize::new(0));
    {
        let chunks = chunks.clone();
        d.registry
            .set_scan_chunk_hook(Some(Arc::new(move |_name, _done| {
                chunks.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(150));
            })));
    }
    d.registry.register("big", src.root()).unwrap();
    let id = source_id(&d.registry, "big");
    assert!(wait_until(WAIT, || chunks.load(Ordering::SeqCst) >= 1));
    assert!(d.registry.is_indexing("big"));

    let mut client = d.connect();
    let began = Instant::now();
    let reply = client.call("source.unregister", json!({ "name": "big" }));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );
    assert!(!d.registry.is_indexing("big"), "the scan was cancelled");
    let list = client.request("source.list", json!({}));
    assert!(!names(&list).contains(&"big".to_string()));

    assert!(d.registry.wait_for_purges(WAIT));
    assert_eq!(units_of(&d.cache_path, id), 0, "no orphan row");
    assert!(
        chunks.load(Ordering::SeqCst) < BIG / 500,
        "the scan was stopped before it finished"
    );
    d.close();
}

// ---------------------------------------------------------------
// E1: re-registering during the purge
// ---------------------------------------------------------------

/// Unregistering `foo` and registering again, while the old tombstoned
/// source is still being purged, succeeds with a fresh id, whether the
/// registration is the same name at the same root, the same name at
/// another root, or a new name at the same root; the purge deletes only the
/// old id.
#[test]
fn e1_registering_again_during_the_purge_keeps_every_row_of_the_new_source() {
    // (new name, use the old root)
    for (new_name, same_root) in [("foo", true), ("foo", false), ("bar", true)] {
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("cache.db");
        let registry = registry_in(cache_dir.path());
        let old = big_source(300);
        let other = big_source(40);
        registry.register_and_wait("foo", old.root()).unwrap();
        let old_id = source_id(&registry, "foo");

        // Hold the purge after its first batch.
        let release = Arc::new(AtomicBool::new(false));
        let first_done = Arc::new(AtomicBool::new(false));
        {
            let release = release.clone();
            let first_done = first_done.clone();
            registry.set_purge_batch_hook(Some(Arc::new(move |_id, _n| {
                first_done.store(true, Ordering::SeqCst);
                let until = Instant::now() + Duration::from_secs(30);
                while !release.load(Ordering::SeqCst) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
            })));
        }
        registry.set_purge_limits(PurgeLimits {
            batch: 100,
            pause: Duration::from_millis(1),
        });
        registry.unregister("foo").unwrap();
        assert!(wait_until(WAIT, || first_done.load(Ordering::SeqCst)));
        assert!(registry.purges_pending() > 0, "the purge is still running");

        let (root, expected) = if same_root {
            (old.root(), 300)
        } else {
            (other.root(), 40)
        };
        registry
            .register_and_wait(new_name, root)
            .unwrap_or_else(|e| panic!("{new_name} same_root={same_root}: {e}"));
        let new_id = source_id(&registry, new_name);
        assert_ne!(new_id, old_id, "a fresh source id");
        assert_eq!(units_of(&cache_path, new_id), expected);

        release.store(true, Ordering::SeqCst);
        assert!(registry.wait_for_purges(WAIT));
        assert_eq!(units_of(&cache_path, old_id), 0, "{new_name} {same_root}");
        assert_eq!(
            units_of(&cache_path, new_id),
            expected,
            "the purge touched the new source ({new_name}, same_root={same_root})"
        );
        assert_eq!(registry.list().unwrap().len(), 1);
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 1);
    }
}

// ---------------------------------------------------------------
// E5: promoted sources
// ---------------------------------------------------------------

/// `source.unregister` of a promoted source is still an unpromote first:
/// the folder goes back into its parent, the promoted source disappears,
/// and the parent keeps every row.
#[test]
fn e5_unregistering_a_promoted_source_still_unpromotes_it_first() {
    let d = daemon();
    let root = d.notes_root().join("proj");
    d.registry
        .promote("proj", root, &d.engine)
        .expect("promote first");
    let mut client = d.connect();
    assert!(names(&client.request("source.list", json!({}))).contains(&"proj".to_string()));

    let reply = client.call("source.unregister", json!({ "name": "proj" }));
    assert!(reply.get("error").is_none(), "{reply}");
    let list = client.request("source.list", json!({}));
    assert!(!names(&list).contains(&"proj".to_string()), "{list}");
    assert!(names(&list).contains(&"notes".to_string()));

    assert!(d.registry.wait_for_purges(WAIT));
    // `proj/P.md` is a unit of `notes` again, and the file is on disk.
    let notes = source_id(&d.registry, "notes");
    assert_eq!(
        count(
            &d.cache_path,
            &format!(
                "SELECT COUNT(*) FROM units WHERE source_id = {notes} AND rel_path = 'proj/P.md'"
            )
        ),
        1
    );
    assert!(d.notes_root().join("proj/P.md").exists());
    d.close();
}

// ---------------------------------------------------------------
// Idempotency, empty tombstones, transient busy
// ---------------------------------------------------------------

/// An unknown name and an already-unregistered one are `Ok` over the RPC
/// too, and send no second `removed`.
#[test]
fn unregistering_an_unknown_or_already_removed_source_is_ok_and_pushes_nothing() {
    let d = daemon();
    let mut client = d.connect();
    for name in ["nobody", "nobody"] {
        let reply = client.call("source.unregister", json!({ "name": name }));
        assert!(reply.get("error").is_none(), "{reply}");
    }
    assert!(client
        .drain(Duration::from_millis(600))
        .iter()
        .all(|p| p["params"].get("sources_changed").is_none()));

    let src = big_source(10);
    d.registry.register_and_wait("tmp", src.root()).unwrap();
    let _ = client.drain(Duration::from_millis(300));
    for _ in 0..2 {
        let reply = client.call("source.unregister", json!({ "name": "tmp" }));
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let removed = client
        .drain(Duration::from_millis(800))
        .iter()
        .filter(|p| p["params"].get("sources_changed").is_some())
        .count();
    assert_eq!(removed, 1, "one push for two calls");
    d.close();
}

/// A tombstoned source with no unit at all still loses its own row.
#[test]
fn an_empty_tombstone_is_finished_cleanly() {
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    let registry = registry_in(cache_dir.path());
    let empty = empty_source();
    registry.register_and_wait("empty", empty.root()).unwrap();
    registry.unregister("empty").unwrap();
    assert!(registry.wait_for_purges(WAIT));
    assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 0);
    assert_eq!(
        count(&cache_path, "SELECT COUNT(*) FROM deleting_sources"),
        0
    );
}

/// A write lock held by another connection in the middle of the purge
/// holds the purge up (no batch commits meanwhile) and does not end it: it
/// runs to the end once the lock is released.
#[test]
fn a_busy_database_in_the_middle_of_a_purge_only_delays_it() {
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");
    let registry = registry_in(cache_dir.path());
    let src = big_source(600);
    registry.register_and_wait("notes", src.root()).unwrap();
    let id = source_id(&registry, "notes");
    let sizes = record_batches(&registry);
    registry.set_purge_limits(PurgeLimits {
        batch: 100,
        pause: Duration::from_millis(40),
    });
    registry.unregister("notes").unwrap();
    assert!(wait_until(WAIT, || !sizes.lock().unwrap().is_empty()));

    let locker = Cache::open(&cache_path).unwrap();
    locker
        .connection()
        .execute_batch("BEGIN IMMEDIATE")
        .unwrap();
    let batches_at_lock = sizes.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        sizes.lock().unwrap().len(),
        batches_at_lock,
        "a batch committed while the database was locked"
    );
    assert!(registry.purges_pending() > 0, "the purge gave up");
    locker.connection().execute_batch("COMMIT").unwrap();

    assert!(registry.wait_for_purges(WAIT));
    assert_eq!(units_of(&cache_path, id), 0);
    assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 0);
    assert_eq!(sizes.lock().unwrap().iter().sum::<usize>(), 600);
}

// ---------------------------------------------------------------
// Concurrency
// ---------------------------------------------------------------

fn removed_events(rx: &mut tokio::sync::broadcast::Receiver<DaemonEvent>) -> usize {
    let mut n = 0;
    while let Ok(event) = rx.try_recv() {
        if let DaemonEvent::SourceListChanged { changes, .. } = event {
            n += changes
                .iter()
                .filter(|c| c.kind == SourceChangeKind::Removed)
                .count();
        }
    }
    n
}

/// Table: simultaneous `unregister` of one source from many threads, and
/// back-to-back `unregister` -> `register` -> `unregister` sequences.
/// Exactly one call removes the source (one `removed` event), nothing
/// panics, and when the dust settles no row of any removed source is left
/// and nothing waits for a purge.
#[test]
fn concurrent_and_repeated_unregister_and_register_settle_with_no_orphan_row() {
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.db");

    // Simultaneous unregisters of one source.
    for threads in [2, 8] {
        let registry = registry_in(cache_dir.path());
        let src = big_source(50);
        registry.register_and_wait("x", src.root()).unwrap();
        let mut rx = registry.subscribe();
        while rx.try_recv().is_ok() {}
        let start = Arc::new(std::sync::Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let registry = registry.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    registry.unregister("x")
                })
            })
            .collect();
        for h in handles {
            h.join().expect("no panic").expect("every call is Ok");
        }
        assert_eq!(removed_events(&mut rx), 1, "{threads} threads");
        assert!(registry.wait_for_purges(WAIT));
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM units"), 0);
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 0);
    }

    // unregister -> register -> unregister, over and over, same name, same root.
    {
        let registry = registry_in(cache_dir.path());
        let src = big_source(60);
        let mut ids = Vec::new();
        for _ in 0..5 {
            registry.register_and_wait("x", src.root()).unwrap();
            ids.push(source_id(&registry, "x"));
            registry.unregister("x").unwrap();
        }
        assert!(registry.wait_for_purges(WAIT));
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 5, "a fresh id every time");
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM units"), 0);
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 0);
        assert_eq!(registry.purges_pending(), 0);
    }

    // Threads registering and unregistering two sources at random.
    {
        let registry = registry_in(cache_dir.path());
        let a = big_source(30);
        let b = big_source(30);
        let roots = Arc::new([a.root().to_path_buf(), b.root().to_path_buf()]);
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let registry = registry.clone();
                let roots = roots.clone();
                std::thread::spawn(move || {
                    for round in 0..15 {
                        let which = (t + round) % 2;
                        let name = ["x", "y"][which];
                        if round % 3 == 2 {
                            registry.unregister(name).expect("unregister is always Ok");
                        } else {
                            // A refusal (already registered) is fine here.
                            let _ = registry.register(name, &roots[which]);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("no panic");
        }
        registry.unregister("x").unwrap();
        registry.unregister("y").unwrap();
        assert!(registry.wait_for_purges(WAIT));
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM units"), 0);
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM sources"), 0);
        assert_eq!(count(&cache_path, "SELECT COUNT(*) FROM scan_state"), 0);
        assert_eq!(registry.queued_scans(), 0);
    }
}

// ---------------------------------------------------------------
// F3: the code paths that must not delete a whole source at once
// ---------------------------------------------------------------

/// The body of `fn <name>` in `text`, up to the next `    pub fn ` or
/// `    fn ` at the same indent.
fn fn_body<'a>(text: &'a str, name: &str) -> &'a str {
    let start = text
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("fn {name} not found"));
    let rest = &text[start..];
    let end = rest[1..]
        .find("\n    pub fn ")
        .into_iter()
        .chain(rest[1..].find("\n    fn "))
        .min()
        .map_or(rest.len(), |e| e + 1);
    &rest[..end]
}

/// F3, by inspection: neither `unregister_with`, nor the code that resumes
/// an unfinished scan, nor the purge, nor the incremental walk calls an
/// unbatched whole-source delete.
#[test]
fn f3_no_path_of_unregister_or_resume_deletes_a_whole_source_in_one_transaction() {
    let registry = include_str!("../src/registry.rs");
    let purge = include_str!("../src/purge.rs");
    for (text, name) in [
        (registry, "unregister_with"),
        (registry, "rescan_unfinished"),
        (registry, "resume_scan"),
        (registry, "resume_purges"),
    ] {
        let body = fn_body(text, name);
        for forbidden in ["delete_source(", "delete_units_for_source"] {
            assert!(!body.contains(forbidden), "{name} calls {forbidden}");
        }
    }
    let loop_body = fn_body(purge, "purge_tombstone");
    assert!(loop_body.contains("delete_source_batch"));
    assert!(loop_body.contains("finalize_tombstoned_source"));
    assert!(loop_body.contains("retry_cache_on_busy"));
    for forbidden in ["delete_source(", "delete_units_for_source"] {
        assert!(!loop_body.contains(forbidden), "purge calls {forbidden}");
    }
}
