//! tephra-3 PR-12 (G9): adding a repo a whole-account source already covers
//! is `source promote` of that repo, under the name given. Real registry,
//! RPC server and fix engine against the fake GitHub, on a `FakeClock`.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use std::time::Duration;

use account_rw_rig::{account, Acct, ALPHA, BETA, COURSE, OLD, SRC};
use remote_support::{Daemon, Fake, MemStore, Tuning};
use serde_json::{json, Value};
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

const CHILD: &str = "alpha-src";

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

fn paths(a: &Acct, source: &str) -> Vec<String> {
    tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_items(source)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect()
}

#[test]
fn adding_a_covered_repo_is_the_promote_of_it_under_the_given_name() {
    let a = Acct::start();
    let reply =
        a.d.rpc("source.add_github", json!({"name": CHILD, "repo": ALPHA}));
    assert!(reply.get("error").is_none(), "{reply}");
    let r = &reply["result"];
    assert_eq!(r["name"], CHILD, "{reply}");
    let promoted = &r["promoted"];
    assert_eq!(promoted["parent"], SRC, "{reply}");
    assert_eq!(promoted["target"], ALPHA, "{reply}");
    assert_eq!(promoted["skipped"], json!([]), "{reply}");

    // What `source promote` does: the rows moved, the parent lists none.
    assert!(paths(&a, CHILD).contains(&OLD.to_string()));
    assert!(paths(&a, SRC).iter().all(|p| !p.starts_with(ALPHA)));
    let row = a.d.source_row(CHILD).expect("listed");
    assert_eq!(row["status"], "active", "{row}");

    // One `promote` entry, and the link in beta follows.
    let entries: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(entries.len(), 1, "{:?}", a.fixes());
    assert!(a
        .file(BETA, "notes/setup-ref.md")
        .contains(&format!("[[@{CHILD}:{OLD}]]")));
    a.assert_no_token();
    a.d.close();
}

/// What one daemon holds after the add or the promote of `ALPHA` as `CHILD`:
/// the item paths of both sources, the promoted roots, the log entries, the
/// source list, and what a client that was connected heard.
#[derive(Debug, PartialEq)]
struct Outcome {
    child: Vec<String>,
    parent: Vec<String>,
    roots: Vec<(String, String, String)>,
    entries: Vec<Value>,
    sources: Value,
    heard: Vec<Value>,
}

/// A log entry as the engine wrote it, without what only the clock and the
/// database make (ids, times).
fn entry(f: &Value) -> Value {
    let mut f = f.clone();
    if let Some(o) = f.as_object_mut() {
        o.retain(|k, _| !(k == "id" || k.ends_with("_at") || k == "at" || k == "created"));
    }
    f
}

fn outcome(a: &Acct, method: &str, params: Value) -> Outcome {
    let mut client = a.d.connect();
    client.drain_graph_changed(remote_support::QUIET);
    let reply = a.d.rpc(method, params);
    assert!(reply.get("error").is_none(), "{method}: {reply}");
    let mut heard = Vec::new();
    while let Some(change) = client.next_sources_changed(remote_support::QUIET) {
        heard.push(change);
    }
    let roots = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_promoted_roots()
        .unwrap()
        .into_iter()
        .map(|r| (r.source, r.parent_source, r.prefix))
        .collect();
    let mut sources = a.d.ok("source.list", json!({}));
    // The listing times are the clock's, not the operation's.
    for s in sources.as_array_mut().into_iter().flatten() {
        if let Some(o) = s.as_object_mut() {
            o.retain(|k, _| !k.ends_with("_at"));
        }
    }
    Outcome {
        child: paths(a, CHILD),
        parent: paths(a, SRC),
        roots,
        entries: a.fixes().iter().map(entry).collect(),
        sources,
        heard,
    }
}

#[test]
fn the_covered_add_and_the_promote_leave_the_same_rows_and_events() {
    let by_add = Acct::start();
    let added = outcome(
        &by_add,
        "source.add_github",
        json!({"name": CHILD, "repo": ALPHA}),
    );
    let by_promote = Acct::start();
    let promoted = outcome(
        &by_promote,
        "source.promote",
        json!({"name": CHILD, "source": SRC, "folder": ALPHA}),
    );

    // The promote's own rows, so none of the comparison is of empty things.
    assert!(added.child.contains(&OLD.to_string()), "{added:?}");
    assert_eq!(
        added.roots,
        vec![(CHILD.to_string(), SRC.to_string(), ALPHA.to_string())]
    );
    assert!(!added.entries.is_empty(), "{added:?}");
    assert!(!added.heard.is_empty(), "a client heard the change");
    assert_eq!(added, promoted);
    by_add.d.close();
    by_promote.d.close();
}

#[test]
fn a_repo_the_whole_source_does_not_cover_is_a_plain_single_add() {
    // Organisation repos are left out of this whole source.
    let a = Acct::start();
    a.d.ok("source.unregister", json!({"name": SRC}));
    a.d.ok(
        "source.add_github",
        json!({"name": SRC, "include_orgs": false}),
    );
    a.d.wait_active(SRC);
    let reply = a.d.rpc(
        "source.add_github",
        json!({"name": "course", "repo": COURSE}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(reply["result"].get("promoted").is_none(), "{reply}");
    assert_eq!(reply["result"]["repo"], COURSE, "{reply}");
    assert!(a.fixes().iter().all(|f| f["kind"] != "promote"));
    a.d.close();
}

#[test]
fn a_taken_name_is_refused_before_the_promote() {
    let a = Acct::start();
    let reply =
        a.d.rpc("source.add_github", json!({"name": SRC, "repo": ALPHA}));
    assert_eq!(reason(&reply), Some("name_taken"), "{reply}");
    assert!(paths(&a, SRC).iter().any(|p| p.starts_with(ALPHA)));
    assert!(a.fixes().is_empty());
    a.d.close();
}

#[test]
fn a_covered_add_is_refused_while_the_whole_source_is_indexing_or_offline() {
    let a = Acct::start();
    let set = |status: &str| {
        tephra_cache::Cache::open(&a.d.cache_path)
            .unwrap()
            .set_remote_status(SRC, status, None, None)
            .unwrap();
    };
    for (status, why) in [
        ("offline", "source_offline"),
        ("indexing", "parent_indexing"),
    ] {
        set(status);
        let before = a.fake.requests();
        let reply =
            a.d.rpc("source.add_github", json!({"name": CHILD, "repo": ALPHA}));
        assert_eq!(reason(&reply), Some(why), "{reply}");
        // Decided from the cache: no request, nothing stored or moved.
        assert_eq!(a.fake.requests(), before, "{why}");
        assert!(a.d.source_row(CHILD).is_none());
        assert!(paths(&a, SRC).iter().any(|p| p.starts_with(ALPHA)));
        assert!(a.fixes().is_empty());
    }
    set("active");
    let reply =
        a.d.rpc("source.add_github", json!({"name": CHILD, "repo": ALPHA}));
    assert!(reply.get("error").is_none(), "{reply}");
    a.d.close();
}

// ---- E4: a covered add that holds or lies inside a promoted child ----------------

#[test]
fn a_covered_add_of_a_repo_that_holds_or_is_a_promoted_child_is_refused_naming_it() {
    let a = Acct::start();
    // A folder of alpha is a source of its own; beta is one as a whole.
    a.d.ok(
        "source.promote",
        json!({"name": "alpha-docs", "source": SRC, "folder": format!("{ALPHA}/docs")}),
    );
    a.d.ok(
        "source.promote",
        json!({"name": "beta-src", "source": SRC, "folder": BETA}),
    );
    let (gh, docs, beta) = (
        paths(&a, SRC),
        paths(&a, "alpha-docs"),
        paths(&a, "beta-src"),
    );
    let sources = a.d.ok("source.list", json!({})).to_string();
    let entries = a.fixes().len();

    // The repo holds a promoted folder.
    let reply =
        a.d.rpc("source.add_github", json!({"name": "again", "repo": ALPHA}));
    assert_eq!(reason(&reply), Some("covers_promoted"), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("alpha-docs"),
        "{reply}"
    );
    // The repo is a promoted child already.
    let reply =
        a.d.rpc("source.add_github", json!({"name": "again", "repo": BETA}));
    assert_eq!(reason(&reply), Some("already_promoted"), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("beta-src"),
        "{reply}"
    );

    // Nothing was stored or moved, and the repo is still in one source.
    assert!(a.d.source_row("again").is_none());
    assert_eq!(paths(&a, SRC), gh);
    assert_eq!(paths(&a, "alpha-docs"), docs);
    assert_eq!(paths(&a, "beta-src"), beta);
    assert_eq!(a.d.ok("source.list", json!({})).to_string(), sources);
    assert_eq!(a.fixes().len(), entries);
    a.d.close();
}

// ---- a branch the whole source does not hold --------------------------------------

#[test]
fn a_covered_add_for_another_branch_is_refused_and_the_repo_stays_in_one_source() {
    let a = Acct::start_with(|gh| {
        gh.put_file(ALPHA, "dev", "dev-only.md", b"# Dev\n");
    });
    let gh = paths(&a, SRC);
    let sources = a.d.ok("source.list", json!({})).to_string();
    let before = a.fake.requests();

    let reply = a.d.rpc(
        "source.add_github",
        json!({"name": CHILD, "repo": ALPHA, "branch": "dev"}),
    );
    assert_eq!(reason(&reply), Some("already_covered"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(SRC) && message.contains("main"),
        "{message}"
    );
    // Decided from the cache, nothing stored, nothing moved.
    assert_eq!(a.fake.requests(), before);
    assert!(a.d.source_row(CHILD).is_none());
    assert_eq!(paths(&a, SRC), gh);
    assert_eq!(a.d.ok("source.list", json!({})).to_string(), sources);

    // The default branch, given by name, is the promote.
    let reply = a.d.rpc(
        "source.add_github",
        json!({"name": CHILD, "repo": ALPHA, "branch": "main"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["promoted"]["parent"], SRC, "{reply}");
    assert_eq!(a.d.source_row(CHILD).unwrap()["branch"], "main");
    a.d.close();
}

// ---- a whole add and a single add racing for one repo -----------------------------

/// The single add lists the repo (a slow tree read), the whole-account add is
/// made and stored meanwhile, and the single add reaches the cache last. The
/// repo ends in exactly one source: the whole one's. The single add is
/// refused, changing nothing, and adding it again is the promote.
#[test]
fn a_single_add_racing_a_whole_add_ends_with_the_repo_in_one_source() {
    let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
    let clock = std::sync::Arc::new(FakeClock::at_epoch_2026());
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
    // Tree reads answer after three seconds: the single add waits in one.
    fake.gh.set_tree_delay(Duration::from_secs(3));

    let (single, whole) = std::thread::scope(|scope| {
        let single =
            scope.spawn(|| d.rpc("source.add_github", json!({"name": CHILD, "repo": ALPHA})));
        // Wait until its tree read is in flight, then make the others fast.
        d.wait_for("the single add's tree read", || {
            fake.gh
                .request_log()
                .all()
                .iter()
                .any(|r| r.target().contains(ALPHA) && r.target().contains("/git/trees/"))
                .then_some(())
        });
        fake.gh.set_tree_delay(Duration::ZERO);
        let whole = d.rpc("source.add_github", json!({"name": SRC}));
        (single.join().unwrap(), whole)
    });

    assert!(whole.get("error").is_none(), "{whole}");
    assert_eq!(whole["result"]["adopted"], Value::Null, "nothing to adopt");
    assert_eq!(reason(&single), Some("already_covered"), "{single}");
    assert!(
        single["error"]["message"].as_str().unwrap().contains(SRC),
        "{single}"
    );
    // The repo is in exactly one source.
    d.wait_active(SRC);
    assert!(
        d.source_row(CHILD).is_none(),
        "the single source is not stored"
    );
    let cache = tephra_cache::Cache::open_read_only(&d.cache_path).unwrap();
    assert!(cache.remote_items(CHILD).unwrap().is_empty());
    assert!(cache
        .remote_items(SRC)
        .unwrap()
        .iter()
        .any(|i| i.path.starts_with(ALPHA)));
    drop(cache);

    // Adding it again is the promote, under the name given.
    let again = d.rpc("source.add_github", json!({"name": CHILD, "repo": ALPHA}));
    assert!(again.get("error").is_none(), "{again}");
    assert_eq!(again["result"]["promoted"]["parent"], SRC, "{again}");
    d.close();
}
