//! tephra-3 PR-5 (G3, E1, F1-F3, F8, F9): the poller of a whole-account
//! GitHub source. Real registry, real RPC server and a real WebSocket
//! client against the fake GitHub, on a `FakeClock` the test moves (the
//! registry owns its own runtime and talks to real sockets, so the clock is
//! the seam, as in `remote_poll.rs`).
//!
//! The first poll after a daemon starts is a FULL list (the time of the
//! last full list is held in the poller), so most tests run one poll first
//! (`Acct::warm_up`): what follows is the ordinary 60 s check.
#![allow(dead_code)]

mod remote_support;

use std::sync::Arc;
use std::time::Duration;

use remote_support::{
    archives_under, files_under, index_snapshot, item_rows, Client, Daemon, Fake, MemStore, Rig,
    QUIET, TOKEN, WAIT,
};
use serde_json::{json, Value};
use tephra_cache::{AccountRepoRow, Cache};
use tephra_remote::credentials::{CredentialStore, Provider, Secret};
use tephra_remote::testing::{FakeGithub, GithubLimit, LoggedRequest};
use tephra_remote::{AdapterOptions, Clock, FakeClock};

const SRC: &str = "gh";

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The fixture account: `danrfletcher` with `alpha` and `beta`, one repo in
/// each of two organisations. Every repo has the same three files and a
/// word of its own in the README.
fn account(gh: &FakeGithub) {
    gh.set_login("danrfletcher");
    gh.set_org_owner("northcoders", true);
    gh.set_org_owner("nueral-dev", true);
    for (full, term) in [
        ("danrfletcher/alpha", "zebrafinch"),
        ("danrfletcher/beta", "yellowhammer"),
        ("northcoders/course", "xenops"),
        ("nueral-dev/service", "wagtail"),
    ] {
        repo(gh, full, term);
    }
}

fn repo(gh: &FakeGithub, full: &str, term: &str) {
    gh.add_repo(full, "main");
    gh.put_file(
        full,
        "main",
        "README.md",
        format!("# {full}\n\nA paragraph about the {term}.\n").as_bytes(),
    );
    gh.put_file(
        full,
        "main",
        "docs/guide.md",
        format!("# Guide\n\nBack to [[README]]. Also {term}guide.\n").as_bytes(),
    );
    gh.put_file(
        full,
        "main",
        "src/lib.rs",
        b"pub fn one() -> u32 {\n    1\n}\n",
    );
}

/// A daemon on a fake clock, with the source `gh` added for the whole
/// account and its first index finished.
struct Acct {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    store: Arc<MemStore>,
    d: Daemon,
}

impl Acct {
    fn start() -> Acct {
        Self::start_with(account, json!({"name": SRC}))
    }

    fn start_with(build: impl FnOnce(&FakeGithub), add: Value) -> Acct {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_gated(clock.clone());
        build(&fake.gh);
        let store = MemStore::signed_in();
        let d = Daemon::start_full(
            &fake,
            store.clone(),
            None,
            clock.clone(),
            AdapterOptions::default(),
        );
        d.ok("source.add_github", add);
        d.wait_active(SRC);
        let a = Acct {
            fake,
            clock,
            store,
            d,
        };
        a.settle();
        a
    }

    /// The first index and its graph refresh may still be pushing when the
    /// source turns `active`: wait until a client sees no more.
    fn settle(&self) {
        self.d.connect().drain_graph_changed(QUIET);
    }

    /// A client that has heard everything so far.
    fn client(&self) -> Client {
        let mut c = self.d.connect();
        c.drain_graph_changed(QUIET);
        c
    }

    fn synced(&self) -> i64 {
        self.d.source_row(SRC).unwrap()["last_scanned_at"]
            .as_i64()
            .unwrap_or(0)
    }

    /// Moves the clock by `by` and waits for the poll that is due to
    /// finish (`last_scanned_at` moves on every poll that gets through).
    fn poll_after(&self, by: Duration) {
        let before = self.synced();
        self.clock.advance(by);
        self.d
            .wait_for("a poll", || (self.synced() != before).then_some(()));
    }

    /// One ordinary interval and the poll it brings.
    fn poll(&self) {
        self.poll_after(s(61));
    }

    /// The first poll after the start, which is a full list. Nothing has
    /// changed, so it changes nothing.
    fn warm_up(&self) {
        let files = self.files();
        let rows = self.rows();
        self.poll();
        // The page-1 ETag is stored; nothing else is.
        assert!(self.etag().is_some());
        assert_eq!(self.files(), files);
        assert_eq!(self.rows(), rows);
        assert!(self.fake.gh.tarball_requests().len() <= rows.len());
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("open the cache")
    }

    fn rows(&self) -> Vec<AccountRepoRow> {
        self.cache().remote_account_repos(SRC).expect("repo rows")
    }

    fn row(&self, owner: &str, repo: &str) -> Option<AccountRepoRow> {
        self.rows()
            .into_iter()
            .find(|r| r.owner == owner && r.repo == repo)
    }

    fn etag(&self) -> Option<String> {
        self.cache()
            .remote_poll_state(SRC)
            .expect("poll state")
            .and_then(|p| p.etag)
    }

    /// The paths of every file of the source, sorted.
    fn files(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .d
            .entries(SRC)
            .iter()
            .filter(|e| e["kind"] != "folder")
            .map(|e| e["rel_path"].as_str().unwrap().to_string())
            .collect();
        v.sort();
        v
    }

    fn folders(&self) -> Vec<String> {
        self.d
            .entries(SRC)
            .iter()
            .filter(|e| e["kind"] == "folder")
            .map(|e| e["rel_path"].as_str().unwrap().to_string())
            .collect()
    }

    fn items_under(&self, prefix: &str) -> usize {
        item_rows(&self.d.cache_path, SRC)
            .iter()
            .filter(|r| r.path.starts_with(prefix))
            .count()
    }

    fn found(&self, term: &str, path: &str) {
        let hits = self.d.ok_when(
            "unit.search",
            json!({"query": term, "scope": "all_blocks", "limit": 10}),
            |h| h.to_string().contains(path),
        );
        assert!(hits.to_string().contains(path), "{term}: {hits}");
    }

    fn not_found(&self, term: &str) {
        let hits = self.d.ok(
            "unit.search",
            json!({"query": term, "scope": "all_blocks", "limit": 10}),
        );
        assert!(
            hits.as_array().is_some_and(|a| a.is_empty()),
            "{term} still found: {hits}"
        );
    }

    fn list_requests(&self) -> Vec<LoggedRequest> {
        self.fake.gh.request_log().matching("/user/repos")
    }

    fn all_requests(&self) -> Vec<LoggedRequest> {
        self.fake.gh.request_log().all()
    }

    fn count_table(&self, table: &str) -> i64 {
        self.cache()
            .connection()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn status(&self) -> Value {
        self.d.source_row(SRC).unwrap()
    }

    fn wait_status(&self, status: &str) -> Value {
        self.d.wait_for(&format!("{SRC} is {status}"), || {
            self.d
                .source_row(SRC)
                .filter(|r| r["status"] == json!(status))
        })
    }
}

/// How many `sources_changed` pushes arrive within `quiet`.
fn events(c: &mut Client, quiet: Duration) -> usize {
    let mut n = 0;
    while c.next_graph_changed(quiet).is_some() {
        n += 1;
    }
    n
}

/// Exactly one `SourceChanged` (G3 events).
fn one_event(c: &mut Client) {
    assert!(
        c.next_graph_changed(WAIT).is_some(),
        "a changed poll sends a SourceChanged"
    );
    assert_eq!(events(c, Duration::from_millis(500)), 0, "and only one");
}

fn changes_to(fake: &Fake, other: &[&str]) {
    let log = fake.gh.request_log().all();
    for q in log {
        for o in other {
            assert!(
                !q.path.contains(o),
                "a request for a repo that did not change: {}",
                q.target()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Cadence and the 304.
// ---------------------------------------------------------------------------

#[test]
fn g3_one_conditional_request_per_interval_and_a_304_writes_only_last_sync() {
    let a = Acct::start();
    a.warm_up();
    let etag = a.etag().expect("page 1's ETag is stored");
    let mut c = a.client();
    let before = index_snapshot(&a.d.cache_path);
    let rows = a.rows();
    let synced = a.synced();
    a.fake.gh.request_log().clear();

    a.clock.advance(s(59));
    std::thread::sleep(QUIET);
    assert!(a.all_requests().is_empty(), "no request at 59 s");

    a.poll_after(s(2));
    let sent = a.all_requests();
    assert_eq!(sent.len(), 1, "exactly one request: {sent:?}");
    assert_eq!(sent[0].path, "/user/repos");
    let query = sent[0].query.clone().unwrap_or_default();
    for part in ["per_page=100", "sort=pushed", "page=1"] {
        assert!(query.contains(part), "{query}");
    }
    assert_eq!(sent[0].header("if-none-match"), Some(etag.as_str()));

    assert_eq!(a.synced(), synced + 61);
    assert_eq!(a.status()["status"], json!("active"));
    assert_eq!(index_snapshot(&a.d.cache_path), before, "no index row");
    assert_eq!(a.rows(), rows, "no remote_account_repos row");
    assert_eq!(a.etag(), Some(etag.clone()), "the stored ETag stays");
    assert_eq!(events(&mut c, QUIET), 0, "and no event");

    // Every interval after: one request, the same ETag.
    a.poll();
    a.poll();
    let sent = a.all_requests();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent
        .iter()
        .all(|r| r.header("if-none-match") == Some(etag.as_str())));
    assert!(a.fake.gh.tarball_requests().is_empty());
    a.d.close();
}

#[test]
fn g3_the_first_poll_after_a_start_is_a_full_list_without_an_etag() {
    let a = Acct::start();
    a.fake.gh.request_log().clear();
    a.poll();
    let sent = a.all_requests();
    assert_eq!(sent.len(), 1, "one page holds the account: {sent:?}");
    assert_eq!(sent[0].path, "/user/repos");
    assert_eq!(sent[0].header("if-none-match"), None, "a full list");
    a.d.close();
}

// ---------------------------------------------------------------------------
// A changed repo.
// ---------------------------------------------------------------------------

#[test]
fn g3_a_pushed_repo_is_read_again_alone_and_applied_as_one_diff_with_one_event() {
    let a = Acct::start();
    a.warm_up();
    let mut c = a.client();
    let beta_before = a.row("danrfletcher", "beta").unwrap();

    let gh = &a.fake.gh;
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "README.md",
        b"# alpha\n\nA paragraph about the quetzal.\n",
    );
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "notes.md",
        b"# Notes\n\nibis\n",
    );
    gh.remove_file("danrfletcher/alpha", "main", "docs/guide.md");
    let stamp = gh.bump_pushed_at("danrfletcher/alpha");
    gh.request_log().clear();

    a.poll();
    one_event(&mut c);

    // One list read, and only the changed repo's own routes after it.
    assert_eq!(a.list_requests().len(), 1);
    changes_to(
        &a.fake,
        &[
            "danrfletcher/beta",
            "northcoders/course",
            "nueral-dev/service",
        ],
    );
    assert!(
        a.fake.gh.tarball_requests().is_empty(),
        "a re-read is no tarball"
    );

    let files = a.files();
    assert!(files.contains(&"danrfletcher/alpha/notes.md".to_string()));
    assert!(!files.contains(&"danrfletcher/alpha/docs/guide.md".to_string()));
    assert!(files.contains(&"danrfletcher/beta/docs/guide.md".to_string()));
    a.found("quetzal", "danrfletcher/alpha/README.md");
    a.found("ibis", "danrfletcher/alpha/notes.md");
    a.not_found("zebrafinch");

    let alpha = a.row("danrfletcher", "alpha").unwrap();
    assert_eq!(
        alpha.head_sha.as_deref(),
        Some(gh.head_sha("danrfletcher/alpha", "main").as_str())
    );
    assert_eq!(alpha.pushed_at.as_deref(), Some(stamp.as_str()));
    assert_eq!(a.row("danrfletcher", "beta").unwrap(), beta_before);
    a.d.close();
}

#[test]
fn g3_a_push_to_another_branch_moves_the_time_and_reads_no_tree() {
    let a = Acct::start();
    a.warm_up();
    let mut c = a.client();
    a.fake
        .gh
        .put_file("danrfletcher/alpha", "side", "x.md", b"# x\n");
    let stamp = a.fake.gh.bump_pushed_at("danrfletcher/alpha");
    a.fake.gh.request_log().clear();

    a.poll();
    assert!(a.fake.tree_reads().is_empty());
    assert_eq!(
        a.row("danrfletcher", "alpha").unwrap().pushed_at.as_deref(),
        Some(stamp.as_str())
    );
    assert_eq!(events(&mut c, QUIET), 0, "nothing a client shows changed");
    a.d.close();
}

#[test]
fn two_repos_with_the_same_name_under_different_owners_never_clash() {
    let a = Acct::start_with(
        |gh| {
            account(gh);
            repo(gh, "danrfletcher/x", "kiwi");
            repo(gh, "northcoders/x", "lorikeet");
        },
        json!({"name": SRC}),
    );
    a.warm_up();
    a.fake
        .gh
        .put_file("northcoders/x", "main", "extra.md", b"# Extra\n\nkakapo\n");
    a.fake.gh.bump_pushed_at("northcoders/x");
    a.fake.gh.request_log().clear();
    a.poll();

    let files = a.files();
    assert!(files.contains(&"northcoders/x/extra.md".to_string()));
    assert!(!files.contains(&"danrfletcher/x/extra.md".to_string()));
    assert!(files.contains(&"danrfletcher/x/README.md".to_string()));
    assert!(files.contains(&"northcoders/x/README.md".to_string()));
    for q in a.all_requests() {
        assert!(!q.path.contains("danrfletcher/x"), "{}", q.target());
    }
    a.found("kakapo", "northcoders/x/extra.md");
    a.d.close();
}

// ---------------------------------------------------------------------------
// A new repo.
// ---------------------------------------------------------------------------

#[test]
fn g3_a_new_repo_is_tarball_indexed_at_its_head_and_shows_in_ls_and_search() {
    let a = Acct::start();
    a.warm_up();
    let mut c = a.client();
    let gh = &a.fake.gh;
    repo(gh, "danrfletcher/gamma", "hoopoe");
    gh.bump_pushed_at("danrfletcher/gamma");
    gh.request_log().clear();

    a.poll();
    one_event(&mut c);

    let tarballs = a.fake.gh.tarball_requests();
    assert_eq!(tarballs.len(), 1, "{tarballs:?}");
    assert_eq!(
        tarballs[0].path,
        format!(
            "/repos/danrfletcher/gamma/tarball/{}",
            gh.head_sha("danrfletcher/gamma", "main")
        )
    );
    assert!(a.fake.reads().is_empty(), "no blob and no contents read");

    let files = a.files();
    for f in ["README.md", "docs/guide.md", "src/lib.rs"] {
        assert!(files.contains(&format!("danrfletcher/gamma/{f}")), "{f}");
    }
    a.found("hoopoe", "danrfletcher/gamma/README.md");
    let row = a.row("danrfletcher", "gamma").expect("a repo row");
    assert_eq!(
        row.head_sha.as_deref(),
        Some(gh.head_sha("danrfletcher/gamma", "main").as_str())
    );
    a.d.close();
}

#[test]
fn e1_a_new_repo_whose_tarball_is_rate_limited_is_read_after_the_reset_and_not_lost() {
    let a = Acct::start();
    a.warm_up();
    let gh = &a.fake.gh;
    repo(gh, "danrfletcher/gamma", "hoopoe");
    gh.bump_pushed_at("danrfletcher/gamma");
    // The list and the tree answer; the tarball is rate limited.
    gh.refuse_tarball("danrfletcher/gamma", Some(429));

    a.clock.advance(s(61));
    let row = a.wait_status("syncing");
    assert!(
        row["status_reason"].as_str().unwrap().contains("UTC"),
        "{row}"
    );
    // The repo is listed (its row and its files are committed) but nothing
    // of it is read yet.
    assert!(a.row("danrfletcher", "gamma").is_some());
    assert!(a
        .files()
        .contains(&"danrfletcher/gamma/README.md".to_string()));
    a.not_found("hoopoe");

    // After the reset the list has not changed since the poll that was
    // stopped, whatever the answer to page 1 is: the repo's text is read.
    gh.refuse_tarball("danrfletcher/gamma", None);
    gh.request_log().clear();
    a.clock.advance(s(61));
    a.wait_status("active");
    a.found("hoopoe", "danrfletcher/gamma/README.md");
    a.found("hoopoeguide", "danrfletcher/gamma/docs/guide.md");
    assert_eq!(
        a.fake.gh.tarball_requests().len(),
        1,
        "read once, after the reset"
    );

    // And once it is read, a poll that finds nothing reads nothing.
    a.fake.gh.request_log().clear();
    a.poll();
    assert!(a.fake.gh.tarball_requests().is_empty());
    a.d.close();
}

#[test]
fn a_repo_with_no_commit_is_an_empty_folder_and_no_error() {
    let a = Acct::start();
    a.warm_up();
    let gh = &a.fake.gh;
    gh.add_repo("danrfletcher/hollow", "main");
    gh.set_empty("danrfletcher/hollow", true);
    gh.bump_pushed_at("danrfletcher/hollow");
    a.poll();

    assert_eq!(a.status()["status"], json!("active"), "{}", a.status());
    let row = a.row("danrfletcher", "hollow").expect("a repo row");
    assert_eq!(row.head_sha, None);
    assert!(a.folders().contains(&"danrfletcher/hollow".to_string()));
    assert_eq!(a.items_under("danrfletcher/hollow/"), 0);
    a.d.close();
}

#[test]
fn a_tree_github_cuts_short_is_finished_and_one_that_cannot_be_marks_only_its_repo() {
    let a = Acct::start();
    a.warm_up();
    let gh = &a.fake.gh;

    // Cut short at 2 entries, finished level by level.
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "docs/deep/more.md",
        b"# More\n\nmoa\n",
    );
    gh.set_repo_tree_limit("danrfletcher/alpha", Some(2));
    gh.bump_pushed_at("danrfletcher/alpha");
    a.poll();
    assert!(a
        .files()
        .contains(&"danrfletcher/alpha/docs/deep/more.md".to_string()));
    assert_eq!(a.status()["status"], json!("active"));

    // One that never completes: only that repo shows it.
    gh.set_repo_tree_limit("danrfletcher/alpha", None);
    gh.set_repo_unlistable("danrfletcher/beta", true);
    gh.put_file("danrfletcher/beta", "main", "new.md", b"# New\n");
    gh.bump_pushed_at("danrfletcher/beta");
    a.poll();
    let rows = item_rows(&a.d.cache_path, SRC);
    let beta: Vec<_> = rows
        .iter()
        .filter(|r| r.path.starts_with("danrfletcher/beta/"))
        .collect();
    assert!(!beta.is_empty());
    for r in &beta {
        assert_eq!(r.state, "needs_attention", "{}", r.path);
        assert!(r.reason.as_deref().is_some_and(|w| !w.is_empty()), "{r:?}");
    }
    for r in rows.iter().filter(|r| r.path.starts_with("northcoders/")) {
        assert_ne!(r.state, "needs_attention", "{}", r.path);
    }
    assert_eq!(a.status()["status"], json!("active"));
    assert!(a.row("danrfletcher", "beta").is_some(), "the repo stays");
    a.d.close();
}

// ---------------------------------------------------------------------------
// A repo Dan can no longer reach.
// ---------------------------------------------------------------------------

#[test]
fn g3_a_403_or_404_when_a_repo_is_read_removes_it_and_makes_the_next_poll_a_full_list() {
    for status in [403, 404] {
        let a = Acct::start();
        a.warm_up();
        let mut c = a.client();
        let course = a.row("northcoders", "course").unwrap();
        a.fake.gh.fail_repo("danrfletcher/beta", Some(status));
        a.fake.gh.bump_pushed_at("danrfletcher/beta");
        a.fake.gh.request_log().clear();

        a.poll();
        one_event(&mut c);
        assert_eq!(a.items_under("danrfletcher/beta"), 0, "{status}");
        assert!(a.row("danrfletcher", "beta").is_none());
        assert!(a
            .files()
            .iter()
            .all(|f| !f.starts_with("danrfletcher/beta/")));
        a.not_found("yellowhammer");
        assert!(a.row("danrfletcher", "alpha").is_some());
        assert_eq!(a.row("northcoders", "course").unwrap(), course);
        assert!(a
            .files()
            .contains(&"northcoders/course/README.md".to_string()));
        let first = a.list_requests();
        assert_eq!(first.len(), 1);
        assert!(first[0].header("if-none-match").is_some(), "a page-1 check");

        // The NEXT step is a full list (no ETag), once.
        a.fake.gh.request_log().clear();
        a.poll();
        let second = a.list_requests();
        assert_eq!(second.len(), 1, "{status}");
        assert_eq!(second[0].header("if-none-match"), None, "{status}: full");
        a.fake.gh.request_log().clear();
        a.poll();
        let third = a.list_requests();
        assert!(third[0].header("if-none-match").is_some(), "{status}: once");
        a.d.close();
    }
}

#[test]
fn g3_a_repo_gone_from_the_list_goes_only_with_a_full_list_every_ten_minutes() {
    let a = Acct::start();
    a.warm_up(); // full list at 61 s
    let mut c = a.client();
    let gh = &a.fake.gh;

    // Changes of several kinds, none of them a push.
    gh.set_hidden("danrfletcher/beta", true);
    gh.set_can_push("northcoders/course", false);
    gh.set_archived("nueral-dev/service", true);
    repo(gh, "danrfletcher/gamma", "hoopoe");
    gh.bump_pushed_at("danrfletcher/gamma");
    gh.request_log().clear();

    // 300 s on: a page-1 check. The new repo is read, a row learns its
    // flags with no read, and the repo missing from page 1 stays.
    a.poll_after(s(300));
    one_event(&mut c);
    let list = a.list_requests();
    assert_eq!(list.len(), 1);
    assert!(list[0].header("if-none-match").is_some());
    assert!(a.row("danrfletcher", "gamma").is_some());
    assert!(
        a.row("danrfletcher", "beta").is_some(),
        "page 1 never removes"
    );
    assert!(a
        .files()
        .contains(&"danrfletcher/beta/README.md".to_string()));
    assert!(!a.row("northcoders", "course").unwrap().can_push);
    let service = a.row("nueral-dev", "service").unwrap();
    assert!(service.archived && !service.can_push);
    assert!(
        a.files()
            .contains(&"nueral-dev/service/README.md".to_string()),
        "an archived repo stays listed"
    );
    assert!(
        a.all_requests()
            .iter()
            .all(|r| !r.path.contains("nueral-dev/service")
                && !r.path.contains("northcoders/course")),
        "a flag change reads nothing"
    );

    // 600 s after the last full list (61 s): a full list. 61 + 600 = 661.
    gh.request_log().clear();
    a.poll_after(s(300));
    let list = a.list_requests();
    assert_eq!(list.len(), 1, "one page holds the account");
    assert_eq!(list[0].header("if-none-match"), None, "a full list");
    one_event(&mut c);
    assert!(a.row("danrfletcher", "beta").is_none());
    assert_eq!(a.items_under("danrfletcher/beta"), 0);
    assert!(a
        .files()
        .iter()
        .all(|f| !f.starts_with("danrfletcher/beta/")));
    a.not_found("yellowhammer");
    assert!(a.row("danrfletcher", "alpha").is_some());
    a.d.close();
}

#[test]
fn g3_the_full_list_reads_every_page_and_refreshes_a_repo_that_is_not_on_page_one() {
    let a = Acct::start_with(|gh| gh.seed_paging_account(), json!({"name": SRC}));
    a.fake.gh.request_log().clear();
    a.poll(); // the first poll after the start: a full list of 3 pages
    let pages: Vec<String> = a
        .list_requests()
        .iter()
        .map(|r| r.query.clone().unwrap_or_default())
        .collect();
    assert_eq!(pages.len(), 3, "{pages:?}");
    for (i, q) in pages.iter().enumerate() {
        assert!(q.contains(&format!("page={}", i + 1)), "{q}");
    }
    assert_eq!(a.rows().len(), 250);

    // `nueral-dev/repo-049` sorts last: page 3, never on page 1.
    a.fake.gh.set_can_push("nueral-dev/repo-049", false);
    assert!(a.row("nueral-dev", "repo-049").unwrap().can_push);
    a.fake.gh.request_log().clear();
    a.poll(); // 121 s: page 1 only, and it did not change
    assert_eq!(a.list_requests().len(), 1);
    assert!(a.row("nueral-dev", "repo-049").unwrap().can_push);

    a.fake.gh.request_log().clear();
    a.poll_after(s(600));
    assert_eq!(a.list_requests().len(), 3, "a full list again");
    assert!(!a.row("nueral-dev", "repo-049").unwrap().can_push);

    // E1: a rate limit during a full list. The pages read before it do not
    // remove a repo the list lacks.
    a.fake.gh.set_hidden("danrfletcher/repo-005", true);
    a.fake.gh.set_latency(Duration::from_millis(300));
    a.fake.gh.request_log().clear();
    let limiter = {
        let fake = a.fake.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while fake.gh.request_log().matching("page=2").is_empty()
                && start.elapsed() < Duration::from_secs(20)
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            // Page 2 is waiting out its latency: the limit catches it.
            fake.gh.rate_limit_requests(1, GithubLimit::RetryAfter429);
        })
    };
    a.clock.advance(s(600));
    let row = a.wait_status("syncing");
    limiter.join().unwrap();
    assert!(
        row["status_reason"].as_str().unwrap().contains("UTC"),
        "{row}"
    );
    assert!(
        a.row("danrfletcher", "repo-005").is_some(),
        "nothing removed"
    );
    assert!(a.items_under("danrfletcher/repo-005/") > 0);

    // After the reset the list is read whole: the repo goes.
    a.fake.gh.set_latency(Duration::ZERO);
    a.poll();
    a.wait_status("active");
    assert!(a.row("danrfletcher", "repo-005").is_none());
    assert_eq!(a.items_under("danrfletcher/repo-005/"), 0);
    assert_eq!(a.rows().len(), 249);
    a.d.close();
}

#[test]
fn e1_a_rate_limit_on_page_two_of_a_full_list_removes_nothing_and_the_next_poll_lists_again() {
    let a = Acct::start_with(|gh| gh.seed_paging_account(), json!({"name": SRC}));
    a.poll(); // the first poll after the start: a full list of 3 pages
    assert_eq!(a.rows().len(), 250);
    let rows = a.rows();
    let files = a.files();

    // A repo of page 1 leaves the account. Only a COMPLETE list may drop it.
    a.fake.gh.set_hidden("danrfletcher/repo-005", true);
    // Page 2 waits out its latency; the limit is set while it waits.
    a.fake.gh.set_latency(Duration::from_millis(300));
    a.fake.gh.request_log().clear();
    let limiter = {
        let fake = a.fake.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while fake.gh.request_log().matching("page=2").is_empty()
                && start.elapsed() < Duration::from_secs(20)
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            fake.gh.rate_limit_requests(1, GithubLimit::RetryAfter429);
        })
    };
    a.clock.advance(s(600)); // a full list is due
    let row = a.wait_status("syncing");
    limiter.join().unwrap();
    assert!(
        row["status_reason"].as_str().unwrap().contains("UTC"),
        "{row}"
    );
    let pages: Vec<String> = a
        .list_requests()
        .iter()
        .map(|r| r.query.clone().unwrap_or_default())
        .collect();
    assert!(
        pages.iter().any(|q| q.contains("page=2")) && pages.iter().all(|q| !q.contains("page=3")),
        "the list stopped at page 2: {pages:?}"
    );
    assert_eq!(a.rows(), rows, "no repo row is removed or changed");
    assert_eq!(a.files(), files, "no file is removed");
    assert!(a.items_under("danrfletcher/repo-005/") > 0);

    // After the limit the NEXT poll is a full list again (no ETag, every
    // page), and this one is complete: now the repo goes.
    a.fake.gh.set_latency(Duration::ZERO);
    a.fake.gh.request_log().clear();
    a.poll();
    a.wait_status("active");
    let pages: Vec<(String, bool)> = a
        .list_requests()
        .iter()
        .map(|r| {
            (
                r.query.clone().unwrap_or_default(),
                r.header("if-none-match").is_some(),
            )
        })
        .collect();
    assert_eq!(pages.len(), 3, "{pages:?}");
    assert!(!pages[0].1, "page 1 is read without an ETag");
    assert!(a.row("danrfletcher", "repo-005").is_none());
    assert_eq!(a.items_under("danrfletcher/repo-005/"), 0);
    assert_eq!(a.rows().len(), 249);
    a.d.close();
}

#[test]
fn a_451_on_a_repo_marks_only_that_repo_and_removes_nothing() {
    let a = Acct::start();
    a.warm_up();
    a.fake.gh.fail_repo("danrfletcher/beta", Some(451));
    a.fake.gh.bump_pushed_at("danrfletcher/beta");
    a.fake.gh.request_log().clear();
    a.poll();

    assert!(a.row("danrfletcher", "beta").is_some(), "the repo stays");
    let rows = item_rows(&a.d.cache_path, SRC);
    let beta: Vec<_> = rows
        .iter()
        .filter(|r| r.path.starts_with("danrfletcher/beta/"))
        .collect();
    assert!(!beta.is_empty());
    for r in &beta {
        assert_eq!(r.state, "needs_attention", "{}", r.path);
        assert!(r.reason.as_deref().is_some_and(|w| !w.is_empty()));
    }
    assert!(rows
        .iter()
        .filter(|r| !r.path.starts_with("danrfletcher/beta/"))
        .all(|r| r.state != "needs_attention"));
    assert_eq!(a.status()["status"], json!("active"));
    // Not a 403 or 404: the next step is an ordinary check.
    a.fake.gh.request_log().clear();
    a.poll();
    assert!(a.list_requests()[0].header("if-none-match").is_some());
    a.d.close();
}

// ---------------------------------------------------------------------------
// Scope switches, rename.
// ---------------------------------------------------------------------------

#[test]
fn g3_the_switches_keep_an_excluded_repo_out_of_every_kind_of_poll() {
    let a = Acct::start_with(
        account,
        json!({"name": SRC, "include_orgs": false, "include_forks": false}),
    );
    let gh = &a.fake.gh;
    // Before the first poll (a full list)...
    repo(gh, "northcoders/extra", "capercaillie");
    gh.bump_pushed_at("northcoders/extra");
    repo(gh, "danrfletcher/forky", "grebe");
    gh.set_fork("danrfletcher/forky", true);
    gh.bump_pushed_at("danrfletcher/forky");
    repo(gh, "danrfletcher/fresh", "bittern");
    gh.bump_pushed_at("danrfletcher/fresh");
    a.poll();
    let owners = |a: &Acct| -> Vec<String> {
        a.rows()
            .iter()
            .map(|r| format!("{}/{}", r.owner, r.repo))
            .collect()
    };
    assert!(owners(&a).contains(&"danrfletcher/fresh".to_string()));
    assert!(!owners(&a).contains(&"northcoders/extra".to_string()));
    assert!(!owners(&a).contains(&"danrfletcher/forky".to_string()));

    // ...and on a page-1 check.
    repo(gh, "northcoders/more", "bustard");
    gh.bump_pushed_at("northcoders/more");
    repo(gh, "danrfletcher/forky2", "smew");
    gh.set_fork("danrfletcher/forky2", true);
    gh.bump_pushed_at("danrfletcher/forky2");
    gh.request_log().clear();
    a.poll();
    assert_eq!(a.list_requests().len(), 1);
    assert!(a.fake.gh.tarball_requests().is_empty(), "nothing was added");
    let files = a.files();
    assert!(
        files.iter().all(|f| f.starts_with("danrfletcher/")),
        "{files:?}"
    );
    assert!(files.iter().all(|f| !f.contains("forky")), "{files:?}");
    a.not_found("capercaillie");
    a.not_found("smew");
    a.d.close();
}

#[test]
fn g3_a_rename_is_one_removal_and_one_addition_with_no_fix_and_one_event() {
    let a = Acct::start();
    a.fake.gh.put_file(
        "danrfletcher/beta",
        "main",
        "points.md",
        b"# Points\n\nSee [[@gh:danrfletcher/alpha/README]].\n",
    );
    a.warm_up();
    let mut c = a.client();
    let fixes = (a.count_table("fix_log"), a.count_table("pending_fixes"));
    let points =
        a.d.ok(
            "unit.list",
            json!({"source": SRC, "folder": "danrfletcher/beta", "recursive": true}),
        )
        .to_string();

    // alpha is renamed to alpha2 (the same files, a push on GitHub's side).
    let gh = &a.fake.gh;
    gh.set_hidden("danrfletcher/alpha", true);
    repo(gh, "danrfletcher/alpha2", "zebrafinch");
    gh.bump_pushed_at("danrfletcher/alpha2");
    a.poll_after(s(600));
    one_event(&mut c);

    assert!(a.row("danrfletcher", "alpha").is_none());
    assert!(a.row("danrfletcher", "alpha2").is_some());
    assert_eq!(a.items_under("danrfletcher/alpha/"), 0);
    assert!(a.items_under("danrfletcher/alpha2/") > 0);
    // No link was rewritten, no fix logged or queued, no event for a fix.
    assert_eq!(
        (a.count_table("fix_log"), a.count_table("pending_fixes")),
        fixes
    );
    let after =
        a.d.ok(
            "unit.list",
            json!({"source": SRC, "folder": "danrfletcher/beta", "recursive": true}),
        )
        .to_string();
    assert_eq!(
        after, points,
        "the repo that linked to the old name is as it was"
    );
    assert!(a.fake.non_get_requests().is_empty());
    a.d.close();
}

// ---------------------------------------------------------------------------
// E1 rate limits, 401, offline.
// ---------------------------------------------------------------------------

#[test]
fn e1_a_rate_limit_on_the_check_shows_syncing_with_the_reset_and_waits_for_it() {
    let a = Acct::start();
    a.warm_up(); // 61 s
    let before = index_snapshot(&a.d.cache_path);
    let rows = a.rows();
    // The limit lifts 300 s from now (61 s on the clock).
    let reset = a
        .clock
        .now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    a.fake.gh.rate_limit_for(s(300), GithubLimit::RetryAfter403);
    a.fake.gh.request_log().clear();

    a.clock.advance(s(61)); // 122 s: limited until 361 s
    let row = a.wait_status("syncing");
    let reason = row["status_reason"].as_str().unwrap();
    assert!(reason.contains("rate limit"), "{reason}");
    let want = format!(
        "{:02}:{:02} UTC",
        (reset % 86_400) / 3600,
        (reset % 3600) / 60
    );
    assert!(reason.contains(&want), "{reason} names {want}");
    assert_eq!(index_snapshot(&a.d.cache_path), before);
    assert_eq!(a.rows(), rows);
    let limited = a.all_requests().len();
    assert_eq!(limited, 1);

    // No request before the reset, and the poll is due AT the reset.
    a.clock.advance(s(100)); // 222 s
    std::thread::sleep(QUIET);
    assert_eq!(a.all_requests().len(), limited);
    a.clock.advance(s(100)); // 322 s
    std::thread::sleep(QUIET);
    assert_eq!(a.all_requests().len(), limited, "still waiting");
    a.clock.advance(s(40)); // 362 s: past the reset
    a.wait_status("active");
    assert!(a.all_requests().len() > limited);
    assert_eq!(index_snapshot(&a.d.cache_path), before, "no new index");
    assert!(a.fake.gh.tarball_requests().is_empty());
    a.d.close();
}

#[test]
fn e1_every_rate_limit_style_is_syncing_and_then_active() {
    for style in [
        GithubLimit::RetryAfter403,
        GithubLimit::RetryAfter429,
        GithubLimit::Reset403,
        GithubLimit::Secondary403,
    ] {
        let a = Acct::start();
        a.warm_up();
        a.fake.gh.rate_limit_for(s(120), style);
        a.clock.advance(s(61));
        let row = a.wait_status("syncing");
        let reason = row["status_reason"].as_str().unwrap();
        assert!(reason.contains("UTC"), "{style:?}: {reason}");
        assert_eq!(a.files().len(), 12, "{style:?}: the index answers");
        a.fake.gh.clear_rate_limit();
        a.clock.advance(s(130));
        a.wait_status("active");
        a.d.close();
    }
}

#[test]
fn e1_a_limit_midway_keeps_the_finished_repos_and_reads_only_the_waiting_ones_after() {
    let a = Acct::start();
    a.warm_up();
    let gh = &a.fake.gh;
    let old_alpha = a.row("danrfletcher", "alpha").unwrap();
    // alpha is pushed first, beta after: the list (latest push first) puts
    // beta first, so beta is read before alpha.
    gh.put_file("danrfletcher/alpha", "main", "a2.md", b"# A2\n\nlyrebird\n");
    gh.bump_pushed_at("danrfletcher/alpha");
    gh.put_file("danrfletcher/beta", "main", "b2.md", b"# B2\n\nbowerbird\n");
    gh.bump_pushed_at("danrfletcher/beta");
    gh.fail_repo("danrfletcher/alpha", Some(429));
    gh.request_log().clear();

    a.clock.advance(s(61));
    let row = a.wait_status("syncing");
    assert!(
        row["status_reason"].as_str().unwrap().contains("UTC"),
        "{row}"
    );
    // beta is committed whole, alpha is as it was.
    assert!(a.files().contains(&"danrfletcher/beta/b2.md".to_string()));
    a.found("bowerbird", "danrfletcher/beta/b2.md");
    assert_eq!(
        a.row("danrfletcher", "beta").unwrap().head_sha.as_deref(),
        Some(gh.head_sha("danrfletcher/beta", "main").as_str())
    );
    assert_eq!(a.row("danrfletcher", "alpha").unwrap(), old_alpha);
    assert!(!a.files().contains(&"danrfletcher/alpha/a2.md".to_string()));

    // After the reset: only alpha is read, nothing is lost.
    gh.fail_repo("danrfletcher/alpha", None);
    gh.request_log().clear();
    a.clock.advance(s(61));
    a.wait_status("active");
    a.d.wait_for("alpha is read", || {
        a.files()
            .contains(&"danrfletcher/alpha/a2.md".to_string())
            .then_some(())
    });
    for q in a.all_requests() {
        assert!(!q.path.contains("danrfletcher/beta"), "{}", q.target());
    }
    assert_eq!(
        a.row("danrfletcher", "alpha").unwrap().head_sha.as_deref(),
        Some(gh.head_sha("danrfletcher/alpha", "main").as_str())
    );
    a.found("lyrebird", "danrfletcher/alpha/a2.md");
    a.d.close();
}

#[test]
fn a_401_is_auth_required_and_the_network_down_is_offline_and_neither_removes_anything() {
    let a = Acct::start();
    a.warm_up();
    let before = index_snapshot(&a.d.cache_path);
    let rows = a.rows();
    let files = a.files();

    a.fake.gh.revoke_token();
    a.clock.advance(s(61));
    let row = a.wait_status("auth_required");
    assert!(!row.to_string().contains(TOKEN), "{row}");
    assert_eq!(a.files(), files);
    assert_eq!(a.rows(), rows);
    a.fake.gh.accept_only_token("ghp_SECOND_sentinel_token");
    a.store
        .set(
            Provider::Github,
            &Secret::new("ghp_SECOND_sentinel_token".to_string()),
        )
        .expect("store the new token");
    a.clock.advance(s(61));
    a.wait_status("active");

    a.fake.network_down();
    a.clock.advance(s(61));
    a.wait_status("offline");
    assert_eq!(a.files(), files);
    assert_eq!(a.rows(), rows);
    a.fake.network_up();
    a.clock.advance(s(61));
    a.wait_status("active");
    assert_eq!(index_snapshot(&a.d.cache_path), before);
    assert_eq!(a.rows(), rows);
    a.d.close();
}

// ---------------------------------------------------------------------------
// Restart, shutdown.
// ---------------------------------------------------------------------------

#[test]
fn the_etag_survives_a_restart_and_a_poll_cut_off_by_the_shutdown_commits_nothing() {
    let a = Acct::start();
    a.warm_up();
    let etag = a.etag().expect("stored");
    let before = index_snapshot(&a.d.cache_path);
    let rows = a.rows();

    // A push, and a tree read that takes long enough to cut the poll off.
    let gh = &a.fake.gh;
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "late.md",
        b"# Late\n\nflamingo\n",
    );
    gh.bump_pushed_at("danrfletcher/alpha");
    gh.set_tree_delay(s(4));
    gh.request_log().clear();
    a.clock.advance(s(61));
    a.d.wait_for("the tree is asked for", || {
        (!a.fake.tree_reads().is_empty()).then_some(())
    });
    let Acct {
        fake,
        clock,
        store,
        d,
    } = a;
    let dir = d.close_keeping_data();
    fake.gh.set_tree_delay(Duration::ZERO);

    let cache_path = dir.path().join("cache.db");
    let cache = Cache::open_read_only(&cache_path).unwrap();
    assert_eq!(
        cache.remote_account_repos(SRC).unwrap(),
        rows,
        "no half repo"
    );
    assert_eq!(index_snapshot(&cache_path), before);
    drop(cache);

    // The daemon comes back: its first poll is a full list that re-reads
    // alpha from the stored head.
    let d = Daemon::restart_clocked(&fake, dir.path(), clock.clone());
    d.wait_active(SRC);
    let a = Acct {
        fake,
        clock,
        store,
        d,
    };
    assert_eq!(a.etag(), Some(etag.clone()), "the ETag is in the cache");
    a.settle();
    a.fake.gh.request_log().clear();
    a.poll();
    let list = a.list_requests();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].header("if-none-match"), None, "a full list");
    a.found("flamingo", "danrfletcher/alpha/late.md");

    // And then the stored ETag is the one sent.
    a.fake.gh.request_log().clear();
    a.poll();
    let etag = a.etag().unwrap();
    assert_eq!(
        a.list_requests()[0].header("if-none-match"),
        Some(etag.as_str())
    );
    a.d.close();
    drop(dir);
}

// ---------------------------------------------------------------------------
// The fence: F1, F2, F3.
// ---------------------------------------------------------------------------

#[test]
fn f1_f2_f3_no_file_no_token_no_write_whatever_the_poll_does() {
    let a = Acct::start();
    a.warm_up();
    let gh = &a.fake.gh;
    // A re-read, a new repo, a removal, and a rate limit.
    gh.put_file("danrfletcher/alpha", "main", "x.md", b"# X\n");
    gh.bump_pushed_at("danrfletcher/alpha");
    repo(gh, "danrfletcher/gamma", "hoopoe");
    gh.bump_pushed_at("danrfletcher/gamma");
    gh.fail_repo("danrfletcher/beta", Some(404));
    gh.bump_pushed_at("danrfletcher/beta");
    a.poll();
    gh.rate_limit_for(s(100), GithubLimit::RetryAfter429);
    a.clock.advance(s(61));
    let limited = a.wait_status("syncing");
    gh.clear_rate_limit();
    a.clock.advance(s(61));
    a.wait_status("active");
    assert!(a.row("danrfletcher", "gamma").is_some());
    assert!(a.row("danrfletcher", "beta").is_none());

    // F1: no byte of remote content on the disk.
    assert!(files_under(&a.d.data_dir.join("remote")).is_empty());
    assert!(archives_under(&a.d.data_dir).is_empty());
    // F3: only GETs.
    assert!(
        a.fake.non_get_requests().is_empty(),
        "{:?}",
        a.fake.non_get_requests()
    );
    // F2: the token is nowhere it must not be, and the download host never
    // saw it.
    let shown = format!("{limited}{}", a.d.rpc("source.list", json!({})));
    assert!(!shown.contains(TOKEN), "{shown}");
    for r in gh.codeload_log().all() {
        assert!(r.header("authorization").is_none(), "{}", r.path);
        for (name, value) in &r.headers {
            assert!(!value.contains(TOKEN), "token in {name}");
        }
    }
    for entry in std::fs::read_dir(&a.d.data_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("cache.db") {
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(
                !bytes.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()),
                "the token is in {name}"
            );
            assert!(
                !bytes.windows(b"codeload".len()).any(|w| w == b"codeload"),
                "a download URL is in {name}"
            );
        }
    }
    a.d.close();
}

// ---------------------------------------------------------------------------
// A single-repo source is untouched.
// ---------------------------------------------------------------------------

#[test]
fn a_single_repo_source_still_polls_its_branch_and_never_the_account_list() {
    let r = Rig::start();
    r.fake.gh.request_log().clear();
    r.advance(s(61));
    r.wait_polls(1);
    r.quiet();
    assert_eq!(r.fake.polls().len(), 1);
    assert!(r.fake.gh.request_log().matching("/user/repos").is_empty());
    r.d.close();
}
