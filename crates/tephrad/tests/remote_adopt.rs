//! tephra-3 PR-12 (G9): a whole-account GitHub source takes in the single-repo
//! sources inside its scope as promoted children. Real registry, RPC server
//! and fix engine against the fake GitHub, on a `FakeClock`.
//!
//! Adoption moves no file and rewrites no link: the child keeps its name, its
//! branch, its rows and its links, the new source stores none of the repo's
//! rows, and no fix entry is written.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use std::sync::Arc;
use std::time::Duration;

use account_rw_rig::{account, ALPHA, BETA, COURSE, OLD, SRC};
use remote_support::{Daemon, Fake, MemStore, Tuning};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::GithubLimit;
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

const ALPHA_SRC: &str = "alpha-src";
const BETA_SRC: &str = "beta-src";
const COURSE_SRC: &str = "course-src";

struct Rig {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    fix_clock: &'static ManualClock,
    d: Daemon,
}

impl Rig {
    /// The small account, a daemon with the fix engine, and nothing added.
    fn start() -> Rig {
        Self::start_with(|_| {})
    }

    /// [`Rig::start`] with `extra` run on the fake GitHub after the account
    /// is made and before the daemon starts.
    fn start_with(extra: impl FnOnce(&tephra_remote::testing::FakeGithub)) -> Rig {
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        account(&fake.gh);
        extra(&fake.gh);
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
        Rig {
            fake,
            clock,
            fix_clock,
            d,
        }
    }

    fn single(&self, name: &str, repo: &str) {
        let reply = self.d.add_github(name, repo);
        assert!(reply.get("error").is_none(), "{reply}");
        self.d.wait_active(name);
    }

    fn whole(&self, params: Value) -> Value {
        self.d.rpc("source.add_github", params)
    }

    /// A poll cycle.
    fn sync(&self) {
        let before = self.d.registry.remote_polls_done();
        self.fix_clock.advance(120);
        self.clock.advance(Duration::from_secs(61));
        self.d.wait_for("a poll cycle", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).unwrap()
    }

    fn paths(&self, source: &str) -> Vec<String> {
        self.cache()
            .remote_items(source)
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect()
    }

    fn fixes(&self) -> Vec<Value> {
        self.d.ok("fix.list", json!({})).as_array().unwrap().clone()
    }

    fn roots(&self) -> Vec<(String, String, String)> {
        self.cache()
            .remote_promoted_roots()
            .unwrap()
            .into_iter()
            .map(|r| (r.source, r.parent_source, r.prefix))
            .collect()
    }
}

fn ok(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
}

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

#[test]
fn a_single_repo_inside_the_scope_becomes_a_promoted_child() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    let before = r.paths(ALPHA_SRC);
    assert!(before.contains(&OLD.to_string()), "{before:?}");
    let row_before = r.d.source_row(ALPHA_SRC).unwrap();
    let writes_before = r.fake.non_get_requests().len();

    let reply = r.whole(json!({"name": SRC}));
    let result = ok(&reply);
    let adopted = result["adopted"].as_array().expect("adopted listed");
    assert_eq!(adopted.len(), 1, "{reply}");
    assert_eq!(adopted[0]["source"], ALPHA_SRC, "{reply}");
    assert_eq!(adopted[0]["folder"], ALPHA, "{reply}");
    assert_eq!(adopted[0]["branch"], "main", "{reply}");

    // The row of the promoted root, and nothing else of the child changed.
    assert_eq!(
        r.roots(),
        vec![(ALPHA_SRC.to_string(), SRC.to_string(), ALPHA.to_string())]
    );
    assert_eq!(r.paths(ALPHA_SRC), before, "the child keeps its rows");
    let row_after = r.d.source_row(ALPHA_SRC).unwrap();
    for key in ["name", "kind", "repo", "branch", "head_sha"] {
        assert_eq!(row_before[key], row_after[key], "{key}");
    }

    // One source per file: the new source holds none of alpha.
    assert!(
        r.paths(SRC).iter().all(|p| !p.starts_with(ALPHA)),
        "{:?}",
        r.paths(SRC)
    );
    assert!(r.paths(SRC).iter().any(|p| p.starts_with(BETA)));

    // No write of any kind: no rewrite, no pending fix, no entry in the log.
    assert_eq!(r.fake.non_get_requests().len(), writes_before);
    assert!(r.fixes().is_empty(), "{:?}", r.fixes());
    assert!(r.cache().pending_fixes(None, None).unwrap().is_empty());
    r.d.close();
}

#[test]
fn links_into_the_adopted_repo_are_left_exactly_as_they_were() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    r.single(BETA_SRC, BETA);
    let beta_before = r.fake.gh.file(BETA, "main", "notes/setup-ref.md").unwrap();
    let alpha_head = r.fake.gh.commits(ALPHA, "main").len();
    let beta_head = r.fake.gh.commits(BETA, "main").len();

    let reply = r.whole(json!({"name": SRC}));
    let adopted = ok(&reply)["adopted"].as_array().unwrap().clone();
    assert_eq!(adopted.len(), 2, "{reply}");

    assert_eq!(
        r.fake.gh.file(BETA, "main", "notes/setup-ref.md").unwrap(),
        beta_before
    );
    assert_eq!(r.fake.gh.commits(ALPHA, "main").len(), alpha_head);
    assert_eq!(r.fake.gh.commits(BETA, "main").len(), beta_head);
    assert!(r.fixes().is_empty());
    r.d.close();
}

#[test]
fn the_adopted_repo_stays_out_of_the_parent_across_polls() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    ok(&r.whole(json!({"name": SRC})));
    r.d.wait_active(SRC);
    r.fake.gh.put_file(ALPHA, "main", "new.md", b"# New\n");
    r.sync();
    r.sync();
    assert!(
        r.paths(SRC).iter().all(|p| !p.starts_with(ALPHA)),
        "{:?}",
        r.paths(SRC)
    );
    // The child's own poll still sees the change.
    assert!(r.paths(ALPHA_SRC).contains(&"new.md".to_string()));
    let listed =
        r.d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        !listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    r.d.close();
}

#[test]
fn a_repo_the_switches_leave_out_stays_a_source_of_its_own() {
    let r = Rig::start();
    r.single(COURSE_SRC, COURSE);
    r.single(ALPHA_SRC, ALPHA);
    let course_before = r.paths(COURSE_SRC);

    let reply = r.whole(json!({"name": SRC, "include_orgs": false}));
    let adopted = ok(&reply)["adopted"].as_array().unwrap().clone();
    assert_eq!(adopted.len(), 1, "only alpha is in scope: {reply}");
    assert_eq!(adopted[0]["source"], ALPHA_SRC);

    assert_eq!(
        r.roots(),
        vec![(ALPHA_SRC.to_string(), SRC.to_string(), ALPHA.to_string())]
    );
    let course = r.d.source_row(COURSE_SRC).expect("still a source");
    assert_eq!(course["status"], "active", "{course}");
    assert_eq!(r.paths(COURSE_SRC), course_before);
    // The switch kept it out of the new source as well.
    assert!(r.paths(SRC).iter().all(|p| !p.starts_with(COURSE)));
    r.d.close();
}

/// F9: a single source added while another GitHub account was signed in is
/// never adopted by a whole-account source of this one: it stays a source of
/// its own, with its rows and its name, and the new source lists the repo.
#[test]
fn a_single_source_of_another_account_is_never_adopted() {
    let r = Rig::start();
    r.fake.gh.set_login("somebody-else");
    r.single(ALPHA_SRC, ALPHA);
    // The login the single add stored is the one that signed in then.
    assert_eq!(
        r.cache()
            .remote_source_options(ALPHA_SRC)
            .unwrap()
            .and_then(|o| o.account)
            .as_deref(),
        Some("somebody-else")
    );
    r.fake.gh.set_login("danrfletcher");
    r.single(BETA_SRC, BETA);
    let alpha_before = r.paths(ALPHA_SRC);

    let reply = r.whole(json!({"name": SRC}));
    let adopted = ok(&reply)["adopted"].as_array().unwrap().clone();
    let names: Vec<&str> = adopted
        .iter()
        .map(|a| a["source"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec![BETA_SRC], "only this account's single: {reply}");
    assert_eq!(
        r.roots(),
        vec![(BETA_SRC.to_string(), SRC.to_string(), BETA.to_string())]
    );
    let alpha = r.d.source_row(ALPHA_SRC).expect("still a source");
    assert_eq!(alpha["status"], "active", "{alpha}");
    assert_eq!(r.paths(ALPHA_SRC), alpha_before);
    r.d.close();
}

#[test]
fn nothing_to_adopt_is_the_plain_whole_account_add() {
    let r = Rig::start();
    let reply = r.whole(json!({"name": SRC}));
    let result = ok(&reply);
    assert!(result.get("adopted").is_none(), "{reply}");
    assert!(r.roots().is_empty());
    r.d.close();
}

#[test]
fn a_second_whole_source_is_already_covered_whatever_its_switches() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    ok(&r.whole(json!({"name": SRC})));
    for params in [
        json!({"name": "again"}),
        json!({"name": "again", "include_orgs": false}),
        json!({"name": "again", "include_forks": false, "include_orgs": false}),
    ] {
        let reply = r.whole(params);
        assert_eq!(reason(&reply), Some("already_covered"), "{reply}");
    }
    assert!(r.d.source_row("again").is_none());
    assert_eq!(r.roots().len(), 1);
    r.d.close();
}

#[test]
fn a_taken_name_is_refused_before_anything_is_adopted() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    let reply = r.whole(json!({"name": ALPHA_SRC}));
    assert_eq!(reason(&reply), Some("name_taken"), "{reply}");
    assert!(r.roots().is_empty());
    assert!(r.d.source_row(SRC).is_none());
    r.d.close();
}

#[test]
fn removing_the_whole_source_leaves_the_children_and_drops_their_rows() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    ok(&r.whole(json!({"name": SRC})));
    let before = r.paths(ALPHA_SRC);
    let reply = r.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(r.d.source_row(SRC).is_none());
    assert!(r.roots().is_empty(), "{:?}", r.roots());
    assert_eq!(r.paths(ALPHA_SRC), before);
    r.d.close();
}

// ---- the scope rule: repo kinds crossed with the switches ---------------------

const COLLAB: &str = "friend/shared-notes";

/// One single source for each kind of repo an account lists: one it owns, a
/// fork it owns, an organisation's, and one a collaborator shares.
fn kinds(gh: &tephra_remote::testing::FakeGithub) {
    gh.set_fork(BETA, true);
    gh.add_repo(COLLAB, "main");
    gh.put_file(COLLAB, "main", "README.md", b"# Shared\n");
}

#[test]
fn the_scope_rule_crosses_each_kind_of_repo_with_the_switches() {
    let sources = [
        ("own", ALPHA),
        ("fork", BETA),
        ("org", COURSE),
        ("collab", COLLAB),
    ];
    // (the switches of the whole add, the sources it must adopt)
    let table: [(Value, &[&str]); 4] = [
        (json!({}), &["collab", "fork", "org", "own"]),
        (json!({"include_forks": false}), &["collab", "org", "own"]),
        (json!({"include_orgs": false}), &["fork", "own"]),
        (
            json!({"include_forks": false, "include_orgs": false}),
            &["own"],
        ),
    ];
    for (switches, expected) in table {
        let r = Rig::start_with(kinds);
        for (name, repo) in sources {
            r.single(name, repo);
        }
        let before: Vec<(String, Vec<String>)> = sources
            .iter()
            .map(|(name, _)| (name.to_string(), r.paths(name)))
            .collect();

        let mut params = json!({"name": SRC});
        for (k, v) in switches.as_object().unwrap() {
            params[k] = v.clone();
        }
        let reply = r.whole(params);
        let result = ok(&reply);
        let mut adopted: Vec<&str> = result
            .get("adopted")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x["source"].as_str().unwrap()).collect())
            .unwrap_or_default();
        adopted.sort_unstable();
        assert_eq!(adopted, expected, "{switches}: {reply}");
        let mut rows: Vec<String> = r.roots().into_iter().map(|(child, _, _)| child).collect();
        rows.sort();
        assert_eq!(rows, expected, "{switches}: the rows follow the reply");

        // Whatever the switches decided, every source still works and keeps
        // its rows, and no repo is in two sources.
        for (name, repo) in sources {
            assert_eq!(r.d.source_row(name).unwrap()["status"], "active");
            assert_eq!(
                r.paths(name),
                before.iter().find(|(n, _)| n == name).unwrap().1,
                "{switches}: {name} keeps its rows"
            );
            assert!(
                r.paths(SRC).iter().all(|p| !p.starts_with(repo)),
                "{switches}: {repo} is not in {SRC}: {:?}",
                r.paths(SRC)
            );
        }
        r.d.close();
    }
}

// ---- two sources on one repo --------------------------------------------------

fn on_dev(gh: &tephra_remote::testing::FakeGithub) {
    gh.put_file(ALPHA, "dev", "dev-only.md", b"# Dev\n");
}

fn single_on(r: &Rig, name: &str, branch: &str) {
    let reply = r.d.rpc(
        "source.add_github",
        json!({"name": name, "repo": ALPHA, "branch": branch}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    r.d.wait_active(name);
}

#[test]
fn two_sources_on_one_repo_adopt_the_oldest_and_the_other_stays_standalone() {
    let r = Rig::start_with(on_dev);
    // `zeta` is added first, so it is the older, though its name sorts last.
    single_on(&r, "zeta", "main");
    r.clock.advance(Duration::from_secs(61));
    single_on(&r, "alpha-dev", "dev");
    let dev_rows = r.paths("alpha-dev");
    assert!(
        dev_rows.contains(&"dev-only.md".to_string()),
        "{dev_rows:?}"
    );

    let reply = r.whole(json!({"name": SRC}));
    let result = ok(&reply);
    let adopted = result["adopted"].as_array().unwrap();
    assert_eq!(adopted.len(), 1, "{reply}");
    assert_eq!(adopted[0]["source"], "zeta", "{reply}");
    let left = result["not_adopted"].as_array().expect("says why");
    assert_eq!(left.len(), 1, "{reply}");
    assert_eq!(left[0]["source"], "alpha-dev", "{reply}");
    assert_eq!(left[0]["reason"], "overlaps_adopted", "{reply}");
    assert!(
        left[0]["message"].as_str().unwrap().contains("zeta"),
        "the message names the adopted source: {reply}"
    );

    assert_eq!(
        r.roots(),
        vec![("zeta".to_string(), SRC.to_string(), ALPHA.to_string())]
    );
    // The other still works as a source of its own, rows untouched.
    assert_eq!(r.d.source_row("alpha-dev").unwrap()["status"], "active");
    assert_eq!(r.paths("alpha-dev"), dev_rows);
    assert!(r.paths(SRC).iter().all(|p| !p.starts_with(ALPHA)));
    r.d.close();
}

#[test]
fn two_sources_on_one_repo_made_together_adopt_the_first_by_name() {
    let r = Rig::start_with(on_dev);
    // Same second, so `created_at` ties: the name decides.
    single_on(&r, "b-main", "main");
    single_on(&r, "a-dev", "dev");
    let reply = r.whole(json!({"name": SRC}));
    let result = ok(&reply);
    assert_eq!(result["adopted"][0]["source"], "a-dev", "{reply}");
    assert_eq!(result["adopted"][0]["branch"], "dev", "{reply}");
    assert_eq!(result["not_adopted"][0]["source"], "b-main", "{reply}");
    assert_eq!(result["not_adopted"][0]["reason"], "overlaps_adopted");
    assert_eq!(r.roots().len(), 1);
    r.d.close();
}

// ---- an add that fails leaves nothing -----------------------------------------

/// The single source still has its rows and works; nothing of the failed add
/// is left: no child row, no row of the new source, no item of it.
fn nothing_left(r: &Rig, before: &[String]) {
    assert!(r.roots().is_empty(), "{:?}", r.roots());
    assert!(r.d.source_row(SRC).is_none());
    let cache = r.cache();
    assert!(cache.remote_source(SRC).unwrap().is_none());
    assert!(cache.remote_source_options(SRC).unwrap().is_none());
    assert!(cache.remote_account_repos(SRC).unwrap().is_empty());
    assert!(cache.remote_items(SRC).unwrap().is_empty());
    assert_eq!(r.paths(ALPHA_SRC), before);
    assert_eq!(r.d.source_row(ALPHA_SRC).unwrap()["status"], "active");
}

#[test]
fn a_listing_the_account_refuses_leaves_no_child_no_source_and_no_exclusion() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    let before = r.paths(ALPHA_SRC);
    // Who is signed in is answered; the list of repos is refused.
    r.fake.gh.fail_after(1, 403);
    let reply = r.whole(json!({"name": SRC}));
    assert!(reply.get("error").is_some(), "{reply}");
    assert!(reply.get("result").is_none(), "{reply}");
    nothing_left(&r, &before);

    // Once the refusal is past, the same call adopts as it would have.
    let reply = r.whole(json!({"name": SRC}));
    assert_eq!(ok(&reply)["adopted"][0]["source"], ALPHA_SRC, "{reply}");
    r.d.close();
}

#[test]
fn a_rate_limit_after_three_tries_leaves_no_child_no_source_and_no_exclusion() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    let before = r.paths(ALPHA_SRC);
    r.fake.gh.rate_limit_requests(3, GithubLimit::RetryAfter429);
    // The add waits out each limit on the fake clock: move it on while the
    // call is in flight.
    let done = std::sync::atomic::AtomicBool::new(false);
    let reply = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                r.clock.advance(Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let reply = r.whole(json!({"name": SRC}));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        reply
    });
    assert_eq!(reason(&reply), Some("rate_limited"), "{reply}");
    nothing_left(&r, &before);

    // The window the account named has passed: the same call adopts.
    r.clock.advance(Duration::from_secs(120));
    let reply = r.whole(json!({"name": SRC}));
    assert_eq!(ok(&reply)["adopted"][0]["source"], ALPHA_SRC, "{reply}");
    r.d.close();
}

// ---- a daemon that stops right after the add -----------------------------------

#[test]
fn a_restart_straight_after_the_add_shows_the_whole_source_with_every_adoption() {
    let r = Rig::start();
    r.single(ALPHA_SRC, ALPHA);
    r.single(BETA_SRC, BETA);
    let alpha = r.paths(ALPHA_SRC);
    let reply = r.whole(json!({"name": SRC}));
    assert_eq!(
        ok(&reply)["adopted"].as_array().unwrap().len(),
        2,
        "{reply}"
    );
    // The daemon stops with the first index perhaps still running.
    let Rig { fake, d, .. } = r;
    let dir = d.close_keeping_data();

    let d = Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    let mut roots: Vec<(String, String)> = cache
        .remote_promoted_roots()
        .unwrap()
        .into_iter()
        .map(|r| (r.source, r.prefix))
        .collect();
    roots.sort();
    assert_eq!(
        roots,
        vec![
            (ALPHA_SRC.to_string(), ALPHA.to_string()),
            (BETA_SRC.to_string(), BETA.to_string())
        ]
    );
    let held: Vec<String> = cache
        .remote_items(SRC)
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert!(
        held.iter()
            .all(|p| !p.starts_with(ALPHA) && !p.starts_with(BETA)),
        "{held:?}"
    );
    assert!(held.iter().any(|p| p.starts_with(COURSE)), "{held:?}");
    let child: Vec<String> = cache
        .remote_items(ALPHA_SRC)
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(child, alpha);
    d.close();
}

// ---- GP1: an account of 209 repos and a source for one of them ---------------

/// Dan's own case: `tephra` is `danrfletcher/Tephra` on branch `dev`, with a
/// clone he made. A whole-account `gh` over 209 other repos takes it in. The
/// add answers `indexing` at once; the repo's clone, rows and links are what
/// they were, `gh` does not list it, and no tarball of it is ever asked for.
#[test]
fn gp1_an_account_of_209_repos_takes_in_tephra_with_its_clone_untouched() {
    const TEPHRA: &str = "danrfletcher/Tephra";
    let fake = Fake::start();
    fake.gh.seed_whole_account();
    fake.gh.add_repo(TEPHRA, "dev");
    fake.gh.put_file(TEPHRA, "dev", "README.md", b"# Tephra\n");
    fake.gh.put_file(
        TEPHRA,
        "dev",
        "docs/guide.md",
        b"# Guide\n\nSee [[README]].\n",
    );
    let d = Daemon::start(&fake);
    let reply = d.rpc(
        "source.add_github",
        json!({"name": "tephra", "repo": TEPHRA, "branch": "dev"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    d.wait_active("tephra");

    // A clone Dan made himself: a file and its mtime, byte for byte after.
    let clone = d.data_dir.join("remote").join("tephra").join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    std::fs::write(clone.join("notes.md"), b"# mine\n").unwrap();
    let stamp = |p: &std::path::Path| {
        let m = std::fs::metadata(p).unwrap();
        (m.len(), m.modified().unwrap())
    };
    let clone_before = stamp(&clone.join("notes.md"));
    let rows_before: Vec<String> = Cache::open_read_only(&d.cache_path)
        .unwrap()
        .remote_items("tephra")
        .unwrap()
        .into_iter()
        .map(|r| format!("{}:{:?}", r.path, r.sha))
        .collect();
    fake.gh.request_log().clear();

    let started = std::time::Instant::now();
    let reply = d.rpc("source.add_github", json!({"name": "gh"}));
    let result = &reply["result"];
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(result["status"], "indexing", "{reply}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(result["repos"], 209, "209 others: {reply}");
    assert_eq!(result["adopted"][0]["source"], "tephra", "{reply}");
    assert_eq!(result["adopted"][0]["branch"], "dev", "{reply}");
    d.wait_active("gh");

    let tarballs: Vec<String> = fake
        .gh
        .request_log()
        .all()
        .iter()
        .map(|r| r.target())
        .filter(|t| t.contains("/tarball/"))
        .collect();
    assert!(
        tarballs.iter().all(|t| !t.contains("Tephra")),
        "no tarball of the adopted repo: {tarballs:?}"
    );
    assert!(!tarballs.is_empty(), "the others were read");
    assert!(
        fake.non_get_requests().is_empty(),
        "{:?}",
        fake.non_get_requests()
    );

    let listed: Vec<String> = d
        .entries("gh")
        .iter()
        .map(|e| e["rel_path"].as_str().unwrap().to_string())
        .collect();
    assert!(
        listed.iter().all(|p| !p.starts_with(TEPHRA)),
        "gh does not list the adopted repo"
    );
    assert!(listed
        .iter()
        .any(|p| p.starts_with("danrfletcher/repo-001")));

    let rows_after: Vec<String> = Cache::open_read_only(&d.cache_path)
        .unwrap()
        .remote_items("tephra")
        .unwrap()
        .into_iter()
        .map(|r| format!("{}:{:?}", r.path, r.sha))
        .collect();
    assert_eq!(rows_after, rows_before);
    assert_eq!(stamp(&clone.join("notes.md")), clone_before);
    assert_eq!(
        d.source_row("tephra").unwrap()["branch"],
        "dev",
        "the branch is kept"
    );
    d.close();
}
