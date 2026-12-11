//! PR-15 fence regression checks for what Tephra now writes to a remote
//! source, asserted from the fake servers' request logs and the clone:
//!
//! - F2: nothing is deleted, moved or renamed on GitHub or Drive. Drive's
//!   only write is a `replace_media` upload (`PATCH /upload/.../files/<id>`,
//!   `uploadType=media`, no `addParents`/`removeParents`); GitHub's only
//!   writes are the git-data calls of one commit and a `PATCH` of the tracked
//!   branch's ref.
//! - F3: no forced ref update (the branch's history only grows, each commit on
//!   the one before), and the clone's `HEAD`, index, working tree and reflog
//!   are untouched by a block ID; Dan's own commits and edits stay his.
//! - F6: a native Google Doc is neither downloaded nor edited: no request
//!   names it, and no Docs API call is made.
//! - F12: a block ID reads through the API and drops the bytes: an uncached
//!   file stays `remote` and the cache holds no more bytes than before.
//! - The same for a WHOLE-ACCOUNT GitHub source (PR-6): every write is a
//!   git-data call or a ref PATCH of the repo the file is in, history only
//!   grows in each repo, a repo the account may not write to gets no write
//!   request at all, and no `.git` appears.
//! - F9: the test tokens are in no RPC answer, refusal, file of the data
//!   directory (`cache.db` included).
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod github_fix_rig;
mod remote_support;

use std::collections::BTreeMap;
use std::path::Path;

use github_fix_rig::*;
use remote_support::{cache_status, item_rows, DriveDaemon, MemStore, Tuning, GOOGLE_TOKEN, TOKEN};
use serde_json::{json, Value};
use tephra_remote::credentials::CredentialStore;
use tephra_remote::testing::LoggedRequest;

// ---------------------------------------------------------------------------
// Shared checks
// ---------------------------------------------------------------------------

/// Every file under `dir` that holds `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                if bytes.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                    found.push(p.display().to_string());
                }
            }
        }
    }
    found
}

fn no_token_in(replies: &[Value], token: &str, data_dir: &Path) {
    for r in replies {
        assert!(!r.to_string().contains(token), "the token is in {r}");
    }
    let holders = files_holding(data_dir, token);
    assert!(holders.is_empty(), "the token is on disk in {holders:?}");
}

// ---------------------------------------------------------------------------
// GitHub
// ---------------------------------------------------------------------------

const PARA: &str = "# Notes\n\nFirst paragraph.\n\nSecond one.\n";
const CODE: &str = "// lib\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
const LFS: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

fn gh_fixture(fake: &remote_support::Fake) {
    fake.gh.put_files(
        REPO,
        "main",
        [
            ("notes/para.md".to_string(), PARA.as_bytes()),
            ("src/lib.rs".to_string(), CODE.as_bytes()),
            ("model.md".to_string(), LFS.as_bytes()),
        ],
    );
    fake.gh.put_executable(
        REPO,
        "main",
        "tools/run.md",
        b"#!/bin/sh\n\nRun it. [[@github-atlas:docs/setup.md]]\n",
    );
    fake.gh
        .put_symlink(REPO, "main", "latest.md", "notes/para.md");
}

fn unit(path: &str) -> String {
    format!("@{SRC}:{path}")
}

fn ensure(rig: &Rig, path: &str, line: u64) -> Value {
    rig.d
        .rpc("block.ensure_id", json!({"unit": unit(path), "line": line}))
}

/// Everything about the clone a block ID must not touch.
fn clone_snapshot(rig: &Rig) -> Vec<String> {
    let dir = rig.clone_dir();
    let mut worktree = BTreeMap::new();
    let mut stack = vec![dir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                worktree.insert(
                    p.strip_prefix(&dir).unwrap().display().to_string(),
                    std::fs::read(&p).unwrap(),
                );
            }
        }
    }
    vec![
        rig.dan(&["rev-parse", "HEAD"]),
        rig.dan(&["write-tree"]),
        rig.dan(&["ls-files", "-s"]),
        rig.dan(&["status", "--porcelain"]),
        rig.dan(&["reflog", "show", "--format=%gs", "HEAD"]),
        rig.dan(&["count-objects", "-v"]),
        format!("{worktree:?}"),
    ]
}

fn gh_writes(rig: &Rig) -> Vec<LoggedRequest> {
    rig.fake
        .gh
        .request_log()
        .all()
        .into_iter()
        .filter(|r| r.method != "GET")
        .collect()
}

#[test]
fn f2_f3_f12_f9_a_run_of_github_block_ids_only_commits_and_leaves_the_clone_alone() {
    let rig = Rig::start_with(gh_fixture);
    // Dan's own work in the clone: a commit nobody has pushed, and an edit.
    write(&rig.clone_dir(), "mine.md", b"Dan's own\n");
    rig.dan(&["add", "mine.md"]);
    rig.dan(&["commit", "-m", "dan: mine"]);
    write(&rig.clone_dir(), "scratch.md", b"not saved to git\n");

    let clone_before = clone_snapshot(&rig);
    let commits_before = rig.commits();
    let cache_bytes = cache_status(&rig.d)["bytes"].clone();
    let states_before: Vec<(String, String)> = item_rows(&rig.d.cache_path, SRC)
        .into_iter()
        .map(|r| (r.path, r.state))
        .collect();
    rig.fake.gh.request_log().clear();

    let mut replies = Vec::new();
    // The writes.
    for (path, line) in [
        ("notes/para.md", 3u64),
        ("notes/para.md", 5),
        ("src/lib.rs", 2),
    ] {
        let r = ensure(&rig, path, line);
        assert!(r.get("error").is_none(), "{path}:{line}: {r}");
        replies.push(r);
    }
    // And a run of refusals.
    for (path, line) in [("notes/para.md", 1u64), ("model.md", 1), ("latest.md", 1)] {
        let r = ensure(&rig, path, line);
        assert!(
            r["error"]["message"].is_string() || r["result"]["id"].is_null(),
            "{path}:{line}: {r}"
        );
        replies.push(r);
    }
    rig.fake.gh.fail_next_writes(1, 401);
    replies.push(ensure(&rig, "README.md", 3));
    rig.store
        .set(
            tephra_remote::credentials::Provider::Github,
            &tephra_remote::credentials::Secret::new("ghp_SECOND_sentinel_token".to_string()),
        )
        .unwrap();
    replies.push(ensure(&rig, "tools/run.md", 3));

    // F2: only git-data writes and one ref PATCH per commit; no delete.
    let writes = gh_writes(&rig);
    assert!(!writes.is_empty());
    let git_data = format!("/repos/{REPO}/git/");
    let mut commits_made = 0;
    for w in &writes {
        assert!(
            w.method == "POST" || w.method == "PATCH",
            "a {} {}",
            w.method,
            w.path
        );
        assert!(
            w.path.starts_with(&format!("/repos/{REPO}/git/")),
            "{} {}",
            w.method,
            w.path
        );
        match w.method.as_str() {
            "POST" => assert!(
                ["blobs", "trees", "commits"]
                    .iter()
                    .any(|k| w.path == format!("{git_data}{k}")),
                "POST {}",
                w.path
            ),
            _ => {
                assert_eq!(w.path, format!("{git_data}refs/heads/main"));
                commits_made += 1;
            }
        }
    }
    let now = rig.commits();
    assert_eq!(now.len(), commits_before.len() + commits_made);

    // F3: the history only grew, each commit on the one before it (nothing
    // was rewritten, so nothing was forced).
    assert_eq!(&now[..commits_before.len()], &commits_before[..]);
    for pair in now.windows(2) {
        assert_eq!(pair[1].parent.as_deref(), Some(pair[0].sha.as_str()));
    }
    // Each commit changed exactly the one file it was for.
    let changed: Vec<Vec<String>> = now[commits_before.len()..]
        .iter()
        .map(|c| c.changed.clone())
        .collect();
    assert_eq!(
        changed,
        vec![
            vec!["notes/para.md".to_string()],
            vec!["notes/para.md".to_string()],
            vec!["src/lib.rs".to_string()],
            // After the 401 the user signed in again, and the retry works.
            vec!["tools/run.md".to_string()],
        ],
        "{replies:?}"
    );
    // The clone is exactly as it was, and Dan's things never went up.
    assert_eq!(clone_snapshot(&rig), clone_before);
    assert!(rig.fake.gh.file(REPO, "main", "mine.md").is_none());
    assert!(rig.fake.gh.file(REPO, "main", "scratch.md").is_none());
    assert!(now.iter().all(|c| !c.message.contains("dan:")));
    // Modes and the symlink are as they were.
    let modes = rig.fake.gh.modes(REPO, "main");
    assert_eq!(
        modes.get("tools/run.md").map(String::as_str),
        Some("100755")
    );
    assert_eq!(modes.get("latest.md").map(String::as_str), Some("120000"));

    // F12: nothing was kept, and no file became cached.
    assert_eq!(cache_status(&rig.d)["bytes"], cache_bytes);
    let states_after: Vec<(String, String)> = item_rows(&rig.d.cache_path, SRC)
        .into_iter()
        .map(|r| (r.path, r.state))
        .collect();
    assert_eq!(states_after, states_before);

    // F9.
    no_token_in(&replies, TOKEN, &rig.d.data_dir);
    no_token_in(&replies, "ghp_SECOND_sentinel_token", &rig.d.data_dir);
}

#[test]
fn f2_f3_a_github_rename_fix_after_block_ids_is_still_only_modifications() {
    let rig = Rig::start_with(gh_fixture);
    let r = ensure(&rig, "notes/para.md", 3);
    assert!(r.get("error").is_none(), "{r}");
    let before: BTreeMap<String, String> = rig.fake.gh.modes(REPO, "main").into_iter().collect();
    rig.fake.gh.request_log().clear();
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_fix("applied");
    let after: BTreeMap<String, String> = rig.fake.gh.modes(REPO, "main").into_iter().collect();
    // Dan's rename moved one path; Tephra's commit moved none.
    let fix = rig.commits().pop().unwrap();
    assert_eq!(fix.message, message(OLD, NEW));
    assert!(fix.changed.iter().all(|p| p != OLD && p != NEW), "{fix:?}");
    assert_eq!(before.len(), after.len());
    for w in gh_writes(&rig) {
        assert!(
            w.method == "POST" || w.method == "PATCH",
            "{} {}",
            w.method,
            w.path
        );
    }
}

// ---------------------------------------------------------------------------
// Drive
// ---------------------------------------------------------------------------

#[test]
fn f2_f3_a_whole_account_run_of_block_ids_and_a_rename_fix_only_commits_to_writable_repos() {
    use account_rw_rig::{Acct, ALPHA, BETA, COURSE, NEW, OLD};
    let a = Acct::start_with(|gh| gh.set_archived(COURSE, true));
    let before: BTreeMap<String, Vec<_>> = [ALPHA, BETA, COURSE]
        .into_iter()
        .map(|r| (r.to_string(), a.commits(r)))
        .collect();
    a.fake.gh.request_log().clear();

    let mut replies = Vec::new();
    replies.push(a.ensure(&format!("{ALPHA}/docs/guide.md"), 3));
    replies.push(a.ensure(&format!("{BETA}/docs/guide.md"), 3));
    replies.push(a.ensure(&format!("{COURSE}/docs/guide.md"), 3)); // read-only
    assert!(replies[0].get("error").is_none() && replies[1].get("error").is_none());
    assert!(replies[2].get("error").is_some(), "{}", replies[2]);
    a.fake.gh.rename_files(ALPHA, "main", &[(OLD, NEW)]);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.wait_for("both fixed", || {
        (a.fix_commits(ALPHA).len() == 1 && a.fix_commits(BETA).len() == 1).then_some(())
    });

    // F2: only git-data POSTs and ref PATCHes, each of a writable repo.
    let writes: Vec<LoggedRequest> = a
        .fake
        .gh
        .request_log()
        .all()
        .into_iter()
        .filter(|r| r.method != "GET")
        .collect();
    assert!(!writes.is_empty());
    for w in &writes {
        assert!(
            w.method == "POST" || w.method == "PATCH",
            "{} {}",
            w.method,
            w.path
        );
        let repo = [ALPHA, BETA]
            .into_iter()
            .find(|r| w.path.starts_with(&format!("/repos/{r}/git/")))
            .unwrap_or_else(|| panic!("a write outside a writable repo: {} {}", w.method, w.path));
        let tail = &w.path[format!("/repos/{repo}/git/").len()..];
        match w.method.as_str() {
            "POST" => assert!(["blobs", "trees", "commits"].contains(&tail), "{tail}"),
            _ => assert_eq!(tail, "refs/heads/main"),
        }
    }
    // The archived repo got no write of any kind, and is as it was.
    assert_eq!(a.writes_to(COURSE), 0, "{:?}", a.writes());
    assert_eq!(a.commits(COURSE), before[COURSE]);
    // F3: in each repo the history only grew, each commit on the one before.
    for repo in [ALPHA, BETA] {
        let now = a.commits(repo);
        assert_eq!(&now[..before[repo].len()], &before[repo][..], "{repo}");
        for pair in now.windows(2) {
            assert_eq!(
                pair[1].parent.as_deref(),
                Some(pair[0].sha.as_str()),
                "{repo}"
            );
        }
    }
    // Nothing was kept (F12), no clone (F3), and no token anywhere (F9).
    assert!(a.cached_files().is_empty(), "{:?}", a.cached_files());
    assert!(!a.source_dir().join("clone").join(".git").exists());
    no_token_in(&replies, TOKEN, &a.d.data_dir);
    a.d.close();
}

fn drive(f: &tephra_remote::testing::FakeDrive) {
    f.add_folder("fld", "Atlas", None);
    f.add_file(
        "s1",
        "Setup.md",
        "text/markdown",
        Some("fld"),
        b"# Setup\n\nSteps.\n",
    );
    f.add_file(
        "r1",
        "README.md",
        "text/markdown",
        Some("fld"),
        b"# Atlas\n\nInstall: [[@gdrive:Setup.md]]\n\nSecond paragraph.\n",
    );
    f.add_file(
        "n1",
        "Notes.md",
        "text/markdown",
        Some("fld"),
        b"# Notes\n\nFirst paragraph.\n",
    );
    f.add_doc(
        "d1",
        "Doc",
        Some("fld"),
        "# Doc\n\nSee [[@gdrive:Setup.md]].\n",
    );
}

fn drive_writes(dd: &DriveDaemon) -> Vec<LoggedRequest> {
    dd.drive
        .request_log()
        .all()
        .into_iter()
        .filter(|r| r.method != "GET")
        .collect()
}

#[test]
fn f2_f6_f12_f9_a_run_of_drive_block_ids_and_a_link_fix_only_replaces_media() {
    let dd = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        drive,
    );
    dd.add_active("gdrive", "fld");
    let cache_bytes = cache_status(&dd.d)["bytes"].clone();
    let states_before: Vec<(String, String)> = item_rows(&dd.d.cache_path, "gdrive")
        .into_iter()
        .map(|r| (r.path, r.state))
        .collect();
    let doc_revision = dd.drive.head_revision("d1");
    dd.drive.request_log().clear();

    let ensure = |path: &str, line: u64| {
        dd.d.rpc(
            "block.ensure_id",
            json!({"unit": format!("@gdrive:{path}"), "line": line}),
        )
    };
    // Block IDs: a write, a repeat, a refusal, and the native Doc.
    let replies = vec![
        ensure("Notes.md", 3),
        ensure("Notes.md", 3),
        ensure("Notes.md", 1),
        ensure("Doc.md", 3),
        ensure("Doc", 3),
    ];
    assert!(replies[0].get("error").is_none(), "{:?}", replies[0]);
    assert_eq!(replies[1]["result"]["created"], json!(false));
    assert!(replies[2]["error"]["message"].is_string() || replies[2]["result"]["id"].is_null());
    assert!(
        replies[3]["error"]["message"].is_string(),
        "{:?}",
        replies[3]
    );

    // Then a rename, and the link fix it starts.
    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    dd.d.wait_for("the link fix", || {
        dd.d.ok("fix.list", json!({}))
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["status"] == json!("applied") || f["status"] == json!("partial"))
            .then_some(())
    });
    dd.poll();

    // F2: every write is an upload of media to a file's own id, and the
    // fake saw no delete, no create, no metadata change.
    let writes = drive_writes(&dd);
    assert!(!writes.is_empty());
    let mut uploaded = Vec::new();
    for w in &writes {
        assert_eq!(w.method, "PATCH", "{} {}", w.method, w.path);
        let id = w
            .path
            .strip_prefix("/upload/drive/v3/files/")
            .unwrap_or_else(|| panic!("a write to {}", w.path));
        let query = w.query.clone().unwrap_or_default();
        assert!(query.contains("uploadType=media"), "{}?{query}", w.path);
        // The parameters, not the `fields` list, name what the call sets.
        let keys: Vec<&str> = query
            .split('&')
            .map(|kv| kv.split('=').next().unwrap_or(""))
            .collect();
        for bad in ["addParents", "removeParents", "name", "trashed", "parents"] {
            assert!(!keys.contains(&bad), "{}?{query}", w.path);
        }
        uploaded.push(id.to_string());
    }
    uploaded.sort();
    // Notes.md once; README.md once, for its link.
    assert_eq!(uploaded, vec!["n1".to_string(), "r1".to_string()]);
    // The renamed file and the folder are as they were.
    assert_eq!(dd.drive.upload_count("s1"), 0);
    assert_eq!(dd.drive.content("s1"), b"# Setup\n\nSteps.\n");

    // F6: the native Doc is only READ here (its export and its structure,
    // since PR-16): nothing was written to it, through Drive or through the
    // Docs API, and it was never downloaded as a file.
    let log = dd.drive.request_log().all();
    assert!(
        log.iter()
            .filter(|r| r.path.contains("/files/d1") || r.path.contains("/documents"))
            .all(|r| r.method == "GET"),
        "{:?}",
        log.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
    );
    assert!(log.iter().all(|r| !(r.path.contains("/files/d1")
        && r.query.as_deref().unwrap_or("").contains("alt=media"))));
    assert_eq!(dd.drive.head_revision("d1"), doc_revision);
    assert_eq!(dd.drive.upload_count("d1"), 0);

    // F12: nothing is kept for an uncached file.
    assert_eq!(cache_status(&dd.d)["bytes"], cache_bytes);
    let states_after: Vec<(String, String)> = item_rows(&dd.d.cache_path, "gdrive")
        .into_iter()
        .map(|r| (r.path, r.state))
        .filter(|(p, _)| p != "Install.md" && p != "Setup.md")
        .collect();
    let states_before: Vec<(String, String)> = states_before
        .into_iter()
        .filter(|(p, _)| p != "Install.md" && p != "Setup.md")
        .collect();
    assert_eq!(states_after, states_before);

    // F9.
    no_token_in(&replies, GOOGLE_TOKEN, &dd.d.data_dir);
}
