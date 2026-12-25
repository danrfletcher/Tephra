//! A repo with a local clone leaves a whole-account GitHub source and stays
//! out, while a poll, a first index or an add is running too. A real daemon
//! on a `FakeClock` against the fake GitHub; clones are made by writing
//! `.git/config` by hand in temporary folders, and passes are run with
//! `check_clones_now`, never by waiting for a tick.

mod remote_support;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use remote_support::{
    index_snapshot, item_rows, seed_cached_copy, Daemon, Fake, MemStore, Tuning, QUIET,
};
use serde_json::{json, Value};
use tephra_cache::{AccountRepoRow, Cache};
use tephra_remote::testing::GithubLimit;
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::registry::DaemonEvent;

const SRC: &str = "gh";
const ALPHA: &str = "danrfletcher/alpha";
const BETA: &str = "danrfletcher/Beta";
const COURSE: &str = "northcoders/course";

fn add_repo(fake: &Fake, full: &str, term: &str) {
    fake.gh.add_repo(full, "main");
    fake.gh.put_file(
        full,
        "main",
        "README.md",
        format!("# {full}\n\nA paragraph about the {term}.\n").as_bytes(),
    );
    fake.gh.put_file(
        full,
        "main",
        "docs/guide.md",
        format!("# Guide\n\nAlso {term}guide.\n").as_bytes(),
    );
}

/// A daemon on a fake clock, and a home of its own for local folders.
struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    d: Daemon,
    home: tempfile::TempDir,
}

impl World {
    /// `alpha`, `Beta` and an organisation's `course`; nothing added yet.
    fn new() -> World {
        Self::with(|fake| {
            add_repo(fake, ALPHA, "zebrafinch");
            add_repo(fake, BETA, "yellowhammer");
            add_repo(fake, COURSE, "xenops");
        })
    }

    fn with(build: impl FnOnce(&Fake)) -> World {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_gated(clock.clone());
        fake.gh.set_login("danrfletcher");
        fake.gh.set_org_owner("northcoders", true);
        build(&fake);
        let d = start(&fake, &clock, None, false);
        World {
            fake,
            clock,
            d,
            home: tempfile::tempdir().expect("home"),
        }
    }

    /// `World::new` with the account added and indexed.
    fn added() -> World {
        let w = World::new();
        w.add();
        w
    }

    fn add(&self) -> Value {
        let reply = self.d.ok("source.add_github", json!({ "name": SRC }));
        self.d.wait_active(SRC);
        self.d.connect().drain_graph_changed(QUIET);
        reply
    }

    /// Registers the local source `dev`, with nothing in it but a note.
    fn register_dev(&self) -> PathBuf {
        let dir = self.home.path().join("dev");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.md"), "# Notes\n").unwrap();
        self.d
            .registry
            .register_and_wait("dev", dir.clone())
            .expect("register dev");
        dir
    }

    /// A clone of `full` in the folder `rel` of the source `dev`.
    fn clone_of(&self, rel: &str, full: &str) -> PathBuf {
        let dir = self.home.path().join("dev").join(rel);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(
            dir.join(".git/config"),
            format!(
                "[remote \"origin\"]\n\turl = https://someone:sekretpassword@github.com/{}.git\n",
                full.to_lowercase()
            ),
        )
        .unwrap();
        // Discovery looks in the folders that hold indexed files.
        if !dir.join("local.md").exists() {
            fs::write(dir.join("local.md"), "# local\n").unwrap();
            self.d.registry.rescan("dev").expect("rescan");
        }
        dir
    }

    /// Clones `full` into `dev` and runs one pass, which finds it.
    fn skip(&self, rel: &str, full: &str) {
        if !self.home.path().join("dev").exists() {
            self.register_dev();
        }
        self.clone_of(rel, full);
        self.pass();
    }

    fn pass(&self) {
        self.d.registry.check_clones_now(true);
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("cache")
    }

    fn rows(&self) -> Vec<AccountRepoRow> {
        self.cache().remote_account_repos(SRC).expect("rows")
    }

    fn row(&self, full: &str) -> AccountRepoRow {
        self.rows()
            .into_iter()
            .find(|r| format!("{}/{}", r.owner, r.repo) == full)
            .unwrap_or_else(|| panic!("no row for {full}"))
    }

    /// The repo holds nothing and its row says so.
    fn assert_cleared(&self, full: &str) {
        let row = self.row(full);
        assert_eq!((row.head_sha, row.pushed_at), (None, None), "{full}");
        assert_eq!(self.items_under(full), 0, "items of {full}");
        assert_eq!(self.units_under(full), 0, "units of {full}");
    }

    fn items_under(&self, full: &str) -> usize {
        let prefix = format!("{full}/");
        item_rows(&self.d.cache_path, SRC)
            .iter()
            .filter(|i| i.path.starts_with(&prefix))
            .count()
    }

    fn units_under(&self, full: &str) -> usize {
        let prefix = format!("{full}/");
        self.d
            .entries(SRC)
            .iter()
            .filter(|e| e["kind"] != "folder")
            .filter(|e| e["rel_path"].as_str().unwrap().starts_with(&prefix))
            .count()
    }

    fn search(&self, term: &str) -> String {
        self.d
            .ok(
                "unit.search",
                json!({"query": term, "scope": "all_blocks", "limit": 10}),
            )
            .to_string()
    }

    /// Every request so far that names `full` for a ref, a tree, a blob or
    /// an archive.
    fn reads_of(&self, full: &str) -> Vec<String> {
        let name = full.to_lowercase();
        self.fake
            .gh
            .request_log()
            .all()
            .iter()
            .map(|r| r.target())
            .filter(|t| {
                let t = t.to_lowercase();
                t.contains(&format!("{name}/commits"))
                    || t.contains(&format!("{name}/git/"))
                    || t.contains(&format!("{name}/tarball"))
                    || t.contains(&format!("{name}/tar.gz"))
                    || t.contains(&format!("{name}/contents"))
            })
            .collect()
    }

    fn data_version(watch: &Cache) -> i64 {
        watch
            .connection()
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap()
    }

    fn synced(&self) -> i64 {
        self.d.source_row(SRC).unwrap()["last_scanned_at"]
            .as_i64()
            .unwrap_or(0)
    }

    /// Moves the clock past the next poll and waits for it to finish.
    fn poll_after(&self, secs: u64) {
        let before = self.synced();
        self.clock.advance(Duration::from_secs(secs));
        self.d
            .wait_for("a poll", || (self.synced() != before).then_some(()));
    }

    fn wait_request(&self, what: &str, full: &str, kind: &str) {
        let want = format!("{}/{kind}", full.to_lowercase());
        self.d.wait_for(what, || {
            self.reads_of(full)
                .iter()
                .any(|t| t.to_lowercase().contains(&want))
                .then_some(())
        });
    }
}

fn start(fake: &Arc<Fake>, clock: &Arc<FakeClock>, data: Option<&Path>, start_all: bool) -> Daemon {
    Daemon::start_tuned(
        fake,
        MemStore::signed_in(),
        data.map(Path::to_path_buf),
        clock.clone(),
        AdapterOptions::default(),
        None,
        None,
        Tuning {
            start_all,
            ..Tuning::default()
        },
    )
}

fn drain(events: &mut tokio::sync::broadcast::Receiver<DaemonEvent>) -> Vec<(String, usize)> {
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let DaemonEvent::SourceChanged { source, paths, .. } = event {
            seen.push((source, paths.len()));
        }
    }
    seen
}

/// Every file under `root`, with its bytes and modification time.
fn tree_of(root: &Path) -> Vec<(PathBuf, Vec<u8>, SystemTime)> {
    let mut out: Vec<_> = remote_support::files_under(root)
        .into_iter()
        .map(|p| root.join(p))
        .map(|p| {
            let modified = fs::metadata(&p).unwrap().modified().unwrap();
            (p.clone(), fs::read(&p).unwrap(), modified)
        })
        .collect();
    out.sort();
    out
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn an_add_leaves_a_cloned_repo_out_from_the_first_listing() {
    let log = Capture::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_env_filter("tephrad=trace")
        .with_writer(move || writer.clone())
        .init();

    let w = World::new();
    w.register_dev();
    // Written after the scan and with no rescan: only the add's own pass,
    // which searches every source, can find it. The source's root is the
    // clone.
    w.clone_of("", BETA);
    assert!(w.cache().local_clones().unwrap().is_empty());
    let reply = w.add();

    w.assert_cleared(BETA);
    assert_eq!(w.reads_of(BETA), Vec::<String>::new());
    assert!(w.units_under(ALPHA) > 0 && w.units_under(COURSE) > 0);
    assert!(!reply.to_string().contains("Beta"), "{reply}");

    let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let row = w.d.source_row(SRC).unwrap().to_string();
    for text in [&logged, &reply.to_string(), &row] {
        assert!(!text.contains("sekretpassword"), "{text}");
        assert!(!text.contains("someone:"), "{text}");
    }
    w.d.close();
}

#[test]
fn one_pass_removes_githubs_copies_and_a_second_does_nothing() {
    let w = World::with(|fake| {
        add_repo(fake, ALPHA, "zebrafinch");
        add_repo(fake, "danrfletcher/alpha-two", "yellowhammer");
        add_repo(fake, "danrfletcher/Alpha_x", "wagtail");
        add_repo(fake, BETA, "firecrest");
        add_repo(fake, COURSE, "xenops");
    });
    w.add();
    let gh = w.d.data_dir.clone();
    let unedited = seed_cached_copy(
        &gh,
        SRC,
        &format!("{ALPHA}/README.md"),
        format!("# {ALPHA}\n\nA paragraph about the zebrafinch.\n").as_bytes(),
    );
    let edited = seed_cached_copy(&gh, SRC, &format!("{ALPHA}/docs/guide.md"), b"my edit\n");
    let dev = w.register_dev();
    w.clone_of("alpha", ALPHA);
    w.clone_of("beta", BETA);
    fs::write(dev.join("alpha/README.md"), "# Mine\n\nThe zebrafinch.\n").unwrap();
    w.d.registry.rescan("dev").unwrap();
    let before = tree_of(&dev);
    let requests = w.fake.requests();
    let mut events = w.d.registry.subscribe();

    // Rate limited: the removal needs no request.
    w.fake
        .gh
        .rate_limit_for(Duration::from_secs(3600), GithubLimit::RetryAfter403);
    w.pass();

    w.assert_cleared(BETA);
    // The edited copy stays, marked as skipped, and nothing else of the repo.
    let row = w.row(ALPHA);
    assert_eq!((row.head_sha, row.pushed_at), (None, None));
    let left: Vec<_> = item_rows(&w.d.cache_path, SRC)
        .into_iter()
        .filter(|i| i.path.starts_with(&format!("{ALPHA}/")))
        .map(|i| (i.path, i.reason))
        .collect();
    assert_eq!(
        left,
        [(
            format!("{ALPHA}/docs/guide.md"),
            Some(tephra_cache::REASON_SKIPPED_KEPT.to_string())
        )]
    );
    for kept in ["danrfletcher/alpha-two", "danrfletcher/Alpha_x", COURSE] {
        assert!(w.row(kept).head_sha.is_some(), "{kept}");
        assert!(w.units_under(kept) > 0, "{kept}");
    }
    assert_eq!(drain(&mut events), [(SRC.to_string(), 0)]);
    assert_eq!(w.fake.requests(), requests, "no request");
    assert!(!unedited.exists(), "an unedited copy goes");
    assert_eq!(fs::read(&edited).unwrap(), b"my edit\n");
    assert_eq!(tree_of(&dev), before, "no local file changed");
    let hits = w.search("zebrafinch");
    assert!(hits.contains("alpha/README.md"), "{hits}");
    assert!(!hits.contains(&format!("{ALPHA}/README.md")), "{hits}");

    let watch = w.cache();
    let version = World::data_version(&watch);
    let snapshot = index_snapshot(&w.d.cache_path);
    let rows = w.rows();
    w.pass();
    assert_eq!(World::data_version(&watch), version, "no write");
    assert_eq!(index_snapshot(&w.d.cache_path), snapshot);
    assert_eq!(w.rows(), rows);
    assert_eq!(drain(&mut events), []);
    w.d.close();
}

#[test]
fn a_git_clone_in_the_data_folder_is_not_touched() {
    let w = World::added();
    let copy = seed_cached_copy(
        &w.d.data_dir,
        SRC,
        &format!("{ALPHA}/README.md"),
        format!("# {ALPHA}\n\nA paragraph about the zebrafinch.\n").as_bytes(),
    );
    fs::create_dir_all(w.d.data_dir.join("remote/gh/clone/.git")).unwrap();
    w.skip("alpha", ALPHA);
    w.assert_cleared(ALPHA);
    assert!(copy.exists());
    w.d.close();
}

#[test]
fn an_offline_or_signed_out_source_is_cleared_and_keeps_its_status() {
    for (repo, status) in [(ALPHA, "offline"), (BETA, "auth_required")] {
        let w = World::added();
        Cache::open(&w.d.cache_path)
            .unwrap()
            .set_remote_status(SRC, status, Some("as it was"), None)
            .unwrap();
        w.skip("tool", repo);
        w.assert_cleared(repo);
        let row = w.d.source_row(SRC).unwrap();
        assert_eq!(row["status"], status, "{row}");
        assert_eq!(row["status_reason"], "as it was", "{row}");
        w.d.close();
    }
}

#[test]
fn a_clearing_that_fails_leaves_everything_and_the_next_pass_finishes_it() {
    let w = World::added();
    let writer = Cache::open(&w.d.cache_path).unwrap();
    // The row update comes after the items and units are deleted, so this
    // fails the transaction half way.
    writer
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_skip BEFORE UPDATE ON remote_account_repos \
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    let (snapshot, rows) = (index_snapshot(&w.d.cache_path), w.rows());
    let units = w.units_under(ALPHA);
    let mut events = w.d.registry.subscribe();
    w.register_dev();
    w.clone_of("alpha", ALPHA);
    w.d.registry.rescan("dev").unwrap();
    drain(&mut events);
    w.pass();
    assert_eq!(w.units_under(ALPHA), units);
    assert_eq!(w.rows(), rows);
    assert_eq!(drain(&mut events), []);
    assert_eq!(
        item_rows(&w.d.cache_path, SRC).len(),
        6,
        "no item is gone: {snapshot}"
    );

    writer
        .connection()
        .execute_batch("DROP TRIGGER fail_skip;")
        .unwrap();
    w.pass();
    w.assert_cleared(ALPHA);
    w.d.close();
}

/// What a repo of the account holds: its items, its units, and its row's
/// `head_sha` and `pushed_at`.
type Held = (i64, i64, Option<String>, Option<String>);

/// [`Held`] for `full` in one `SELECT`, so it is one snapshot of the cache.
fn held(reader: &Cache, full: &str) -> Held {
    loop {
        let read = reader.connection().query_row(
            "SELECT \
                 (SELECT COUNT(*) FROM remote_items \
                  WHERE source = ?1 AND substr(path, 1, length(?2)) = ?2), \
                 (SELECT COUNT(*) FROM units u JOIN sources s ON s.id = u.source_id \
                  WHERE s.name = ?1 AND substr(u.rel_path, 1, length(?2)) = ?2), \
                 head_sha, pushed_at \
             FROM remote_account_repos \
             WHERE source = ?1 AND owner || '/' || repo || '/' = ?2",
            [SRC, &format!("{full}/")],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        );
        match read {
            Ok(held) => return held,
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy => {}
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn a_reader_sees_all_of_the_old_state_or_all_of_the_new_while_a_repo_is_cleared() {
    // Enough files that the clearing takes a while.
    let w = World::with(|fake| {
        add_repo(fake, ALPHA, "zebrafinch");
        for n in 0..200 {
            let body = format!("# Note {n}\n");
            fake.gh
                .put_file(ALPHA, "main", &format!("n{n}.md"), body.as_bytes());
        }
    });
    w.add();
    w.register_dev();
    w.clone_of("alpha", ALPHA);
    let old = held(&w.cache(), ALPHA);
    assert_eq!((old.0, old.1), (202, 202));
    assert!(old.2.is_some() && old.3.is_some(), "{old:?}");
    let new: Held = (0, 0, None, None);

    let (sampled, first) = std::sync::mpsc::channel();
    let passed = AtomicBool::new(false);
    let (cache_path, passed_seen) = (w.d.cache_path.clone(), &passed);
    let samples = std::thread::scope(|s| {
        let reader = s.spawn(move || {
            let reader = Cache::open_read_only(&cache_path).expect("cache");
            let mut samples = Vec::new();
            loop {
                // Read before the sample, so the last one is after the pass.
                let last = passed_seen.load(Ordering::SeqCst);
                samples.push(held(&reader, ALPHA));
                if samples.len() == 1 {
                    sampled.send(()).unwrap();
                }
                if last {
                    return samples;
                }
            }
        });
        first.recv().expect("a sample before the pass");
        w.d.registry.check_clones_now(true);
        passed.store(true, Ordering::SeqCst);
        reader.join().unwrap()
    });

    assert_eq!(samples.first(), Some(&old));
    assert_eq!(samples.last(), Some(&new));
    for sample in &samples {
        assert!(*sample == old || *sample == new, "half cleared: {sample:?}");
    }
    w.d.close();
}

#[test]
fn a_poll_reads_nothing_of_a_skipped_repo() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    w.poll_after(61);
    let before = w.reads_of(ALPHA).len();
    w.fake.gh.put_file(ALPHA, "main", "new.md", b"# New\n");
    w.fake.gh.bump_pushed_at(ALPHA);
    w.fake.gh.put_file(BETA, "main", "new.md", b"# New\n");
    w.fake.gh.bump_pushed_at(BETA);
    w.poll_after(61);
    w.d.wait_for("beta's new file", || {
        (w.items_under(BETA) == 3).then_some(())
    });
    assert_eq!(w.reads_of(ALPHA).len(), before);
    w.assert_cleared(ALPHA);

    // Gone from a complete list: the row goes.
    w.fake.gh.set_hidden(ALPHA, true);
    w.poll_after(601);
    w.d.wait_for("alpha's row to go", || {
        w.rows().iter().all(|r| r.repo != "alpha").then_some(())
    });
    w.d.close();
}

#[test]
fn a_skipped_repo_new_on_github_gets_an_unread_row() {
    let w = World::added();
    w.skip("new", "danrfletcher/Fresh");
    add_repo(&w.fake, "danrfletcher/Fresh", "goldcrest");
    w.fake.gh.bump_pushed_at("danrfletcher/Fresh");
    w.poll_after(601);
    w.d.wait_for("the new row", || {
        w.rows().iter().any(|r| r.repo == "Fresh").then_some(())
    });
    w.assert_cleared("danrfletcher/Fresh");
    assert_eq!(w.reads_of("danrfletcher/Fresh"), Vec::<String>::new());
    w.d.close();
}

#[test]
fn a_repo_skipped_while_a_poll_waits_for_its_tree_is_thrown_away() {
    let w = World::added();
    w.register_dev();
    let delay = Duration::from_secs(2);
    for repo in [ALPHA, BETA] {
        w.fake.gh.put_file(repo, "main", "new.md", b"# New\n");
        w.fake.gh.bump_pushed_at(repo);
    }
    let trees = w.fake.tree_reads().len();
    w.fake.gh.set_tree_delay(delay);
    w.clock.advance(Duration::from_secs(61));
    w.d.wait_for("a tree read", || {
        (w.fake.tree_reads().len() > trees).then_some(())
    });
    let first = w.fake.tree_reads()[trees].to_lowercase();
    let (held, other) = if first.contains("/alpha/") {
        (ALPHA, BETA)
    } else {
        (BETA, ALPHA)
    };
    w.clone_of("held", held);
    w.d.registry.rescan("dev").unwrap();
    w.pass();

    w.d.wait_for("the other repo to commit", || {
        (w.items_under(other) == 3).then_some(())
    });
    std::thread::sleep(delay + QUIET);
    w.assert_cleared(held);
    w.d.close();
}

#[test]
fn a_repo_skipped_while_its_tarball_downloads_is_not_indexed_and_the_next_is_not_asked_for() {
    let w = World::new();
    w.register_dev();
    let delay = Duration::from_secs(3);
    w.fake.gh.set_tarball_delay(delay);
    w.d.ok("source.add_github", json!({ "name": SRC }));
    w.d.wait_for("the first tarball", || {
        (!w.fake.gh.tarball_requests().is_empty()).then_some(())
    });
    // The first index reads in `owner/repo` order: `Beta` is first.
    w.clone_of("beta", BETA);
    w.clone_of("alpha", ALPHA);
    w.d.registry.rescan("dev").unwrap();
    w.pass();

    w.d.wait_active(SRC);
    w.assert_cleared(ALPHA);
    w.assert_cleared(BETA);
    assert!(w.units_under(COURSE) > 0);
    assert_eq!(
        w.fake.gh.tarball_requests().len(),
        2,
        "Beta and course only"
    );
    w.d.close();
}

#[test]
fn a_repo_skipped_while_the_add_lists_it_is_stored_unread() {
    let w = World::new();
    w.register_dev();
    w.fake.gh.set_tree_delay(Duration::from_secs(2));
    std::thread::scope(|s| {
        let add = s.spawn(|| w.d.ok("source.add_github", json!({ "name": SRC })));
        w.wait_request("the add to ask for alpha's tree", ALPHA, "git/trees");
        w.clone_of("alpha", ALPHA);
        w.d.registry.rescan("dev").unwrap();
        w.pass();
        add.join().unwrap();
    });
    w.d.wait_active(SRC);
    w.assert_cleared(ALPHA);
    assert!(w.units_under(BETA) > 0);
    w.d.close();
}

#[test]
fn a_clone_made_while_the_daemon_was_down_is_applied_before_github_is_read() {
    let w = World::added();
    w.register_dev();
    let World {
        fake,
        clock,
        d,
        home,
    } = w;
    let data = d.close_keeping_sources().expect("its own data dir");
    fake.gh.put_file(ALPHA, "main", "new.md", b"# New\n");
    fake.gh.bump_pushed_at(ALPHA);
    let clone = home.path().join("dev/alpha");
    fs::create_dir_all(clone.join(".git")).unwrap();
    fs::write(clone.join("local.md"), "# local\n").unwrap();
    fs::write(
        clone.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:danrfletcher/alpha.git\n",
    )
    .unwrap();
    let requests = fake.gh.request_log().count();
    let d = start(&fake, &clock, Some(data.path()), true);
    let w = World {
        fake,
        clock,
        d,
        home,
    };
    w.assert_cleared(ALPHA);
    w.poll_after(61);
    let since: Vec<String> = w.fake.gh.request_log().all()[requests..]
        .iter()
        .map(|r| r.target().to_lowercase())
        .filter(|t| t.contains("danrfletcher/alpha/"))
        .collect();
    assert_eq!(since, Vec::<String>::new());

    // A second start changes nothing.
    let (snapshot, rows) = (index_snapshot(&w.d.cache_path), w.rows());
    let World {
        fake,
        clock,
        d,
        home,
    } = w;
    d.close_keeping_sources();
    let watch = Cache::open_read_only(data.path().join("cache.db")).expect("cache");
    let version = World::data_version(&watch);
    let d = start(&fake, &clock, Some(data.path()), true);
    let mut events = d.registry.subscribe();
    let w = World {
        fake,
        clock,
        d,
        home,
    };
    std::thread::sleep(QUIET);
    assert_eq!(World::data_version(&watch), version, "no write");
    assert_eq!(index_snapshot(&w.d.cache_path), snapshot);
    assert_eq!(w.rows(), rows);
    assert!(drain(&mut events).iter().all(|(source, _)| source != SRC));
    w.d.close();
}

#[test]
fn a_restart_with_only_a_kept_copy_left_writes_nothing() {
    let w = World::with(|fake| add_repo(fake, ALPHA, "zebrafinch"));
    w.add();
    seed_cached_copy(
        &w.d.data_dir,
        SRC,
        &format!("{ALPHA}/docs/guide.md"),
        b"my edit\n",
    );
    w.skip("alpha", ALPHA);
    assert_eq!(item_rows(&w.d.cache_path, SRC).len(), 1);
    let (snapshot, rows) = (index_snapshot(&w.d.cache_path), w.rows());
    let World {
        fake,
        clock,
        d,
        home,
    } = w;
    let data = d.close_keeping_sources().expect("its own data dir");
    let watch = Cache::open_read_only(data.path().join("cache.db")).expect("cache");
    let version = World::data_version(&watch);
    let d = start(&fake, &clock, Some(data.path()), true);
    std::thread::sleep(QUIET);
    let w = World {
        fake,
        clock,
        d,
        home,
    };
    assert_eq!(World::data_version(&watch), version, "no write");
    assert_eq!(index_snapshot(&w.d.cache_path), snapshot);
    assert_eq!(w.rows(), rows);
    assert_eq!(w.d.source_row(SRC).unwrap()["status"], "active");
    w.d.close();
}

// ---- G13: the `source.list` row --------------------------------------------

/// The `repo` of every entry of the account row's `skipped_repos`.
fn skipped_names(row: &Value) -> Vec<String> {
    row["skipped_repos"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|e| e["repo"].as_str().unwrap().to_string())
        .collect()
}

fn keys(row: &Value) -> Vec<String> {
    let mut keys: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

/// The empty-folder and file paths `unit.list` shows for the account.
fn listed_paths(w: &World) -> Vec<String> {
    w.d.entries(SRC)
        .iter()
        .map(|e| e["rel_path"].as_str().unwrap().to_string())
        .collect()
}

impl World {
    fn gh_row(&self) -> Value {
        self.d.source_row(SRC).expect("the account")
    }
}

#[test]
fn g13_the_row_names_each_skipped_repo_and_counts_and_folders_leave_it_out() {
    const EMPTY: &str = "danrfletcher/empty";
    let w = World::with(|fake| {
        add_repo(fake, ALPHA, "zebrafinch");
        add_repo(fake, BETA, "yellowhammer");
        add_repo(fake, COURSE, "xenops");
        fake.gh.add_repo(EMPTY, "main");
        fake.gh.set_empty(EMPTY, true);
    });
    w.add();
    let dev = w.register_dev();
    let local_keys = keys(&w.d.source_row("dev").unwrap());
    let before = w.gh_row();
    assert!(before.get("skipped_repos").is_none(), "{before}");
    assert_eq!(before["repo_count"], 4);

    // A source whose root is itself a clone.
    let root = w.home.path().join("root");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("local.md"), "# local\n").unwrap();
    fs::write(
        root.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:danrfletcher/beta.git\n",
    )
    .unwrap();
    w.d.registry
        .register_and_wait("root", root.clone())
        .expect("register root");
    w.clone_of("alpha", ALPHA);
    w.clone_of("empty", EMPTY);
    // A clone of a repo the account does not list.
    w.clone_of("other", "someone/other");
    w.pass();

    let requests = w.fake.requests();
    let watch = w.cache();
    let version = World::data_version(&watch);
    let row = w.gh_row();
    assert_eq!(w.fake.requests(), requests, "source.list sends nothing");
    assert_eq!(World::data_version(&watch), version, "and writes nothing");

    let entry = |repo: &str, source: &str, rel: &str, path: &Path| {
        json!({"repo": repo, "source": source, "rel_path": rel,
               "path": path.to_str().unwrap(), "offline": false})
    };
    // A source's path is kept with its links resolved.
    let root = fs::canonicalize(&root).unwrap();
    let dev = fs::canonicalize(&dev).unwrap();
    // By `repo` in byte order, in GitHub's spelling.
    assert_eq!(
        row["skipped_repos"],
        json!([
            entry(BETA, "root", "", &root),
            entry(ALPHA, "dev", "alpha", &dev.join("alpha")),
            entry(EMPTY, "dev", "empty", &dev.join("empty")),
        ]),
        "{row}"
    );
    assert_eq!(row["repo_count"], 1, "{row}");
    assert_eq!(row["status"], "active", "{row}");
    let paths = listed_paths(&w);
    assert!(paths.iter().any(|p| p.starts_with(COURSE)), "{paths:?}");
    for gone in [ALPHA, BETA, EMPTY] {
        assert!(!paths.iter().any(|p| p.starts_with(gone)), "{paths:?}");
    }
    assert_eq!(keys(&w.d.source_row("dev").unwrap()), local_keys);
    assert!(w
        .d
        .source_row("root")
        .unwrap()
        .get("skipped_repos")
        .is_none());
    w.d.close();
}

#[test]
fn g13_a_repo_with_no_commit_still_shows_as_an_empty_folder() {
    const EMPTY: &str = "danrfletcher/empty";
    let w = World::with(|fake| {
        add_repo(fake, ALPHA, "zebrafinch");
        fake.gh.add_repo(EMPTY, "main");
        fake.gh.set_empty(EMPTY, true);
    });
    w.add();
    w.skip("alpha", ALPHA);
    let paths = listed_paths(&w);
    assert!(paths.iter().any(|p| p == EMPTY), "{paths:?}");
    assert!(!paths.iter().any(|p| p == ALPHA), "{paths:?}");
    w.d.close();
}

#[test]
fn g13_an_add_counts_only_the_repos_it_does_not_skip() {
    let w = World::new();
    w.register_dev();
    w.clone_of("alpha", ALPHA);
    let reply = w.add();
    assert_eq!(reply["repos"], 2, "{reply}");
    assert_eq!(w.gh_row()["repo_count"], 2);
    assert_eq!(skipped_names(&w.gh_row()), [ALPHA]);
    w.d.close();
}

#[test]
fn e1_one_entry_names_the_primary_of_two_clones_then_the_other() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    w.skip("deeper/alpha", ALPHA);
    let entries = w.gh_row()["skipped_repos"].clone();
    assert_eq!(entries.as_array().unwrap().len(), 1, "{entries}");
    assert_eq!(entries[0]["rel_path"], "alpha");

    assert!(Cache::open(&w.d.cache_path)
        .unwrap()
        .delete_local_clone("dev", "alpha")
        .unwrap());
    let entries = w.gh_row()["skipped_repos"].clone();
    assert_eq!(entries.as_array().unwrap().len(), 1, "{entries}");
    assert_eq!(entries[0]["rel_path"], "deeper/alpha");
    w.d.close();
}

#[test]
fn e2_offline_follows_the_source_root_with_no_restart() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    let online = w.gh_row()["skipped_repos"].clone();
    assert_eq!(online[0]["offline"], false);
    let dev = w.home.path().join("dev");
    let away = w.home.path().join("away");
    fs::rename(&dev, &away).unwrap();
    let mut offline = online.clone();
    offline[0]["offline"] = json!(true);
    assert_eq!(w.gh_row()["skipped_repos"], offline);
    fs::rename(&away, &dev).unwrap();
    assert_eq!(w.gh_row()["skipped_repos"], online);
    w.d.close();
}

#[test]
fn g13_every_repo_skipped_counts_none_and_release_brings_one_back() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    w.skip("beta", BETA);
    w.skip("course", COURSE);
    let row = w.gh_row();
    assert_eq!(row["repo_count"], 0, "{row}");
    assert_eq!(skipped_names(&row), [BETA, ALPHA, COURSE]);

    fs::remove_dir_all(w.home.path().join("dev/alpha/.git")).unwrap();
    w.pass();
    w.pass();
    let row = w.gh_row();
    assert_eq!(row["repo_count"], 1, "{row}");
    assert_eq!(skipped_names(&row), [BETA, COURSE]);
    w.d.close();
}

#[test]
fn g13_a_restart_with_github_unreachable_names_the_same_repos() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    let before = w.gh_row();
    let World {
        fake,
        clock,
        d,
        home,
    } = w;
    let data = d.close_keeping_sources().expect("its own data dir");
    fake.network_down();
    let d = start(&fake, &clock, Some(data.path()), true);
    let w = World {
        fake,
        clock,
        d,
        home,
    };
    let row = w.gh_row();
    assert_eq!(row["skipped_repos"], before["skipped_repos"], "{row}");
    assert_eq!(row["repo_count"], before["repo_count"], "{row}");
    w.d.close();
}

#[test]
fn f4_no_part_of_the_origin_url_but_the_repo_is_listed() {
    let w = World::added();
    w.skip("alpha", ALPHA);
    fs::write(
        w.home.path().join("dev/alpha/.git/config"),
        "[remote \"origin\"]\n\turl = ssh://urluser9:urlpass9@github.com:2222/danrfletcher/alpha.git\n",
    )
    .unwrap();
    w.pass();
    let list = w.d.ok("source.list", json!({})).to_string();
    assert!(list.contains("skipped_repos"), "{list}");
    for part in ["urluser9", "urlpass9", "2222", "github.com"] {
        assert!(!list.contains(part), "{part}: {list}");
    }
    w.d.close();
}
