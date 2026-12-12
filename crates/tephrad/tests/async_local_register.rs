//! PR-2 (G1, G6, E9): `source.register` of a local folder returns before
//! the folder is indexed. A bounded pool of background workers walks it in
//! chunks, `source.list` shows live `index_done`/`index_total`, and the
//! watcher starts only once the scan has finished cleanly.
//!
//! Everything runs through the real path: a real `SourceRegistry` and scan
//! pool over a real SQLite cache, the real RPC server and forwarder
//! (`fix_world::Daemon`), a WebSocket client. Nothing is mocked. The scan is
//! held between two chunks with the registry's `ScanChunkHook` seam (the
//! worker blocks after a chunk is committed and its writer-gate permit is
//! released), so every state "while the scan runs" is observed
//! deterministically, never by racing a sleep. Waits end as soon as the
//! condition holds, with a bounded timeout.

#![allow(dead_code)]

mod fix_world;
mod fixtures;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fix_world::{real_writer, wait_until, Daemon};
use serde_json::{json, Value};
use tephra_cache::{Cache, SourceStatus};
use tephrad::registry::{DaemonEvent, RegistryError, ScanChunkHook, SourceRegistry};

use fixtures::{empty_source, TempSource};

const WAIT: Duration = Duration::from_secs(30);
/// More than two chunks (`SCAN_COMMIT_CHUNK_SIZE` is 500).
const BIG: usize = 1200;

/// Holds a scan between two chunks while closed, and records every chunk
/// it was called for.
struct Gate {
    open: Mutex<bool>,
    /// Chunk boundaries the scan may pass while the gate is closed: a test
    /// steps a scan one chunk at a time with [`Gate::release`].
    passes: Mutex<usize>,
    changed: Condvar,
    calls: Mutex<Vec<(String, usize)>>,
}

impl Gate {
    fn closed() -> Arc<Gate> {
        Arc::new(Gate {
            open: Mutex::new(false),
            passes: Mutex::new(0),
            changed: Condvar::new(),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    /// Lets the scan pass `n` more chunk boundaries (it holds again at the
    /// one after) without opening the gate for good.
    fn release(&self, n: usize) {
        let _open = self.open.lock().unwrap();
        *self.passes.lock().unwrap() += n;
        self.changed.notify_all();
    }

    fn hook(self: &Arc<Self>) -> ScanChunkHook {
        let gate = self.clone();
        Arc::new(move |name: &str, done: usize| {
            gate.calls.lock().unwrap().push((name.to_string(), done));
            // A test that fails while the scan is held must not hang its
            // daemon's shutdown: the hold ends by itself after a while.
            let until = Instant::now() + Duration::from_secs(20);
            let mut open = gate.open.lock().unwrap();
            while !*open && Instant::now() < until {
                {
                    let mut passes = gate.passes.lock().unwrap();
                    if *passes > 0 {
                        *passes -= 1;
                        break;
                    }
                }
                open = gate
                    .changed
                    .wait_timeout(open, Duration::from_millis(200))
                    .unwrap()
                    .0;
            }
        })
    }

    fn sources_seen(&self) -> BTreeSet<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    fn calls_for(&self, name: &str) -> Vec<usize> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, d)| *d)
            .collect()
    }
}

fn daemon() -> Daemon {
    Daemon::start(
        &[("a.md", "# a\n")],
        &[("b.md", "# b\n")],
        real_writer(),
        false,
    )
}

fn files(n: usize) -> TempSource {
    let src = empty_source();
    for i in 0..n {
        src.write(&format!("n{i}.md"), &format!("# Note {i}\n"));
    }
    src
}

fn unit_count(d: &Daemon, source: &str) -> i64 {
    let cache = Cache::open(&d.cache_path).expect("cache");
    cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM units u JOIN sources s ON s.id = u.source_id WHERE s.name = ?1",
            [source],
            |r| r.get(0),
        )
        .expect("count units")
}

fn row_of(list: &Value, name: &str) -> Value {
    list["result"]
        .as_array()
        .unwrap_or_else(|| panic!("a list: {list}"))
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no row {name} in {list}"))
        .clone()
}

/// The registered source names, sorted.
fn source_names(d: &Daemon) -> Vec<String> {
    let mut names: Vec<String> = d
        .registry
        .list()
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    names.sort();
    names
}

fn wait_idle(d: &Daemon, name: &str) {
    assert!(
        wait_until(WAIT, || !d.registry.is_indexing(name)),
        "the scan of {name} did not finish"
    );
}

/// G1/G6: the call returns at once, while the scan has not got past its
/// first chunk; the list shows the live counters and `active`; when the
/// scan finishes the counters are gone and the rows are all there.
#[test]
fn register_returns_before_the_scan_and_list_shows_live_progress() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);

    let started = Instant::now();
    let stats = d.registry.register("big", src.root()).expect("register");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(stats.files_seen, 0, "register returns zeroed stats");
    assert!(d.registry.is_indexing("big"));

    // The worker pre-counts, indexes the first chunk and holds there.
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));
    assert_eq!(gate.calls_for("big"), vec![500]);

    let listing = d
        .registry
        .list_with_runtime_status()
        .expect("list")
        .into_iter()
        .find(|l| l.row.name == "big")
        .expect("big is listed");
    assert_eq!(listing.indexing, Some((500, BIG)));
    assert_eq!(listing.row.status, SourceStatus::Active);
    assert!(
        listing.row.last_scanned_at.is_none(),
        "scan not recorded yet"
    );
    assert!(
        !d.registry.is_watching("big"),
        "no watcher until the scan is done"
    );

    // Over the wire: `active`, the counters named as a remote row names
    // them, and no counters on a row that is not being indexed.
    let mut client = d.connect();
    let list = client.call("source.list", json!({}));
    let big = row_of(&list, "big");
    assert_eq!(big["status"], "active");
    assert_eq!(big["index_done"], 500);
    assert_eq!(big["index_total"], BIG);
    let notes = row_of(&list, "notes");
    assert!(notes.get("index_done").is_none() && notes.get("index_total").is_none());

    // A first chunk's rows are readable while the scan is held.
    assert_eq!(unit_count(&d, "big"), 500);

    gate.open();
    wait_idle(&d, "big");
    assert!(wait_until(WAIT, || d.registry.is_watching("big")));
    assert_eq!(unit_count(&d, "big"), BIG as i64);
    let list = client.call("source.list", json!({}));
    let big = row_of(&list, "big");
    assert_eq!(big["status"], "active");
    assert!(big.get("index_done").is_none() && big.get("index_total").is_none());
    assert!(big["last_scanned_at"].is_i64(), "scan recorded: {big}");
    assert_eq!(
        gate.calls_for("big"),
        vec![500, 1000],
        "one call per full chunk"
    );
    d.close();
}

/// The golden path: ~5,000 files, the RPC reply comes back in under a
/// second with zeroed stats, `status: active` and the counters; the index
/// is complete afterwards.
#[test]
fn registering_five_thousand_files_over_rpc_returns_in_under_a_second() {
    let d = daemon();
    let src = files(5000);
    let mut client = d.connect();

    let started = Instant::now();
    let reply = client.call(
        "source.register",
        json!({ "name": "huge", "root": src.root().to_string_lossy() }),
    );
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "register took {took:?}");
    let result = &reply["result"];
    assert_eq!(result["files_seen"], 0);
    assert_eq!(result["units_written"], 0);
    assert_eq!(result["status"], "active");
    assert_eq!(result["index_done"], 0);
    assert_eq!(result["index_total"], 0);

    wait_idle(&d, "huge");
    assert_eq!(unit_count(&d, "huge"), 5000);
    d.close();
}

/// Refusals that need no scan stay in the call: nothing is queued, no row
/// is written.
#[test]
fn a_refused_register_queues_nothing() {
    let d = daemon();
    let src = files(3);
    let mut events = d.registry.subscribe();

    assert!(d
        .registry
        .register("ghost", "/no/such/folder/for/tephra")
        .is_err());
    assert!(matches!(
        d.registry.register("notes", src.root()),
        Err(RegistryError::Validation(_))
    ));
    assert!(matches!(
        d.registry.register("again", d.notes.root()),
        Err(RegistryError::Validation(_))
    ));
    assert!(!d.registry.is_indexing("ghost"));
    assert!(!d.registry.is_indexing("notes"));
    assert!(!d.registry.is_indexing("again"));
    assert_eq!(d.registry.queued_scans(), 0);
    let names = source_names(&d);
    assert_eq!(names, vec!["notes".to_string(), "other".to_string()]);
    assert!(
        events.try_recv().is_err(),
        "a refused register sends nothing"
    );
    d.close();
}

/// E9: `source.rename`, `source.promote` and `source.unpromote` are refused
/// with `source_indexing` while a local source is still being indexed, and
/// nothing changes; once it is done they are allowed.
#[test]
fn rename_promote_unpromote_are_refused_while_indexing() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    src.write("sub/inner.md", "# inner\n");
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));
    let mut client = d.connect();

    let renamed = client.call(
        "source.rename",
        json!({ "name": "big", "new_name": "huge" }),
    );
    assert_eq!(renamed["error"]["data"]["reason"], "source_indexing");
    assert!(renamed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("still being indexed"));

    let promoted = client.call(
        "source.promote",
        json!({ "name": "inner", "root": src.root().join("sub").to_string_lossy() }),
    );
    assert_eq!(promoted["error"]["data"]["reason"], "source_indexing");

    let unpromoted = client.call("source.unpromote", json!({ "name": "big" }));
    assert_eq!(unpromoted["error"]["data"]["reason"], "source_indexing");

    // Nothing changed.
    let names = source_names(&d);
    assert_eq!(names, vec!["big", "notes", "other"]);
    assert!(d.registry.is_indexing("big"));

    gate.open();
    wait_idle(&d, "big");
    let renamed = client.call(
        "source.rename",
        json!({ "name": "big", "new_name": "huge" }),
    );
    assert!(
        renamed.get("error").is_none(),
        "rename allowed after: {renamed}"
    );
    d.close();
}

/// E9: `source.rescan` of a source still being indexed cancels that scan
/// and starts again from the first file; the source ends fully indexed,
/// watched, with no scan left.
#[test]
fn rescan_during_indexing_cancels_and_restarts() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let registry = d.registry.clone();
    let rescan = std::thread::spawn(move || registry.rescan("big"));
    // The rescan has taken the running scan out of the registry (and is
    // waiting for its worker, held in the hook): release the worker.
    assert!(wait_until(WAIT, || !d.registry.is_indexing("big")));
    gate.open();
    let stats = rescan.join().unwrap().expect("rescan");
    assert_eq!(stats.files_seen, BIG);

    assert_eq!(unit_count(&d, "big"), BIG as i64);
    assert!(!d.registry.is_indexing("big"));
    assert!(
        wait_until(WAIT, || d.registry.is_watching("big")),
        "the restarted source is watched once its scan finished"
    );
    // The cancelled scan stopped at its next file: it never got to a
    // second chunk.
    assert_eq!(gate.calls_for("big"), vec![500]);
    d.close();
}

/// `source.unregister` of a source being indexed cancels the scan, waits
/// for the worker, and leaves no row of it behind.
#[test]
fn unregister_during_indexing_cancels_the_scan_and_leaves_nothing() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let registry = d.registry.clone();
    let unregister = std::thread::spawn(move || registry.unregister("big"));
    assert!(wait_until(WAIT, || !d.registry.is_indexing("big")));
    gate.open();
    unregister.join().unwrap().expect("unregister");

    assert_eq!(unit_count(&d, "big"), 0);
    let names = source_names(&d);
    assert_eq!(names, vec!["notes", "other"]);
    assert!(!d.registry.is_watching("big"));
    assert_eq!(gate.calls_for("big"), vec![500]);
    // The name is free again, and a new registration of it indexes fully.
    gate.open();
    d.registry
        .register_and_wait("big", src.root())
        .expect("register again");
    assert_eq!(unit_count(&d, "big"), BIG as i64);
    d.close();
}

/// G1: the root disappears mid-scan. The source stays registered, goes
/// `offline`, the counters are gone, and exactly one `source_changed`
/// says so.
#[test]
fn a_root_deleted_mid_scan_leaves_the_source_offline() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    let mut events = d.registry.subscribe();
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    std::fs::remove_dir_all(src.root()).expect("remove the root");
    gate.open();
    wait_idle(&d, "big");

    let mut client = d.connect();
    let list = client.call("source.list", json!({}));
    let big = row_of(&list, "big");
    assert_eq!(big["status"], "offline", "{big}");
    assert!(big.get("index_done").is_none() && big.get("index_total").is_none());
    assert!(!d.registry.is_watching("big"));
    // Its first chunk is kept, as for any offline source.
    assert_eq!(unit_count(&d, "big"), 500);

    let mut changed = 0;
    let mut added = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match events.try_recv() {
            Ok(DaemonEvent::SourceChanged { source, .. }) if source == "big" => changed += 1,
            Ok(DaemonEvent::SourceListChanged { .. }) => added += 1,
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(added, 1, "one push for the registration");
    assert_eq!(changed, 1, "one push for the state change");
    d.close();
}

/// G1: the OS refuses the root mid-scan. The source stays registered with
/// the runtime status `permission_denied`.
#[cfg(unix)]
#[test]
fn a_root_made_unreadable_mid_scan_is_permission_denied() {
    use std::os::unix::fs::PermissionsExt;

    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let root = src.root().to_path_buf();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&root).is_ok() {
        // Permissions are not enforced (running as root): nothing to test.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        gate.open();
        d.close();
        return;
    }
    gate.open();
    wait_idle(&d, "big");
    let mut client = d.connect();
    let list = client.call("source.list", json!({}));
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

    let big = row_of(&list, "big");
    assert_eq!(big["status"], "permission_denied", "{big}");
    assert!(big.get("index_done").is_none());
    assert!(!d.registry.is_watching("big"));
    d.close();
}

/// G1: at most two scans run at once; the rest wait their turn, listed as
/// `active` with nothing done, and all finish.
#[test]
fn only_two_scans_run_at_once_and_the_rest_queue() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let sources: Vec<TempSource> = (0..4).map(|_| files(600)).collect();
    for (i, src) in sources.iter().enumerate() {
        d.registry
            .register(&format!("s{i}"), src.root())
            .expect("register");
    }
    // Two workers reach their first chunk and hold; the other two wait.
    assert!(wait_until(WAIT, || gate.sources_seen().len() == 2));
    assert!(wait_until(WAIT, || d.registry.queued_scans() == 2));
    assert_eq!(gate.sources_seen().len(), 2, "never more than two at once");

    let listing = d.registry.list_with_runtime_status().unwrap();
    let running = |n: &str| {
        listing
            .iter()
            .find(|l| l.row.name == n)
            .and_then(|l| l.indexing)
    };
    let seen = gate.sources_seen();
    for i in 0..4 {
        let name = format!("s{i}");
        if seen.contains(&name) {
            assert_eq!(running(&name), Some((500, 600)), "{name} is running");
        } else {
            assert_eq!(running(&name), Some((0, 0)), "{name} is queued");
        }
    }

    gate.open();
    for i in 0..4 {
        wait_idle(&d, &format!("s{i}"));
        assert_eq!(unit_count(&d, &format!("s{i}")), 600);
    }
    assert_eq!(d.registry.queued_scans(), 0);
    d.close();
}

/// R13 through the new order: a file written while the scan runs is not
/// lost, and is indexed exactly once, because the watch is subscribed
/// before the walk and only drained after it.
#[test]
fn a_file_written_mid_scan_is_indexed_once_after_the_scan() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));
    assert!(!d.registry.is_watching("big"));

    src.write("late.md", "# Late\n");
    gate.open();
    wait_idle(&d, "big");
    assert!(wait_until(WAIT, || d.registry.is_watching("big")));
    // The OS watch is subscribed before the walk (R13), so it also reports
    // the files the fixture wrote just before registering; the watcher
    // re-checks all of them with the late one, which is slow on a busy
    // machine. A generous bound, ended by the condition as soon as it holds.
    assert!(
        wait_until(Duration::from_secs(120), || fixtures::unit_rows(
            &d.cache_path,
            "big",
            "late.md"
        )
        .is_some()),
        "the mid-scan file is indexed"
    );
    assert_eq!(unit_count(&d, "big"), BIG as i64 + 1);
    d.close();
}

/// G1: one push when the scan finishes, never one per chunk; and it reaches
/// the graph: a link into the new source resolves once it arrives.
#[test]
fn one_push_when_the_scan_finishes_not_one_per_chunk() {
    let d = daemon();
    let src = files(BIG);
    let mut events = d.registry.subscribe();
    let mut client = d.connect();
    let _ = client.call(
        "source.register",
        json!({ "name": "big", "root": src.root().to_string_lossy() }),
    );
    wait_idle(&d, "big");

    let mut changed = 0;
    let mut listed = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match events.try_recv() {
            Ok(DaemonEvent::SourceChanged { source, paths, .. }) if source == "big" => {
                // A watcher batch (FSEvents can report the files written
                // just before the register late) names files; the scan's
                // completion push is the whole source.
                if paths.is_empty() {
                    changed += 1;
                }
            }
            Ok(DaemonEvent::SourceListChanged { .. }) => listed += 1,
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(listed, 1, "one `added` push");
    assert_eq!(changed, 1, "one completion push for three chunks");

    // The forwarder refreshed the graph for it.
    assert!(wait_until(WAIT, || {
        let reply = client.call(
            "unit.resolve_link",
            json!({ "link": "[[n7]]", "default_source": "big" }),
        );
        reply.get("error").is_none()
    }));
    d.close();
}

/// `list()` and `list_with_runtime_status()` answer while the scan is parked
/// between two chunks (the registry's worker holds nothing then); the
/// per-call bound and the contention with a running scan are in
/// `concurrent_list_polls_stay_fast_active_and_monotonic_during_a_scan`.
#[test]
fn list_answers_while_a_scan_is_held_mid_chunk_boundary() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(BIG);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let registry: Arc<SourceRegistry> = d.registry.clone();
    for _ in 0..50 {
        let started = Instant::now();
        assert_eq!(registry.list().unwrap().len(), 3);
        assert_eq!(registry.list_with_runtime_status().unwrap().len(), 3);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    gate.open();
    wait_idle(&d, "big");
    d.close();
}

// ---------------------------------------------------------------------
// R1: the edge and failure matrix, the lock-free reads under contention,
// and the F4 disk-immutability checks.
// ---------------------------------------------------------------------

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Restores a directory's mode on drop, so a failed assertion never
/// leaves an unremovable tempdir behind.
#[cfg(unix)]
struct RestoreMode<'a>(&'a Path);

#[cfg(unix)]
impl Drop for RestoreMode<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// `(index_done, index_total)` of a wire row, when it carries them.
fn wire_progress(row: &Value) -> Option<(u64, u64)> {
    match (row.get("index_done"), row.get("index_total")) {
        (Some(done), Some(total)) => Some((done.as_u64()?, total.as_u64()?)),
        _ => None,
    }
}

/// `n` notes spread over twelve folders, so a scan has folders it has not
/// reached yet when a test changes the tree after the first chunk.
fn folders(n: usize) -> TempSource {
    let src = empty_source();
    for i in 0..n {
        src.write(&format!("d{}/n{i}.md", i % 12), &format!("# Note {i}\n"));
    }
    src
}

fn files_on_disk(root: &Path) -> usize {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .count()
}

/// E-empty/1-file: a source with no file, or one file, is indexed without a
/// stuck counter: the watcher starts, the counters are gone from the
/// registry and from the wire, the scan is recorded.
#[test]
fn empty_and_one_file_sources_finish_cleanly_and_start_the_watcher() {
    let d = daemon();
    let mut client = d.connect();
    for n in [0usize, 1] {
        let name = format!("tiny{n}");
        let src = files(n);
        let reply = client.call(
            "source.register",
            json!({ "name": name, "root": src.root().to_string_lossy() }),
        );
        let result = &reply["result"];
        assert_eq!(result["status"], "active", "{reply}");
        assert_eq!(result["files_seen"], 0, "zeroed stats: {reply}");

        wait_idle(&d, &name);
        assert!(
            wait_until(WAIT, || d.registry.is_watching(&name)),
            "{name}: the watcher starts once the scan is done"
        );
        assert_eq!(unit_count(&d, &name), n as i64);
        let listing = d
            .registry
            .list_with_runtime_status()
            .unwrap()
            .into_iter()
            .find(|l| l.row.name == name)
            .unwrap();
        assert_eq!(listing.indexing, None, "{name}: no stuck counters");
        assert_eq!(listing.row.status, SourceStatus::Active);
        let list = client.call("source.list", json!({}));
        let row = row_of(&list, &name);
        assert_eq!(row["status"], "active", "{row}");
        assert!(
            row.get("index_done").is_none() && row.get("index_total").is_none(),
            "{name}: progress is cleared: {row}"
        );
        assert!(row["last_scanned_at"].is_i64(), "{name}: scan recorded");
        assert_eq!(d.registry.queued_scans(), 0);
    }
    // The pool slot of each is free again: a source after them is scanned.
    let after = files(3);
    d.registry.register_and_wait("after", after.root()).unwrap();
    assert_eq!(unit_count(&d, "after"), 3);
    d.close();
}

/// Pre-count drift, growth: files created after the pre-count (in folders
/// the walk has not reached) are indexed, and at no point, in the registry
/// or on the wire, does `index_done` exceed `index_total`.
#[test]
fn files_created_after_the_pre_count_never_push_done_past_total() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = folders(1200);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));
    let mut client = d.connect();

    // After the pre-count (1200) and the first chunk: grow every folder.
    for dir in 0..12 {
        for k in 0..60 {
            src.write(
                &format!("d{dir}/late{k}.md"),
                &format!("# Late {dir} {k}\n"),
            );
        }
    }

    let check = |client: &mut fix_world::Client, expect_done: usize| {
        let (done, total) = d.registry.index_progress("big").expect("indexing");
        assert_eq!(done, expect_done);
        assert!(done <= total, "registry: done {done} > total {total}");
        let list = client.call("source.list", json!({}));
        let row = row_of(&list, "big");
        let (wire_done, wire_total) = wire_progress(&row).expect("progress on the wire");
        assert!(wire_done <= wire_total, "wire: {row}");
        assert_eq!(row["status"], "active");
        (total, wire_total)
    };
    check(&mut client, 500);
    gate.release(1);
    assert!(wait_until(WAIT, || gate.calls_for("big").len() == 2));
    check(&mut client, 1000);
    gate.release(1);
    // 1500 files done: more than the pre-count of 1200, so the walk saw
    // files that did not exist when the total was counted.
    assert!(wait_until(WAIT, || gate.calls_for("big").len() == 3));
    let (total, wire_total) = check(&mut client, 1500);
    assert!(total >= 1500 && wire_total >= 1500, "the total grew");

    gate.open();
    wait_idle(&d, "big");
    assert!(wait_until(WAIT, || d.registry.is_watching("big")));
    let list = client.call("source.list", json!({}));
    let row = row_of(&list, "big");
    assert_eq!(row["status"], "active");
    assert!(wire_progress(&row).is_none(), "counters cleared: {row}");

    // A rescan brings the files the walk had already passed in line.
    d.registry.rescan("big").expect("rescan");
    assert_eq!(unit_count(&d, "big"), files_on_disk(src.root()) as i64);
    d.close();
}

/// Pre-count drift, shrinkage: files deleted after the pre-count leave the
/// scan finishing below its total: no underflow, no panic, no stuck
/// counters, the source ends active and watched.
#[test]
fn files_deleted_after_the_pre_count_finish_cleanly() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = folders(1200);
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));
    let mut client = d.connect();

    for i in 0..1200usize {
        if i / 12 >= 40 {
            std::fs::remove_file(src.root().join(format!("d{}/n{i}.md", i % 12))).unwrap();
        }
    }
    let on_disk = files_on_disk(src.root());
    assert_eq!(on_disk, 480);

    let mut samples = Vec::new();
    std::thread::scope(|scope| {
        let poll = scope.spawn(|| {
            while d.registry.is_indexing("big") {
                if let Some((done, total)) = d.registry.index_progress("big") {
                    samples.push((done, total));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        gate.open();
        poll.join().unwrap();
    });
    assert!(
        samples.iter().all(|(done, total)| done <= total),
        "done never passes total: {samples:?}"
    );
    wait_idle(&d, "big");
    assert!(wait_until(WAIT, || d.registry.is_watching("big")));
    let list = client.call("source.list", json!({}));
    let row = row_of(&list, "big");
    assert_eq!(row["status"], "active", "{row}");
    assert!(wire_progress(&row).is_none(), "counters cleared: {row}");

    d.registry.rescan("big").expect("rescan");
    assert_eq!(unit_count(&d, "big"), on_disk as i64);
    d.close();
}

/// E4 through the wire: every refusal that needs no scan comes back from the
/// call with its reason code, writes no row, queues no scan and sends no
/// event.
#[test]
fn the_validation_refusals_all_fail_synchronously_with_their_reason() {
    let d = daemon();
    let mut client = d.connect();

    // A source whose parent folder is then offered as a source.
    let outer = empty_source();
    outer.mkdir("inner");
    d.registry
        .register_and_wait("inner", outer.root().join("inner"))
        .expect("inner");
    d.notes.mkdir("sub");
    let plain = files(2);
    plain.write("file.md", "# a file\n");
    let mut events = d.registry.subscribe();

    let mut cases: Vec<(&str, String, String, &str)> = vec![
        (
            "missing",
            "ghost".into(),
            "/no/such/folder/for/tephra".into(),
            "not_a_folder",
        ),
        (
            "a file",
            "afile".into(),
            plain.root().join("file.md").to_string_lossy().into(),
            "not_a_folder",
        ),
        (
            "duplicate name",
            "notes".into(),
            plain.root().to_string_lossy().into(),
            "name_taken",
        ),
        (
            "duplicate name, other case",
            "NOTES".into(),
            plain.root().to_string_lossy().into(),
            "name_taken",
        ),
        (
            "duplicate root",
            "again".into(),
            d.notes.root().to_string_lossy().into(),
            "is_a_source_root",
        ),
        (
            "nested inside a source",
            "nested".into(),
            d.notes.root().join("sub").to_string_lossy().into(),
            "nested_source",
        ),
        (
            "an ancestor of a source",
            "ancestor".into(),
            outer.root().to_string_lossy().into(),
            "nested_source",
        ),
    ];
    #[cfg(unix)]
    let locked = {
        use std::os::unix::fs::PermissionsExt;
        let locked = empty_source();
        locked.write("a.md", "# a\n");
        let root = locked.root().to_path_buf();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&root).is_ok() {
            eprintln!("permissions are not enforced here: permission_denied case skipped");
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            cases.push((
                "permission denied",
                "locked".into(),
                root.to_string_lossy().into(),
                "not_readable",
            ));
        }
        locked
    };
    #[cfg(unix)]
    let _restore = RestoreMode(locked.root());

    for (what, name, root, reason) in &cases {
        let started = Instant::now();
        let reply = client.call("source.register", json!({ "name": name, "root": root }));
        assert!(started.elapsed() < Duration::from_secs(1), "{what}");
        assert_eq!(reply["error"]["data"]["reason"], *reason, "{what}: {reply}");
        assert!(reply.get("result").is_none(), "{what}: {reply}");
        assert!(!d.registry.is_indexing(name), "{what}: nothing queued");
    }
    assert_eq!(d.registry.queued_scans(), 0);
    assert_eq!(source_names(&d), vec!["inner", "notes", "other"]);
    for (_, name, _, _) in &cases {
        if name != "notes" {
            assert_eq!(unit_count(&d, name), 0, "{name}: no row");
        }
    }
    let mut pushed = Vec::new();
    while let Ok(event) = events.try_recv() {
        pushed.push(event);
    }
    assert!(
        pushed.iter().all(|e| match e {
            DaemonEvent::SourceListChanged { .. } => false,
            DaemonEvent::SourceChanged { source, .. } =>
                !cases.iter().any(|(_, name, _, _)| name == source),
        }),
        "a refused register announces nothing: {pushed:?}"
    );
    d.registry.unregister("inner").unwrap();
    d.close();
}

/// G6: `source.list` and a `tephractl status` (which is `source.list`) are
/// answered over HTTP and the WebSocket, many at once, while a 3,000-file
/// scan runs, and each reply is under a second, keeps `status: active` and
/// shows `index_done` only ever rising, never past `index_total`. The scan
/// commits in chunks of 500: one hook call per chunk.
#[test]
fn concurrent_list_polls_stay_fast_active_and_monotonic_during_a_scan() {
    struct Sample {
        took: Duration,
        status: String,
        progress: Option<(u64, u64)>,
    }
    fn sample_of(took: Duration, reply: &Value) -> Sample {
        let row = row_of(reply, "big");
        Sample {
            took,
            status: row["status"].as_str().unwrap_or_default().to_string(),
            progress: wire_progress(&row),
        }
    }

    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = files(3000);
    let reply = d.connect().call(
        "source.register",
        json!({ "name": "big", "root": src.root().to_string_lossy() }),
    );
    assert_eq!(reply["result"]["status"], "active");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let url = format!("http://{}/rpc", d.addr);
    let stop = Arc::new(AtomicBool::new(false));
    let pollers: Vec<_> = (0..3)
        .map(|_| {
            let (url, token, stop) = (url.clone(), d.token.clone(), stop.clone());
            d.rt.spawn(async move {
                let http = reqwest::Client::new();
                let mut samples = Vec::new();
                loop {
                    let started = Instant::now();
                    let reply: Value = http
                        .post(&url)
                        .bearer_auth(&token)
                        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "source.list", "params": {}}))
                        .send()
                        .await
                        .expect("http reply")
                        .json()
                        .await
                        .expect("json");
                    samples.push(sample_of(started.elapsed(), &reply));
                    if stop.load(Ordering::SeqCst) {
                        return samples;
                    }
                    tokio::time::sleep(Duration::from_millis(3)).await;
                }
            })
        })
        .collect();

    // While the scan is held between chunks, then while it runs on.
    let mut client = d.connect();
    let mut over_ws = Vec::new();
    let poll_ws = |client: &mut fix_world::Client| {
        let started = Instant::now();
        let reply = client.call("source.list", json!({}));
        sample_of(started.elapsed(), &reply)
    };
    for _ in 0..30 {
        over_ws.push(poll_ws(&mut client));
    }
    assert_eq!(
        over_ws.last().unwrap().progress,
        Some((500, 3000)),
        "held after the first chunk"
    );
    gate.open();
    while d.registry.is_indexing("big") {
        over_ws.push(poll_ws(&mut client));
    }
    over_ws.push(poll_ws(&mut client));
    stop.store(true, Ordering::SeqCst);

    let mut all = vec![over_ws];
    for poller in pollers {
        all.push(d.rt.block_on(poller).expect("poller"));
    }
    for (who, samples) in all.iter().enumerate() {
        assert!(
            samples.len() >= 3,
            "poller {who}: {} samples",
            samples.len()
        );
        let mut last_done = 0;
        let mut finished = false;
        for s in samples {
            assert!(
                s.took < Duration::from_secs(1),
                "poller {who}: a list took {:?}",
                s.took
            );
            assert_eq!(s.status, "active", "poller {who}");
            match s.progress {
                Some((done, total)) => {
                    assert!(!finished, "poller {who}: progress came back");
                    assert!(done >= last_done, "poller {who}: {done} < {last_done}");
                    assert!(done <= total, "poller {who}: {done} > {total}");
                    assert_eq!(total, 3000);
                    last_done = done;
                }
                None => finished = true,
            }
        }
        assert!(finished, "poller {who} saw the counters clear");
        assert!(last_done >= 500, "poller {who} saw the held chunk");
    }

    // Chunked commits: the hook was called once per 500 rows, in order.
    let calls = gate.calls_for("big");
    assert!(calls.len() >= 5, "{calls:?}");
    for (i, done) in calls.iter().enumerate() {
        assert_eq!(*done, 500 * (i + 1), "{calls:?}");
    }
    assert_eq!(unit_count(&d, "big"), 3000);
    d.close();
}

/// A snapshot of everything under `root`: path, kind, size, mtime and a
/// hash of the bytes. The root itself is `.`.
fn snapshot(root: &Path) -> BTreeMap<String, (bool, u64, Option<std::time::SystemTime>, u64)> {
    let mut map = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.expect("walk the snapshot");
        let meta = entry.metadata().expect("metadata");
        let rel = entry.path().strip_prefix(root).unwrap();
        let rel = if rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            rel.to_string_lossy().into_owned()
        };
        let hash = if meta.is_file() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::fs::read(entry.path()).unwrap().hash(&mut h);
            h.finish()
        } else {
            0
        };
        map.insert(rel, (meta.is_dir(), meta.len(), meta.modified().ok(), hash));
    }
    map
}

/// A folder with everything a scan reads: notes with links, tags and
/// block ids over several folders, a non-note, an ignore file, ignored
/// folders.
fn rich_tree(n: usize) -> TempSource {
    let src = folders(n);
    for i in 0..n.min(50) {
        src.write(
            &format!("linked/l{i}.md"),
            &format!("# L{i}\n\nSee [[n{i}]] and [md](../d0/n0.md) #tag{i}\n\nA para. ^blk{i}\n"),
        );
    }
    src.write("notes.txt", "not a note\n");
    src.write(".tephraignore", "skipme/\n");
    src.write("skipme/x.md", "# skipped\n");
    src.write(".git/HEAD", "ref: refs/heads/main\n");
    src.write("node_modules/p/i.md", "# never\n");
    src
}

/// F4: a whole scan, to the end and the watcher started, touches no byte,
/// no mtime and no file of the registered folder.
#[test]
fn a_finished_scan_leaves_the_folder_untouched() {
    let d = daemon();
    let src = rich_tree(1200);
    let before = snapshot(src.root());
    d.registry
        .register_and_wait("big", src.root())
        .expect("register");
    assert!(wait_until(WAIT, || d.registry.is_watching("big")));
    assert_eq!(snapshot(src.root()), before);
    d.registry.rescan("big").expect("rescan");
    assert_eq!(snapshot(src.root()), before, "a rescan too");
    d.close();
}

/// F4: cancelling a scan (a rescan restart, an unregister) leaves the
/// folder as it was.
#[test]
fn cancelling_a_scan_leaves_the_folder_untouched() {
    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));

    let restarted = rich_tree(1200);
    let before = snapshot(restarted.root());
    d.registry
        .register("restarted", restarted.root())
        .expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("restarted").is_empty()));
    let registry = d.registry.clone();
    let rescan = std::thread::spawn(move || registry.rescan("restarted"));
    assert!(wait_until(WAIT, || !d.registry.is_indexing("restarted")));
    gate.open();
    rescan.join().unwrap().expect("rescan");
    assert_eq!(snapshot(restarted.root()), before, "after the restart");

    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let removed = rich_tree(1200);
    let before = snapshot(removed.root());
    d.registry
        .register("removed", removed.root())
        .expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("removed").is_empty()));
    let registry = d.registry.clone();
    let unregister = std::thread::spawn(move || registry.unregister("removed"));
    assert!(wait_until(WAIT, || !d.registry.is_indexing("removed")));
    gate.open();
    unregister.join().unwrap().expect("unregister");
    assert_eq!(snapshot(removed.root()), before, "after the unregister");
    d.close();
}

/// F4: a scan that fails half way (the OS refuses the root) leaves the
/// folder as it was, and the source `permission_denied`, no worker held.
#[cfg(unix)]
#[test]
fn a_scan_that_fails_mid_way_leaves_the_folder_untouched() {
    use std::os::unix::fs::PermissionsExt;

    let d = daemon();
    let gate = Gate::closed();
    d.registry.set_scan_chunk_hook(Some(gate.hook()));
    let src = rich_tree(1200);
    let before = snapshot(src.root());
    d.registry.register("big", src.root()).expect("register");
    assert!(wait_until(WAIT, || !gate.calls_for("big").is_empty()));

    let root = src.root().to_path_buf();
    let _restore = RestoreMode(&root);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&root).is_ok() || running_as_root() {
        eprintln!("permissions are not enforced here: nothing to test");
        gate.open();
        d.close();
        return;
    }
    gate.open();
    wait_idle(&d, "big");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut client = d.connect();
    let list = client.call("source.list", json!({}));
    assert_eq!(row_of(&list, "big")["status"], "permission_denied");
    assert_eq!(snapshot(&root), before);

    // The pool slot was given back: the next scan runs to its end.
    let next = files(5);
    d.registry.register_and_wait("next", next.root()).unwrap();
    assert_eq!(unit_count(&d, "next"), 5);
    d.close();
}
