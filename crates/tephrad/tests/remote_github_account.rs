//! tephra-3 PR-3 (G1, E5, GP8): the whole-account form of
//! `source.add_github`, on a real daemon over the fake GitHub holding a
//! 209-repo account signed in as `danrfletcher` (see
//! `FakeGithub::seed_whole_account`): 158 + `archived-old` + `empty-repo` of
//! its own (20 of them forks), 30 + 18 in two organisations, and one repo of
//! a friend it collaborates on.
#![allow(dead_code)]

mod remote_support;

use std::time::{Duration, Instant};

use remote_support::{files_under, Daemon, Fake, QUIET, TOKEN};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::GithubLimit;

const SOURCE_ERROR: i64 = -32011;

fn account() -> std::sync::Arc<Fake> {
    let fake = Fake::start();
    fake.gh.seed_whole_account();
    fake
}

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

/// Every `rel_path` of the source's recursive `unit.list`.
fn paths(d: &Daemon, source: &str) -> Vec<String> {
    d.entries(source)
        .iter()
        .map(|e| e["rel_path"].as_str().unwrap().to_string())
        .collect()
}

fn files(d: &Daemon, source: &str) -> Vec<String> {
    d.entries(source)
        .iter()
        .filter(|e| e["kind"] != json!("folder"))
        .map(|e| e["rel_path"].as_str().unwrap().to_string())
        .collect()
}

fn count(d: &Daemon, table: &str, source: &str) -> i64 {
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    let column = if table == "remote_sources" {
        "name"
    } else {
        "source"
    };
    cache
        .connection()
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
            [source],
            |r| r.get(0),
        )
        .unwrap()
}

fn total(d: &Daemon, table: &str) -> i64 {
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    cache
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn nothing_stored(d: &Daemon) {
    for table in [
        "remote_sources",
        "remote_items",
        "remote_cursors",
        "remote_source_options",
        "remote_account_repos",
    ] {
        assert_eq!(total(d, table), 0, "{table}");
    }
    assert_eq!(d.ok("source.list", json!({})), json!([]));
}

// ---- G1: the listing ---------------------------------------------------------

#[test]
fn g1_every_repo_of_the_account_is_listed_under_owner_repo_path_and_the_add_is_indexing() {
    let fake = account();
    // The first index (PR-4) reads the repos in the background; a download
    // that is slow keeps the source `indexing` while the listing is looked at.
    fake.gh.set_tarball_delay(Duration::from_secs(60));
    let d = Daemon::start(&fake);
    let started = Instant::now();
    let reply = d.ok("source.add_github", json!({"name": "gh"}));
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "209 repos list in seconds: {:?}",
        started.elapsed()
    );
    assert_eq!(reply["name"], json!("gh"));
    assert_eq!(reply["repo"], json!("@account"));
    assert_eq!(reply["status"], json!("indexing"), "{reply}");
    assert_eq!(reply["repos"], json!(209), "{reply}");
    assert_eq!(reply["skipped"], json!([]), "{reply}");
    // 208 READMEs: the empty repo has no file.
    assert_eq!(reply["files"], json!(208), "{reply}");

    let listed = files(&d, "gh");
    assert_eq!(listed.len(), 208);
    for p in [
        "danrfletcher/repo-050/README.md",
        "danrfletcher/archived-old/README.md",
        "northcoders/course-07/README.md",
        "nueral-dev/service-17/README.md",
        "friend/shared-notes/README.md",
    ] {
        assert!(listed.contains(&p.to_string()), "{p}");
    }

    // `source.list`: no branch, no head, the count.
    let row = d.source_row("gh").unwrap();
    assert_eq!(row["kind"], json!("github"));
    assert_eq!(row["branch"], Value::Null, "{row}");
    assert_eq!(row["head_sha"], Value::Null, "{row}");
    assert_eq!(row["repo_count"], json!(209), "{row}");
    assert_eq!(row["scope"], json!("all repos"), "{row}");
    assert_eq!(
        row["status"],
        json!("indexing"),
        "the first index is reading"
    );
    d.close();
}

#[test]
fn g1_the_options_row_has_the_login_and_the_switches_and_one_repo_row_each_with_its_head() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    let options = cache.remote_source_options("gh").unwrap().expect("options");
    assert_eq!(options.account.as_deref(), Some("danrfletcher"));
    assert!(options.include_orgs && options.include_forks);
    assert_eq!(options.subpath, None);
    assert_eq!(count(&d, "remote_source_options", "gh"), 1);
    assert_eq!(count(&d, "remote_account_repos", "gh"), 209);

    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
        bool,
        bool,
    );
    let mut stmt = cache
        .connection()
        .prepare(
            "SELECT owner, repo, default_branch, head_sha, can_push, archived, fork \
             FROM remote_account_repos WHERE source = 'gh'",
        )
        .unwrap();
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let find = |owner: &str, repo: &str| -> &Row {
        rows.iter()
            .find(|r| r.0 == owner && r.1 == repo)
            .unwrap_or_else(|| panic!("{owner}/{repo}"))
    };
    // Each row carries the head of its repo's default branch.
    for (owner, repo, branch, head, _, _, _) in &rows {
        if repo == "empty-repo" {
            assert_eq!(head, &None);
            continue;
        }
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(
            head.as_deref(),
            Some(
                fake.gh
                    .head_sha(&format!("{owner}/{repo}"), "main")
                    .as_str()
            ),
            "{owner}/{repo}"
        );
    }
    let archived = find("danrfletcher", "archived-old");
    assert!(archived.5 && !archived.4, "archived, cannot push");
    assert!(find("danrfletcher", "repo-003").6, "a fork");
    assert!(!find("danrfletcher", "repo-050").6);
    assert!(find("danrfletcher", "repo-050").4, "its owner can push");
    let empty = find("danrfletcher", "empty-repo");
    assert_eq!(empty.3, None);
    let pushed: Option<String> = cache
        .connection()
        .query_row(
            "SELECT pushed_at FROM remote_account_repos WHERE source='gh' AND repo='repo-050'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(pushed.is_some());
    d.close();
}

#[test]
fn g1_an_empty_repo_is_an_empty_folder_and_an_archived_repo_is_listed() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let all = paths(&d, "gh");
    assert!(all.contains(&"danrfletcher/empty-repo".to_string()));
    assert!(!all
        .iter()
        .any(|p| p.starts_with("danrfletcher/empty-repo/")));
    let entries = d.entries("gh");
    let empty = entries
        .iter()
        .find(|e| e["rel_path"] == json!("danrfletcher/empty-repo"))
        .unwrap();
    assert_eq!(empty["kind"], json!("folder"), "{empty}");
    // It can be listed as a folder, and is empty.
    let listing = d.ok(
        "unit.list",
        json!({"source": "gh", "folder": "danrfletcher/empty-repo"}),
    );
    assert_eq!(listing["entries"], json!([]), "{listing}");
    // The owners are the folders of the root.
    let root = d.ok("unit.list", json!({"source": "gh", "folder": ""}));
    let names: Vec<&str> = root["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["rel_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["danrfletcher", "friend", "northcoders", "nueral-dev"]
    );
    assert!(all.contains(&"danrfletcher/archived-old/README.md".to_string()));
    d.close();
}

#[test]
fn g1_no_orgs_keeps_only_repos_the_login_owns_and_no_forks_drops_forks() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok(
        "source.add_github",
        json!({"name": "mine", "include_orgs": false}),
    );
    let listed = files(&d, "mine");
    // 158 + archived-old, not the empty repo (no file); no org, no friend.
    assert_eq!(listed.len(), 159);
    assert!(
        listed.iter().all(|p| p.starts_with("danrfletcher/")),
        "{listed:?}"
    );
    assert_eq!(d.source_row("mine").unwrap()["repo_count"], json!(160));
    assert_eq!(
        d.source_row("mine").unwrap()["scope"],
        json!("all repos · orgs off")
    );
    d.ok("source.unregister", json!({"name": "mine"}));

    // The friend's repo is a collaborator repo: it drops with the orgs, not
    // with the forks.
    fake.gh.set_fork("friend/shared-notes", true);
    d.ok(
        "source.add_github",
        json!({"name": "unforked", "include_forks": false}),
    );
    let listed = files(&d, "unforked");
    assert!(
        !listed.iter().any(|p| p.starts_with("friend/")),
        "a fork of a friend"
    );
    assert!(!listed.contains(&"danrfletcher/repo-003/README.md".to_string()));
    assert!(listed.contains(&"danrfletcher/repo-020/README.md".to_string()));
    assert!(listed.contains(&"northcoders/course-07/README.md".to_string()));
    // 208 files, 20 forks of the account and the friend's fork gone.
    assert_eq!(listed.len(), 208 - 20 - 1);
    assert_eq!(
        d.source_row("unforked").unwrap()["scope"],
        json!("all repos · forks off")
    );
    d.close();
}

#[test]
fn g1_listing_reads_four_repos_at_a_time_each_tree_at_its_listed_head() {
    let fake = account();
    fake.gh.set_tree_delay(Duration::from_millis(30));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let most = fake.gh.max_trees_in_flight();
    assert!(
        (2..=4).contains(&most),
        "never more than 4 tree reads at once, and in parallel: {most}"
    );

    // Every tree read is of a sha some repo was listed at.
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    let mut stmt = cache
        .connection()
        .prepare("SELECT head_sha FROM remote_account_repos WHERE source = 'gh' AND head_sha IS NOT NULL")
        .unwrap();
    let heads: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(heads.len(), 208);
    let reads = fake.tree_reads();
    assert!(reads.len() >= 208, "{}", reads.len());
    for read in &reads {
        assert!(
            heads.iter().any(|h| read.contains(h.as_str())),
            "a tree read not pinned to a listed head: {read}"
        );
    }
    // The account list is paged: 100 a page.
    let pages: Vec<String> = fake
        .gh
        .request_log()
        .matching("/user/repos")
        .iter()
        .map(|r| r.target())
        .collect();
    assert_eq!(pages.len(), 3, "{pages:?}");
    d.close();
}

#[test]
fn g1_the_add_reads_no_file_writes_nothing_and_leaves_no_byte_on_disk() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    assert!(
        fake.reads().is_empty(),
        "no blob, no contents: {:?}",
        fake.reads()
    );
    assert!(fake.non_get_requests().is_empty());
    assert!(files_under(&d.data_dir.join("remote")).is_empty());
    // Nor does the token appear in what the daemon answers or stores.
    let row = d.source_row("gh").unwrap().to_string();
    assert!(!row.contains(TOKEN));
    d.close();
}

// ---- repos that fail are skipped ---------------------------------------------

#[test]
fn a_repo_that_fails_403_404_451_or_cannot_be_completed_is_skipped_as_needs_attention() {
    let fake = account();
    fake.gh.fail_repo("northcoders/course-01", Some(403));
    fake.gh.fail_repo("northcoders/course-02", Some(404));
    fake.gh.fail_repo("northcoders/course-03", Some(451));
    fake.gh
        .put_file("nueral-dev/service-04", "main", "docs/a.md", b"# a\n");
    fake.gh.set_repo_unlistable("nueral-dev/service-04", true);
    let d = Daemon::start(&fake);
    let reply = d.ok("source.add_github", json!({"name": "gh"}));
    assert_eq!(reply["status"], json!("indexing"), "{reply}");
    assert_eq!(reply["repos"], json!(205), "{reply}");
    let skipped = reply["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 4, "{reply}");
    let by = |repo: &str| -> &Value {
        skipped
            .iter()
            .find(|s| s["repo"] == json!(repo))
            .unwrap_or_else(|| panic!("{repo} in {skipped:?}"))
    };
    for repo in [
        "northcoders/course-01",
        "northcoders/course-02",
        "northcoders/course-03",
        "nueral-dev/service-04",
    ] {
        assert_eq!(by(repo)["status"], json!("needs_attention"));
        assert!(!by(repo)["reason"].as_str().unwrap().is_empty(), "{repo}");
    }
    assert!(by("northcoders/course-01")["reason"]
        .as_str()
        .unwrap()
        .contains("403"));
    assert!(by("northcoders/course-01")["reason"]
        .as_str()
        .unwrap()
        .contains("SAML"));
    assert!(by("northcoders/course-02")["reason"]
        .as_str()
        .unwrap()
        .contains("404"));
    assert!(by("northcoders/course-03")["reason"]
        .as_str()
        .unwrap()
        .contains("451"));
    assert!(by("nueral-dev/service-04")["reason"]
        .as_str()
        .unwrap()
        .contains("too large"));

    // The others are listed; the skipped four have no files and no row.
    let listed = files(&d, "gh");
    assert_eq!(listed.len(), 204);
    assert!(listed.contains(&"northcoders/course-04/README.md".to_string()));
    assert!(!listed
        .iter()
        .any(|p| p.starts_with("northcoders/course-01/")));
    assert_eq!(count(&d, "remote_account_repos", "gh"), 205);
    assert_eq!(d.source_row("gh").unwrap()["repo_count"], json!(205));
    d.close();
}

#[test]
fn a_tree_github_cuts_short_is_skipped_but_one_that_can_be_walked_whole_is_listed() {
    let fake = account();
    // A recursive read is cut at 1 entry; the walk by directory completes
    // this repo (a README and a docs folder), so it is listed whole.
    fake.gh
        .put_file("friend/shared-notes", "main", "docs/a.md", b"# a\n");
    fake.gh.set_repo_tree_limit("friend/shared-notes", Some(1));
    let d = Daemon::start(&fake);
    let reply = d.ok("source.add_github", json!({"name": "gh"}));
    assert_eq!(reply["skipped"], json!([]), "{reply}");
    let listed = files(&d, "gh");
    assert!(listed.contains(&"friend/shared-notes/README.md".to_string()));
    assert!(listed.contains(&"friend/shared-notes/docs/a.md".to_string()));
    d.close();
}

// ---- rate limits -------------------------------------------------------------

#[test]
fn a_rate_limit_in_the_first_listing_waits_and_tries_again() {
    let fake = account();
    let d = Daemon::start(&fake);
    // The first two calls are refused with a one second wait each.
    fake.gh.rate_limit_requests(2, GithubLimit::RetryAfter429);
    let started = Instant::now();
    let reply = d.ok("source.add_github", json!({"name": "gh"}));
    assert!(started.elapsed() >= Duration::from_secs(1), "it waited");
    assert_eq!(reply["repos"], json!(209), "{reply}");
    assert_eq!(count(&d, "remote_account_repos", "gh"), 209);
    d.close();
}

#[test]
fn after_three_rate_limited_tries_the_add_fails_and_stores_nothing_and_says_nothing() {
    let fake = account();
    let d = Daemon::start(&fake);
    let mut watcher = d.connect();
    watcher.drain_graph_changed(QUIET);
    fake.gh.rate_limit_requests(3, GithubLimit::RetryAfter429);
    let reply = d.rpc("source.add_github", json!({"name": "gh"}));
    assert_eq!(reply["error"]["code"], json!(SOURCE_ERROR), "{reply}");
    assert_eq!(reason(&reply), Some("rate_limited"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("nothing was added"), "{message}");
    assert!(!message.contains(TOKEN));
    nothing_stored(&d);
    assert!(watcher.next_sources_changed(QUIET).is_none(), "no event");
    assert!(fake.tree_reads().is_empty());

    // The same call works once the limit has lifted, with the same name.
    let reply = d.ok("source.add_github", json!({"name": "gh"}));
    assert_eq!(reply["repos"], json!(209));
    d.close();
}

#[test]
fn a_rejected_token_fails_the_add_with_auth_required_and_stores_nothing() {
    let fake = account();
    let d = Daemon::start(&fake);
    fake.gh.revoke_token();
    let reply = d.rpc("source.add_github", json!({"name": "gh"}));
    assert_eq!(reason(&reply), Some("auth_required"), "{reply}");
    nothing_stored(&d);
    d.close();
}

#[test]
fn a_rejected_token_part_way_through_the_trees_fails_the_add_and_stores_nothing() {
    let fake = account();
    // Slow trees: the token is taken back while the repos are being read.
    fake.gh.set_tree_delay(Duration::from_millis(40));
    let d = Daemon::start(&fake);
    let revoker = {
        let fake = fake.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            while fake.tree_reads().len() < 10 && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(5));
            }
            fake.gh.revoke_token();
        })
    };
    let reply = d.rpc("source.add_github", json!({"name": "gh"}));
    revoker.join().unwrap();
    assert_eq!(reason(&reply), Some("auth_required"), "{reply}");
    nothing_stored(&d);
    d.close();
}

// ---- E5 ----------------------------------------------------------------------

#[test]
fn e5_a_second_whole_account_source_for_the_same_login_is_already_covered() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let mut watcher = d.connect();
    watcher.drain_graph_changed(QUIET);
    let before = fake.requests();
    let repo_pages_before = fake.gh.request_log().matching("/user/repos").len();
    let trees_before = fake.tree_reads().len();

    let reply = d.rpc("source.add_github", json!({"name": "gh2"}));
    assert_eq!(reply["error"]["code"], json!(SOURCE_ERROR), "{reply}");
    assert_eq!(reason(&reply), Some("already_covered"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("\"gh\""),
        "names the covering source: {message}"
    );
    assert!(message.contains("danrfletcher"), "{message}");
    // No listing call: the signed-in login (one request) is all it asked.
    assert_eq!(
        fake.gh.request_log().matching("/user/repos").len(),
        repo_pages_before
    );
    assert_eq!(fake.tree_reads().len(), trees_before);
    assert!(
        fake.requests() - before <= 1,
        "{}",
        fake.requests() - before
    );
    // Nothing stored, no event.
    assert!(d.source_row("gh2").is_none());
    assert_eq!(count(&d, "remote_source_options", "gh2"), 0);
    assert_eq!(count(&d, "remote_account_repos", "gh2"), 0);
    assert_eq!(total(&d, "remote_source_options"), 1);
    assert!(watcher.next_sources_changed(QUIET).is_none(), "no event");

    // Still refused with different switches, and for a login in another case.
    for params in [
        json!({"name": "gh3", "include_orgs": false}),
        json!({"name": "gh3", "include_forks": false, "include_orgs": false}),
    ] {
        let reply = d.rpc("source.add_github", params);
        assert_eq!(reason(&reply), Some("already_covered"), "{reply}");
    }
    fake.gh.set_login("DanRFletcher");
    let reply = d.rpc("source.add_github", json!({"name": "gh3"}));
    assert_eq!(reason(&reply), Some("already_covered"), "{reply}");

    // A single repo of the account is still a plain add.
    fake.gh.set_login("danrfletcher");
    d.ok(
        "source.add_github",
        json!({"name": "one", "repo": "danrfletcher/repo-050"}),
    );
    d.close();
}

#[test]
fn e5_after_the_login_changes_a_whole_account_add_is_allowed() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    fake.gh.set_login("friend");
    let reply = d.ok("source.add_github", json!({"name": "friends"}));
    assert_eq!(reply["status"], json!("indexing"));
    let options = Cache::open_read_only(&d.cache_path)
        .unwrap()
        .remote_source_options("friends")
        .unwrap()
        .unwrap();
    assert_eq!(options.account.as_deref(), Some("friend"));
    // With the orgs off the account `friend` owns exactly one repo.
    d.ok("source.unregister", json!({"name": "friends"}));
    let reply = d.ok(
        "source.add_github",
        json!({"name": "friends-own", "include_orgs": false}),
    );
    assert_eq!(reply["repos"], json!(1), "{reply}");
    assert_eq!(files(&d, "friends-own"), ["friend/shared-notes/README.md"]);
    d.close();
}

#[test]
fn e5_a_name_that_is_taken_is_refused_for_its_name_before_the_account_is_looked_at() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    // The first index makes requests of its own until it is done.
    d.wait_active("gh");
    let before = fake.requests();
    let reply = d.rpc("source.add_github", json!({"name": "GH"}));
    assert_eq!(reason(&reply), Some("name_taken"), "{reply}");
    assert_eq!(fake.requests(), before);
    d.close();
}

// ---- GP8 and removal ---------------------------------------------------------

#[test]
fn gp8_removing_the_source_clears_every_row_and_the_account_can_be_added_again_narrower() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.ok("source.unregister", json!({"name": "gh"}));
    nothing_stored(&d);
    assert_eq!(d.ok("source.list", json!({})), json!([]));

    let reply = d.ok(
        "source.add_github",
        json!({"name": "gh-own", "include_orgs": false, "include_forks": false}),
    );
    assert_eq!(reply["status"], json!("indexing"));
    let listed = files(&d, "gh-own");
    // 158 - 20 forks + archived-old; the empty repo has no file.
    assert_eq!(listed.len(), 139, "{listed:?}");
    assert!(listed.iter().all(|p| p.starts_with("danrfletcher/")));
    assert!(!listed.contains(&"danrfletcher/repo-003/README.md".to_string()));
    let row = d.source_row("gh-own").unwrap();
    assert_eq!(
        row["scope"],
        json!("all repos · forks off · orgs off"),
        "{row}"
    );
    assert_eq!(row["repo_count"], json!(140), "{row}");
    let options = Cache::open_read_only(&d.cache_path)
        .unwrap()
        .remote_source_options("gh-own")
        .unwrap()
        .unwrap();
    assert!(!options.include_orgs && !options.include_forks);
    d.close();
}

#[test]
fn removal_of_a_whole_account_source_leaves_other_sources_alone() {
    let fake = account();
    let d = Daemon::start(&fake);
    // The single source is added first: a repo a whole-account source
    // already covers is promoted out of it (PR-12), not kept beside it.
    d.ok(
        "source.add_github",
        json!({"name": "one", "repo": "danrfletcher/repo-050"}),
    );
    d.ok("source.add_github", json!({"name": "gh"}));
    d.ok("source.unregister", json!({"name": "gh"}));
    assert!(d.source_row("one").is_some());
    assert_eq!(count(&d, "remote_account_repos", "gh"), 0);
    assert_eq!(count(&d, "remote_items", "gh"), 0);
    d.close();
}

// ---- restart -----------------------------------------------------------------

#[test]
fn a_restart_keeps_a_finished_whole_account_source_listed_and_calls_no_one() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    // Once its first index is done a restart has nothing to read (an
    // index cut short is `remote_account_index.rs`'s restart rule).
    d.wait_active("gh");
    let listed = paths(&d, "gh");
    let kept = d.close_keeping_data();

    let before = fake.requests();
    let d2 = Daemon::restart(&fake, kept.path());
    // Let a background start (there is none) show itself.
    std::thread::sleep(QUIET);
    let row = d2.source_row("gh").expect("still registered");
    assert_eq!(row["status"], json!("active"), "{row}");
    assert_eq!(row["repo_count"], json!(209));
    assert_eq!(paths(&d2, "gh"), listed);
    assert_eq!(
        fake.requests(),
        before,
        "no call for a whole-account source"
    );
    d2.close();
}
