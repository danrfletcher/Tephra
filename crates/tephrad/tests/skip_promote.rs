//! `source.promote` and `source.unpromote` of a repo that has a local clone
//! are refused with `skipped_local_primary`; a whole-account add still adopts
//! a suspended source (tephra-6). A real daemon on a `FakeClock` against the
//! fake GitHub; clones are made by writing `.git/config` by hand, and passes
//! are run with `check_clones_now`.

mod account_rw_rig;
mod remote_support;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_rw_rig::{account, ALPHA, BETA, OLD, SRC};
use remote_support::{index_snapshot, Daemon, Fake, MemStore, Tuning, QUIET};
use serde_json::{json, Value};
use tephra_cache::{Cache, LocalCloneRow};
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

const CHILD: &str = "alpha-src";
const USER: &str = "urluser9";
const PASSWORD: &str = "s3cretpw";
const NOTE: &str = "# Notes\n\n[[@alpha-src:docs/setup.md]]\n";

struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    fix_clock: &'static ManualClock,
    d: Daemon,
    home: tempfile::TempDir,
}

impl World {
    /// The small account and the local source `dev`; nothing from GitHub.
    fn empty() -> World {
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        account(&fake.gh);
        let d = Daemon::start_tuned(
            &fake,
            MemStore::signed_in(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            Tuning {
                fixes: true,
                fix_clock: Some(fix_clock),
                ..Tuning::default()
            },
        );
        let home = tempfile::tempdir().expect("home");
        let dev = home.path().join("dev");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("notes.md"), NOTE).unwrap();
        // Discovery looks in the folders that hold indexed files. They are
        // written before `dev` is watched: a clone made later writes under
        // `.git` alone, so no watcher event races what a test compares.
        for rel in ["tool", "other", "ghost"] {
            fs::create_dir_all(dev.join(rel)).unwrap();
            fs::write(dev.join(rel).join("local.md"), "# local\n").unwrap();
        }
        d.registry
            .register_and_wait("dev", dev)
            .expect("register dev");
        World {
            fake,
            clock,
            fix_clock,
            d,
            home,
        }
    }

    /// And the whole-account source `gh`.
    fn new() -> World {
        let w = World::empty();
        w.add_whole();
        w
    }

    /// And alpha promoted as [`CHILD`].
    fn promoted() -> World {
        let w = World::new();
        w.promote_ok(CHILD, ALPHA);
        w
    }

    fn add_whole(&self) -> Value {
        let reply = self.d.ok("source.add_github", json!({"name": SRC}));
        self.d.wait_active(SRC);
        self.d.connect().drain_graph_changed(QUIET);
        self.sync();
        reply
    }

    fn sync(&self) {
        let before = self.d.registry.remote_polls_done();
        self.fix_clock.advance(120);
        self.clock.advance(Duration::from_secs(61));
        self.d.wait_for("a poll cycle", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
        self.d.connect().drain_graph_changed(QUIET);
    }

    fn promote(&self, name: &str, folder: &str) -> Value {
        self.d.rpc(
            "source.promote",
            json!({"name": name, "source": SRC, "folder": folder}),
        )
    }

    fn promote_ok(&self, name: &str, folder: &str) {
        let reply = self.promote(name, folder);
        assert!(reply.get("error").is_none(), "{reply}");
        self.d.wait_active(name);
        self.d.connect().drain_graph_changed(QUIET);
    }

    fn unpromote(&self, name: &str) -> Value {
        self.d.rpc("source.unpromote", json!({"name": name}))
    }

    /// A clone of `repo` in `dev/<rel>`, seen by a scan and by no pass yet.
    fn clone_of(&self, rel: &str, repo: &str) -> PathBuf {
        let dir = self.home.path().join("dev").join(rel);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(
            dir.join(".git/config"),
            format!(
                "[remote \"origin\"]\n\turl = https://{USER}:{PASSWORD}@github.com/{repo}.git\n"
            ),
        )
        .unwrap();
        self.d.registry.rescan("dev").expect("rescan");
        dir
    }

    fn skip(&self, rel: &str, repo: &str) -> PathBuf {
        let dir = self.clone_of(rel, repo);
        self.d.registry.check_clones_now(false);
        self.d.connect().drain_graph_changed(QUIET);
        dir
    }

    fn release(&self, dir: &Path) {
        fs::remove_dir_all(dir.join(".git")).unwrap();
        self.d.registry.check_clones_now(true);
        self.d.registry.check_clones_now(true);
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("cache")
    }

    fn count(&self, sql: &str) -> i64 {
        self.cache()
            .connection()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn items(&self, source: &str) -> Vec<String> {
        self.cache()
            .remote_items(source)
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect()
    }

    fn units(&self, source: &str) -> i64 {
        self.count(&format!(
            "SELECT COUNT(*) FROM units JOIN sources s ON s.id = source_id WHERE s.name = '{source}'"
        ))
    }

    fn fixes(&self) -> Value {
        self.d.ok("fix.list", json!({}))
    }

    fn note(&self) -> Vec<u8> {
        fs::read(self.home.path().join("dev/notes.md")).unwrap()
    }

    fn kept_clones(&self) -> PathBuf {
        self.d.data_dir.join("remote").join(SRC).join("kept-clones")
    }

    /// Everything a refusal must leave as it was.
    fn frozen(&self) -> (String, Value, Value, usize, Vec<String>, Vec<u8>) {
        (
            without_row_ids(&index_snapshot(&self.d.cache_path)),
            self.d.ok("source.list", json!({})),
            self.fixes(),
            self.fake.requests(),
            self.fake.non_get_requests(),
            self.note(),
        )
    }

    /// `call` is refused with `reason` and changes nothing; the message.
    fn refused(&self, reason: &str, call: impl Fn(&World) -> Value) -> String {
        let before = self.frozen();
        let mut client = self.d.connect();
        client.drain_graph_changed(QUIET);
        let reply = call(self);
        assert_eq!(reply["error"]["code"], -32011, "{reply}");
        assert_eq!(reply["error"]["data"]["reason"], reason, "{reply}");
        assert!(client.next_sources_changed(QUIET).is_none(), "a push");
        assert_eq!(self.frozen(), before);
        assert!(!self.kept_clones().exists());
        reply["error"]["message"].as_str().unwrap().to_string()
    }
}

/// The index snapshot without row ids: the watcher of `dev` can index its
/// files again at any time, which gives unchanged rows new ids.
fn without_row_ids(snapshot: &str) -> String {
    let lines = snapshot.split('\n').enumerate().map(|(n, line)| {
        let mut rows: Vec<&str> = line
            .split(';')
            .map(|row| match n {
                // units: `path|hash|id`
                0 => row.rsplit_once('|').map_or(row, |(rest, _)| rest),
                // links: `from>raw>to@line`
                1 => row.split_once('>').map_or(row, |(_, rest)| rest),
                _ => row,
            })
            .collect();
        rows.sort_unstable();
        rows.join(";")
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn skipped(w: &World, call: impl Fn(&World) -> Value) -> String {
    w.refused("skipped_local_primary", call)
}

#[test]
fn g12_promote_of_a_skipped_repo_is_refused_however_it_is_typed() {
    let w = World::new();
    let dir = w.skip("tool", ALPHA);
    for folder in [
        ALPHA.to_string(),
        format!("{ALPHA}/docs"),
        "DANRFLETCHER/Alpha".to_string(),
    ] {
        let message = skipped(&w, |w| w.promote(CHILD, &folder));
        assert!(message.contains(&dir.display().to_string()), "{message}");
    }
}

#[test]
fn a_clone_stored_but_not_applied_refuses_both_calls() {
    let w = World::promoted();
    Cache::open(&w.d.cache_path)
        .unwrap()
        .insert_local_clone(&LocalCloneRow {
            source: "dev".into(),
            rel_path: "tool".into(),
            owner: "danrfletcher".into(),
            repo: "alpha".into(),
            is_worktree: false,
        })
        .unwrap();
    assert!(!w.items(CHILD).is_empty());
    skipped(&w, |w| w.unpromote(CHILD));

    Cache::open(&w.d.cache_path)
        .unwrap()
        .insert_local_clone(&LocalCloneRow {
            source: "dev".into(),
            rel_path: "other".into(),
            owner: "danrfletcher".into(),
            repo: "beta".into(),
            is_worktree: false,
        })
        .unwrap();
    assert!(w.items(SRC).iter().any(|p| p.starts_with(BETA)));
    skipped(&w, |w| w.promote("beta-src", BETA));
}

#[test]
fn g12_unpromote_of_a_suspended_child_is_refused() {
    let w = World::promoted();
    let note = w.note();
    let dir = w.skip("tool", ALPHA);
    assert_eq!((w.units(CHILD), w.items(CHILD).len()), (0, 0));
    let message = skipped(&w, |w| w.unpromote(CHILD));
    assert!(message.contains(&dir.display().to_string()), "{message}");
    assert!(
        message.contains("links to this source would stop working"),
        "{message}"
    );
    assert_eq!(w.note(), note);
    assert_eq!(w.d.source_row(CHILD).unwrap()["status"], "active");
}

#[test]
fn g12_unpromote_of_a_suspended_folder_child_is_refused() {
    let w = World::new();
    w.promote_ok("docs", &format!("{ALPHA}/docs"));
    w.skip("tool", ALPHA);
    assert_eq!(w.units("docs"), 0);
    skipped(&w, |w| w.unpromote("docs"));
}

#[test]
fn existing_promote_refusals_come_first() {
    let w = World::promoted();
    w.skip("tool", ALPHA);
    w.refused("already_promoted", |w| w.promote("again", ALPHA));

    let w = World::new();
    w.promote_ok("docs", &format!("{ALPHA}/docs"));
    w.skip("tool", ALPHA);
    w.refused("covers_promoted", |w| w.promote(CHILD, ALPHA));
    w.skip("ghost", "danrfletcher/nothere");
    w.refused("not_found", |w| w.promote("x", "danrfletcher/nothere"));
}

#[test]
fn unpromote_of_a_suspended_child_checks_the_parent_first() {
    let w = World::promoted();
    w.skip("tool", ALPHA);
    Cache::open(&w.d.cache_path)
        .unwrap()
        .set_remote_status(SRC, "offline", None, None)
        .unwrap();
    w.refused("source_offline", |w| w.unpromote(CHILD));

    let removed = w.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(removed.get("error").is_none(), "{removed}");
    let reply = w.unpromote(CHILD);
    assert_eq!(reply["error"]["data"]["reason"], "not_promoted", "{reply}");
}

#[test]
fn a_clone_of_alpha_does_not_affect_beta() {
    let w = World::new();
    w.skip("tool", ALPHA);
    w.promote_ok("beta-src", BETA);
    let reply = w.unpromote("beta-src");
    assert!(reply.get("error").is_none(), "{reply}");
}

#[test]
fn a_released_repo_is_parent_indexing_until_read_again_then_promotes() {
    let w = World::new();
    let dir = w.skip("tool", ALPHA);
    w.release(&dir);
    let message = w.refused("parent_indexing", |w| w.promote(CHILD, ALPHA));
    assert!(message.contains("still being read again"), "{message}");

    w.sync();
    w.d.wait_for("alpha read again", || {
        let reply = w.promote(CHILD, ALPHA);
        reply.get("error").is_none().then_some(())
    });
}

#[test]
fn a_released_child_is_parent_indexing_until_read_again_then_folds_back() {
    let w = World::promoted();
    let dir = w.skip("tool", ALPHA);
    w.release(&dir);
    let message = w.refused("parent_indexing", |w| w.unpromote(CHILD));
    assert!(message.contains("still being read again"), "{message}");

    w.sync();
    w.d.wait_for("alpha read again", || {
        let reply = w.unpromote(CHILD);
        reply.get("error").is_none().then_some(())
    });
    let want = format!("[[@{SRC}:{ALPHA}/{OLD}]]");
    w.d.wait_for("the note rewritten", || {
        String::from_utf8(w.note())
            .unwrap()
            .contains(&want)
            .then_some(())
    });
}

#[test]
fn a_repo_never_pushed_to_still_promotes() {
    let w = World::new();
    Cache::open(&w.d.cache_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE remote_account_repos SET head_sha = NULL, pushed_at = NULL \
             WHERE repo = 'alpha'",
            [],
        )
        .unwrap();
    let reply = w.promote(CHILD, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
}

#[test]
fn a_child_folded_back_then_skipped_is_cleared_once() {
    let w = World::promoted();
    let reply = w.unpromote(CHILD);
    assert!(reply.get("error").is_none(), "{reply}");
    w.d.connect().drain_graph_changed(QUIET);
    // The parent has not polled the repo yet.
    assert_eq!(
        w.count(
            "SELECT COUNT(*) FROM remote_account_repos \
             WHERE repo = 'alpha' AND head_sha IS NULL AND pushed_at IS NULL"
        ),
        1
    );
    let prefix = format!("{ALPHA}/");
    let under = |w: &World| {
        (
            w.items(SRC)
                .into_iter()
                .filter(|p| p.starts_with(&prefix))
                .count(),
            w.count(&format!(
                "SELECT COUNT(*) FROM units WHERE rel_path LIKE '{prefix}%'"
            )),
        )
    };
    assert_ne!(under(&w).0, 0);

    w.skip("tool", ALPHA);
    assert_eq!(under(&w), (0, 0));

    let before = w.frozen();
    let mut client = w.d.connect();
    client.drain_graph_changed(QUIET);
    w.d.registry.check_clones_now(false);
    assert!(client.next_graph_changed(QUIET).is_none(), "an event");
    assert!(client.next_sources_changed(QUIET).is_none(), "a push");
    assert_eq!(w.frozen(), before);
}

#[test]
fn unregister_of_a_suspended_child_removes_it() {
    let w = World::promoted();
    w.skip("tool", ALPHA);
    let note = w.note();
    let reply = w.d.rpc("source.unregister", json!({"name": CHILD}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(w.d.source_row(CHILD).is_none());
    assert_eq!(w.note(), note);
    w.sync();
    assert!(!w.items(SRC).iter().any(|p| p.starts_with(ALPHA)));
}

/// An unforced unregister of [`CHILD`] is refused as unsent work; the counts.
fn kept_back(w: &World) -> Value {
    let reply = w.d.rpc("source.unregister", json!({"name": CHILD}));
    assert_eq!(reply["error"]["data"]["reason"], "unsent_work", "{reply}");
    assert!(w.d.source_row(CHILD).is_some());
    reply["error"]["data"].clone()
}

fn force_remove(w: &World) {
    let reply =
        w.d.rpc("source.unregister", json!({"name": CHILD, "force": true}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(w.d.source_row(CHILD).is_none());
}

#[test]
fn unregister_of_a_suspended_child_keeps_an_edited_copy() {
    let w = World::promoted();
    w.d.ok("unit.fetch", json!({"unit": "@alpha-src:docs/setup.md"}));
    let copy = w.d.data_dir.join("remote/alpha-src/clone/docs/setup.md");
    fs::write(&copy, "# Mine\n").unwrap();
    w.skip("tool", ALPHA);

    assert_eq!(kept_back(&w)["needs_attention"], 1);
    assert_eq!(fs::read_to_string(&copy).unwrap(), "# Mine\n");
    force_remove(&w);
}

#[test]
fn unregister_of_a_suspended_child_keeps_a_stash_and_another_branch() {
    let w = World::promoted();
    w.skip("tool", ALPHA);
    let root = w.d.data_dir.join("remote/alpha-src/clone");
    fs::create_dir_all(&root).unwrap();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-b", "main"]);
    fs::write(root.join("a.md"), "# A\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "pushed"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);

    // Each alone, with a clean tree on the pushed branch.
    fs::write(root.join("a.md"), "# Stashed\n").unwrap();
    git(&["stash"]);
    assert_ne!(kept_back(&w)["not_pushed"], 0);
    git(&["stash", "drop"]);
    git(&["switch", "-c", "side"]);
    git(&["commit", "--allow-empty", "-m", "not pushed"]);
    git(&["switch", "main"]);
    assert_eq!(kept_back(&w)["not_pushed"], 1);
    assert!(root.join(".git").exists());

    git(&["branch", "-D", "side"]);
    let reply = w.d.rpc("source.unregister", json!({"name": CHILD}));
    assert!(reply.get("error").is_none(), "nothing unsent: {reply}");
    assert!(!root.exists());
}

/// The requests for a tarball or a file tree of `repo` since the last clear.
fn downloads(w: &World, repo: &str) -> Vec<String> {
    w.fake
        .gh
        .request_log()
        .all()
        .iter()
        .map(|r| r.target())
        .filter(|t| t.contains(repo) && (t.contains("tarball") || t.contains("/git/trees")))
        .collect()
}

#[test]
fn g12_a_whole_add_adopts_a_suspended_one_repo_source() {
    let w = World::empty();
    w.d.add_github(CHILD, ALPHA);
    w.d.wait_active(CHILD);
    w.d.connect().drain_graph_changed(QUIET);
    w.skip("tool", ALPHA);
    let (note, fixes) = (w.note(), w.fixes());
    w.fake.gh.request_log().clear();

    let reply = w.d.ok("source.add_github", json!({"name": SRC}));
    w.d.wait_active(SRC);
    let adopted = &reply["adopted"][0];
    assert_eq!(adopted["source"], CHILD, "{reply}");
    assert_eq!(adopted["folder"], ALPHA, "{reply}");
    assert_eq!(adopted["branch"], "main", "{reply}");
    assert_eq!(
        w.count("SELECT COUNT(*) FROM remote_promoted_roots WHERE source = 'alpha-src' AND parent_source = 'gh'"),
        1
    );
    w.d.connect().drain_graph_changed(QUIET);
    w.sync();
    assert_eq!(w.d.source_row(CHILD).unwrap()["status"], "active");
    assert_eq!((w.items(CHILD).len(), w.units(CHILD)), (0, 0));
    assert!(!downloads(&w, BETA).is_empty(), "the filter sees downloads");
    assert_eq!(downloads(&w, ALPHA), Vec::<String>::new());
    assert_eq!((w.note(), w.fixes()), (note, fixes));
}

#[test]
fn g12_a_whole_add_adopts_a_suspended_folder_source() {
    let w = World::new();
    w.promote_ok("docs", &format!("{ALPHA}/docs"));
    let removed = w.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(removed.get("error").is_none(), "{removed}");
    w.skip("tool", ALPHA);

    let reply = w.d.ok("source.add_github", json!({"name": SRC}));
    w.d.wait_active(SRC);
    assert_eq!(reply["adopted"][0]["source"], "docs", "{reply}");
    assert_eq!(
        reply["adopted"][0]["folder"],
        format!("{ALPHA}/docs"),
        "{reply}"
    );
    assert_eq!(w.units("docs"), 0);
}

#[test]
fn f6_suspending_and_releasing_an_adopted_child_changes_no_link_and_no_fix() {
    let w = World::empty();
    w.d.add_github(CHILD, ALPHA);
    w.d.wait_active(CHILD);
    w.add_whole();
    let linking = |w: &World| {
        (
            w.note(),
            w.fake.gh.file(BETA, "main", "notes/setup-ref.md"),
            w.fixes(),
        )
    };
    let before = linking(&w);
    let dir = w.skip("tool", ALPHA);
    w.sync();
    assert_eq!(linking(&w), before);
    w.release(&dir);
    w.sync();
    w.d.wait_for("alpha back", || (w.units(CHILD) > 0).then_some(()));
    assert_eq!(linking(&w), before);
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
fn f4_no_refusal_and_no_log_line_shows_the_origin_url() {
    let log = Capture::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_env_filter("tephrad=trace")
        .with_writer(move || writer.clone())
        .init();

    let w = World::promoted();
    w.skip("tool", ALPHA);
    let unpromote = skipped(&w, |w| w.unpromote(CHILD));
    w.skip("other", BETA);
    let promote = skipped(&w, |w| w.promote("beta-src", BETA));

    let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(!logged.is_empty());
    for text in [&unpromote, &promote, &logged] {
        for part in [USER, PASSWORD, "@github.com", "https://github.com"] {
            assert!(!text.contains(part), "{part}: {text}");
        }
    }
}

// ---- G13: which rows name a promoted child's repo --------------------------

/// The `repo`s of the `skipped_repos` of `source`'s row.
fn skipped_on(w: &World, source: &str) -> Vec<String> {
    let row = w.d.source_row(source).expect("listed");
    row["skipped_repos"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|e| e["repo"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn g13_a_suspended_whole_repo_child_shows_the_repo_on_its_own_row_only() {
    let w = World::promoted();
    let count = w.d.source_row(SRC).unwrap()["repo_count"].clone();
    w.skip("tool", ALPHA);
    w.sync();
    assert_eq!(skipped_on(&w, CHILD), [ALPHA]);
    assert_eq!(skipped_on(&w, SRC), Vec::<String>::new());
    assert_eq!(w.d.source_row(SRC).unwrap()["repo_count"], count);
}

#[test]
fn g13_a_suspended_folder_child_shows_the_repo_on_both_rows() {
    let w = World::new();
    w.promote_ok("docs", &format!("{ALPHA}/docs"));
    let count = w.d.source_row(SRC).unwrap()["repo_count"]
        .as_u64()
        .expect("a count");
    w.skip("tool", ALPHA);
    w.sync();
    assert_eq!(skipped_on(&w, "docs"), [ALPHA]);
    assert_eq!(skipped_on(&w, SRC), [ALPHA]);
    assert_eq!(w.d.source_row(SRC).unwrap()["repo_count"], count - 1);
}
