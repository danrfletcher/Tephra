//! PR-14 fence regression checks (F2, F3, F12) for the fix that rewrites
//! links on GitHub:
//!
//! - F2: Tephra never deletes, moves or renames a remote file. The fix
//!   commit's tree diff holds only modifications to the files that link, with
//!   their modes as they were, and the renamed file is not touched.
//! - F3: no force-push, rebase or merge in the clone (the one entry that
//!   moves the branch is a fast-forward), and Tephra never commits or pushes
//!   Dan's edits.
//! - F12: the fix reads linking files through the API and drops the bytes
//!   again: no file becomes `cached` because of it, and the clone's `.git`
//!   gains no object of its own.
#![allow(dead_code)]

mod fixtures;
mod github_fix_rig;
mod remote_support;

use std::collections::{BTreeMap, BTreeSet};

use github_fix_rig::*;
use remote_support::Fake;
use serde_json::json;

/// What the fake's branch holds: every path with its mode and blob sha.
type Tree = BTreeMap<String, (String, String)>;

fn tree(rig: &Rig) -> Tree {
    let modes = rig.fake.gh.modes(REPO, "main");
    modes
        .into_iter()
        .map(|(path, mode)| {
            let bytes = rig.fake.gh.file(REPO, "main", &path).unwrap();
            let sha = tephra_remote::testing::FakeGithub::blob_sha(&bytes);
            (path, (mode, sha))
        })
        .collect()
}

const RUN: &str = "tools/run.md";

fn fixture(fake: &Fake) {
    // A linking file that is executable, and a symlink: neither may change
    // in anything but the link text of the first.
    fake.gh.put_executable(
        REPO,
        "main",
        RUN,
        b"#!/bin/sh\n[[@github-atlas:docs/setup.md]]\n",
    );
    fake.gh.put_symlink(REPO, "main", "latest.md", "README.md");
}

/// Waits until the executable file's link is in the graph, as the others are.
fn links_of_run_seen(rig: &Rig) {
    rig.d.ok_when(
        "graph.get_forward_links",
        json!({ "id": format!("@{SRC}:{RUN}") }),
        |r| r.as_array().is_some_and(|a| !a.is_empty()),
    );
}

#[test]
fn f2_the_fix_commit_only_modifies_the_files_that_link_and_nothing_else() {
    let rig = Rig::start_with(fixture);
    links_of_run_seen(&rig);
    rig.mirror("fixture");
    rig.sync();

    rig.dan_renames(&[(OLD, NEW)]);
    let before = tree(&rig);
    let before_commits = rig.commits().len();
    rig.sync();
    rig.wait_fix("applied");
    let after = tree(&rig);

    // One commit, on the tip Dan's rename made.
    let commits = rig.commits();
    assert_eq!(commits.len(), before_commits + 1);
    let fix = commits.last().unwrap();
    assert_eq!(fix.message, message(OLD, NEW));
    assert_eq!(
        fix.parent.as_deref(),
        Some(commits[before_commits - 1].sha.as_str())
    );

    // The tree diff: the same paths (nothing added, deleted, moved or
    // renamed), the same modes, and a new blob only for a linking file.
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>(),
        "no path appears or goes"
    );
    let changed: BTreeSet<&str> = before
        .iter()
        .filter(|(path, was)| after[*path] != **was)
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(
        changed,
        BTreeSet::from(["README.md", "notes/other.md", RUN]),
        "only the files that link are modified"
    );
    for (path, (mode, _)) in &before {
        assert_eq!(&after[path].0, mode, "the mode of {path} is as it was");
    }
    assert_eq!(after[RUN].0, "100755");
    assert_eq!(after["latest.md"].0, "120000");
    // The renamed file itself, and the file that is not a text file, are the
    // very blobs they were.
    assert_eq!(after[NEW], before[NEW]);
    assert_eq!(after["latest.md"], before["latest.md"]);
    // What the commit says it changed is the same list.
    let mut said = fix.changed.clone();
    said.sort();
    assert_eq!(said, vec!["README.md", "notes/other.md", RUN]);
    // The executable file kept its first line and its bit; only the link moved.
    assert_eq!(
        rig.file(RUN),
        "#!/bin/sh\n[[@github-atlas:docs/install.md]]\n"
    );
}

/// The reflog subjects of the clone's HEAD and branch, oldest first.
fn reflog(rig: &Rig) -> Vec<String> {
    let out = rig.dan(&["reflog", "show", "--format=%gs", "HEAD"]);
    out.lines().rev().map(str::to_string).collect()
}

fn assert_only_fetch_and_fast_forward(entries: &[String]) {
    for e in entries {
        let low = e.to_lowercase();
        for bad in [
            "rebase",
            "forced",
            "reset",
            "cherry-pick",
            "revert",
            "pull",
            "commit (merge)",
        ] {
            assert!(!low.contains(bad), "the reflog has `{e}`");
        }
        if low.contains("merge") {
            assert!(
                low.contains("fast-forward"),
                "a merge that is not a fast-forward: `{e}`"
            );
        }
    }
}

#[test]
fn f3_a_clean_clone_only_fast_forwards_and_the_reflog_has_no_rebase_merge_or_force() {
    let rig = Rig::start();
    let before = reflog(&rig);
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_fix("applied");
    rig.mirror_tephra_commit();
    rig.sync();
    let after = reflog(&rig);
    assert!(after.len() > before.len(), "the clone moved");
    assert_only_fetch_and_fast_forward(&after);
    // Its branch is Tephra's commit, on Dan's rename, as the origin has it.
    assert_eq!(
        rig.dan(&["log", "-1", "--format=%s"]).trim(),
        message(OLD, NEW)
    );
    assert_eq!(
        rig.dan(&["rev-parse", "HEAD"]),
        git(rig.origin.path(), &["rev-parse", "main"])
    );
    assert_eq!(rig.dan(&["status", "--porcelain"]).trim(), "");
}

#[test]
fn f3_dans_edits_and_commits_are_never_committed_or_pushed_by_the_fix() {
    let rig = Rig::start();
    // An unpushed commit of Dan's on a file that does NOT link, so that the
    // fix is made; and an uncommitted edit on another that does not link.
    write(&rig.clone_dir(), "mine.md", b"Dan's own\n");
    rig.dan(&["add", "mine.md"]);
    rig.dan(&["commit", "-m", "dan: mine"]);
    write(&rig.clone_dir(), "scratch.md", b"not saved to git\n");
    let head = rig.dan(&["rev-parse", "HEAD"]);
    let log_before = rig.dan(&["reflog", "show", "--format=%gs", "HEAD"]);

    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_fix("applied");
    rig.mirror_tephra_commit();
    rig.sync();

    // HEAD, the log and the files are Dan's, exactly.
    assert_eq!(rig.dan(&["rev-parse", "HEAD"]), head);
    assert_eq!(
        rig.dan(&["reflog", "show", "--format=%gs", "HEAD"]),
        log_before
    );
    assert_eq!(
        std::fs::read(rig.clone_dir().join("scratch.md")).unwrap(),
        b"not saved to git\n"
    );
    assert!(rig.dan(&["status", "--porcelain"]).contains("scratch.md"));
    assert_only_fetch_and_fast_forward(&reflog(&rig));
    // Nothing of Dan's reached GitHub: not in the fake, not in the origin.
    assert!(rig.fake.gh.file(REPO, "main", "mine.md").is_none());
    assert!(rig.fake.gh.file(REPO, "main", "scratch.md").is_none());
    assert!(rig
        .commits()
        .iter()
        .all(|c| !c.message.contains("dan:") && !c.changed.iter().any(|p| p == "mine.md")));
    let origin_subjects = git(rig.origin.path(), &["log", "--format=%s", "main"]);
    assert!(!origin_subjects.contains("dan: mine"), "{origin_subjects}");
    // And the clone is behind by the fix commit, as the user is told.
    let row = rig.row();
    assert_eq!(row["behind"], json!(2), "Dan's rename and the fix");
    assert_eq!(row["fix_behind"], json!(1), "one of them is Tephra's");
    assert!(row["not_pushed"].as_u64().unwrap_or(0) >= 1);
}

fn files_under(dir: &std::path::Path, skip: &std::path::Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.starts_with(skip) {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out
}

#[test]
fn f12_a_fix_leaves_no_bytes_behind_and_no_file_becomes_cached() {
    let rig = Rig::start();
    let source_dir = rig.d.data_dir.join("remote").join(SRC);
    let states = |rig: &Rig| -> BTreeMap<String, String> {
        rig.d
            .entries(SRC)
            .into_iter()
            .filter_map(|e| {
                Some((
                    e["path"].as_str()?.to_string(),
                    e["state"].as_str().unwrap_or("").to_string(),
                ))
            })
            .collect()
    };
    let states_before = states(&rig);
    let files_before = files_under(&rig.d.data_dir, &rig.clone_dir());

    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_fix("applied");

    // What the fix read is not kept: no file outside the clone is new.
    assert_eq!(files_under(&rig.d.data_dir, &rig.clone_dir()), files_before);
    assert!(source_dir.join("clone").is_dir());

    // The index says what it said: the fix made no file `cached` (the
    // rename of one file changes that one item's path, and nothing else).
    let states_after = states(&rig);
    for (path, state) in &states_after {
        if let Some(was) = states_before.get(path) {
            assert_eq!(state, was, "{path} changed state");
        }
    }

    // The clone's `.git` holds objects of its own only: nothing is
    // unreachable, so the fix put no blob there.
    let all = rig.dan(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectname)",
    ]);
    let reachable = rig.dan(&["rev-list", "--objects", "--all"]);
    let reachable: BTreeSet<&str> = reachable
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    for object in all.lines() {
        assert!(
            reachable.contains(object.trim()),
            "an unreachable object {object}"
        );
    }
    assert!(rig.dan(&["count-objects", "-v"]).contains("garbage: 0"));
}
