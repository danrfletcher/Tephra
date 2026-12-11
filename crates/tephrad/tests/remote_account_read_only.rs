//! tephra-3 PR-6 (E3, F2, F6): a whole-account GitHub source with repos the
//! account cannot write to (archived, or no push right). Real registry, RPC
//! server and fix engine against the fake GitHub, on a `FakeClock`.
//!
//! Reading is never gated: browse, search, fetch and pin work on such a
//! repo. Writing is: `block.ensure_id` and link fixes read the repo live
//! first and refuse with `read_only`, naming the repo, before any write
//! request. That refusal is not `permission_denied`. A stored flag is never
//! believed over GitHub's live answer, in either direction.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use serde_json::{json, Value};

fn refusal(reply: &Value) -> (String, Value) {
    let err = reply
        .get("error")
        .unwrap_or_else(|| panic!("no refusal: {reply}"));
    (
        err["message"].as_str().unwrap_or("").to_string(),
        err["data"].clone(),
    )
}

fn assert_read_only(reply: &Value, repo: &str) {
    let (message, data) = refusal(reply);
    assert!(message.starts_with("read_only"), "{message}");
    assert!(message.contains(repo), "{message}");
    assert!(!message.contains("permission_denied"), "{message}");
    assert_eq!(data["reason"], "read_only", "{reply}");
}

const GUIDE: &str = "docs/guide.md";

#[test]
fn reading_works_on_an_archived_repo_and_on_one_with_no_push_right() {
    let a = Acct::start_with(|gh| {
        gh.set_archived(ALPHA, true);
        gh.set_can_push(COURSE, false);
    });
    // Browse and search.
    let listed = a.d.ok(
        "unit.list",
        json!({"source": SRC, "folder": ALPHA, "recursive": true}),
    );
    assert!(listed.to_string().contains("README.md"), "{listed}");
    let hits = a.d.ok(
        "unit.search",
        json!({"query": "zebrafinch", "scope": "all_blocks", "limit": 10}),
    );
    assert!(
        hits.to_string().contains("danrfletcher/alpha/README.md"),
        "{hits}"
    );
    // Fetch and pin.
    assert!(a
        .fetched_path(&format!("{ALPHA}/{GUIDE}"))
        .ends_with("danrfletcher/alpha/docs/guide.md"));
    let reply = a.d.rpc("unit.pin", json!({"unit": Acct::unit(COURSE)}));
    assert_eq!(reply["result"]["status"], "pinned", "{reply}");
    a.d.wait_for("course downloaded", || {
        let n = a
            .cached_files()
            .iter()
            .filter(|f| f.contains("northcoders/course/"))
            .count();
        (n == 3).then_some(())
    });
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    a.d.close();
}

#[test]
fn ensure_id_on_an_archived_repo_is_read_only_and_writes_nothing() {
    let a = Acct::start_with(|gh| gh.set_archived(ALPHA, true));
    let tip = a.fake.gh.head_sha(ALPHA, "main");
    let reply = a.ensure(&format!("{ALPHA}/{GUIDE}"), 3);
    assert_read_only(&reply, ALPHA);
    let (message, _) = refusal(&reply);
    assert!(message.contains("archived"), "{message}");
    assert!(
        a.writes().is_empty(),
        "the write log is empty: {:?}",
        a.writes()
    );
    assert_eq!(a.fake.gh.head_sha(ALPHA, "main"), tip);
    // The repo's own file is as it was, and a writable repo still works.
    assert!(!a.file(ALPHA, GUIDE).contains('^'));
    let ok = a.ensure(&format!("{BETA}/{GUIDE}"), 3);
    assert!(ok.get("error").is_none(), "{ok}");
    assert_eq!(a.writes_to(ALPHA), 0);
    a.d.close();
}

#[test]
fn ensure_id_on_a_repo_with_no_push_right_is_read_only() {
    let a = Acct::start_with(|gh| gh.set_can_push(COURSE, false));
    let reply = a.ensure(&format!("{COURSE}/{GUIDE}"), 3);
    assert_read_only(&reply, COURSE);
    let (message, _) = refusal(&reply);
    assert!(message.contains("no push right"), "{message}");
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    a.d.close();
}

#[test]
fn a_stored_right_that_is_gone_on_github_refuses() {
    let a = Acct::start();
    // The listing stored `can_push: true` for alpha.
    let row = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_account_repos(SRC)
        .unwrap()
        .into_iter()
        .find(|r| r.repo == "alpha")
        .unwrap();
    assert!(row.can_push && !row.archived, "stored as writable");
    // GitHub's answer changed since: the live read decides, with no poll
    // in between.
    a.fake.gh.set_can_push(ALPHA, false);
    let reply = a.ensure(&format!("{ALPHA}/{GUIDE}"), 3);
    assert_read_only(&reply, ALPHA);
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    a.d.close();
}

#[test]
fn a_stored_no_push_that_is_writable_on_github_writes() {
    let a = Acct::start_with(|gh| gh.set_can_push(ALPHA, false));
    // Stored as read-only by the first listing.
    let row = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_account_repos(SRC)
        .unwrap()
        .into_iter()
        .find(|r| r.repo == "alpha")
        .unwrap();
    assert!(!row.can_push, "stored as read-only");
    // GitHub says it is writable now.
    a.fake.gh.set_can_push(ALPHA, true);
    let reply = a.ensure(&format!("{ALPHA}/{GUIDE}"), 3);
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(a.file(ALPHA, GUIDE).contains('^'));
    a.d.close();
}

#[test]
fn a_failed_live_read_is_not_read_only_and_writes_nothing() {
    let a = Acct::start();
    a.fake.gh.fail_repo(ALPHA, Some(403));
    let reply = a.ensure(&format!("{ALPHA}/{GUIDE}"), 3);
    let (message, data) = refusal(&reply);
    assert!(!message.starts_with("read_only"), "{message}");
    assert_ne!(data["reason"], "read_only", "{reply}");
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    a.d.close();
}

#[test]
fn a_missing_permissions_object_is_read_only_not_a_guess_of_writable() {
    let a = Acct::start_with(|gh| gh.omit_repo_permissions(ALPHA, true));
    let reply = a.ensure(&format!("{ALPHA}/{GUIDE}"), 3);
    assert_read_only(&reply, ALPHA);
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    a.d.close();
}

#[test]
fn a_fix_row_of_a_read_only_repo_waits_and_is_written_once_it_is_writable() {
    let a = Acct::start_with(|gh| gh.set_archived(BETA, true));

    a.fake.gh.rename_files(ALPHA, "main", &[(OLD, NEW)]);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    // alpha's own linking file is fixed; beta's row waits as read_only; and
    // nothing at all was sent to beta.
    a.d.wait_for("alpha fixed", || {
        (a.fix_commits(ALPHA).len() == 1).then_some(())
    });
    let waiting = a.d.wait_for("beta waits", || {
        let rows = a.pending();
        (!rows.is_empty()
            && rows.iter().all(|r| {
                r.reason
                    .as_deref()
                    .is_some_and(|w| w != tephrad::fixes::remote::IN_FLIGHT)
            }))
        .then_some(rows)
    });
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let reason = waiting[0].reason.clone().unwrap();
    assert!(reason.starts_with("read_only"), "{reason}");
    assert!(reason.contains(BETA), "{reason}");
    assert_eq!(a.fix_commits(BETA).len(), 0);
    assert_eq!(a.writes_to(BETA), 0, "{:?}", a.writes());
    assert!(a.file(BETA, "notes/setup-ref.md").contains(OLD));
    // The other repo's row was not held back.
    assert!(a
        .file(ALPHA, "docs/links.md")
        .contains(&format!("{ALPHA}/{NEW}")));
    a.sync();
    a.sync();
    assert_eq!(
        a.fix_commits(BETA).len(),
        0,
        "still read-only: still waiting"
    );
    assert_eq!(a.pending().len(), 1);
    a.assert_no_token();

    // The repo is writable now; the next sync writes the row.
    a.fake.gh.set_archived(BETA, false);
    a.sync();
    a.d.wait_for("beta fixed", || {
        (a.fix_commits(BETA).len() == 1).then_some(())
    });
    a.d.wait_for("nothing waits", || a.pending().is_empty().then_some(()));
    assert!(a
        .file(BETA, "notes/setup-ref.md")
        .contains(&format!("{ALPHA}/{NEW}")));
    assert_eq!(
        a.fix_commits(ALPHA).len(),
        1,
        "alpha was not committed twice"
    );
    a.d.close();
}
