//! A one-repo or repo-folder GitHub source whose repo has a local clone is
//! suspended, released when the last clone goes, and can be added suspended
//! (tephra-6). A real daemon on a `FakeClock` against the fake GitHub;
//! clones are made by writing `.git/config` by hand, and passes are run with
//! `check_clones_now`.

mod remote_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use remote_support::{seed_cached_copy, Daemon, Fake, MemStore, Tuning, QUIET};
use serde_json::{json, Value};
use tephra_cache::{Cache, PollState, RemoteSourceRow};
use tephra_remote::testing::GithubLimit;
use tephra_remote::{AdapterOptions, FakeClock};

const SRC: &str = "one";
const REPO: &str = "danrfletcher/Tephra";
const PASSWORD: &str = "s3cretpw";
const EDIT: &[u8] = b"# Guide\n\nMy own edit.\n";
const NOTE: &str = "# Notes\n\n[[@one:GUIDE]]\n";

const FILES: [(&str, &str); 3] = [
    ("GUIDE.md", "zebrafinch"),
    ("README.md", "yellowhammer"),
    ("docs/deep.md", "goldcrest"),
];

fn body(word: &str) -> Vec<u8> {
    format!("# Page\n\nA paragraph about the {word}.\n").into_bytes()
}

fn start(fake: &Arc<Fake>, clock: &Arc<FakeClock>, data: Option<&Path>, tuning: Tuning) -> Daemon {
    Daemon::start_tuned(
        fake,
        MemStore::signed_in(),
        data.map(Path::to_path_buf),
        clock.clone(),
        AdapterOptions::default(),
        None,
        None,
        tuning,
    )
}

fn tuning() -> Tuning {
    Tuning {
        fixes: true,
        ..Tuning::default()
    }
}

struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    d: Daemon,
    home: tempfile::TempDir,
    /// The data dir once a restart has taken it from the first daemon.
    data: Option<tempfile::TempDir>,
}

impl World {
    /// The fake's repo and the local source `dev`; nothing added from GitHub.
    fn empty(tuning: Tuning) -> World {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        fake.gh.set_login("danrfletcher");
        fake.gh.add_repo(REPO, "main");
        for (path, word) in FILES {
            fake.gh.put_file(REPO, "main", path, &body(word));
        }
        let d = start(&fake, &clock, None, tuning);
        let home = tempfile::tempdir().expect("home");
        let dev = home.path().join("dev");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("notes.md"), NOTE).unwrap();
        d.registry
            .register_and_wait("dev", dev)
            .expect("register dev");
        World {
            fake,
            clock,
            d,
            home,
            data: None,
        }
    }

    /// And the one-repo source, indexed.
    fn new() -> World {
        let w = World::empty(tuning());
        w.add();
        w
    }

    fn add(&self) {
        self.d
            .ok("source.add_github", json!({"name": SRC, "repo": REPO}));
        self.d.wait_active(SRC);
        self.d.connect().drain_graph_changed(QUIET);
    }

    fn dev(&self) -> PathBuf {
        self.home.path().join("dev")
    }

    fn clone_of(&self, rel: &str) -> PathBuf {
        let dir = self.dev().join(rel);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(
            dir.join(".git/config"),
            format!(
                "[remote \"origin\"]\n\turl = https://someone:{PASSWORD}@github.com/{}.git\n",
                REPO.to_lowercase()
            ),
        )
        .unwrap();
        fs::write(dir.join("local.md"), "# local\n").unwrap();
        self.d.registry.rescan("dev").expect("rescan");
        dir
    }

    fn pass(&self) {
        self.d.registry.check_clones_now(false);
    }

    fn skip(&self, rel: &str) -> PathBuf {
        let dir = self.clone_of(rel);
        self.pass();
        dir
    }

    fn drop_clone(&self, dir: &Path) {
        fs::remove_dir_all(dir).unwrap();
        self.d.registry.check_clones_now(true);
        self.d.registry.check_clones_now(true);
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("cache")
    }

    fn row(&self, name: &str) -> RemoteSourceRow {
        self.cache().remote_source(name).unwrap().expect("a source")
    }

    fn count(&self, sql: &str) -> i64 {
        self.cache()
            .connection()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn paths(&self, name: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .cache()
            .remote_items(name)
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
        v.sort();
        v
    }

    fn units(&self, name: &str) -> i64 {
        self.count(&format!(
            "SELECT COUNT(*) FROM units JOIN sources s ON s.id = source_id WHERE s.name = '{name}'"
        ))
    }

    fn assert_suspended(&self, name: &str) {
        assert_eq!(self.paths(name), Vec::<String>::new(), "{name}");
        assert_eq!(self.units(name), 0, "{name}");
        let state = self.state(name);
        assert_eq!((state.commit, state.etag), (None, None));
        assert!(state.index_complete, "{name}");
        let row = self.row(name);
        assert_eq!((row.status.as_str(), row.status_reason), ("active", None));
    }

    fn state(&self, name: &str) -> PollState {
        self.cache()
            .remote_poll_state(name)
            .unwrap()
            .expect("state")
    }

    /// Moves the clock over three poll intervals, giving the poller real
    /// time to act on each.
    fn three_intervals(&self) {
        for _ in 0..3 {
            self.clock.advance(Duration::from_secs(61));
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn assert_quiet(&self, name: &str) {
        let (requests, synced) = (self.fake.requests(), self.row(name).last_sync_at);
        self.three_intervals();
        assert_eq!(self.fake.requests(), requests, "no request");
        assert_eq!(self.row(name).last_sync_at, synced);
    }

    fn found(&self, word: &str) -> bool {
        self.d
            .ok(
                "unit.search",
                json!({"query": word, "scope": "all_blocks", "limit": 10}),
            )
            .to_string()
            .contains("\"@one:")
    }

    /// The next due poll after a release has read the whole tree again.
    fn wait_filled(&self) {
        self.clock.advance(Duration::from_secs(61));
        self.d.wait_for("the files back", || {
            (self.paths(SRC).len() >= FILES.len()).then_some(())
        });
        for (_, word) in FILES {
            self.d.wait_for(word, || self.found(word).then_some(()));
        }
    }

    fn pins(&self) -> Vec<(String, bool)> {
        let cache = self.cache();
        let mut stmt = cache
            .connection()
            .prepare("SELECT path, is_folder FROM remote_pins ORDER BY path")
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    fn pin(&self, path: &str, is_folder: bool) {
        Cache::open(&self.d.cache_path)
            .unwrap()
            .connection()
            .execute(
                "INSERT INTO remote_pins (source, path, is_folder, created_at) \
                 VALUES (?1, ?2, ?3, 1)",
                (SRC, path, is_folder),
            )
            .unwrap();
    }

    fn restart(self, tuning: Tuning) -> World {
        let World {
            fake,
            clock,
            d,
            home,
            data: kept,
        } = self;
        let data = d.close_keeping_sources();
        let data = data.or(kept).expect("its own data dir");
        let d = start(&fake, &clock, Some(data.path()), tuning);
        World {
            fake,
            clock,
            d,
            home,
            data: Some(data),
        }
    }
}

// ---- G8: suspended ---------------------------------------------------------

#[test]
fn g8_a_clone_empties_the_source_and_stops_its_requests() {
    let w = World::new();
    seed_cached_copy(&w.d.data_dir, SRC, "README.md", &body("yellowhammer"));
    w.pin("docs", true);
    w.pin("README.md", false);
    let before = w.row(SRC);

    w.skip("tool");

    w.assert_suspended(SRC);
    let list = w.d.ok("source.list", json!({}));
    let listed = list.as_array().expect("sources");
    let one = listed.iter().find(|s| s["name"] == SRC).expect("listed");
    assert_eq!(one["status"], "active", "{one}");
    let after = w.row(SRC);
    assert_eq!((&after.name, &after.branch), (&before.name, &before.branch));
    assert_eq!(after.last_sync_at, before.last_sync_at);
    assert_eq!(w.pins(), [("docs".to_string(), true)]);
    w.assert_quiet(SRC);
    assert_eq!(fs::read_to_string(w.dev().join("notes.md")).unwrap(), NOTE);
    let requests = w.fake.requests();

    let w = w.restart(tuning());
    w.three_intervals();
    w.assert_suspended(SRC);
    assert_eq!(w.fake.requests(), requests, "no request after a restart");
}

#[test]
fn g8_a_repo_folder_source_is_suspended_and_keeps_its_parent_and_subpath() {
    let w = World::empty(tuning());
    w.d.ok("source.add_github", json!({"name": "gh"}));
    w.d.wait_active("gh");
    w.d.ok(
        "source.promote",
        json!({"name": "docs", "source": "gh", "folder": format!("{REPO}/docs")}),
    );
    w.d.wait_active("docs");
    assert_eq!(w.paths("docs"), ["deep.md"]);
    let options = |w: &World| {
        w.cache()
            .connection()
            .query_row(
                "SELECT quote(subpath) || (SELECT group_concat(prefix) FROM \
                 remote_promoted_roots) FROM remote_source_options WHERE source = 'docs'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    let before = options(&w);

    let clone = w.skip("tool");

    w.assert_suspended("docs");
    assert_eq!(options(&w), before);
    // The parent goes on listing the account; nothing asks for the repo.
    let synced = w.row("docs").last_sync_at;
    w.fake.gh.request_log().clear();
    w.three_intervals();
    let asked: Vec<String> = w
        .fake
        .gh
        .request_log()
        .all()
        .iter()
        .map(|r| r.target())
        .filter(|t| t.contains(&format!("/repos/{REPO}")))
        .collect();
    assert_eq!(asked, Vec::<String>::new());
    assert_eq!(w.row("docs").last_sync_at, synced);

    // Released: only the files below its folder, relative to it.
    w.drop_clone(&clone);
    w.d.wait_for("the folder back", || {
        w.clock.advance(Duration::from_secs(61));
        (w.paths("docs") == ["deep.md"]).then_some(())
    });
}

#[test]
fn g8_no_git_fetch_runs_on_a_clone_in_the_data_folder() {
    let tools = tempfile::tempdir().unwrap();
    let real = Command::new("which").arg("git").output().unwrap().stdout;
    let real = String::from_utf8(real).unwrap();
    let log = tools.path().join("git-calls.log");
    let script = tools.path().join("git.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.trim()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let w = World::empty(Tuning {
        git: Some(Box::leak(script.display().to_string().into_boxed_str())),
        ..tuning()
    });
    w.add();
    w.skip("tool");
    let root = w.d.data_dir.join("remote").join(SRC).join("clone");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let calls = || fs::read_to_string(&log).unwrap_or_default();
    let before = calls();

    w.three_intervals();

    assert!(!calls()[before.len()..].contains("fetch"), "{}", calls());
    assert_eq!(
        fs::read_to_string(root.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );
}

// ---- G10: released ---------------------------------------------------------

#[test]
fn g10_the_last_clone_going_fills_the_source_again() {
    let w = World::new();
    let fresh = (w.paths(SRC), w.units(SRC));
    let commit = w.fake.gh.head_sha(REPO, "main");
    let clone = w.skip("tool");
    w.drop_clone(&clone);

    w.wait_filled();

    w.d.wait_for("the units back", || (w.units(SRC) == fresh.1).then_some(()));
    assert_eq!(w.paths(SRC), fresh.0);
    assert_eq!(fs::read_to_string(w.dev().join("notes.md")).unwrap(), NOTE);
    assert_eq!(w.state(SRC).commit, Some(commit));
}

#[test]
fn g10_a_restart_while_suspended_still_releases() {
    let w = World::new();
    let clone = w.skip("tool");
    let w = w.restart(tuning());
    w.drop_clone(&clone);
    w.wait_filled();
}

#[test]
fn g10_a_release_while_rate_limited_waits_for_the_limit() {
    let w = World::new();
    let clone = w.skip("tool");
    w.fake
        .gh
        .rate_limit_for(Duration::from_secs(300), GithubLimit::RetryAfter429);
    w.drop_clone(&clone);
    w.clock.advance(Duration::from_secs(61));
    let requests = w.d.wait_for("the refused poll", || {
        (w.row(SRC).status != "active").then(|| w.fake.requests())
    });
    w.three_intervals();
    assert_eq!(w.fake.requests(), requests, "nothing until the limit lifts");
    w.clock.advance(Duration::from_secs(300));
    w.wait_filled();
}

#[test]
fn an_edited_copy_survives_suspension_and_release() {
    let w = World::new();
    let edited = seed_cached_copy(&w.d.data_dir, SRC, "GUIDE.md", EDIT);
    let unedited = seed_cached_copy(&w.d.data_dir, SRC, "README.md", &body("yellowhammer"));
    let mark = |w: &World| {
        let item = w
            .cache()
            .remote_items(SRC)
            .unwrap()
            .into_iter()
            .find(|i| i.path == "GUIDE.md")
            .expect("the kept item");
        (item.state, item.reason.unwrap_or_default())
    };

    let clone = w.skip("tool");

    assert_eq!(w.paths(SRC), ["GUIDE.md"]);
    assert_eq!(
        mark(&w).1,
        "not indexed from GitHub any more; this cached copy has edits"
    );
    assert!(!unedited.exists(), "an unedited copy goes");
    assert_eq!(fs::read(&edited).unwrap(), EDIT);

    w.drop_clone(&clone);
    w.wait_filled();
    assert_eq!(
        mark(&w),
        (
            "needs_attention".to_string(),
            "indexed from GitHub again; the cached copy has edits".to_string()
        )
    );
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
}

// ---- G11: adding a skipped repo --------------------------------------------

#[test]
fn g11_adding_a_cloned_repo_succeeds_suspended_and_names_the_clone() {
    let w = World::empty(tuning());
    // No pass: the add finds the clone itself.
    let clone = w.clone_of("tool");
    w.fake.gh.request_log().clear();

    let reply =
        w.d.ok("source.add_github", json!({"name": SRC, "repo": REPO}));

    assert_eq!(
        (&reply["files"], &reply["index_done"], &reply["index_total"]),
        (&json!(0), &json!(0), &json!(0)),
        "{reply}"
    );
    assert_eq!(
        (&reply["commit"], &reply["status"]),
        (&json!(""), &json!("active"))
    );
    let skipped = reply["skipped_repos"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{reply}");
    assert_eq!(skipped[0]["repo"], REPO);
    assert_eq!(skipped[0]["source"], "dev");
    assert_eq!(skipped[0]["rel_path"], "tool");
    assert_eq!(
        fs::canonicalize(skipped[0]["path"].as_str().unwrap()).unwrap(),
        fs::canonicalize(clone).unwrap()
    );
    assert_eq!(skipped[0]["offline"], false);
    assert!(!reply.to_string().contains(PASSWORD), "{reply}");
    w.assert_suspended(SRC);
    w.three_intervals();
    let sent: Vec<String> = w
        .fake
        .gh
        .request_log()
        .all()
        .iter()
        .map(|r| r.target())
        .collect();
    for wanted in [format!("/repos/{REPO}"), "/user".into(), "/commits/".into()] {
        assert!(
            sent.iter().any(|t| t.contains(&wanted)),
            "{wanted}: {sent:?}"
        );
    }
    assert!(
        !sent
            .iter()
            .any(|t| t.contains("/git/trees") || t.contains("/git/blobs") || t.contains("tarball")),
        "{sent:?}"
    );
    for file in ["", "-wal"] {
        let mut path = w.d.cache_path.clone().into_os_string();
        path.push(file);
        let dump = fs::read(path).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&dump).contains(PASSWORD));
    }

    // A clone that goes leaves an empty source the next poll fills.
    w.drop_clone(&w.dev().join("tool"));
    w.wait_filled();
}

#[test]
fn g11_the_usual_refusals_still_come_first_and_register_nothing() {
    let w = World::empty(tuning());
    w.clone_of("tool");
    let reason =
        |params: Value| w.d.rpc("source.add_github", params)["error"]["data"]["reason"].clone();
    assert_eq!(
        reason(json!({"name": "x", "repo": "danrfletcher/nope"})),
        "not_found"
    );
    assert_eq!(
        reason(json!({"name": "x", "repo": REPO, "branch": "nope"})),
        "unknown_branch"
    );
    w.fake.gh.fail_next(8, 401);
    assert_eq!(reason(json!({"name": "x", "repo": REPO})), "auth_required");
    assert!(w.cache().remote_source("x").unwrap().is_none());
}

#[test]
fn g11_a_covered_cloned_repo_is_refused_with_no_request_in_order() {
    let w = World::empty(tuning());
    w.d.ok("source.add_github", json!({"name": "gh"}));
    w.d.wait_active("gh");
    w.clone_of("tool");
    w.pass();
    w.d.connect().drain_graph_changed(QUIET);
    let requests = w.fake.requests();

    let reply =
        w.d.rpc("source.add_github", json!({"name": SRC, "repo": REPO}));
    let error = &reply["error"];
    assert_eq!(error["data"]["reason"], "skipped_local_primary", "{reply}");
    assert!(
        error["message"].as_str().unwrap().contains("tool"),
        "{reply}"
    );
    assert!(!reply.to_string().contains(PASSWORD), "{reply}");
    // It comes before the other-branch refusal, and after a taken name.
    let branch = w.d.rpc(
        "source.add_github",
        json!({"name": SRC, "repo": REPO, "branch": "other"}),
    );
    assert_eq!(branch["error"]["data"]["reason"], "skipped_local_primary");
    let taken =
        w.d.rpc("source.add_github", json!({"name": "gh", "repo": REPO}));
    assert_eq!(taken["error"]["data"]["reason"], "name_taken");
    assert_eq!(w.fake.requests(), requests, "no request");
    assert!(w.cache().remote_source(SRC).unwrap().is_none());
    assert_eq!(w.count("SELECT COUNT(*) FROM remote_promoted_roots"), 0);
    assert!(w.cache().list_fix_log(None, 10).unwrap().is_empty());
}

#[test]
fn g11_an_already_promoted_repo_says_so_before_it_says_skipped() {
    let w = World::empty(tuning());
    w.d.ok("source.add_github", json!({"name": "gh"}));
    w.d.wait_active("gh");
    w.d.ok("source.add_github", json!({"name": SRC, "repo": REPO}));
    w.d.wait_active(SRC);
    w.skip("tool");
    let reply =
        w.d.rpc("source.add_github", json!({"name": "two", "repo": REPO}));
    assert_eq!(
        reply["error"]["data"]["reason"], "already_promoted",
        "{reply}"
    );
}

// ---- edge and failure cases ------------------------------------------------

#[test]
fn every_starting_status_ends_active_with_no_request() {
    let w = World::new();
    let dir = w.clone_of("tool");
    let requests = w.fake.requests();
    for status in [
        "indexing",
        "offline",
        "auth_required",
        "syncing",
        "needs_attention",
    ] {
        let writer = Cache::open(&w.d.cache_path).unwrap();
        writer
            .set_remote_status(SRC, status, Some("why"), None)
            .unwrap();
        w.pass();
        w.assert_suspended(SRC);
    }
    assert_eq!(w.fake.requests(), requests);
    drop(dir);
}

#[test]
fn e15_the_pass_that_suspends_sends_one_event_and_the_next_writes_nothing() {
    let w = World::new();
    let mut client = w.d.connect();
    while client.next_graph_changed(QUIET).is_some() {}

    // The rescan that sees the clone may already run the check.
    w.skip("tool");

    let mut events = Vec::new();
    while let Some(event) = client.next_graph_changed(QUIET) {
        let text = event.to_string();
        if text.contains(&format!("\"{SRC}\"")) {
            events.push(event);
        }
    }
    assert_eq!(events.len(), 1, "{events:?}");
    let text = events[0].to_string();
    assert!(text.contains("\"paths\":[]"), "{text}");
    let version = |w: &World| w.count("SELECT total_changes() + (SELECT COUNT(*) FROM units)");
    let (row, count) = (w.row(SRC), version(&w));
    w.pass();
    assert!(client.next_graph_changed(QUIET).is_none());
    assert_eq!((w.row(SRC), version(&w)), (row, count));
}

#[test]
fn a_source_left_half_cleared_is_repaired_by_the_next_pass() {
    let w = World::new();
    let old = w.state(SRC).commit.expect("a commit");
    w.skip("tool");
    let writer = Cache::open(&w.d.cache_path).unwrap();
    writer.set_remote_poll_state(SRC, &old, None, 1).unwrap();

    w.pass();

    w.assert_suspended(SRC);
}

#[test]
fn e1_with_two_clones_removing_the_primary_keeps_it_suspended() {
    let w = World::new();
    let first = w.skip("a");
    w.skip("b");
    let requests = w.fake.requests();
    w.drop_clone(&first);
    w.three_intervals();
    w.assert_suspended(SRC);
    assert_eq!(w.fake.requests(), requests);
}

#[test]
fn e2_a_missing_source_root_keeps_it_suspended_and_offline() {
    let w = World::new();
    w.skip("tool");
    fs::rename(w.dev(), w.home.path().join("away")).unwrap();
    for _ in 0..3 {
        w.d.registry.check_clones_now(true);
    }
    w.assert_suspended(SRC);
    let row = w.d.source_row(SRC).unwrap();
    assert_eq!(row["skipped_repos"][0]["offline"], true, "{row}");
    let reply =
        w.d.ok("source.add_github", json!({"name": "two", "repo": REPO}));
    assert_eq!(reply["skipped_repos"][0]["offline"], true, "{reply}");
}

#[test]
fn e14_a_clone_found_during_a_first_index_leaves_nothing_of_it() {
    let w = World::empty(tuning());
    w.fake.gh.set_tarball_delay(Duration::from_secs(2));
    w.fake.gh.set_tree_delay(Duration::ZERO);
    w.d.ok("source.add_github", json!({"name": SRC, "repo": REPO}));
    w.skip("tool");
    std::thread::sleep(Duration::from_millis(2500));
    w.pass();
    w.assert_suspended(SRC);
}

#[test]
fn e14_a_clone_found_during_a_poll_leaves_nothing_of_it() {
    let w = World::new();
    w.fake
        .gh
        .put_file(REPO, "main", "new.md", &body("firecrest"));
    w.fake.gh.set_tree_delay(Duration::from_secs(2));
    let reads = w.fake.tree_reads().len();
    w.clock.advance(Duration::from_secs(61));
    w.d.wait_for("the tree read", || {
        (w.fake.tree_reads().len() > reads).then_some(())
    });
    w.skip("tool");
    std::thread::sleep(Duration::from_millis(2500));
    w.pass();
    w.assert_suspended(SRC);
}

#[test]
fn g10_a_folder_pin_downloads_its_files_again_after_release() {
    let w = World::new();
    w.d.ok("unit.pin", json!({"unit": "@one:docs/", "confirm": true}));
    let file = w.d.data_dir.join("remote/one/clone/docs/deep.md");
    w.d.wait_for("the pinned file", || file.exists().then_some(()));

    let clone = w.skip("tool");
    assert!(!file.exists(), "an unedited copy goes");
    w.drop_clone(&clone);
    w.wait_filled();

    w.d.wait_for("the pinned file again", || file.exists().then_some(()));
}

#[test]
fn removing_a_suspended_source_still_refuses_unpushed_work() {
    let w = World::new();
    w.skip("tool");
    let root = w.d.data_dir.join("remote").join(SRC).join("clone");
    fs::create_dir_all(&root).unwrap();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-b", "main"]);
    git(&["commit", "--allow-empty", "-m", "pushed"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fs::write(root.join("mine.md"), "# Mine\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "not pushed"]);

    let reply = w.d.rpc("source.unregister", json!({"name": SRC}));

    assert_eq!(reply["error"]["data"]["reason"], "unsent_work", "{reply}");
    assert!(root.join("mine.md").exists());
}

#[test]
fn a_clone_that_appears_during_the_add_gives_a_suspended_source() {
    let w = World::empty(tuning());
    w.fake.gh.set_tree_delay(Duration::from_secs(2));
    let reply = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            w.d.rpc("source.add_github", json!({"name": SRC, "repo": REPO}))
        });
        w.d.wait_for("the tree read", || {
            (!w.fake.tree_reads().is_empty()).then_some(())
        });
        w.skip("tool");
        call.join().unwrap()
    });
    assert_eq!(reply["result"]["files"], 0, "{reply}");
    assert_eq!(reply["result"]["skipped_repos"][0]["rel_path"], "tool");
    w.assert_suspended(SRC);
}

#[test]
fn a_clone_that_goes_during_the_add_gives_an_empty_source_the_poll_fills() {
    let w = World::empty(tuning());
    let clone = w.clone_of("tool");
    w.fake.gh.set_commit_delay(Duration::from_secs(3));
    w.fake.gh.request_log().clear();
    let reply = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            w.d.rpc("source.add_github", json!({"name": SRC, "repo": REPO}))
        });
        w.d.wait_for("the branch read", || {
            let log = w.fake.gh.request_log().all();
            log.iter()
                .any(|r| r.target().contains("/commits/"))
                .then_some(())
        });
        w.drop_clone(&clone);
        call.join().unwrap()
    });
    assert_eq!(reply["result"]["files"], 0, "{reply}");
    assert!(reply["result"].get("skipped_repos").is_none(), "{reply}");
    w.assert_suspended(SRC);
    w.fake.gh.set_commit_delay(Duration::ZERO);
    w.wait_filled();
}

#[test]
fn a_whole_source_stored_during_the_add_refuses_it_as_skipped() {
    let w = World::empty(tuning());
    w.fake.gh.set_tree_delay(Duration::from_secs(3));
    let reply = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            w.d.rpc("source.add_github", json!({"name": SRC, "repo": REPO}))
        });
        w.d.wait_for("the tree read", || {
            (!w.fake.tree_reads().is_empty()).then_some(())
        });
        w.skip("tool");
        w.d.ok("source.add_github", json!({"name": "gh"}));
        call.join().unwrap()
    });
    assert_eq!(
        reply["error"]["data"]["reason"], "skipped_local_primary",
        "{reply}"
    );
    assert!(w.cache().remote_source(SRC).unwrap().is_none());
}

// ---- G13: the row of a suspended source ------------------------------------

#[test]
fn g13_a_suspended_source_names_its_own_repo_until_release() {
    let w = World::new();
    let before = w.d.source_row(SRC).unwrap();
    assert!(before.get("skipped_repos").is_none(), "{before}");
    let clone = w.skip("tool");

    let row = w.d.source_row(SRC).unwrap();
    assert_eq!(
        row["skipped_repos"],
        json!([{"repo": REPO, "source": "dev", "rel_path": "tool",
                "path": fs::canonicalize(&clone).unwrap().to_str().unwrap(),
                "offline": false}]),
        "{row}"
    );
    // No new status value (F10).
    assert_eq!(row["status"], "active", "{row}");
    assert!(row.get("status_reason").is_none(), "{row}");
    assert!(!row.to_string().contains(PASSWORD), "{row}");

    w.drop_clone(&clone);
    let row = w.d.source_row(SRC).unwrap();
    assert!(row.get("skipped_repos").is_none(), "{row}");
}
