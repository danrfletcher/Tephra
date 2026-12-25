//! A repo skipped for a local clone: the edited cached copies it keeps, and
//! its release when the last stored clone goes. A real daemon on a
//! `FakeClock` against the fake GitHub; clones are made by writing
//! `.git/config` by hand in temporary folders, and timed passes are run with
//! `check_clones_now(true)`, so no test waits for a tick.

mod remote_support;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remote_support::{
    files_under, item_rows, seed_cached_copy, Daemon, Fake, MemStore, Tuning, QUIET,
};
use serde_json::{json, Value};
use tephra_cache::{AccountRepoRow, Cache, RemoteItemRow};
use tephra_remote::testing::GithubLimit;
use tephra_remote::{AdapterOptions, FakeClock};

const SRC: &str = "gh";
const REPO: &str = "danrfletcher/Tephra";
const OTHER: &str = "danrfletcher/other";

const SKIPPED: &str = "not indexed from GitHub any more; this cached copy has edits";
const RELISTED: &str = "indexed from GitHub again; the cached copy has edits";
const DELETED: &str = "deleted on GitHub";
const EDIT: &[u8] = b"# Guide\n\nMy own edit.\n";

/// `GUIDE.md`, `README.md` and `docs/deep.md`, each with a word of its own.
const FILES: [(&str, &str); 3] = [
    ("GUIDE.md", "zebrafinch"),
    ("README.md", "yellowhammer"),
    ("docs/deep.md", "goldcrest"),
];

fn body(word: &str) -> Vec<u8> {
    format!("# Page\n\nA paragraph about the {word}.\n").into_bytes()
}

fn account(fake: &Fake) {
    fake.gh.add_repo(REPO, "main");
    for (path, word) in FILES {
        fake.gh.put_file(REPO, "main", path, &body(word));
    }
    fake.gh.add_repo(OTHER, "main");
    fake.gh
        .put_file(OTHER, "main", "README.md", &body("wagtail"));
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
            fixes: true,
            ..Tuning::default()
        },
    )
}

struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    d: Daemon,
    home: tempfile::TempDir,
}

impl World {
    /// The account added, indexed and polled once (the full list every
    /// daemon starts with), and the local source `dev` with a note.
    fn new() -> World {
        Self::with(account)
    }

    fn with(build: impl FnOnce(&Fake)) -> World {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_gated(clock.clone());
        fake.gh.set_login("danrfletcher");
        build(&fake);
        let d = start(&fake, &clock, None, false);
        let home = tempfile::tempdir().expect("home");
        let w = World {
            fake,
            clock,
            d,
            home,
        };
        w.d.ok("source.add_github", json!({ "name": SRC }));
        w.d.wait_active(SRC);
        w.d.connect().drain_graph_changed(QUIET);
        let dev = w.dev();
        fs::create_dir_all(&dev).unwrap();
        fs::write(
            dev.join("notes.md"),
            "# Notes\n\n[[@gh:danrfletcher/Tephra/GUIDE]]\n",
        )
        .unwrap();
        w.d.registry
            .register_and_wait("dev", dev)
            .expect("register dev");
        w.poll();
        w
    }

    fn dev(&self) -> PathBuf {
        self.home.path().join("dev")
    }

    fn clone_of(&self, rel: &str, full: &str) -> PathBuf {
        let dir = self.dev().join(rel);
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
        fs::write(dir.join("local.md"), "# local\n").unwrap();
        self.d.registry.rescan("dev").expect("rescan");
        dir
    }

    /// Clones `full` into `dev/rel` and runs the pass that finds it.
    fn skip(&self, rel: &str, full: &str) -> PathBuf {
        let dir = self.clone_of(rel, full);
        self.pass();
        dir
    }

    fn pass(&self) {
        self.d.registry.check_clones_now(true);
    }

    /// Deletes the clone and runs the two passes that drop its row.
    fn drop_clone(&self, dir: &Path) {
        fs::remove_dir_all(dir).unwrap();
        self.pass();
        self.pass();
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("cache")
    }

    fn row(&self, full: &str) -> AccountRepoRow {
        self.cache()
            .remote_account_repos(SRC)
            .expect("rows")
            .into_iter()
            .find(|r| format!("{}/{}", r.owner, r.repo) == full)
            .unwrap_or_else(|| panic!("no row for {full}"))
    }

    fn assert_skipped(&self, full: &str) {
        let row = self.row(full);
        assert_eq!((row.head_sha, row.pushed_at), (None, None), "{full}");
        assert_eq!(self.units_under(full), Vec::<String>::new());
    }

    fn items_under(&self, full: &str) -> Vec<RemoteItemRow> {
        let prefix = format!("{full}/");
        item_rows(&self.d.cache_path, SRC)
            .into_iter()
            .filter(|i| i.path.starts_with(&prefix))
            .collect()
    }

    fn item(&self, path: &str) -> (String, Option<String>) {
        let full = format!("{REPO}/{path}");
        let row = item_rows(&self.d.cache_path, SRC)
            .into_iter()
            .find(|i| i.path == full)
            .unwrap_or_else(|| panic!("no item {full}"));
        (row.state, row.reason)
    }

    fn assert_marked(&self, path: &str, reason: &str) {
        assert_eq!(
            self.item(path),
            ("needs_attention".to_string(), Some(reason.to_string())),
            "{path}"
        );
    }

    fn units_under(&self, full: &str) -> Vec<String> {
        let prefix = format!("{full}/");
        let mut paths: Vec<String> = self
            .d
            .entries(SRC)
            .iter()
            .filter(|e| e["kind"] != "folder")
            .map(|e| e["rel_path"].as_str().unwrap().to_string())
            .filter(|p| p.starts_with(&prefix))
            .collect();
        paths.sort();
        paths
    }

    fn found(&self, word: &str, path: &str) -> bool {
        self.d
            .ok(
                "unit.search",
                json!({"query": word, "scope": "all_blocks", "limit": 10}),
            )
            .to_string()
            .contains(&format!("{REPO}/{path}"))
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

    fn poll(&self) {
        self.poll_after(61);
    }

    fn requests(&self) -> Vec<String> {
        self.fake
            .gh
            .request_log()
            .all()
            .iter()
            .map(|r| r.target())
            .collect()
    }

    /// The list requests sent with no ETag: the first page of a full list.
    fn full_lists(&self) -> usize {
        self.fake
            .gh
            .request_log()
            .all()
            .iter()
            .filter(|r| r.target().starts_with("/user/repos"))
            .filter(|r| r.header("if-none-match").is_none())
            .filter(|r| !r.target().contains("page=2"))
            .count()
    }

    fn blob_reads(&self) -> usize {
        self.requests()
            .iter()
            .filter(|t| t.contains("/git/blobs/"))
            .count()
    }

    fn tarballs(&self) -> usize {
        self.fake.gh.tarball_requests().len()
    }

    fn seed(&self, path: &str, bytes: &[u8]) -> PathBuf {
        seed_cached_copy(&self.d.data_dir, SRC, &format!("{REPO}/{path}"), bytes)
    }

    fn wait_back(&self) {
        self.d.wait_for("the repo to come back", || {
            let row = self.row(REPO);
            (row.head_sha.is_some() && row.pushed_at.is_some()).then_some(())
        });
    }

    /// The poll after a release, and every file of the repo readable.
    fn poll_back(&self) {
        self.poll();
        self.wait_back();
    }

    fn assert_indexed(&self) {
        for (path, word) in FILES {
            self.d
                .wait_for(path, || self.found(word, path).then_some(()));
        }
    }

    fn resolve_guide(&self) -> Value {
        self.d.rpc(
            "unit.resolve_link",
            json!({ "link": "[[@gh:danrfletcher/Tephra/GUIDE]]" }),
        )
    }

    fn pins(&self) -> Vec<String> {
        let cache = self.cache();
        let mut stmt = cache
            .connection()
            .prepare("SELECT path FROM remote_pins ORDER BY path")
            .unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// Every note and linking file of `dev`, with its bytes.
    fn note(&self) -> Vec<u8> {
        fs::read(self.dev().join("notes.md")).unwrap()
    }

    fn assert_no_fix_and_no_write(&self) {
        assert!(self.cache().list_fix_log(None, 50).unwrap().is_empty());
        assert_eq!(self.fake.non_get_requests(), Vec::<String>::new());
    }
}

fn tree_of(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out: Vec<_> = files_under(root)
        .into_iter()
        .map(|p| root.join(p))
        .map(|p| (p.clone(), fs::read(&p).unwrap()))
        .collect();
    out.sort();
    out
}

#[test]
fn g9_a_skip_keeps_edited_copies_and_a_release_indexes_them_again() {
    let w = World::new();
    let edited = w.seed("GUIDE.md", EDIT);
    let unedited = w.seed("README.md", &body("yellowhammer"));
    let elsewhere = seed_cached_copy(
        &w.d.data_dir,
        SRC,
        &format!("{OTHER}/README.md"),
        &body("wagtail"),
    );
    let writer = Cache::open(&w.d.cache_path).unwrap();
    for path in [
        format!("{REPO}/GUIDE.md"),
        format!("{REPO}/README.md"),
        format!("{OTHER}/README.md"),
    ] {
        writer
            .connection()
            .execute(
                "INSERT INTO remote_pins (source, path, is_folder, created_at) \
                 VALUES (?1, ?2, 0, 1)",
                [SRC, &path],
            )
            .unwrap();
    }
    let note = w.note();

    let clone = w.skip("tool", REPO);

    w.assert_skipped(REPO);
    w.assert_marked("GUIDE.md", SKIPPED);
    assert_eq!(w.items_under(REPO).len(), 1);
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
    assert!(!unedited.exists(), "an unedited copy goes");
    assert!(elsewhere.exists());
    assert_eq!(w.pins(), [format!("{OTHER}/README.md")]);
    assert_eq!(w.note(), note);

    w.drop_clone(&clone);
    let (tarballs, blobs) = (w.tarballs(), w.blob_reads());
    w.poll_back();

    w.assert_marked("GUIDE.md", RELISTED);
    w.assert_indexed();
    assert_eq!(w.tarballs(), tarballs, "a kept copy: file by file");
    assert_eq!(w.blob_reads(), blobs + FILES.len());
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
    assert_eq!(w.pins(), [format!("{OTHER}/README.md")]);
    assert_eq!(w.d.source_row(SRC).unwrap()["status"], "active");
    assert_eq!(w.note(), note);
    w.assert_no_fix_and_no_write();

    // A later push of the file is read, and the mark stays.
    w.fake
        .gh
        .put_file(REPO, "main", "GUIDE.md", &body("firecrest"));
    w.fake.gh.bump_pushed_at(REPO);
    w.poll();
    w.d.wait_for("the new text", || {
        w.found("firecrest", "GUIDE.md").then_some(())
    });
    w.assert_marked("GUIDE.md", RELISTED);
    assert_eq!(fs::read(&edited).unwrap(), EDIT);

    // Skipped again: the copy survives and the reason goes back.
    w.skip("tool", REPO);
    w.assert_skipped(REPO);
    w.assert_marked("GUIDE.md", SKIPPED);
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
    assert_eq!(w.note(), note);
    w.d.close();
}

#[test]
fn g9_a_git_clone_in_the_data_folder_is_the_same_after_a_skip_and_a_release() {
    let w = World::new();
    let root = w.d.data_dir.join("remote").join(SRC).join("clone");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    w.seed("GUIDE.md", EDIT);
    w.seed("README.md", &body("yellowhammer"));
    let before = tree_of(&root);

    let clone = w.skip("tool", REPO);
    w.assert_skipped(REPO);
    assert_eq!(tree_of(&root), before);

    w.drop_clone(&clone);
    w.poll_back();
    w.assert_indexed();
    assert_eq!(tree_of(&root), before);
    w.d.close();
}

#[test]
fn g10_with_nothing_kept_a_release_reads_one_tarball_and_no_blob() {
    let w = World::new();
    let clone = w.skip("tool", REPO);
    w.assert_skipped(REPO);
    assert!(w.items_under(REPO).is_empty());
    w.drop_clone(&clone);

    let (lists, tarballs, blobs) = (w.full_lists(), w.tarballs(), w.blob_reads());
    w.poll_back();
    w.assert_indexed();
    assert_eq!(w.full_lists(), lists + 1, "read without an ETag");
    assert_eq!(w.tarballs(), tarballs + 1);
    assert_eq!(w.blob_reads(), blobs);
    w.d.close();
}

#[test]
fn a_release_asks_for_one_full_list() {
    let w = World::with(|fake| {
        account(fake);
        fake.gh.add_repo("danrfletcher/never", "main");
        fake.gh.set_empty("danrfletcher/never", true);
        fake.gh.set_pushed_at("danrfletcher/never", None);
    });
    let never = w.row("danrfletcher/never");
    assert_eq!((never.head_sha, never.pushed_at), (None, None));
    let lists = w.full_lists();
    w.pass();
    w.poll();
    assert_eq!(w.full_lists(), lists);

    let clone = w.skip("tool", REPO);
    w.drop_clone(&clone);
    w.poll_back();
    assert_eq!(w.full_lists(), lists + 1);
    for _ in 0..3 {
        w.pass();
        w.poll();
    }
    assert_eq!(w.full_lists(), lists + 1);
    w.d.close();
}

#[test]
fn g10_a_release_while_rate_limited_waits_for_the_limit() {
    let w = World::new();
    let clone = w.skip("tool", REPO);
    w.fake
        .gh
        .rate_limit_for(Duration::from_secs(300), GithubLimit::RetryAfter429);
    w.clock.advance(Duration::from_secs(61));
    w.d.wait_for("the limit to show", || {
        (w.d.source_row(SRC).unwrap()["status"] == "syncing").then_some(())
    });
    let sent = w.requests().len();

    w.drop_clone(&clone);
    for _ in 0..3 {
        w.clock.advance(Duration::from_secs(61));
        std::thread::sleep(QUIET);
    }
    assert_eq!(w.requests().len(), sent, "nothing before the limit lifts");

    w.clock.advance(Duration::from_secs(150));
    w.wait_back();
    w.assert_indexed();
    w.d.close();
}

#[test]
fn gp7_the_second_timed_pass_releases_and_the_link_resolves() {
    let w = World::new();
    let clone = w.skip("tool", REPO);
    let note = w.note();
    let lists = w.full_lists();

    fs::remove_dir_all(&clone).unwrap();
    w.pass();
    w.poll();
    w.assert_skipped(REPO);
    assert_eq!(w.cache().local_clones().unwrap().len(), 1);
    assert_eq!(w.full_lists(), lists);

    w.pass();
    w.poll_back();
    w.assert_indexed();
    w.d.wait_for("the link to resolve", || {
        (w.resolve_guide()["result"]["unit"]["id"] == "@gh:danrfletcher/Tephra/GUIDE.md")
            .then_some(())
    });
    assert_eq!(w.note(), note);
    w.assert_no_fix_and_no_write();
    w.d.close();
}

#[test]
fn e18_a_rename_that_was_never_pushed_leaves_the_link_unresolved() {
    let w = World::with(|fake| {
        fake.gh.add_repo(REPO, "main");
        fake.gh
            .put_file(REPO, "main", "MANUAL.md", &body("zebrafinch"));
    });
    let clone = w.clone_of("tool", REPO);
    fs::write(clone.join("GUIDE.md"), body("zebrafinch")).unwrap();
    w.d.registry.rescan("dev").unwrap();
    w.pass();
    let note = w.note();
    w.drop_clone(&clone);
    w.poll_back();
    w.d.wait_for("the old name", || {
        w.found("zebrafinch", "MANUAL.md").then_some(())
    });
    std::thread::sleep(QUIET);
    let reply = w.resolve_guide();
    assert!(!reply.to_string().contains("@gh:"), "{reply}");
    assert_eq!(w.note(), note);
    w.assert_no_fix_and_no_write();
    w.d.close();
}

#[test]
fn e1_only_the_last_clone_of_a_repo_releases_it() {
    let w = World::new();
    w.skip("one", REPO);
    w.skip("two", REPO);
    let primary = w
        .cache()
        .primary_of("danrfletcher", "tephra")
        .unwrap()
        .expect("a primary");
    let (first, second) = if primary.rel_path == "one" {
        ("one", "two")
    } else {
        ("two", "one")
    };
    let lists = w.full_lists();
    w.drop_clone(&w.dev().join(first));
    w.poll();
    w.assert_skipped(REPO);
    assert_eq!(w.full_lists(), lists);

    w.drop_clone(&w.dev().join(second));
    w.poll_back();
    assert_eq!(w.full_lists(), lists + 1);
    w.d.close();
}

#[test]
fn e2_f2_a_source_root_that_is_missing_or_empty_releases_nothing_ever() {
    for empty in [false, true] {
        let w = World::new();
        w.skip("tool", REPO);
        fs::rename(w.dev(), w.home.path().join("unplugged")).unwrap();
        if empty {
            fs::create_dir(w.dev()).unwrap();
        }
        let lists = w.full_lists();
        for _ in 0..5 {
            w.pass();
        }
        w.poll();
        w.assert_skipped(REPO);
        assert_eq!(w.full_lists(), lists);

        // Thirty days on. The account's own full list is due by then, so
        // what counts is that the repo and its clone are as they were.
        w.poll_after(30 * 24 * 3600);
        w.pass();
        w.pass();
        w.poll();
        w.assert_skipped(REPO);
        assert!(w.items_under(REPO).is_empty());
        assert_eq!(w.cache().local_clones().unwrap().len(), 1);
        w.d.close();
    }
}

#[test]
fn e3_a_deleted_source_root_clone_is_released_once_the_source_is_removed() {
    let w = World::new();
    w.skip("", REPO);
    fs::remove_dir_all(w.dev()).unwrap();
    let lists = w.full_lists();
    w.pass();
    w.pass();
    w.pass();
    w.poll();
    w.assert_skipped(REPO);
    assert_eq!(w.full_lists(), lists);

    w.d.registry.unregister("dev").expect("remove dev");
    w.pass();
    w.poll_back();
    assert_eq!(w.full_lists(), lists + 1);
    w.d.close();
}

#[test]
fn e4_a_repo_cloned_again_before_the_poll_is_not_read() {
    let w = World::new();
    let clone = w.skip("tool", REPO);
    w.drop_clone(&clone);
    w.skip("tool", REPO);

    let requests = w.requests().len();
    let tarballs = w.tarballs();
    w.poll();
    let since = w.requests().split_off(requests);
    assert!(
        since.iter().all(|t| !t.to_lowercase().contains("/tephra/")),
        "{since:?}"
    );
    assert_eq!(w.tarballs(), tarballs);
    w.assert_skipped(REPO);
    w.d.close();
}

#[test]
fn a_restart_between_the_release_and_the_poll_still_brings_the_repo_back() {
    let w = World::new();
    let clone = w.skip("tool", REPO);
    w.drop_clone(&clone);
    w.assert_skipped(REPO);
    let World {
        fake,
        clock,
        d,
        home,
    } = w;
    let data = d.close_keeping_sources().expect("its own data dir");
    let d = start(&fake, &clock, Some(data.path()), true);
    let w = World {
        fake,
        clock,
        d,
        home,
    };
    w.poll_back();
    w.assert_indexed();
    w.d.close();
}

#[test]
fn a_full_list_that_stops_half_way_removes_nothing_and_the_next_reads_the_repo() {
    let w = World::with(|fake| {
        account(fake);
        for n in 0..100 {
            let full = format!("danrfletcher/filler-{n:03}");
            fake.gh.add_repo(&full, "main");
            fake.gh.set_empty(&full, true);
        }
    });
    let clone = w.skip("tool", REPO);
    w.drop_clone(&clone);
    w.fake.gh.set_hidden(OTHER, true);
    w.fake.gh.set_latency(Duration::from_millis(300));
    w.fake.gh.request_log().clear();
    let fake = w.fake.clone();
    let limiter = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while fake.gh.request_log().matching("page=2").is_empty()
            && start.elapsed() < Duration::from_secs(20)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        fake.gh.rate_limit_requests(1, GithubLimit::RetryAfter429);
    });
    w.clock.advance(Duration::from_secs(61));
    w.d.wait_for("the limit to show", || {
        (w.d.source_row(SRC).unwrap()["status"] == "syncing").then_some(())
    });
    limiter.join().unwrap();
    assert!(!w.items_under(OTHER).is_empty(), "nothing is removed");
    w.assert_skipped(REPO);

    w.fake.gh.set_latency(Duration::ZERO);
    w.fake.gh.request_log().clear();
    w.clock.advance(Duration::from_secs(61));
    w.wait_back();
    assert_eq!(w.full_lists(), 1);
    w.assert_indexed();
    w.d.wait_for("the gone repo to go", || {
        w.items_under(OTHER).is_empty().then_some(())
    });
    w.d.close();
}

#[test]
fn a_kept_copy_whose_file_left_github_keeps_the_skipped_reason() {
    let w = World::new();
    let edited = w.seed("GUIDE.md", EDIT);
    let clone = w.skip("tool", REPO);
    w.fake.gh.remove_file(REPO, "main", "GUIDE.md");
    w.fake.gh.bump_pushed_at(REPO);
    w.drop_clone(&clone);
    w.poll_back();
    w.d.wait_for("the other files", || {
        w.found("goldcrest", "docs/deep.md").then_some(())
    });
    w.assert_marked("GUIDE.md", SKIPPED);
    assert_eq!(
        w.units_under(REPO),
        [format!("{REPO}/README.md"), format!("{REPO}/docs/deep.md")]
    );
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
    w.d.close();
}

#[test]
fn a_copy_already_deleted_on_github_keeps_its_reason_through_a_skip() {
    let w = World::new();
    let edited = w.seed("GUIDE.md", EDIT);
    Cache::open(&w.d.cache_path)
        .unwrap()
        .connection()
        .execute(
            "INSERT INTO remote_pins (source, path, is_folder, created_at) \
             VALUES (?1, ?2, 0, 1)",
            [SRC, &format!("{REPO}/GUIDE.md")],
        )
        .unwrap();
    w.fake.gh.remove_file(REPO, "main", "GUIDE.md");
    w.fake.gh.bump_pushed_at(REPO);
    w.poll();
    w.d.wait_for("the deletion", || {
        (w.item("GUIDE.md").1.as_deref() == Some(DELETED)).then_some(())
    });
    w.skip("tool", REPO);
    w.assert_skipped(REPO);
    w.assert_marked("GUIDE.md", DELETED);
    assert_eq!(fs::read(&edited).unwrap(), EDIT);
    assert_eq!(w.pins(), Vec::<String>::new());
    w.d.close();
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
fn f4_no_reason_or_log_line_of_a_release_holds_more_of_a_url_than_owner_and_repo() {
    let log = Capture::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_env_filter("tephrad=trace")
        .with_writer(move || writer.clone())
        .init();

    let w = World::new();
    w.seed("GUIDE.md", EDIT);
    let clone = w.skip("tool", REPO);
    w.drop_clone(&clone);
    w.poll_back();
    w.assert_marked("GUIDE.md", RELISTED);

    let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(logged.contains("repo released"), "the release is logged");
    for text in [SKIPPED, RELISTED, &logged] {
        for part in ["sekretpassword", "someone", "https://github.com", ".git/"] {
            assert!(!text.contains(part), "{part}: {text}");
        }
    }
    w.d.close();
}
