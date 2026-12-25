//! The clone checker on temporary folders: a real `SourceRegistry` scans
//! real folders, clones are made by writing `.git/config` by hand, and
//! passes are run with `check_clones_now`, never by waiting for a tick.
//! Only the timer case needs the fake GitHub.

mod remote_support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use remote_support::{Daemon, Fake, MemStore, Tuning};
use serde_json::json;
use tephra_cache::{Cache, LocalCloneRow, NewFixLog, NewSourceRename, SourceStatus};
use tephra_remote::testing::GithubLimit;
use tephra_remote::{AdapterOptions, SystemClock};
use tephrad::registry::SourceRegistry;
use tephrad::rename_detect::RenameFixer;

/// A registry with no hub, so its data folder is the cache's.
struct World {
    registry: Arc<SourceRegistry>,
    cache_path: PathBuf,
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("data")).unwrap();
        let cache_path = dir.path().join("data/cache.db");
        World {
            registry: open(&cache_path),
            cache_path,
            dir,
        }
    }

    /// `rel` under the world's folder (not the data folder).
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        write(&self.path(rel), text);
    }

    fn clone_at(&self, rel: &str, repo: &str) {
        make_clone(&self.path(rel), repo);
    }

    fn register(&self, name: &str, rel: &str) {
        self.registry
            .register_and_wait(name, self.path(rel))
            .unwrap_or_else(|e| panic!("register {name}: {e}"));
    }

    fn rescan(&self, name: &str) {
        self.registry.rescan(name).expect("rescan");
    }

    /// One counting pass.
    fn pass(&self) {
        self.registry.check_clones_now(true);
    }

    fn passes(&self, n: usize) {
        for _ in 0..n {
            self.pass();
        }
    }

    fn cache(&self) -> Cache {
        Cache::open(&self.cache_path).expect("cache")
    }

    fn rows(&self) -> Vec<LocalCloneRow> {
        self.cache().local_clones().expect("rows")
    }

    /// `source:rel owner/repo`, with ` file` for a `.git` file.
    fn stored(&self) -> Vec<String> {
        self.rows()
            .into_iter()
            .map(|c| {
                let file = if c.is_worktree { " file" } else { "" };
                format!("{}:{} {}/{}{file}", c.source, c.rel_path, c.owner, c.repo)
            })
            .collect()
    }

    fn primary(&self) -> Option<String> {
        self.cache().primary_of("o", "r").unwrap().map(|c| c.source)
    }

    /// The folders the next passes look at, in order.
    fn record_looks(&self) -> Arc<Mutex<Vec<PathBuf>>> {
        let looks = Arc::new(Mutex::new(Vec::new()));
        let seen = looks.clone();
        self.registry.set_clone_look_hook(Some(Arc::new(move |dir| {
            seen.lock().unwrap().push(dir.to_path_buf());
        })));
        looks
    }
}

fn open(cache_path: &Path) -> Arc<SourceRegistry> {
    Arc::new(SourceRegistry::new(Cache::open(cache_path).expect("open cache")).expect("registry"))
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn config(url: &str) -> String {
    format!("[remote \"origin\"]\n\turl = {url}\n")
}

fn make_clone(dir: &Path, repo: &str) {
    write(
        &dir.join(".git/config"),
        &config(&format!("https://github.com/{repo}.git")),
    );
}

fn running_as_root() -> bool {
    unsafe {
        extern "C" {
            fn geteuid() -> u32;
        }
        geteuid() == 0
    }
}

/// Takes every permission from a path until dropped.
struct Locked(PathBuf, u32);

impl Locked {
    fn new(path: PathBuf) -> Locked {
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o0)).unwrap();
        Locked(path, mode)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
    }
}

/// `dev` with one clone of `o/r` at `tool` and a file beside it, stored.
fn one_clone() -> World {
    let w = World::new();
    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/a.md", "# A\n");
    w.write("dev/keep.md", "# Keep\n");
    w.register("dev", "dev");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    w
}

// ---------------------------------------------------------------
// G1: discovery
// ---------------------------------------------------------------

#[test]
fn a_clone_in_a_finished_source_is_stored_with_a_relative_folder() {
    let w = World::new();
    w.clone_at("rooted", "Own/Root");
    w.write("rooted/a.md", "# A\n");
    // The only indexed file is three folders below the clone.
    w.clone_at("dev/deep", "o/three");
    w.write("dev/deep/x/y/z/a.md", "# A\n");
    w.register("rooted", "rooted");
    w.register("dev", "dev");
    assert_eq!(w.stored(), [""; 0]);

    w.pass();

    assert_eq!(w.stored(), ["dev:deep o/three", "rooted: own/root"]);
}

#[test]
fn an_unchanged_source_is_searched_again_on_the_tenth_counting_pass() {
    let w = World::new();
    w.write("dev/tool/a.md", "# A\n");
    w.register("dev", "dev");
    w.pass();

    w.clone_at("dev/tool", "o/r");
    for n in 2..10 {
        // A pass that counts no misses does not move the count on.
        w.registry.check_clones_now(false);
        w.pass();
        assert_eq!(w.stored(), [""; 0], "counting pass {n}");
    }
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
}

#[test]
fn a_changed_index_is_searched_on_the_next_pass() {
    let w = World::new();
    w.write("dev/tool/a.md", "# A\n");
    w.register("dev", "dev");
    w.pass();

    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/b.md", "# B\n");
    w.rescan("dev");
    w.pass();

    assert_eq!(w.stored(), ["dev:tool o/r"]);
}

#[test]
fn discovery_only_inserts() {
    let w = World::new();
    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/a.md", "# A\n");
    w.register("dev", "dev");
    // Another writer stores the folder's row between discovery's read of
    // the stored rows and its insert.
    let theirs = LocalCloneRow {
        source: "dev".into(),
        rel_path: "tool".into(),
        owner: "other".into(),
        repo: "row".into(),
        is_worktree: true,
    };
    let (path, row) = (w.cache_path.clone(), theirs.clone());
    w.registry.set_clone_look_hook(Some(Arc::new(move |dir| {
        if dir.ends_with("tool") {
            Cache::open(&path)
                .unwrap()
                .insert_local_clone(&row)
                .unwrap();
        }
    })));

    w.pass();

    assert_eq!(w.rows(), [theirs]);
}

#[test]
fn an_unfinished_or_unreadable_source_is_searched_once_that_ends() {
    let w = World::new();
    w.write("dev/tool/a.md", "# A\n");
    w.register("dev", "dev");
    w.pass();
    w.clone_at("dev/tool", "o/r");
    let id = w.cache().get_source("dev").unwrap().unwrap().id;

    // The same units before and after: only the pause can be why the next
    // pass searches.
    w.cache().mark_scan_started(id).unwrap();
    w.pass();
    assert_eq!(w.stored(), [""; 0], "scan not finished");
    w.cache().mark_scan_finished(id).unwrap();
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);

    if running_as_root() {
        eprintln!("skipped: running as root, file modes are ignored");
        return;
    }
    w.cache().delete_local_clone("dev", "tool").unwrap();
    let locked = Locked::new(w.path("dev"));
    w.pass();
    assert_eq!(w.stored(), [""; 0], "root unreadable");
    drop(locked);
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
}

#[test]
fn nothing_at_or_below_the_data_folder_is_stored_and_no_symlink_is_followed() {
    let w = World::new();
    // The source contains the data folder; its cache files are not indexed.
    w.write("src/.tephraignore", "data/cache.db*\n");
    let cache_path = w.path("src/data/cache.db");
    make_clone(&w.path("src/data"), "o/data");
    make_clone(&w.path("src/data/inner"), "o/inner");
    w.write("src/data/inner/a.md", "# A\n");
    w.write("src/real/a.md", "# A\n");
    make_clone(&w.path("src/real"), "o/real");
    w.write("src/link/a.md", "# A\n");
    w.write("outside/a.md", "# A\n");
    make_clone(&w.path("outside"), "o/outside");
    let registry = open(&cache_path);
    registry.register_and_wait("src", w.path("src")).unwrap();
    // The folder becomes a symlink to a clone while its rows are still
    // there.
    registry.pause_all_watchers();
    fs::remove_dir_all(w.path("src/link")).unwrap();
    std::os::unix::fs::symlink(w.path("outside"), w.path("src/link")).unwrap();

    registry.check_clones_now(true);

    let rows = Cache::open(&cache_path).unwrap().local_clones().unwrap();
    let folders: Vec<&str> = rows.iter().map(|c| c.rel_path.as_str()).collect();
    assert_eq!(folders, ["real"]);
}

// ---------------------------------------------------------------
// G3: checking the stored clones
// ---------------------------------------------------------------

#[test]
fn a_clone_is_dropped_at_its_second_miss_in_a_row() {
    type Cause = (&'static str, fn(&World));
    let causes: [Cause; 3] = [
        (".git gone", |w| {
            fs::remove_dir_all(w.path("dev/tool/.git")).unwrap();
        }),
        ("no GitHub origin", |w| {
            w.write(
                "dev/tool/.git/config",
                &config("https://example.com/o/r.git"),
            );
        }),
        ("no indexed file", |w| {
            fs::remove_file(w.path("dev/tool/a.md")).unwrap();
            w.rescan("dev");
        }),
    ];
    for (why, cause) in causes {
        let w = one_clone();
        cause(&w);
        w.registry.check_clones_now(false);
        w.registry.check_clones_now(false);
        w.pass();
        assert_eq!(w.stored(), ["dev:tool o/r"], "{why}: first miss");
        w.pass();
        assert_eq!(w.stored(), [""; 0], "{why}: second miss");
    }
}

#[test]
fn a_good_look_between_two_misses_starts_the_count_again() {
    let w = one_clone();
    let (git, aside) = (w.path("dev/tool/.git"), w.path("aside"));
    fs::rename(&git, &aside).unwrap();
    w.pass();
    fs::rename(&aside, &git).unwrap();
    w.pass();
    fs::rename(&git, &aside).unwrap();
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

#[test]
fn a_changed_origin_or_kind_of_git_updates_the_row_in_that_pass() {
    let w = one_clone();
    w.clone_at("dev/tool", "New/Name");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool new/name"]);

    // `.git` becomes a file that names a git dir elsewhere.
    fs::rename(w.path("dev/tool/.git"), w.path("gitdir")).unwrap();
    w.write(
        "dev/tool/.git",
        &format!("gitdir: {}\n", w.path("gitdir").display()),
    );
    w.pass();
    assert_eq!(w.stored(), ["dev:tool new/name file"]);

    fs::remove_file(w.path("dev/tool/.git")).unwrap();
    fs::rename(w.path("gitdir"), w.path("dev/tool/.git")).unwrap();
    w.pass();
    assert_eq!(w.stored(), ["dev:tool new/name"]);
}

#[test]
fn a_root_that_is_away_keeps_the_row_and_sets_its_misses_to_none() {
    type Change = fn(&Path, &Path) -> Option<Locked>;
    let cases: [(&str, Change); 4] = [
        ("missing", |root, aside| {
            fs::rename(root, aside).unwrap();
            None
        }),
        ("unreadable", |root, _| {
            Some(Locked::new(root.to_path_buf()))
        }),
        ("not a folder", |root, aside| {
            fs::rename(root, aside).unwrap();
            fs::write(root, "a file").unwrap();
            None
        }),
        ("no entry", |root, aside| {
            fs::rename(root, aside).unwrap();
            fs::create_dir(root).unwrap();
            None
        }),
    ];
    for (why, away) in cases {
        if why == "unreadable" && running_as_root() {
            eprintln!("skipped: running as root, file modes are ignored");
            continue;
        }
        let w = one_clone();
        w.registry.pause_all_watchers();
        fs::remove_dir_all(w.path("dev/tool/.git")).unwrap();
        w.pass();
        let (root, aside) = (w.path("dev"), w.path("aside"));
        let locked = away(&root, &aside);
        w.passes(3);
        assert_eq!(w.stored(), ["dev:tool o/r"], "{why}: away");

        drop(locked);
        if aside.exists() {
            if root.is_dir() {
                fs::remove_dir(&root).unwrap();
            } else if root.exists() {
                fs::remove_file(&root).unwrap();
            }
            fs::rename(&aside, &root).unwrap();
        }
        w.pass();
        assert_eq!(w.stored(), ["dev:tool o/r"], "{why}: one miss again");
        w.pass();
        assert_eq!(w.stored(), [""; 0], "{why}: two misses");
    }
}

#[test]
fn any_other_read_error_changes_nothing_and_counts_no_miss() {
    if running_as_root() {
        eprintln!("skipped: running as root, file modes are ignored");
        return;
    }
    let w = one_clone();
    let locked = Locked::new(w.path("dev/tool/.git/config"));
    w.passes(3);
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    drop(locked);
}

#[test]
fn unregister_drops_the_rows_of_that_source_only() {
    let w = World::new();
    for name in ["one", "two"] {
        w.clone_at(name, "o/r");
        w.write(&format!("{name}/a.md"), "# A\n");
        w.register(name, name);
    }
    w.pass();
    assert_eq!(w.stored(), ["one: o/r", "two: o/r"]);

    w.registry.unregister("one").unwrap();

    assert_eq!(w.stored(), ["two: o/r"]);
}

// ---------------------------------------------------------------
// G3: the timer
// ---------------------------------------------------------------

#[test]
fn the_timer_runs_the_pass_by_itself_and_asks_github_nothing() {
    let fake = Fake::start();
    fake.atlas();
    let d = Daemon::start_tuned(
        &fake,
        MemStore::signed_in(),
        None,
        Arc::new(SystemClock),
        AdapterOptions::default(),
        None,
        None,
        Tuning {
            clone_tick: Duration::from_millis(20),
            // No poll falls due while the test runs.
            poll_tick: Duration::from_secs(3600),
            ..Tuning::default()
        },
    );
    let added = d.add_github("atlas", remote_support::REPO);
    assert!(added.get("error").is_none(), "{added}");
    d.wait_active("atlas");
    fake.gh
        .rate_limit_for(Duration::from_secs(3600), GithubLimit::RetryAfter403);
    let before = fake.requests();

    let dir = tempfile::tempdir().unwrap();
    make_clone(dir.path(), "danrfletcher/atlas");
    write(&dir.path().join("a.md"), "# A\n");
    d.ok(
        "source.register",
        json!({ "name": "dev", "root": dir.path() }),
    );

    let cache = Cache::open(&d.cache_path).unwrap();
    let rows = d.wait_for("the timed pass", || {
        Some(cache.local_clones().unwrap()).filter(|r| !r.is_empty())
    });
    assert_eq!(rows[0].source, "dev");
    // Some more ticks, one of which would drop the clone.
    fs::remove_dir_all(dir.path().join(".git")).unwrap();
    d.wait_for("the second miss", || {
        cache.local_clones().unwrap().is_empty().then_some(())
    });
    assert_eq!(fake.requests(), before);
}

// ---------------------------------------------------------------
// G4: startup and shutdown
// ---------------------------------------------------------------

/// Notes the stored clones when it is first asked to fix a rename.
struct Recorder {
    cache_path: PathBuf,
    rows: Mutex<Option<Vec<LocalCloneRow>>>,
}

impl Recorder {
    fn begin(&self) -> Result<(), String> {
        let rows = Cache::open(&self.cache_path)
            .and_then(|c| c.local_clones())
            .map_err(|e| e.to_string())?;
        self.rows.lock().unwrap().get_or_insert(rows);
        Ok(())
    }
}

impl RenameFixer for Recorder {
    fn fix_rename(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        self.begin()
    }

    fn fix_folder_rename(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &[(String, String)],
    ) -> Result<(), String> {
        self.begin()
    }

    fn fix_move(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), String> {
        self.begin()
    }

    fn record_uncertain(&self, _: &str, _: &str) -> Result<(), String> {
        self.begin()
    }
}

/// A world whose first daemon scanned `dev` and stopped.
fn scanned_and_stopped() -> World {
    let w = World::new();
    w.write("dev/tool/a.md", "# A\n");
    w.write("dev/old.md", "# Old, renamed while the daemon is down\n");
    w.register("dev", "dev");
    w
}

fn restart(w: &mut World) {
    w.registry.shutdown_background();
    w.registry = open(&w.cache_path);
}

#[test]
fn startup_stores_the_clones_before_the_first_rename_is_handed_on() {
    let mut w = scanned_and_stopped();
    w.clone_at("dev/tool", "o/r");
    fs::rename(w.path("dev/old.md"), w.path("dev/new.md")).unwrap();
    restart(&mut w);
    let recorder = Arc::new(Recorder {
        cache_path: w.cache_path.clone(),
        rows: Mutex::new(None),
    });
    w.registry.set_rename_fixer(recorder.clone());
    w.registry.set_rename_hold(Duration::from_millis(100));

    w.registry.start_all(|| false);

    let start = std::time::Instant::now();
    let rows = loop {
        if let Some(rows) = recorder.rows.lock().unwrap().clone() {
            break rows;
        }
        assert!(start.elapsed() < remote_support::WAIT, "no rename");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].rel_path, "tool");
}

#[test]
fn a_clone_deleted_while_down_is_dropped_by_the_second_counting_pass() {
    let mut w = scanned_and_stopped();
    w.clone_at("dev/tool", "o/r");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    w.registry.shutdown_background();
    fs::remove_dir_all(w.path("dev/tool")).unwrap();
    w.registry = open(&w.cache_path);

    w.registry.start_all(|| false);

    assert_eq!(w.stored(), ["dev:tool o/r"], "startup counts no miss");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

/// The README's way to choose between two clones: an edit to
/// `.tephraignore` counts from the next restart, not before.
#[test]
fn ignoring_the_primary_moves_it_to_the_other_clone_after_a_restart() {
    let mut w = World::new();
    for (source, rel) in [("a", "a/tool"), ("b", "bb/tool")] {
        w.clone_at(rel, "o/r");
        w.write(&format!("{rel}/n.md"), "# N\n");
        w.register(source, rel.trim_end_matches("/tool"));
    }
    w.pass();
    assert_eq!(w.primary().as_deref(), Some("a"));

    w.write("a/.tephraignore", "tool\n");
    w.passes(3);
    assert_eq!(w.primary().as_deref(), Some("a"), "not reloaded yet");

    restart(&mut w);
    w.registry.start_all(|| false);
    w.pass();
    assert_eq!(w.primary().as_deref(), Some("a"));
    w.pass();
    assert_eq!(w.primary().as_deref(), Some("b"));
}

#[test]
fn a_shutdown_stops_a_running_pass_before_its_next_folder() {
    let w = World::new();
    for tool in ["a", "b"] {
        w.clone_at(&format!("dev/{tool}"), "o/r");
        w.write(&format!("dev/{tool}/a.md"), "# A\n");
    }
    w.register("dev", "dev");
    let looks = Arc::new(AtomicUsize::new(0));
    let (count, registry) = (looks.clone(), Arc::downgrade(&w.registry));
    w.registry.set_clone_look_hook(Some(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        registry.upgrade().unwrap().begin_shutdown();
    })));

    w.pass();
    assert_eq!(looks.load(Ordering::SeqCst), 1);

    w.pass();
    assert_eq!(looks.load(Ordering::SeqCst), 1, "a later pass does nothing");
}

#[test]
fn a_start_that_should_stop_runs_no_pass() {
    let mut w = scanned_and_stopped();
    w.clone_at("dev/tool", "o/r");
    restart(&mut w);
    let looks = w.record_looks();

    w.registry.start_all(|| true);

    assert_eq!(*looks.lock().unwrap(), Vec::<PathBuf>::new());
    assert_eq!(w.stored(), [""; 0]);
}

// ---------------------------------------------------------------
// Edge and failure cases
// ---------------------------------------------------------------

#[test]
fn e1_and_e2_the_other_clone_takes_over_from_a_deleted_primary_not_an_unplugged_one() {
    let w = World::new();
    for (name, rel) in [("one", "one"), ("two", "far/two")] {
        w.clone_at(&format!("{rel}/tool"), "o/r");
        w.write(&format!("{rel}/tool/a.md"), "# A\n");
        w.register(name, rel);
    }
    w.pass();
    assert_eq!(w.stored(), ["one:tool o/r", "two:tool o/r"]);
    assert_eq!(w.primary().as_deref(), Some("one"));

    // E2: the primary's root moves away, as with an unplugged disk.
    fs::rename(w.path("one"), w.path("unplugged")).unwrap();
    w.passes(3);
    assert_eq!(w.stored().len(), 2);
    assert_eq!(w.primary().as_deref(), Some("one"));
    fs::rename(w.path("unplugged"), w.path("one")).unwrap();

    // E1: the primary is deleted.
    w.write("one/keep.md", "# Keep\n");
    fs::remove_dir_all(w.path("one/tool")).unwrap();
    w.passes(2);
    assert_eq!(w.stored(), ["two:tool o/r"]);
    assert_eq!(w.primary().as_deref(), Some("two"));
    assert!(w.cache().is_skipped("o", "r").unwrap());
}

#[test]
fn e3_a_clone_that_was_all_of_its_root_is_kept_until_the_source_goes() {
    for rel in ["", "tool"] {
        let w = World::new();
        let clone = w.path("dev").join(rel);
        make_clone(&clone, "o/r");
        write(&clone.join("a.md"), "# A\n");
        w.register("dev", "dev");
        w.pass();
        assert_eq!(w.stored().len(), 1);

        if rel.is_empty() {
            fs::remove_dir_all(clone.join(".git")).unwrap();
            fs::remove_file(clone.join("a.md")).unwrap();
        } else {
            fs::remove_dir_all(&clone).unwrap();
        }
        w.passes(5);
        assert_eq!(w.stored().len(), 1, "{rel:?}: an empty root");
        w.registry.unregister("dev").unwrap();
        assert_eq!(w.stored(), [""; 0]);
    }

    // With something left in it the root is not empty.
    let w = World::new();
    w.clone_at("dev", "o/r");
    w.write("dev/a.md", "# A\n");
    w.register("dev", "dev");
    w.pass();
    w.write("dev/.DS_Store", "");
    fs::remove_dir_all(w.path("dev/.git")).unwrap();
    fs::remove_file(w.path("dev/a.md")).unwrap();
    w.pass();
    assert_eq!(w.stored(), ["dev: o/r"]);
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

#[test]
fn e4_and_e20_a_clone_gone_and_back() {
    let w = one_clone();
    // E4: deleted and written again between two passes.
    w.pass();
    fs::remove_dir_all(w.path("dev/tool")).unwrap();
    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/a.md", "# A\n");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);

    // E4, E20: gone for two passes, then back and indexed.
    fs::remove_dir_all(w.path("dev/tool")).unwrap();
    w.rescan("dev");
    w.passes(2);
    assert_eq!(w.stored(), [""; 0]);
    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/a.md", "# A\n");
    w.rescan("dev");
    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"]);
}

#[test]
fn e6_a_partly_ignored_clone_counts_and_a_fully_ignored_one_does_not() {
    let w = World::new();
    for tool in ["part", "full"] {
        w.clone_at(&format!("dev/{tool}"), &format!("o/{tool}"));
        w.write(&format!("dev/{tool}/a.md"), "# A\n");
        w.write(&format!("dev/{tool}/skip/b.md"), "# B\n");
    }
    w.write("dev/.tephraignore", "full\npart/skip\n");
    w.register("dev", "dev");
    w.pass();
    assert_eq!(w.stored(), ["dev:part o/part"]);

    w.write("dev/.tephraignore", "full\npart\n");
    w.rescan("dev");
    w.pass();
    assert_eq!(w.stored(), ["dev:part o/part"]);
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

#[test]
fn e7_no_folder_above_the_source_root_is_looked_at() {
    let w = World::new();
    w.clone_at("repo", "o/r");
    w.write("repo/docs/sub/a.md", "# A\n");
    w.register("docs", "repo/docs");
    let looks = w.record_looks();

    w.pass();

    assert_eq!(w.stored(), [""; 0]);
    let root = fs::canonicalize(w.path("repo/docs")).unwrap();
    let looks = looks.lock().unwrap();
    assert!(!looks.is_empty());
    assert!(looks.iter().all(|d| d.starts_with(&root)), "{looks:?}");
}

#[test]
fn e21_an_emptied_index_drops_no_clone_until_the_scan_has_finished() {
    let w = one_clone();
    let id = w.cache().get_source("dev").unwrap().unwrap().id;
    // What a rescan does first.
    w.cache().mark_scan_started(id).unwrap();
    w.cache().delete_units_for_source(id).unwrap();
    w.passes(3);
    assert_eq!(w.stored(), ["dev:tool o/r"]);

    // Finished and still empty, it counts.
    w.cache().mark_scan_finished(id).unwrap();
    w.passes(2);
    assert_eq!(w.stored(), [""; 0]);
}

fn rename_source(cache_path: &Path, old: &str, new: &str) {
    let log = NewFixLog {
        created_at: 1,
        kind: "source_rename".into(),
        status: "applied".into(),
        old_source: Some(old.into()),
        old_path: None,
        new_source: Some(new.into()),
        new_path: None,
        files_changed: 0,
        detail_json: None,
    };
    Cache::open(cache_path)
        .unwrap()
        .begin_source_rename(&NewSourceRename {
            old_name: old,
            new_name: new,
            created_at: 1,
            log: &log,
            pending: &[],
        })
        .unwrap();
}

#[test]
fn a_source_removed_or_renamed_during_a_look_gets_no_row_under_its_old_name() {
    for rename in [false, true] {
        let w = World::new();
        w.clone_at("dev/tool", "o/r");
        w.write("dev/tool/a.md", "# A\n");
        w.register("dev", "dev");
        let (path, registry) = (w.cache_path.clone(), Arc::downgrade(&w.registry));
        w.registry.set_clone_look_hook(Some(Arc::new(move |dir| {
            if !dir.ends_with("tool") {
                return;
            }
            if rename {
                rename_source(&path, "dev", "code");
            } else {
                registry.upgrade().unwrap().unregister("dev").unwrap();
            }
        })));

        w.pass();

        assert_eq!(w.stored(), [""; 0], "rename: {rename}");
    }
}

#[test]
fn misses_do_not_outlive_their_row() {
    let w = one_clone();
    fs::remove_dir_all(w.path("dev/tool/.git")).unwrap();
    w.pass();
    w.registry.unregister("dev").unwrap();
    w.register("dev", "dev");
    // The same folder stored again under the same name, with no pass in
    // between to see it go.
    w.cache()
        .insert_local_clone(&LocalCloneRow {
            source: "dev".into(),
            rel_path: "tool".into(),
            owner: "o".into(),
            repo: "r".into(),
            is_worktree: false,
        })
        .unwrap();

    w.pass();
    assert_eq!(w.stored(), ["dev:tool o/r"], "its first miss");
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

#[test]
fn a_row_of_no_registered_source_goes_after_two_counting_passes() {
    let w = World::new();
    w.cache()
        .insert_local_clone(&LocalCloneRow {
            source: "gone".into(),
            rel_path: "tool".into(),
            owner: "o".into(),
            repo: "r".into(),
            is_worktree: false,
        })
        .unwrap();
    w.pass();
    assert_eq!(w.stored(), ["gone:tool o/r"]);
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}

#[test]
fn two_passes_asked_for_at_once_run_one_after_the_other() {
    let w = World::new();
    w.clone_at("dev/tool", "o/r");
    w.write("dev/tool/a.md", "# A\n");
    w.register("dev", "dev");
    let (entered, first_in) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let looks = Arc::new(AtomicUsize::new(0));
    let count = looks.clone();
    w.registry.set_clone_look_hook(Some(Arc::new(move |_| {
        // The first look waits until the test lets it go.
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            entered.send(()).unwrap();
            released.lock().unwrap().recv().unwrap();
        }
    })));

    std::thread::scope(|s| {
        s.spawn(|| w.pass());
        first_in.recv().unwrap();
        let second = s.spawn(|| w.pass());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(looks.load(Ordering::SeqCst), 1, "the second waits");
        assert!(!second.is_finished());
        release.send(()).unwrap();
    });

    assert_eq!(w.stored(), ["dev:tool o/r"]);
}

// ---------------------------------------------------------------
// Fence
// ---------------------------------------------------------------

#[test]
fn f1_identical_folders_with_no_git_are_both_indexed_and_give_no_row() {
    let w = World::new();
    for name in ["one", "two"] {
        w.write(&format!("{name}/same.md"), "# Same\n");
        w.register(name, name);
    }
    w.pass();

    assert_eq!(w.stored(), [""; 0]);
    let hits = w.registry.search_names("same", 10).unwrap();
    assert_eq!(hits.len(), 2);
}

#[test]
fn f2_a_row_whose_root_is_missing_is_never_dropped() {
    let w = one_clone();
    fs::rename(w.path("dev"), w.path("unplugged")).unwrap();
    w.passes(50);
    assert_eq!(w.stored(), ["dev:tool o/r"]);
    let row = w.cache().get_source("dev").unwrap().unwrap();
    assert!(matches!(
        row.status,
        SourceStatus::Active | SourceStatus::Offline
    ));
}

#[test]
fn f8_a_clone_is_stored_wherever_it_is_and_one_ignore_line_keeps_it_out() {
    let w = World::new();
    let rel = "home/.local/share/vector/repos/tool";
    w.clone_at(&format!("dev/{rel}"), "o/r");
    w.write(&format!("dev/{rel}/a.md"), "# A\n");
    w.register("dev", "dev");
    w.pass();
    assert_eq!(w.stored(), [format!("dev:{rel} o/r")]);

    let w = World::new();
    w.clone_at(&format!("dev/{rel}"), "o/r");
    w.write(&format!("dev/{rel}/a.md"), "# A\n");
    w.write("dev/.tephraignore", "home/.local/share/vector/repos\n");
    w.register("dev", "dev");
    w.pass();
    assert_eq!(w.stored(), [""; 0]);
}
