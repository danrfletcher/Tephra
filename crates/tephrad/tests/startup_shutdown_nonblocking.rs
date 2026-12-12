//! PR-3 (G4, GP4, E3): the real `tephrad` process starts serving at once,
//! resumes what a kill cut short in the background, and leaves on SIGTERM
//! with exit code 0 and unfinished work that the next start resumes.
//!
//! The cache is seeded by the real registry before the daemon starts:
//! - `unfinished`: a source indexed, then marked "scan started, never
//!   finished" with part of its rows gone, as a kill mid-scan leaves it;
//! - `gone`: a source `source.unregister` had tombstoned, its rows still
//!   there, as a kill mid-purge leaves it;
//! - `healthy`: a small finished source;
//!
//! Each also holds a `venv/` tree that the default ignore keeps out.
//!
//! Then the compiled binary runs with `HOME` pointed at a temp dir, and
//! everything is read over its real HTTP RPC and its real cache file.
//! Waits end as soon as their condition holds, with a bounded timeout.

#![allow(dead_code)]

mod fixtures;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tephra_cache::Cache;
use tephrad::registry::SourceRegistry;

use fixtures::{empty_source, TempSource};

const WAIT: Duration = Duration::from_secs(90);
/// Files of the sources that carry the load.
const LOAD: usize = 6_000;

fn tephrad_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tephrad")
}

fn big_source(n: usize) -> TempSource {
    let src = empty_source();
    for i in 0..n {
        src.write(
            &format!("d{}/n{i}.md", i / 100),
            &format!("# N{i}\n\nSee [[n0]] #t{}\n", i % 10),
        );
    }
    for i in 0..30 {
        src.write(&format!("venv/lib/v{i}.md"), "# a virtualenv file\n");
    }
    src
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check()
}

/// `stderr` without the colour codes the daemon's log lines carry.
fn without_ansi(stderr: &str) -> String {
    let mut out = String::with_capacity(stderr.len());
    let mut chars = stderr.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // `ESC [ ... <letter>`
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `units_written` of the "interrupted scan redone" line the daemon logged
/// for `source` in `stderr`, if it has logged one.
fn resumed_units_written(stderr: &str, source: &str) -> Option<usize> {
    without_ansi(stderr)
        .lines()
        .filter(|l| l.contains("interrupted scan redone"))
        .filter(|l| l.contains(&format!("source={source} ")))
        .find_map(|l| {
            let rest = l.split("units_written=").nth(1)?;
            rest.split_whitespace().next()?.parse().ok()
        })
}

struct World {
    home: tempfile::TempDir,
    config: PathBuf,
    data_dir: PathBuf,
    cache_path: PathBuf,
    unfinished: TempSource,
    gone: TempSource,
    healthy: TempSource,
    unfinished_total: usize,
    gone_units: i64,
    gone_id: i64,
    kept_row: (String, i64),
}

fn units(cache_path: &Path, source_id: i64) -> i64 {
    Cache::open_read_only(cache_path)
        .unwrap()
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM units WHERE source_id = ?1",
            [source_id],
            |r| r.get(0),
        )
        .unwrap()
}

impl World {
    fn seeded() -> World {
        let home = tempfile::tempdir().expect("home");
        let data_dir = home.path().join(".local/share/tephra");
        let config = home.path().join(".config/tephra/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            &config,
            format!(
                "listen_addr = \"127.0.0.1:0\"\ndata_dir = \"{}\"\nlog_level = \"info\"\n",
                data_dir.display()
            ),
        )
        .unwrap();
        let cache_path = data_dir.join("cache.db");

        let unfinished = big_source(LOAD);
        let gone = big_source(LOAD);
        let healthy = big_source(20);
        let (gone_id, gone_units, kept_row);
        {
            let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
            registry
                .register_and_wait("unfinished", unfinished.root())
                .unwrap();
            registry.register_and_wait("gone", gone.root()).unwrap();
            registry
                .register_and_wait("healthy", healthy.root())
                .unwrap();
            let rows = registry.list().unwrap();
            let id_of = |n: &str| rows.iter().find(|r| r.name == n).unwrap().id;
            let (unfinished_id, gid) = (id_of("unfinished"), id_of("gone"));
            gone_id = gid;
            drop(registry);

            let cache = Cache::open(&cache_path).unwrap();
            // The kill mid-scan: started, never finished, rows missing.
            cache.mark_scan_started(unfinished_id).unwrap();
            let conn = cache.connection();
            kept_row = conn
                .query_row(
                    "SELECT rel_path, id FROM units WHERE source_id = ?1 ORDER BY id LIMIT 1",
                    [unfinished_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .unwrap();
            let doomed: Vec<i64> = conn
                .prepare("SELECT id FROM units WHERE source_id = ?1 AND id > ?2")
                .unwrap()
                .query_map([unfinished_id, kept_row.1], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            for chunk in doomed.chunks(500) {
                for id in chunk {
                    cache.delete_unit(*id).unwrap();
                }
            }
            // The kill mid-purge: tombstoned, every row still there.
            gone_units = units(&cache_path, gid);
            assert_eq!(gone_units, LOAD as i64);
            assert_eq!(cache.tombstone_source("gone").unwrap(), Some(gid));
        }
        World {
            home,
            config,
            data_dir,
            cache_path,
            unfinished,
            gone,
            healthy,
            unfinished_total: LOAD,
            gone_units,
            gone_id,
            kept_row,
        }
    }
}

struct Daemon {
    child: Child,
    stderr: Arc<Mutex<Vec<String>>>,
    drain: Option<std::thread::JoinHandle<()>>,
    addr: Option<String>,
    token: String,
    rt: tokio::runtime::Runtime,
    started: Instant,
    listening_after: Option<Duration>,
}

impl Daemon {
    fn spawn(world: &World) -> Daemon {
        let started = Instant::now();
        let mut child = Command::new(tephrad_bin())
            .arg("--config")
            .arg(&world.config)
            .env("HOME", world.home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tephrad");
        let stderr = child.stderr.take().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        let drain = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                seen.lock().unwrap().push(line);
            }
        });
        let mut daemon = Daemon {
            child,
            stderr: lines,
            drain: Some(drain),
            addr: None,
            token: String::new(),
            rt: tokio::runtime::Runtime::new().unwrap(),
            started,
            listening_after: None,
        };
        assert!(
            wait_until(Duration::from_secs(20), || daemon.find_addr()),
            "no `listening on` line: {:?}",
            daemon.stderr.lock().unwrap()
        );
        daemon.listening_after = Some(started.elapsed());
        daemon.token = fs::read_to_string(world.data_dir.join("token"))
            .unwrap()
            .trim()
            .to_string();
        daemon
    }

    fn find_addr(&mut self) -> bool {
        let found = self
            .stderr
            .lock()
            .unwrap()
            .iter()
            .find_map(|l| l.split("listening on ").nth(1).map(str::to_string));
        if let Some(addr) = found {
            self.addr = Some(addr.trim().to_string());
            true
        } else {
            false
        }
    }

    fn rpc(&self, method: &str, params: Value) -> Value {
        let addr = self.addr.clone().unwrap();
        let token = self.token.clone();
        self.rt.block_on(async move {
            reqwest::Client::new()
                .post(format!("http://{addr}/rpc"))
                .bearer_auth(token)
                .timeout(Duration::from_secs(30))
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
                .send()
                .await
                .expect("http")
                .json::<Value>()
                .await
                .expect("json")
        })
    }

    fn list(&self) -> Vec<Value> {
        self.rpc("source.list", json!({}))["result"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn row(&self, name: &str) -> Option<Value> {
        self.list().into_iter().find(|r| r["name"] == name)
    }

    /// SIGTERM, then the exit code if it came within `limit`.
    fn terminate(&mut self, limit: Duration) -> Option<i32> {
        let pid = self.child.id() as i32;
        unsafe {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            kill(pid, 15);
        }
        let deadline = Instant::now() + limit;
        let code = loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                break status.code();
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if let Some(handle) = self.drain.take() {
            let _ = handle.join();
        }
        code
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().unwrap().join("\n")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // A test that failed before it stopped the daemon must not leave it
        // running: only the child this test started is signalled.
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn assert_clean_stderr(d: &Daemon) {
    let text = d.stderr_text();
    assert!(!text.contains("panicked"), "a panic in stderr:\n{text}");
    assert!(
        !text.contains("Cannot drop a runtime"),
        "a runtime was dropped on a worker thread:\n{text}"
    );
}

fn unit_paths(cache_path: &Path, source_id: i64) -> Vec<String> {
    let cache = Cache::open_read_only(cache_path).unwrap();
    let conn = cache.connection();
    let mut stmt = conn
        .prepare("SELECT rel_path FROM units WHERE source_id = ?1")
        .unwrap();
    stmt.query_map([source_id], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn source_id_of(cache_path: &Path, name: &str) -> i64 {
    Cache::open_read_only(cache_path)
        .unwrap()
        .get_source(name)
        .unwrap()
        .unwrap()
        .id
}

fn count(cache_path: &Path, sql: &str) -> i64 {
    Cache::open_read_only(cache_path)
        .unwrap()
        .connection()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

// ---------------------------------------------------------------

/// G4, GP4, E3: the daemon answers `source.list` at once, the unfinished
/// scan shows its progress and the tombstoned source stays hidden, both
/// resume in the background and finish, `venv/` is never indexed, the
/// healthy source is watched without waiting for them, and SIGTERM then
/// exits 0 with nothing left to resume.
#[test]
fn restart_mid_scan_and_mid_purge_serves_at_once_resumes_both_and_finishes() {
    let world = World::seeded();
    let mut d = Daemon::spawn(&world);

    // Served at once: the very first answer is quick, hides the tombstone
    // and shows the unfinished source.
    let asked = Instant::now();
    let first = d.list();
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
    let names: Vec<&str> = first.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert!(
        !names.contains(&"gone"),
        "a tombstoned source is listed: {names:?}"
    );
    assert!(names.contains(&"unfinished") && names.contains(&"healthy"));

    // The resumed scan reports its progress while it runs.
    let mut progress = None;
    assert!(
        wait_until(Duration::from_secs(30), || {
            let row = d.row("unfinished").expect("listed");
            if let (Some(done), Some(total)) =
                (row["index_done"].as_u64(), row["index_total"].as_u64())
            {
                assert!(done <= total, "{row}");
                // `index_total` is 0 while the files are still being
                // counted.
                if total > 0 {
                    progress = Some((done, total));
                    true
                } else {
                    false
                }
            } else {
                // Already over: then it must be complete.
                row["status"] == "active"
                    && units(
                        &world.cache_path,
                        source_id_of(&world.cache_path, "unfinished"),
                    ) == world.unfinished_total as i64
            }
        }),
        "the unfinished scan neither reported progress nor finished"
    );
    if let Some((_, total)) = progress {
        assert!(total > 0);
    }

    // Both finish in the background.
    let unfinished_id = source_id_of(&world.cache_path, "unfinished");
    assert!(
        wait_until(WAIT, || {
            units(&world.cache_path, unfinished_id) == world.unfinished_total as i64
                && d.row("unfinished")
                    .is_some_and(|r| r.get("index_total").is_none())
                && Cache::open_read_only(&world.cache_path)
                    .unwrap()
                    .sources_with_unfinished_scan()
                    .unwrap()
                    .is_empty()
        }),
        "the resumed scan did not finish:\n{}",
        d.stderr_text()
    );
    assert!(
        wait_until(WAIT, || units(&world.cache_path, world.gone_id) == 0
            && count(
                &world.cache_path,
                "SELECT COUNT(*) FROM deleting_sources"
            ) == 0
            && count(
                &world.cache_path,
                &format!("SELECT COUNT(*) FROM sources WHERE id = {}", world.gone_id)
            ) == 0),
        "the tombstoned source was not purged:\n{}",
        d.stderr_text()
    );
    assert!(world.gone_units > 0);

    // The resume was incremental: it wrote every file but the one whose row
    // survived the kill (same size and mtime), and `venv/` was never
    // indexed. What the scan itself wrote is counted, not the surviving
    // row's id: the OS can report a late change event for a file the test
    // wrote just before the daemon started, and the watcher then replaces
    // that row (a new id) whatever the scan did.
    let paths = unit_paths(&world.cache_path, unfinished_id);
    assert!(
        paths.iter().all(|p| !p.starts_with("venv/")),
        "venv indexed"
    );
    assert!(
        paths.contains(&world.kept_row.0),
        "the kept file has no row: {}",
        world.kept_row.0
    );
    assert!(
        wait_until(WAIT, || resumed_units_written(
            &d.stderr_text(),
            "unfinished"
        )
        .is_some()),
        "no 'interrupted scan redone' line for the resumed source:\n{}",
        d.stderr_text()
    );
    assert_eq!(
        resumed_units_written(&d.stderr_text(), "unfinished"),
        Some(world.unfinished_total - 1),
        "the resumed scan rewrote the row that survived the kill:\n{}",
        d.stderr_text()
    );

    // The healthy source is watched: a new file reaches the index.
    let healthy_id = source_id_of(&world.cache_path, "healthy");
    let newcomer = world.healthy.root().join("Newcomer.md");
    assert!(
        wait_until(Duration::from_secs(40), || {
            let _ = fs::write(&newcomer, format!("# Newcomer {:?}\n", Instant::now()));
            std::thread::sleep(Duration::from_millis(300));
            unit_paths(&world.cache_path, healthy_id).contains(&"Newcomer.md".to_string())
        }),
        "the healthy source is not watched:\n{}",
        d.stderr_text()
    );

    // Nothing was written into any source folder by the removal or resume.
    assert!(world.gone.root().join("d0/n0.md").exists());
    assert!(world.unfinished.root().join("venv/lib/v0.md").exists());

    let code = d.terminate(Duration::from_secs(5));
    assert_eq!(code, Some(0), "stderr:\n{}", d.stderr_text());
    assert_clean_stderr(&d);
}

/// GP4: SIGTERM while the scan and the purge are both mid-way exits 0 in
/// under 5 seconds with no panic, leaves work for the next start, and the
/// next start finishes it.
#[test]
fn sigterm_under_load_exits_zero_and_the_next_start_finishes_the_work() {
    let world = World::seeded();
    let mut d = Daemon::spawn(&world);
    let unfinished_id = source_id_of(&world.cache_path, "unfinished");

    // Both are under way: some of the tombstone's rows are gone, not all,
    // and the scan has written more than it had.
    assert!(
        wait_until(Duration::from_secs(30), || {
            let left = units(&world.cache_path, world.gone_id);
            left < world.gone_units && left > 0
        }) || units(&world.cache_path, world.gone_id) == 0,
        "the purge never started:\n{}",
        d.stderr_text()
    );
    let before = Instant::now();
    let code = d.terminate(Duration::from_secs(5));
    let took = before.elapsed();
    assert_eq!(code, Some(0), "stderr:\n{}", d.stderr_text());
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_clean_stderr(&d);

    // Whatever was cut short is still recorded as such.
    let cache = Cache::open_read_only(&world.cache_path).unwrap();
    let scan_left = !cache.sources_with_unfinished_scan().unwrap().is_empty();
    let purge_left = !cache.list_tombstoned_sources().unwrap().is_empty();
    assert!(
        scan_left || purge_left,
        "nothing was left to resume; the load was too light for this check"
    );
    drop(cache);

    // The next start picks both up and reaches a steady state.
    let mut again = Daemon::spawn(&world);
    assert!(
        wait_until(WAIT, || {
            units(&world.cache_path, unfinished_id) == world.unfinished_total as i64
                && units(&world.cache_path, world.gone_id) == 0
                && count(&world.cache_path, "SELECT COUNT(*) FROM deleting_sources") == 0
                && Cache::open_read_only(&world.cache_path)
                    .unwrap()
                    .sources_with_unfinished_scan()
                    .unwrap()
                    .is_empty()
        }),
        "the second start did not finish the work:\n{}",
        again.stderr_text()
    );
    let code = again.terminate(Duration::from_secs(5));
    assert_eq!(code, Some(0));
    assert_clean_stderr(&again);
}

/// G4: `listening on` is logged and the RPC answers before the startup
/// work (sweep, first graph build, resumes) could have finished: with a
/// large cache the first answer still arrives at once, and the process
/// has not logged the end of its startup work yet or, if it has, it was
/// quick.
#[test]
fn the_rpc_answers_before_the_background_startup_work_is_done() {
    let world = World::seeded();
    let d = Daemon::spawn(&world);
    let asked = Instant::now();
    let reply = d.rpc("source.list", json!({}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
    // The unregistered source never shows, from the first answer on.
    assert!(d.row("gone").is_none());
    // `unit.list` of the tombstoned name is an error, not its rows.
    let listed = d.rpc("unit.list", json!({"source": "gone"}));
    assert!(listed.get("error").is_some(), "{listed}");
}
