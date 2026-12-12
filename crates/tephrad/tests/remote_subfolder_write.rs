//! tephra-3 PR-10 (E8): a source that is a FOLDER of a repo writes and
//! clone-syncs under its own rules.
//!
//! - Its paths are the folder's: `block.ensure_id` on `api/x.md` sends ONE
//!   commit that edits `docs/api/x.md`, and a link fix maps the same way.
//! - It has no clone slot: a pass over it, even with a real `.git` in the
//!   directory where a clone would be, makes no git call (a recording
//!   stand-in for git proves it) and leaves the status and the items alone.
//! - The right to push is read before the write, as for any promoted repo.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use std::path::{Path, PathBuf};
use std::process::Command;

use account_rw_rig::*;
use serde_json::json;

const CHILD: &str = "alpha-docs";
const FOLDER: &str = "danrfletcher/alpha/docs";
const X: &str = "api/x.md";
const X_BYTES: &[u8] = b"# X\n\nThe api.\n\nA line.\n";

/// A recording stand-in for `git`: it logs its arguments and runs the real one.
fn recording_git(dir: &Path) -> (&'static str, PathBuf) {
    let real = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let log = dir.join("git-calls.log");
    let script = dir.join("git-wrapper.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (
        Box::leak(script.display().to_string().into_boxed_str()),
        log,
    )
}

fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn start(git: Option<&'static str>) -> Acct {
    let a = Acct::start_with_git(
        |gh| {
            gh.put_file(ALPHA, "main", "docs/api/x.md", X_BYTES);
            gh.put_file(ALPHA, "main", "docs-old/y.md", b"# Y\n");
        },
        git,
    );
    let reply = a.d.rpc(
        "source.promote",
        json!({"name": CHILD, "source": SRC, "folder": FOLDER}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    a
}

fn child_unit(path: &str) -> String {
    format!("@{CHILD}:{path}")
}

fn rows(a: &Acct) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_items(CHILD)
        .unwrap()
        .into_iter()
        .map(|r| (r.path, format!("{:?}", r.state)))
        .collect();
    v.sort();
    v
}

#[test]
fn ensure_id_on_a_file_of_the_folder_edits_the_file_in_the_repo() {
    let a = start(None);
    let tip = a.fake.gh.head_sha(ALPHA, "main");
    let before = a.commits(ALPHA).len();
    let writes = a.writes();
    let reply =
        a.d.rpc("block.ensure_id", json!({"unit": child_unit(X), "line": 3}));
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["result"]["id"].as_str().expect("an id").to_string();

    let commits = a.commits(ALPHA);
    assert_eq!(commits.len(), before + 1, "one commit");
    let commit = commits.last().unwrap();
    assert_eq!(commit.parent.as_deref(), Some(tip.as_str()), "on the tip");
    assert_eq!(commit.changed, vec!["docs/api/x.md"], "{commit:?}");
    assert!(a.file(ALPHA, "docs/api/x.md").contains(&format!("^{id}")));
    // Not a file outside the folder, and nothing but the one commit.
    assert!(!a.file(ALPHA, "README.md").contains(&format!("^{id}")));
    assert!(
        a.fake.gh.file(ALPHA, "main", X).is_none(),
        "no stripped path"
    );
    // The requests of the write are the four of one commit, all to alpha.
    let sent: Vec<String> = a.writes().into_iter().skip(writes.len()).collect();
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(
        sent.iter()
            .all(|w| w.contains("/repos/danrfletcher/alpha/")),
        "{sent:?}"
    );
    assert_eq!(sent.iter().filter(|w| w.starts_with("PATCH ")).count(), 1);
    a.assert_no_token();
    a.d.close();
}

#[test]
fn a_path_that_could_leave_the_folder_is_refused_before_any_request() {
    let a = start(None);
    let before = (a.fake.requests(), a.writes(), a.commits(ALPHA).len());
    for bad in ["../README.md", "api/../../README.md", "/README.md"] {
        let reply = a.d.rpc(
            "block.ensure_id",
            json!({"unit": child_unit(bad), "line": 1}),
        );
        assert!(reply.get("error").is_some(), "{bad}: {reply}");
    }
    assert_eq!(a.writes(), before.1, "nothing was written");
    assert_eq!(a.commits(ALPHA).len(), before.2);
    a.d.close();
}

#[test]
fn a_rename_in_the_folder_fixes_the_links_at_their_place_in_the_repo() {
    let a = start(None);
    // `docs/links.md` links the setup page; the promote wrote it as a link
    // inside the child. The page is renamed on GitHub.
    let old = a.file(ALPHA, "docs/links.md");
    a.fake
        .gh
        .rename_files(ALPHA, "main", &[("docs/setup.md", "docs/install.md")]);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    // The message names the paths as the child has them (PR-9's promote
    // commit also starts "Tephra: update links").
    let want = message("setup.md", "install.md");
    let renamed = || -> Vec<_> {
        a.fix_commits(ALPHA)
            .into_iter()
            .filter(|c| c.message == want)
            .collect()
    };
    a.d.wait_for("the link is fixed", || (renamed().len() == 1).then_some(()));
    a.sync();
    let commits = renamed();
    assert_eq!(commits.len(), 1, "{commits:?}");
    // The file is where the repo has it, never at the child's own path.
    assert_eq!(
        commits[0].changed,
        vec!["docs/links.md"],
        "{:?}",
        commits[0]
    );
    let new = a.file(ALPHA, "docs/links.md");
    assert_ne!(old, new);
    assert!(new.contains("[[install]]"), "{new}");
    assert!(!new.contains("[[setup]]"), "{new}");
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    a.assert_no_token();
    a.d.close();
}

#[test]
fn a_pass_over_the_folder_makes_no_git_call_even_with_a_real_git_dir() {
    let tools = tempfile::tempdir().unwrap();
    let (program, log) = recording_git(tools.path());
    let a = start(Some(program));

    // A real repository where a clone of the child would be.
    let clone = a.d.data_dir.join("remote").join(CHILD).join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=Dan", "-c", "user.email=dan@example.com"])
            .args(args)
            .current_dir(&clone)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
    };
    git(&["init", "-b", "main", "."]);
    std::fs::write(clone.join("note.md"), b"# Note\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "first"]);

    let row = a.d.source_row(CHILD).unwrap();
    let items = rows(&a);
    let seen = calls(&log).len();

    // The pass of a poll runs after it, in the same task: once the CHILD has
    // been polled again, the pass of the poll before it is done.
    let scanned = |a: &Acct| a.d.source_row(CHILD).unwrap()["last_scanned_at"].as_i64();
    let first = scanned(&a);
    for _ in 0..6 {
        a.fake.gh.bump_pushed_at(ALPHA);
        a.sync();
    }
    assert_ne!(scanned(&a), first, "the child was polled meanwhile");
    let after = calls(&log);
    assert_eq!(after.len(), seen, "git was run: {after:?}");
    let now = a.d.source_row(CHILD).unwrap();
    assert_eq!(now["status"], row["status"], "{now}");
    assert_eq!(now["status_reason"], row["status_reason"], "{now}");
    for key in ["not_pushed", "behind"] {
        assert_eq!(now[key], row[key], "{key}: {now}");
    }
    assert_eq!(rows(&a), items, "the items are as they were");
    a.d.close();
}

fn assert_read_only(reply: &serde_json::Value) {
    assert_eq!(reply["error"]["data"]["reason"], "read_only", "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("read_only"),
        "{reply}"
    );
}

/// E3 and F6: the repo of the child is archived, or the token has no push
/// right on it: reading works, a write is refused with `read_only` and no
/// write request is sent. The live right decides, not the stored one.
#[test]
fn a_child_of_a_read_only_repo_reads_and_refuses_every_write() {
    for archived in [true, false] {
        let a = Acct::start_with(|gh| {
            gh.put_file(ALPHA, "main", "docs/api/x.md", X_BYTES);
            if archived {
                gh.set_archived(ALPHA, true);
            } else {
                gh.set_can_push(ALPHA, false);
            }
        });
        let reply = a.d.rpc(
            "source.promote",
            json!({"name": CHILD, "source": SRC, "folder": FOLDER}),
        );
        assert!(reply.get("error").is_none(), "{archived}: {reply}");
        let before = a.writes().len();
        let fetched = a.d.rpc("unit.fetch", json!({"unit": child_unit(X)}));
        assert!(fetched.get("error").is_none(), "{archived}: {fetched}");
        let pinned = a.d.rpc("unit.pin", json!({"unit": child_unit("api/")}));
        assert!(pinned.get("error").is_none(), "{archived}: {pinned}");
        let ensured =
            a.d.rpc("block.ensure_id", json!({"unit": child_unit(X), "line": 3}));
        assert_read_only(&ensured);
        assert_eq!(a.writes().len(), before, "{archived}: {:?}", a.writes());
        a.d.close();
    }
    // Writable at the promote, read-only on GitHub since: the live read decides.
    let a = start(None);
    a.fake.gh.set_can_push(ALPHA, false);
    let before = a.writes().len();
    let ensured =
        a.d.rpc("block.ensure_id", json!({"unit": child_unit(X), "line": 3}));
    assert_read_only(&ensured);
    assert_eq!(a.writes().len(), before);
    a.d.close();
}
