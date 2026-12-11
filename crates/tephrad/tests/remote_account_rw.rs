//! tephra-3 PR-6 (G4, F2, F3, F12): reading and writing files of a
//! whole-account GitHub source. Real registry, RPC server and fix engine
//! against the fake GitHub, on a `FakeClock`.
//!
//! - fetch reads the blob from the repo the path names, and the same file
//!   name in two repos lands in two places;
//! - pin and unpin of a repo or a folder of it touch only that repo's files;
//! - `block.ensure_id` is ONE non-forced commit of the file on the repo's
//!   default branch, and the index shows the ID at once;
//! - a rename in one repo with links in two repos is one commit per repo,
//!   each with only that repo's linking files, and none to a repo with no
//!   linking file;
//! - no `.git` is made, and the cache holds only what was asked for.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::TOKEN;
use serde_json::{json, Value};

fn result(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
}

#[test]
fn fetch_reads_the_blob_from_the_repo_the_path_names() {
    let a = Acct::start();
    let alpha = a.fetched_path(&format!("{ALPHA}/README.md"));
    let course = a.fetched_path(&format!("{COURSE}/README.md"));
    assert_ne!(alpha, course, "one file name in two repos is two places");
    assert!(std::fs::read_to_string(&alpha)
        .unwrap()
        .contains("A paragraph about the zebrafinch"));
    assert!(std::fs::read_to_string(&course)
        .unwrap()
        .contains("A paragraph about the xenops"));
    // Both are under the source's cache directory, at their own path.
    let root = a.source_dir();
    assert!(alpha.starts_with(&root) && course.starts_with(&root));
    assert!(alpha.ends_with("danrfletcher/alpha/README.md"), "{alpha:?}");
    assert!(
        course.ends_with("northcoders/course/README.md"),
        "{course:?}"
    );

    // The blobs were asked of the repos that hold them, by sha: no other
    // repo's blob route was used for either.
    let reads = a.fake.reads();
    assert!(reads
        .iter()
        .any(|r| r.contains("/repos/danrfletcher/alpha/git/blobs/")));
    assert!(reads
        .iter()
        .any(|r| r.contains("/repos/northcoders/course/git/blobs/")));
    assert!(
        !reads
            .iter()
            .any(|r| r.contains("/repos/danrfletcher/beta/")),
        "{reads:?}"
    );
    a.assert_no_token();
    a.d.close();
}

#[test]
fn a_path_in_no_repo_of_the_account_is_refused_before_any_request() {
    let a = Acct::start();
    let before = a.fake.requests();
    for bad in [
        "danrfletcher",
        "danrfletcher/README.md",
        "danrfletcher/nosuch/README.md",
        "stranger/alpha/README.md",
        "danrfletcher/../northcoders/course/README.md",
    ] {
        let reply = a.fetch(bad);
        assert!(reply.get("error").is_some(), "{bad}: {reply}");
    }
    assert_eq!(a.fake.requests(), before, "no request was made for them");
    assert!(a.cached_files().is_empty(), "{:?}", a.cached_files());
    a.d.close();
}

#[test]
fn pin_and_unpin_of_a_repo_and_of_a_folder_touch_only_that_repo() {
    let a = Acct::start();
    // A folder of one repo.
    let reply = a.d.rpc(
        "unit.pin",
        json!({"unit": Acct::unit(&format!("{ALPHA}/docs/"))}),
    );
    let pinned = result(&reply);
    assert_eq!(pinned["status"], "pinned", "{pinned}");
    // docs/guide.md, docs/links.md and docs/setup.md of alpha.
    assert_eq!(pinned["files"], 3, "{pinned}");
    a.d.wait_for("alpha docs downloaded", || {
        let files = a.cached_files();
        (files.iter().filter(|f| f.ends_with(".md")).count() == 3).then_some(())
    });
    let files = a.cached_files();
    assert!(
        files.iter().all(|f| f.contains("danrfletcher/alpha/docs/")),
        "{files:?}"
    );
    assert!(a
        .fake
        .reads()
        .iter()
        .all(|r| !r.contains("/beta/") && !r.contains("/course/")));

    // A whole repo.
    let reply = a.d.rpc("unit.pin", json!({"unit": Acct::unit(COURSE)}));
    let pinned = result(&reply);
    assert_eq!(pinned["status"], "pinned", "{pinned}");
    assert_eq!(pinned["files"], 3, "{pinned}");
    a.d.wait_for("course downloaded", || {
        let n = a
            .cached_files()
            .iter()
            .filter(|f| f.contains("northcoders/course/"))
            .count();
        (n == 3).then_some(())
    });
    let files = a.cached_files();
    assert!(
        !files.iter().any(|f| f.contains("danrfletcher/beta")),
        "{files:?}"
    );
    assert!(files.iter().all(|f| !f.contains(".git")), "{files:?}");

    // Unpin of the folder leaves the other pin alone.
    let reply = a.d.rpc(
        "unit.unpin",
        json!({"unit": Acct::unit(&format!("{ALPHA}/docs/"))}),
    );
    assert_eq!(result(&reply)["status"], "unpinned");
    let again = a.d.rpc("unit.pin", json!({"unit": Acct::unit(COURSE)}));
    assert_eq!(result(&again)["status"], "already_pinned");
    a.assert_no_token();
    a.d.close();
}

#[test]
fn no_git_directory_is_made_and_the_cache_holds_only_what_was_fetched() {
    let a = Acct::start();
    a.fetched_path(&format!("{ALPHA}/docs/guide.md"));
    a.sync();
    a.sync();
    let files = a.cached_files();
    assert_eq!(
        files,
        vec!["clone/danrfletcher/alpha/docs/guide.md"],
        "{files:?}"
    );
    fn has_git(dir: &std::path::Path) -> bool {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name() == ".git" || (e.path().is_dir() && has_git(&e.path())))
    }
    assert!(!has_git(&a.d.data_dir), "a .git was made");
    a.d.close();
}

#[test]
fn ensure_id_is_one_non_forced_commit_of_one_file_on_the_default_branch() {
    let a = Acct::start();
    let path = format!("{COURSE}/docs/guide.md");
    let before = a.commits(COURSE).len();
    let tip = a.fake.gh.head_sha(COURSE, "main");
    let log_from = a.fake.requests();

    let reply = a.ensure(&path, 3);
    let id = result(&reply)["id"].as_str().expect("an id").to_string();
    let commits = a.commits(COURSE);
    assert_eq!(commits.len(), before + 1, "one commit");
    let commit = commits.last().unwrap();
    assert_eq!(
        commit.parent.as_deref(),
        Some(tip.as_str()),
        "on the tip it read"
    );
    assert_eq!(commit.changed, vec!["docs/guide.md"], "that one file");
    assert!(a.file(COURSE, "docs/guide.md").contains(&format!("^{id}")));

    // The other repos are as they were.
    assert_eq!(
        a.writes_to(ALPHA) + a.writes_to(BETA),
        0,
        "{:?}",
        a.writes()
    );
    // One ref update, a PATCH, never forced.
    let patches: Vec<_> = a
        .fake
        .gh
        .request_log()
        .all()
        .into_iter()
        .skip(log_from)
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(patches.len(), 1, "{patches:?} {:?}", a.writes());
    assert!(patches[0]
        .path
        .contains("/repos/northcoders/course/git/refs/heads/main"));

    // The index shows the ID at once, with no poll in between.
    let hits = a.d.ok(
        "unit.search",
        json!({"query": "Guide of", "scope": "all_blocks", "limit": 10}),
    );
    let hits = hits.as_array().expect("hits");
    assert!(
        hits.iter()
            .any(|h| h["unit"] == json!(Acct::unit(&path)) && h["block_id"] == json!(id)),
        "no hit carrying ^{id}: {hits:#?}"
    );
    // No clone was made for the write.
    assert!(a.cached_files().is_empty(), "{:?}", a.cached_files());
    a.assert_no_token();
    a.d.close();
}

#[test]
fn ensure_id_writes_a_code_file_of_a_repo_with_its_own_comment_marker() {
    let a = Acct::start();
    let path = format!("{BETA}/src/lib.rs");
    let reply = a.d.rpc(
        "block.ensure_id",
        json!({"unit": Acct::unit(&path), "symbol": "add"}),
    );
    let id = result(&reply)["id"].as_str().unwrap().to_string();
    let text = a.file(BETA, "src/lib.rs");
    assert!(text.contains(&format!("-> i32 {{ // ^{id}\n")), "{text:?}");
    assert_eq!(a.writes_to(ALPHA) + a.writes_to(COURSE), 0);
    a.d.close();
}

#[test]
fn a_rename_in_one_repo_with_links_in_two_is_one_commit_per_repo() {
    let a = Acct::start();
    let course_before = a.commits(COURSE).len();

    a.fake.gh.rename_files(ALPHA, "main", &[(OLD, NEW)]);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.wait_for("both repos fixed", || {
        (a.fix_commits(ALPHA).len() == 1 && a.fix_commits(BETA).len() == 1).then_some(())
    });
    a.sync();

    // The message is the one every commit of a rename has, with the paths as
    // the source names them (`<owner>/<repo>/<path>`).
    let want = message(&format!("{ALPHA}/{OLD}"), &format!("{ALPHA}/{NEW}"));
    let alpha = a.fix_commits(ALPHA);
    let beta = a.fix_commits(BETA);
    assert_eq!((alpha.len(), beta.len()), (1, 1), "one commit per repo");
    assert_eq!(alpha[0].message, want);
    assert_eq!(beta[0].message, want);
    // Each commit has only its own repo's linking files.
    assert_eq!(alpha[0].changed, vec!["docs/links.md"], "{:?}", alpha[0]);
    assert_eq!(beta[0].changed, vec!["notes/setup-ref.md"], "{:?}", beta[0]);
    assert!(a
        .file(ALPHA, "docs/links.md")
        .contains(&format!("{ALPHA}/{NEW}")));
    assert!(a
        .file(BETA, "notes/setup-ref.md")
        .contains(&format!("{ALPHA}/{NEW}")));
    assert!(!a.file(BETA, "notes/setup-ref.md").contains(OLD));
    // No commit, and no write request of any kind, to the repo with no
    // linking file.
    assert_eq!(a.commits(COURSE).len(), course_before);
    assert_eq!(a.writes_to(COURSE), 0, "{:?}", a.writes());
    // Nothing is left waiting, and one entry says it was applied.
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    assert!(
        a.fixes().iter().any(|e| e["status"] == "applied"),
        "{:?}",
        a.fixes()
    );
    // Each commit is of one repo and never forced: each is on the tip
    // before it.
    for repo in [ALPHA, BETA] {
        let all = a.commits(repo);
        for pair in all.windows(2) {
            assert_eq!(pair[1].parent.as_deref(), Some(pair[0].sha.as_str()));
        }
    }
    a.assert_no_token();
    assert!(!format!("{:?}", a.writes()).contains(TOKEN));
    a.d.close();
}

#[test]
fn single_repo_sources_are_not_touched_by_any_of_this() {
    // A single-repo source beside the account: its paths are not
    // `<owner>/<repo>/...`, and it is fetched as before.
    let a = Acct::start();
    a.d.ok("source.add_github", json!({"name": "solo", "repo": ALPHA}));
    a.d.wait_active("solo");
    let reply = a.d.rpc("unit.fetch", json!({"unit": "@solo:README.md"}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(reply["result"]["path"]
        .as_str()
        .unwrap()
        .contains("/solo/clone/README.md"));
    a.d.close();
}
