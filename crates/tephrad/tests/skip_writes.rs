//! A repo with a local clone gets no commit, download or pin from Tephra
//! (tephra-6). A real daemon on fake clocks against the fake GitHub, over the
//! three kinds of GitHub source (whole account, one repo, repo folder). A
//! skip with no apply step is a clone row put straight into the cache; the
//! clone's `.git/config` is written by hand.

mod account_rw_rig;
mod fixtures;
mod github_fix_rig;
mod remote_support;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use account_rw_rig::{account, s, ALPHA, BETA, NEW, OLD};
use remote_support::{Daemon, Fake, MemStore, Tuning, QUIET, TOKEN};
use serde_json::{json, Value};
use tephra_cache::{Cache, LocalCloneRow, PendingFixRow, PendingOp};
use tephra_remote::testing::Protection;
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::remote::{in_flight_on, is_in_flight};
use tephrad::fixes::ManualClock;

const SKIP_REASON: &str = "skipped: the local copy is the primary";
const CODE: &str = "skipped_local_primary";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Whole,
    Repo,
    Folder,
}

const KINDS: [Kind; 3] = [Kind::Whole, Kind::Repo, Kind::Folder];

impl Kind {
    fn source(self) -> &'static str {
        match self {
            Kind::Whole => "gh",
            Kind::Repo => "one",
            Kind::Folder => "alpha-docs",
        }
    }

    /// The path, in this kind of source, of `in_repo` (a file of alpha).
    fn path(self, in_repo: &str) -> String {
        match self {
            Kind::Whole => format!("{ALPHA}/{in_repo}"),
            Kind::Repo => in_repo.to_string(),
            Kind::Folder => in_repo.strip_prefix("docs/").expect("in docs/").to_string(),
        }
    }

    fn unit(self, in_repo: &str) -> String {
        format!("@{}:{}", self.source(), self.path(in_repo))
    }
}

struct World {
    kind: Kind,
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    fix_clock: &'static ManualClock,
    d: Daemon,
    home: tempfile::TempDir,
    /// The data dir once a restart has taken it from the first daemon.
    data: Option<tempfile::TempDir>,
}

fn tuned(fix_clock: &'static ManualClock, stop_after_remote_commit: bool) -> Tuning {
    Tuning {
        fixes: true,
        fix_clock: Some(fix_clock),
        stop_after_remote_commit,
        ..Tuning::default()
    }
}

fn start_daemon(
    fake: &Arc<Fake>,
    clock: &Arc<FakeClock>,
    data: Option<PathBuf>,
    tuning: Tuning,
) -> Daemon {
    Daemon::start_tuned(
        fake,
        MemStore::signed_in(),
        data,
        clock.clone(),
        AdapterOptions::default(),
        None,
        None,
        tuning,
    )
}

impl World {
    fn new(kind: Kind) -> World {
        Self::stopping(kind, false)
    }

    /// `stop_after_remote_commit`: the daemon stops between a commit and
    /// the record of it.
    fn stopping(kind: Kind, stop_after_remote_commit: bool) -> World {
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        account(&fake.gh);
        fake.gh.put_file(ALPHA, "main", "docs/api/x.md", b"# X\n");
        fake.gh.put_file(ALPHA, "main", "docs/data.txt", b"one\n");
        if stop_after_remote_commit && kind == Kind::Folder {
            // A promote rewrites links by a commit, which would stop too:
            // leave it none to rewrite.
            fake.gh
                .put_file(ALPHA, "main", "docs/links.md", b"# Links\n");
            fake.gh
                .put_file(BETA, "main", "notes/setup-ref.md", b"# Ref\n");
        }
        let d = start_daemon(
            &fake,
            &clock,
            None,
            tuned(fix_clock, stop_after_remote_commit),
        );
        let add = match kind {
            Kind::Repo => json!({"name": "one", "repo": ALPHA}),
            _ => json!({"name": "gh"}),
        };
        d.ok("source.add_github", add);
        let added = if kind == Kind::Repo { "one" } else { "gh" };
        d.wait_active(added);
        d.connect().drain_graph_changed(QUIET);
        let home = tempfile::tempdir().expect("home");
        fs::create_dir_all(home.path().join("dev")).unwrap();
        fs::write(home.path().join("dev/notes.md"), "# Notes\n").unwrap();
        let w = World {
            kind,
            fake,
            clock,
            fix_clock,
            d,
            home,
            data: None,
        };
        w.register_dev();
        if kind == Kind::Folder {
            w.d.ok(
                "source.promote",
                json!({"name": kind.source(), "source": "gh", "folder": format!("{ALPHA}/docs")}),
            );
            w.d.wait_active(kind.source());
        }
        // The link a rename of the setup page has to rewrite, as this kind
        // of source writes it.
        w.fake.gh.put_file(
            ALPHA,
            "main",
            "docs/fix-me.md",
            format!("# Fix\n\n[[{}]]\n", kind.unit(OLD)).as_bytes(),
        );
        w.fake.gh.bump_pushed_at(ALPHA);
        w.sync();
        w.d.ok_when(
            "graph.get_forward_links",
            json!({"id": kind.unit("docs/fix-me.md")}),
            |r| r.as_array().is_some_and(|a| !a.is_empty()),
        );
        w
    }

    /// Stops the daemon and starts it again on the same data.
    fn restart(mut self) -> World {
        let dir = match self.data.take() {
            Some(dir) => {
                self.d.close();
                dir
            }
            None => self.d.close_keeping_data(),
        };
        let d = start_daemon(
            &self.fake,
            &self.clock,
            Some(dir.path().to_path_buf()),
            tuned(self.fix_clock, false),
        );
        d.wait_active(self.kind.source());
        World {
            d,
            data: Some(dir),
            ..self
        }
    }

    fn register_dev(&self) {
        if self.cache().get_source("dev").unwrap().is_none() {
            self.d
                .registry
                .register_and_wait("dev", self.home.path().join("dev"))
                .expect("register dev");
        }
    }

    /// Both clocks past the poll interval and any retry's backoff.
    fn advance(&self) {
        self.fix_clock.advance(120);
        self.clock.advance(Duration::from_secs(61));
    }

    fn sync(&self) {
        let before = self.d.registry.remote_polls_done();
        self.advance();
        self.d.wait_for("a poll cycle", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
    }

    /// What follows a stored skip: a whole-account source takes its next
    /// poll; a suspended one has none, so the clone pass retries its fixes.
    fn after_skip(&self) {
        match self.kind {
            Kind::Whole => self.sync(),
            Kind::Repo | Kind::Folder => {
                self.advance();
                self.d.registry.check_clones_now(false);
            }
        }
    }

    fn cache(&self) -> Cache {
        Cache::open(&self.d.cache_path).expect("cache")
    }

    /// Writes `.git/config` for a clone of `full` in `dev/<rel>`.
    fn git_config(&self, rel: &str, full: &str) {
        let git = self.home.path().join("dev").join(rel).join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(
            git.join("config"),
            format!("[remote \"origin\"]\n\turl = https://github.com/{full}.git\n"),
        )
        .unwrap();
    }

    /// Stores a clone of `full` at `dev/<rel>`, with no apply step.
    fn skip(&self, rel: &str, full: &str) {
        self.git_config(rel, full);
        store_clone(&self.d.cache_path, rel, full);
    }

    fn rename(&self) {
        self.fake.gh.rename_files(ALPHA, "main", &[(OLD, NEW)]);
        self.fake.gh.bump_pushed_at(ALPHA);
    }

    fn protect(&self, full: &str, on: bool) {
        self.fake
            .gh
            .protect_branch(full, "main", on.then_some(Protection::Unprocessable422));
    }

    fn pending(&self) -> Vec<PendingFixRow> {
        self.cache().pending_fixes(None, None).unwrap()
    }

    /// Renames with alpha protected, and waits for the refused row.
    fn queue_fix(&self) -> Vec<PendingFixRow> {
        self.protect(ALPHA, true);
        self.rename();
        self.sync();
        self.d.wait_for("a waiting fix", || {
            let rows = self.pending();
            (!rows.is_empty()
                && rows.iter().all(|r| {
                    r.reason
                        .as_deref()
                        .is_some_and(|why| !is_in_flight(Some(why)))
                }))
            .then_some(rows)
        })
    }

    /// Leaves `rows` as a stop between the pin and the send leaves them.
    fn mark_in_flight(&self, rows: &[PendingFixRow]) {
        let tip = self.fake.gh.head_sha(ALPHA, "main");
        let cache = self.cache();
        for row in rows {
            cache
                .apply_fix_step(
                    row.id,
                    &PendingOp::Update {
                        state: row.state.clone(),
                        reason: Some(in_flight_on(&tip)),
                        attempts: row.attempts,
                    },
                    1_800_000_000,
                    None,
                    |_| None,
                )
                .unwrap();
        }
    }

    fn wait_closed(&self) {
        self.d
            .wait_for("no pending row", || self.pending().is_empty().then_some(()));
    }

    fn fixes(&self) -> Vec<Value> {
        self.d.ok("fix.list", json!({})).as_array().unwrap().clone()
    }

    /// What the log says of the linking file `docs/fix-me.md`.
    fn file_entry(&self) -> (String, Option<String>) {
        let wanted = self.kind.path("docs/fix-me.md");
        let cache = self.cache();
        for entry in self.fixes() {
            let id = entry["id"].as_i64().unwrap();
            let row = cache.get_fix_log(id).unwrap().expect("entry");
            let detail = tephrad::fixes::FixDetail::parse(row.detail_json.as_deref());
            if let Some(f) = detail.files.iter().find(|f| f.path == wanted) {
                return (f.status.clone(), f.reason.clone());
            }
        }
        panic!(
            "{:?}: no entry holds {wanted}: {:?}",
            self.kind,
            self.fixes()
        );
    }

    fn assert_skip_closed(&self) {
        assert_eq!(
            self.file_entry(),
            ("nothing_to_fix".to_string(), Some(SKIP_REASON.to_string())),
            "{:?}",
            self.kind
        );
        assert!(self.pending().is_empty(), "{:?}", self.kind);
        let shown = format!("{:?}", self.fixes());
        assert!(
            !shown.contains(TOKEN) && !shown.contains("https://"),
            "{shown}"
        );
    }

    fn writes(&self) -> Vec<String> {
        self.fake.non_get_requests()
    }

    fn tree_reads(&self) -> usize {
        let alpha = ALPHA.to_lowercase();
        self.fake
            .gh
            .request_log()
            .all()
            .iter()
            .map(|r| r.target().to_lowercase())
            .filter(|t| t.contains(&alpha) && t.contains("/git/trees"))
            .count()
    }

    fn tephra_commits(&self, full: &str) -> usize {
        self.fake
            .gh
            .commits(full, "main")
            .iter()
            .filter(|c| c.message.starts_with("Tephra: update links"))
            .count()
    }
}

fn store_clone(cache_path: &std::path::Path, rel: &str, full: &str) {
    let (owner, repo) = full.split_once('/').unwrap();
    Cache::open(cache_path)
        .unwrap()
        .insert_local_clone(&LocalCloneRow {
            source: "dev".into(),
            rel_path: rel.into(),
            owner: owner.into(),
            repo: repo.into(),
            is_worktree: false,
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// Link fixes
// ---------------------------------------------------------------------------

#[test]
fn a_skip_before_the_run_closes_the_waiting_row_and_sends_nothing() {
    for kind in KINDS {
        let w = World::new(kind);
        w.queue_fix();
        // The branch is unprotected by then: only the skip stops the commit.
        w.skip("alpha", ALPHA);
        w.protect(ALPHA, false);
        let writes = w.writes();
        let commits = w.tephra_commits(ALPHA);
        w.after_skip();
        w.wait_closed();
        w.assert_skip_closed();
        assert_eq!(w.writes(), writes, "{kind:?}");
        assert_eq!(w.tephra_commits(ALPHA), commits, "{kind:?}");
    }
}

#[test]
fn a_clone_stored_during_the_read_gives_no_write_request() {
    for kind in KINDS {
        let w = World::new(kind);
        w.queue_fix();
        w.protect(ALPHA, false);
        let writes = w.writes();
        let reads = w.tree_reads();
        w.fake.gh.set_tree_delay(s(2));
        w.advance();
        w.d.wait_for("the tree read of the commit", || {
            (w.tree_reads() > reads).then_some(())
        });
        w.skip("alpha", ALPHA);
        w.wait_closed();
        w.assert_skip_closed();
        assert_eq!(w.writes(), writes, "{kind:?}");
    }
}

#[test]
fn a_commit_already_being_sent_when_the_skip_lands_still_arrives() {
    let w = World::new(Kind::Whole);
    w.queue_fix();
    w.protect(ALPHA, false);
    let (cache_path, config) = (w.d.cache_path.clone(), w.home.path().join("dev/alpha"));
    fs::create_dir_all(&config).unwrap();
    w.fake
        .gh
        .on_next_write(move || store_clone(&cache_path, "alpha", ALPHA));
    w.sync();
    w.wait_closed();
    assert_eq!(w.file_entry().0, "written");
    assert_eq!(w.tephra_commits(ALPHA), 1);
}

#[test]
fn a_resumed_commit_that_was_never_sent_closes_with_the_skip() {
    for kind in KINDS {
        let w = World::new(kind);
        let rows = w.queue_fix();
        w.mark_in_flight(&rows);
        w.protect(ALPHA, false);
        let writes = w.writes();
        let w = w.restart();
        w.register_dev();
        w.skip("alpha", ALPHA);
        w.after_skip();
        w.wait_closed();
        w.assert_skip_closed();
        assert_eq!(w.writes(), writes, "{kind:?}");
    }
}

#[test]
fn a_resumed_commit_that_is_on_the_branch_is_recorded_as_written() {
    for kind in KINDS {
        let w = World::stopping(kind, true);
        w.rename();
        w.sync();
        w.d.wait_for("the commit", || {
            (w.tephra_commits(ALPHA) == 1).then_some(())
        });
        std::thread::sleep(s(1));
        let rows = w.pending();
        assert!(
            !rows.is_empty() && rows.iter().all(|r| is_in_flight(r.reason.as_deref())),
            "{kind:?}: {rows:?}"
        );
        let writes = w.writes();
        let w = w.restart();
        w.register_dev();
        w.skip("alpha", ALPHA);
        w.after_skip();
        // What a daemon does at its start.
        w.d.engine.resume().expect("retry");
        w.wait_closed();
        assert_eq!(w.file_entry().0, "written", "{kind:?}");
        assert_eq!(w.writes(), writes, "{kind:?}");
        assert_eq!(w.tephra_commits(ALPHA), 1, "{kind:?}");
    }
}

#[test]
fn a_read_only_repo_or_an_unpushed_edit_does_not_keep_a_skipped_row() {
    // Read only, whole account.
    let w = World::new(Kind::Whole);
    let rows = w.queue_fix();
    w.fake.gh.set_archived(ALPHA, true);
    w.skip("alpha", ALPHA);
    w.fix_clock.advance(120);
    let requests = w.fake.requests();
    w.d.registry.check_clones_now(false);
    w.wait_closed();
    w.assert_skip_closed();
    assert_eq!(w.fake.requests(), requests, "{rows:?}");

    // An edit of Dan's in Tephra's own clone, one repo, resumed: the port
    // itself asks about the skip before it looks at the clone.
    let rig = github_fix_rig::Rig::start();
    rig.fake.gh.protect_branch(
        github_fix_rig::REPO,
        "main",
        Some(Protection::Unprocessable422),
    );
    rig.dan_renames(&[(github_fix_rig::OLD, github_fix_rig::NEW)]);
    rig.sync();
    rig.wait_pending();
    github_fix_rig::write(&rig.clone_dir(), "README.md", b"# edited\n");
    rig.fake
        .gh
        .protect_branch(github_fix_rig::REPO, "main", None);
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("notes.md"), "# n\n").unwrap();
    rig.d
        .registry
        .register_and_wait("dev", home.path())
        .expect("register dev");
    store_clone(&rig.d.cache_path, "atlas", github_fix_rig::REPO);
    let writes = rig.fake.non_get_requests();
    // The clone pass suspends the source and retries its fixes.
    rig.d.registry.check_clones_now(false);
    rig.d
        .wait_for("no pending row", || rig.pending().is_empty().then_some(()));
    let entry = rig.fixes().remove(0);
    let files = rig.fix_files(entry["id"].as_i64().unwrap());
    assert!(
        files
            .iter()
            .all(|f| f.reason.as_deref() == Some(SKIP_REASON)),
        "{files:?}"
    );
    assert_eq!(rig.fake.non_get_requests(), writes);
}

#[test]
fn suspending_a_source_tries_its_waiting_fixes_once_with_no_poll() {
    for kind in [Kind::Repo, Kind::Folder] {
        let w = World::new(kind);
        w.queue_fix();
        let writes = w.writes();

        // Neither clock moves: no poll, and no backoff runs out.
        w.git_config("alpha", ALPHA);
        store_clone(&w.d.cache_path, "alpha", ALPHA);
        w.d.registry.check_clones_now(false);

        w.wait_closed();
        w.assert_skip_closed();
        assert_eq!(w.writes(), writes, "{kind:?}");
    }
}

#[test]
fn clearing_a_repo_retries_the_waiting_fixes_with_no_poll() {
    let w = World::new(Kind::Whole);
    w.queue_fix();
    w.protect(ALPHA, false);
    w.skip("alpha", ALPHA);
    // Still inside its backoff: the row is left for the next sync.
    w.d.registry.check_clones_now(false);
    assert!(!w.pending().is_empty());

    // Cleared again (a second pass finds nothing to clear, so it tries
    // nothing): beta is the next one to be cleared.
    w.fix_clock.advance(120);
    let polls = w.d.registry.remote_polls_done();
    w.d.registry.check_clones_now(false);
    assert!(!w.pending().is_empty(), "nothing changed, nothing tried");
    w.skip("beta", BETA);
    w.d.registry.check_clones_now(false);
    w.wait_closed();
    assert_eq!(w.d.registry.remote_polls_done(), polls, "no poll");
    w.assert_skip_closed();
}

#[test]
fn a_rename_linked_from_a_skipped_repo_and_another_commits_only_in_the_other() {
    let w = World::new(Kind::Whole);
    w.protect(BETA, true);
    w.queue_fix();
    w.d.wait_for("a waiting row for both repos", || {
        let rows = w.pending();
        let in_repo = |full: &str| rows.iter().any(|r| r.file_path.starts_with(full));
        (in_repo(ALPHA) && in_repo(BETA)).then_some(())
    });
    w.protect(ALPHA, false);
    w.protect(BETA, false);
    w.skip("beta", BETA);
    w.fix_clock.advance(120);
    w.d.registry.check_clones_now(false);
    w.wait_closed();
    assert_eq!(w.tephra_commits(ALPHA), 1);
    assert_eq!(w.tephra_commits(BETA), 0);
    let entries = w.fixes();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["status"], json!("applied"), "{entries:?}");
}

// ---------------------------------------------------------------------------
// Refused calls
// ---------------------------------------------------------------------------

/// The reply is the refusal of `method`, naming `local` and `absolute`.
fn assert_refused(reply: &Value, method: &str, local: &str, absolute: &str) {
    let error = &reply["error"];
    let code = if method == "block.ensure_id" {
        -32013
    } else {
        -32011
    };
    assert_eq!(error["code"], json!(code), "{method}: {reply}");
    assert_eq!(error["data"]["reason"], json!(CODE), "{method}: {reply}");
    let text = error["message"].as_str().unwrap();
    assert!(text.contains(local), "{method}: {local} not in {text}");
    assert!(
        text.contains(absolute),
        "{method}: {absolute} not in {text}"
    );
    let shown = reply.to_string();
    assert!(
        !shown.contains(TOKEN) && !shown.contains("https://"),
        "{shown}"
    );
}

/// Every refused call, for a clone at `dev/<rel>`.
fn assert_all_refused(w: &World, rel: &str) {
    let root = w.cache().get_source("dev").unwrap().expect("dev").path;
    let kind = w.kind;
    let at = |inside: &str| {
        let joined = [rel, inside]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let absolute = if joined.is_empty() {
            root.clone()
        } else {
            format!("{root}/{joined}")
        };
        (format!("@dev:{joined}"), absolute)
    };
    let pins = |w: &World| w.cache().remote_pinned_sources().unwrap();
    let pinned = pins(w);
    let requests = w.fake.requests();
    let check = |method: &str, params: Value, inside: &str| {
        let (local, absolute) = at(inside);
        assert_refused(&w.d.rpc(method, params), method, &local, &absolute);
    };

    let file = kind.unit(OLD);
    check("block.ensure_id", json!({"unit": file, "line": 1}), OLD);
    check("unit.fetch", json!({"unit": file}), OLD);
    let folder_in_repo = if kind == Kind::Folder {
        "docs/api"
    } else {
        "docs"
    };
    let folder = format!("{}/", kind.unit(folder_in_repo));
    let mut units = vec![(file.clone(), OLD), (folder, folder_in_repo)];
    if kind == Kind::Whole {
        units.push((format!("@gh:{ALPHA}/"), ""));
        units.push((format!("@gh:DanRFletcher/Alpha/{OLD}"), OLD));
        let mixed = format!("@gh:DanRFletcher/Alpha/{OLD}");
        check("block.ensure_id", json!({"unit": mixed, "line": 1}), OLD);
        check("unit.fetch", json!({"unit": mixed}), OLD);
    }
    for (unit, inside) in units {
        for confirm in [false, true] {
            check(
                "unit.pin",
                json!({"unit": unit, "confirm": confirm}),
                inside,
            );
        }
    }
    assert_eq!(w.fake.requests(), requests, "{kind:?}: no request");
    assert_eq!(pins(w), pinned, "{kind:?}");
}

#[test]
fn block_ids_fetches_and_pins_are_refused_naming_the_local_copy() {
    for kind in KINDS {
        for rel in ["work/alpha", ""] {
            let w = World::new(kind);
            // A cached copy Dan edited stays as it is.
            let fetched =
                w.d.ok("unit.fetch", json!({"unit": kind.unit("docs/api/x.md")}));
            let cached = PathBuf::from(fetched["path"].as_str().unwrap());
            let mut perms = fs::metadata(&cached).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(&cached, perms).unwrap();
            fs::write(&cached, b"edited by Dan\n").unwrap();

            w.skip(rel, ALPHA);
            assert_all_refused(&w, rel);
            let again =
                w.d.rpc("unit.fetch", json!({"unit": kind.unit("docs/api/x.md")}));
            assert_eq!(again["error"]["data"]["reason"], json!(CODE), "{again}");
            assert_eq!(fs::read(&cached).unwrap(), b"edited by Dan\n");

            if kind == Kind::Whole {
                // The same once the repo's items have left the index.
                w.d.registry.check_clones_now(false);
                let left = w.cache().remote_items("gh").unwrap();
                assert!(!left.iter().any(|i| i.path == format!("{ALPHA}/{OLD}")));
                assert_all_refused(&w, rel);
            }
        }
    }
}

#[test]
fn a_clone_stored_during_a_block_id_read_stops_the_commit() {
    for kind in KINDS {
        let w = World::new(kind);
        let writes = w.writes();
        let reads = w.tree_reads();
        w.fake.gh.set_tree_delay(s(2));
        let unit = kind.unit(OLD);
        let reply = std::thread::scope(|scope| {
            let call = scope.spawn(|| w.d.rpc("block.ensure_id", json!({"unit": unit, "line": 3})));
            w.d.wait_for("the tree read", || (w.tree_reads() > reads).then_some(()));
            w.skip("alpha", ALPHA);
            call.join().unwrap()
        });
        let root = w.cache().get_source("dev").unwrap().unwrap().path;
        assert_refused(
            &reply,
            "block.ensure_id",
            &format!("@dev:alpha/{OLD}"),
            &format!("{root}/alpha/{OLD}"),
        );
        assert_eq!(w.writes(), writes, "{kind:?}");
    }
}

#[test]
fn an_owner_folder_pins_only_the_repos_with_no_clone() {
    let w = World::new(Kind::Whole);
    w.skip("alpha", ALPHA);
    w.d.ok(
        "unit.pin",
        json!({"unit": "@gh:danrfletcher/", "confirm": true}),
    );
    let root = w.d.data_dir.join("remote/gh");
    let beta = format!("{BETA}/docs/guide.md");
    w.d.wait_for("beta's pinned files", || {
        w.cache()
            .remote_items("gh")
            .unwrap()
            .iter()
            .any(|i| i.path == beta && format!("{:?}", i.state) != "Stub")
            .then_some(())
    });
    assert!(!root.join("files").join(ALPHA).exists());
    assert!(!root
        .join("clone")
        .join(ALPHA)
        .join("docs/data.txt")
        .exists());
    w.d.ok("unit.unpin", json!({"unit": "@gh:danrfletcher/"}));
}

#[test]
fn a_pin_stored_before_the_clone_downloads_nothing_while_other_pins_do() {
    let w = World::new(Kind::Whole);
    let skipped = format!("{ALPHA}/docs/data.txt");
    w.fake.gh.put_file(BETA, "main", "docs/data.txt", b"beta\n");
    w.fake.gh.bump_pushed_at(BETA);
    let other = format!("{BETA}/docs/data.txt");
    w.d.wait_for("beta's new file", || {
        w.sync();
        let items = w.cache().remote_items("gh").unwrap();
        items.iter().any(|i| i.path == other).then_some(())
    });
    let cache = w.cache();
    cache.add_remote_pin("gh", &skipped, false, 1).unwrap();
    cache.reconcile_remote_pins("gh").unwrap();
    w.skip("alpha", ALPHA);
    let alpha = ALPHA.to_lowercase();
    let asked = |w: &World| {
        let log = w.fake.gh.request_log().all();
        log.iter()
            .filter(|r| r.target().to_lowercase().contains(&alpha))
            .count()
    };
    let before = asked(&w);
    // Pinning beta's file starts the pass over every pin of the source.
    w.d.ok("unit.pin", json!({"unit": format!("@gh:{other}")}));
    let files = w.d.data_dir.join("remote/gh");
    w.d.wait_for("beta's pinned file", || {
        let items = w.cache().remote_items("gh").unwrap();
        items
            .iter()
            .any(|i| i.path == other && i.state == "pinned")
            .then_some(())
    });
    std::thread::sleep(s(1));
    assert_eq!(asked(&w), before);
    assert!(!tree_holds(&files, "data.txt", b"one\n"), "{files:?}");
    assert!(tree_holds(&files, "data.txt", b"beta\n"), "{files:?}");
}

fn tree_holds(dir: &std::path::Path, name: &str, bytes: &[u8]) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let path = e.path();
            if path.is_dir() {
                tree_holds(&path, name, bytes)
            } else {
                e.file_name() == name && fs::read(&path).is_ok_and(|b| b == bytes)
            }
        })
    })
}
