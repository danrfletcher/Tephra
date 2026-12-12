//! tephra-3 PR-11 (G8 kept clone, E6, E9, F4): `source.unpromote` of a repo
//! whose child has a real git clone. The clone is MOVED (a rename) to
//! `remote/<parent>/kept-clones/<repo>`, byte for byte, whatever state it is
//! in; it is never deleted, reset or run through git; removing the parent
//! never deletes it; the start-up sweep never removes it.
//!
//! Everything here is a real `git init` clone in a temp data dir, with a
//! recording `git` as the program the daemon would run.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use account_rw_rig::*;
use serde_json::{json, Value};
use tephra_cache::RemoteUnpromoteStep;
use tephrad::remote::unpromote::UnpromoteStop;

const CHILD: &str = "alpha-src";

/// Runs real git as Dan would, with an identity and no global settings.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Dan", "-c", "user.email=dan@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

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
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (
        Box::leak(script.display().to_string().into_boxed_str()),
        log,
    )
}

/// Every entry below `dir`: path, kind, mode and bytes (or link target).
/// Two snapshots are equal when nothing in the tree differs.
fn snapshot(dir: &Path) -> Vec<(String, String, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            let mode = meta.permissions().mode();
            if meta.file_type().is_symlink() {
                let t = std::fs::read_link(&p).unwrap();
                out.push((
                    rel,
                    "link".into(),
                    mode,
                    t.to_string_lossy().as_bytes().to_vec(),
                ));
            } else if meta.is_dir() {
                out.push((rel, "dir".into(), mode, Vec::new()));
                stack.push(p);
            } else {
                out.push((rel, "file".into(), mode, std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

struct Rig {
    a: Acct,
    tools: tempfile::TempDir,
    origin: tempfile::TempDir,
    log: PathBuf,
}

impl Rig {
    fn start() -> Rig {
        let tools = tempfile::tempdir().unwrap();
        let (program, log) = recording_git(tools.path());
        let a = Acct::start_with_git(|_| {}, Some(program));
        let origin = tempfile::tempdir().unwrap();
        Rig {
            a,
            tools,
            origin,
            log,
        }
    }

    fn data(&self) -> &Path {
        &self.a.d.data_dir
    }

    fn child_clone(&self) -> PathBuf {
        self.data().join("remote").join(CHILD).join("clone")
    }

    fn kept(&self) -> PathBuf {
        self.data().join("remote").join(SRC).join("kept-clones")
    }

    fn promote(&self) {
        let r = self.a.d.rpc(
            "source.promote",
            json!({"name": CHILD, "source": SRC, "folder": ALPHA}),
        );
        assert!(r.get("error").is_none(), "{r}");
    }

    fn unpromote(&self) -> Value {
        self.a.d.rpc("source.unpromote", json!({"name": CHILD}))
    }

    /// Makes the child's clone slot a real clone in the state Dan leaves one
    /// in: an uncommitted edit, an untracked file, a read-only file, a stash,
    /// another branch, a commit that is not pushed.
    fn dirty_clone(&self) -> PathBuf {
        let c = self.child_clone();
        std::fs::create_dir_all(&c).unwrap();
        git(self.origin.path(), &["init", "--bare", "-b", "main", "."]);
        git(&c, &["init", "-b", "main", "."]);
        std::fs::write(c.join("README.md"), "# Alpha\n").unwrap();
        std::fs::write(c.join("notes.md"), "notes\n").unwrap();
        git(&c, &["add", "README.md", "notes.md"]);
        git(&c, &["commit", "-m", "first"]);
        git(
            &c,
            &[
                "remote",
                "add",
                "origin",
                &self.origin.path().display().to_string(),
            ],
        );
        git(&c, &["push", "origin", "main"]);
        // Another branch with its own commit.
        git(&c, &["checkout", "-b", "feature"]);
        std::fs::write(c.join("feature.md"), "feature\n").unwrap();
        git(&c, &["add", "feature.md"]);
        git(&c, &["commit", "-m", "on a branch"]);
        git(&c, &["checkout", "main"]);
        // A stash.
        std::fs::write(c.join("notes.md"), "stashed edit\n").unwrap();
        git(&c, &["stash"]);
        // A commit that is not pushed, then an uncommitted edit.
        std::fs::write(c.join("unpushed.md"), "unpushed\n").unwrap();
        git(&c, &["add", "unpushed.md"]);
        git(&c, &["commit", "-m", "not pushed"]);
        std::fs::write(c.join("README.md"), "# Alpha\n\nan edit in progress\n").unwrap();
        std::fs::write(c.join("untracked.txt"), "untracked\n").unwrap();
        std::fs::write(c.join("readonly.txt"), "do not touch\n").unwrap();
        std::fs::set_permissions(
            c.join("readonly.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        // A hook, to show hooks are carried too.
        let hook = c.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.quiet();
        c
    }

    /// Waits until the daemon's own git passes have stopped for a moment, so
    /// the state to compare is the one the unpromote starts from.
    fn quiet(&self) {
        let mut last = self.calls().len();
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_millis(1200) {
            std::thread::sleep(Duration::from_millis(100));
            let now = self.calls().len();
            if now != last {
                last = now;
                since = Instant::now();
            }
        }
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The git commands that change a clone.
const WRITERS: [&str; 18] = [
    "commit", "reset", "checkout", "clean", "stash", "merge", "rebase", "pull", "push", "add",
    "rm", "mv", "restore", "switch", "gc", "prune", "branch", "tag",
];

fn assert_no_writer(calls: &[String]) {
    for call in calls {
        let verb = call
            .split_whitespace()
            .find(|w| !w.starts_with('-') && !w.contains('='))
            .unwrap_or("");
        assert!(!WRITERS.contains(&verb), "git ran a writer: {call}");
    }
}

fn reply_path(r: &Value) -> PathBuf {
    PathBuf::from(
        r["result"]["kept_clone_path"]
            .as_str()
            .unwrap_or_else(|| panic!("a kept clone path: {r}")),
    )
}

fn note_files(rig: &Rig) -> Vec<String> {
    std::fs::read_dir(rig.data().join("remote"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".unpromote-"))
        .collect()
}

// ---- the move --------------------------------------------------------------

#[test]
fn a_dirty_clone_moves_to_kept_clones_with_every_byte_unchanged() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let calls_before = rig.calls().len();

    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    let kept = reply_path(&reply);
    assert_eq!(kept, rig.kept().join("alpha"), "{reply}");
    assert!(kept.is_absolute());

    // Moved, not copied: nothing of it is left, and what is there is the
    // same tree (the `.git`, the working files, the index, the hooks, the
    // config, the stash, the branches).
    assert!(!clone.exists());
    assert!(!rig.data().join("remote").join(CHILD).exists());
    assert_eq!(snapshot(&kept), before);
    assert_eq!(git(&kept, &["branch", "--list"]).lines().count(), 2);
    assert_eq!(git(&kept, &["stash", "list"]).lines().count(), 1);
    assert!(git(&kept, &["status", "--porcelain"]).contains("untracked.txt"));
    assert_eq!(
        std::fs::metadata(kept.join("readonly.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );

    // F4: no git command that writes ran for it.
    assert_no_writer(&rig.calls()[calls_before..]);
    // The repo is the parent's again, the child is gone.
    assert!(rig.a.d.source_row(CHILD).is_none());
    assert!(note_files(&rig).is_empty(), "{:?}", note_files(&rig));
    rig.a.assert_no_token();
    rig.a.d.close();
}

#[test]
fn a_taken_name_gets_a_number_and_nothing_is_overwritten() {
    let rig = Rig::start();
    rig.promote();
    // Two clones already hold the names.
    for name in ["alpha", "alpha-2"] {
        let held = rig.kept().join(name);
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("KEEP"), name).unwrap();
    }
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    let kept = reply_path(&reply);
    assert_eq!(kept, rig.kept().join("alpha-3"), "{reply}");
    assert_eq!(snapshot(&kept), before);
    for name in ["alpha", "alpha-2"] {
        assert_eq!(
            std::fs::read_to_string(rig.kept().join(name).join("KEEP")).unwrap(),
            name
        );
    }
    rig.a.d.close();
}

#[test]
fn a_child_without_a_clone_unpromotes_cleanly_and_makes_no_kept_clones_folder() {
    let rig = Rig::start();
    rig.promote();
    assert!(!rig.child_clone().join(".git").exists());
    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["kept_clone_path"], Value::Null, "{reply}");
    assert!(!rig.kept().exists());
    rig.a.d.close();
}

#[test]
fn a_clone_that_was_deleted_by_hand_is_no_clone() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    // Dan deleted it himself (not Tephra).
    std::fs::set_permissions(
        clone.join("readonly.txt"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    std::fs::remove_dir_all(&clone).unwrap();
    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["kept_clone_path"], Value::Null, "{reply}");
    assert!(!rig.kept().exists());
    rig.a.d.close();
}

// ---- a failure after the move: the clone goes back --------------------------

#[test]
fn a_failure_after_the_clone_moved_moves_it_back_and_leaves_kept_clones_empty() {
    for step in [
        RemoteUnpromoteStep::Items,
        RemoteUnpromoteStep::Units,
        RemoteUnpromoteStep::Bookkeeping,
    ] {
        let rig = Rig::start();
        rig.promote();
        let clone = rig.dirty_clone();
        let before = snapshot(&clone);
        let rows_before = remote_support::index_snapshot(&rig.a.d.cache_path);
        rig.a.d.registry.set_unpromote_fail_after(Some(step));

        let reply = rig.unpromote();
        assert!(reply.get("error").is_some(), "{step:?}: {reply}");
        assert_eq!(snapshot(&clone), before, "{step:?}");
        assert!(
            !rig.kept().exists(),
            "{step:?}: nothing is left in kept-clones"
        );
        assert!(note_files(&rig).is_empty(), "{step:?}");
        assert!(rig.a.d.source_row(CHILD).is_some(), "{step:?}");
        assert_eq!(
            remote_support::index_snapshot(&rig.a.d.cache_path),
            rows_before,
            "{step:?}: the rows are as they were"
        );

        // The next try, with nothing failing, works.
        rig.a.d.registry.set_unpromote_fail_after(None);
        let again = rig.unpromote();
        assert!(again.get("error").is_none(), "{step:?}: {again}");
        assert_eq!(snapshot(&reply_path(&again)), before, "{step:?}");
        rig.a.d.close();
    }
}

#[test]
fn a_child_with_a_kept_clone_gets_its_copies_back_as_remote_and_a_pinned_file_downloads_again() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let cache = rig.a.d.cache_path.clone();
    let (pinned, cached) = (OLD, "README.md");
    // As the child leaves them: a pinned copy and a cached one, each with its
    // stamp and revision, in the clone's tree.
    let sql = |source: &str| {
        format!(
            "UPDATE remote_items SET state = 'pinned' WHERE source = '{source}' AND path = '{pinned}'; \
             UPDATE remote_items SET state = 'cached' WHERE source = '{source}' AND path = '{cached}'; \
             INSERT INTO remote_pins (source, path, is_folder, created_at) VALUES ('{source}', '{pinned}', 0, 1795132000); \
             INSERT INTO remote_copy_stamps (source, path, hash) VALUES ('{source}', '{pinned}', 'h1'), ('{source}', '{cached}', 'h2'); \
             INSERT INTO remote_copy_revisions (source, path, revision) VALUES ('{source}', '{pinned}', 'r1'), ('{source}', '{cached}', 'r2')"
        )
    };
    remote_support::exec_sql(&cache, &sql(CHILD));
    let state_of = |source: &str, path: &str| -> String {
        tephra_cache::Cache::open_read_only(&cache)
            .unwrap()
            .remote_fetch_row(source, path)
            .unwrap()
            .unwrap_or_else(|| panic!("a row for {source}/{path}"))
            .state
    };
    assert_eq!(state_of(CHILD, pinned), "pinned");
    assert_eq!(state_of(CHILD, cached), "cached");

    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    let kept = reply_path(&reply);
    assert_eq!(snapshot(&kept), before, "the clone is untouched");

    // No row says the parent has a copy it does not have: the file that is
    // not pinned is `remote`, nothing is left of the stamps and revisions of
    // the copies that stayed in the clone.
    let parent_pinned = format!("{ALPHA}/{pinned}");
    let parent_cached = format!("{ALPHA}/{cached}");
    assert_eq!(state_of(SRC, &parent_cached), "remote");
    let rows = |sql: &str, path: &str| -> i64 {
        tephra_cache::Cache::open_read_only(&cache)
            .unwrap()
            .connection()
            .query_row(sql, [path], |r| r.get(0))
            .unwrap()
    };
    for table in ["remote_copy_stamps", "remote_copy_revisions"] {
        let of_path = format!("SELECT COUNT(*) FROM {table} WHERE path = ?1");
        assert_eq!(rows(&of_path, &parent_cached), 0, "{table} {parent_cached}");
        let of_child = format!("SELECT COUNT(*) FROM {table} WHERE source = '{CHILD}'");
        let n: i64 = tephra_cache::Cache::open_read_only(&cache)
            .unwrap()
            .connection()
            .query_row(&of_child, [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "{table} of the child");
    }
    let pin = "SELECT COUNT(*) FROM remote_pins WHERE source = 'gh' AND path = ?1";
    assert_eq!(rows(pin, &parent_pinned), 1, "the pin is kept");

    // The pinned file is downloaded again: a `pinned` row for a file that is
    // not there would have stayed so for good (a fetch fails with `no_copy`).
    let copy = rig
        .data()
        .join("remote")
        .join(SRC)
        .join("clone")
        .join(ALPHA)
        .join(pinned);
    rig.a.sync();
    rig.a.d.wait_for("the pinned file downloaded again", || {
        (state_of(SRC, &parent_pinned) == "pinned"
            && std::fs::read_to_string(&copy).ok().as_deref() == Some(SETUP))
        .then_some(())
    });
    let fetched = rig.a.fetch(&parent_pinned);
    assert!(fetched.get("error").is_none(), "{fetched}");
    assert_eq!(snapshot(&kept), before, "the clone is still untouched");
    rig.a.d.close();
}

#[test]
fn a_child_without_a_clone_keeps_its_copy_state_and_the_file_moves_back() {
    let rig = Rig::start();
    rig.promote();
    let cache = rig.a.d.cache_path.clone();
    // A real fetch in the child: the file and its `cached` row.
    let got = rig
        .a
        .d
        .rpc("unit.fetch", json!({"unit": format!("@{CHILD}:{OLD}")}));
    assert!(got.get("error").is_none(), "{got}");
    let reply = rig.unpromote();
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["kept_clone_path"], Value::Null, "{reply}");
    let c = tephra_cache::Cache::open_read_only(&cache).unwrap();
    let path = format!("{ALPHA}/{OLD}");
    assert_eq!(
        c.remote_fetch_row(SRC, &path).unwrap().unwrap().state,
        "cached"
    );
    assert_eq!(
        std::fs::read_to_string(
            rig.data()
                .join("remote")
                .join(SRC)
                .join("clone")
                .join(ALPHA)
                .join(OLD)
        )
        .unwrap(),
        SETUP
    );
    rig.a.d.close();
}

// ---- a kill at each step ----------------------------------------------------

/// Stops the unpromote as a kill would, closes the daemon and starts it
/// again on the same data.
fn killed_at(rig: Rig, at: UnpromoteStop) -> (remote_support::Daemon, tempfile::TempDir, PathBuf) {
    rig.a.d.registry.set_unpromote_stop(Some(at));
    let reply = rig.unpromote();
    assert!(reply.get("error").is_some(), "{reply}");
    let data = rig.data().to_path_buf();
    let Rig {
        a, tools, origin, ..
    } = rig;
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let restarted = remote_support::Daemon::restart(&fake, dir.path());
    restarted.wait_active(SRC);
    let _ = (tools, origin);
    (restarted, dir, data)
}

#[test]
fn a_kill_before_the_clone_moves_changes_nothing() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let (d, dir, _) = killed_at(rig, UnpromoteStop::BeforeMove);
    assert_eq!(snapshot(&clone), before);
    assert!(!dir
        .path()
        .join("remote")
        .join(SRC)
        .join("kept-clones")
        .exists());
    d.wait_active(CHILD);
    d.close();
}

#[test]
fn a_kill_after_the_clone_moved_is_undone_at_the_next_start() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let kept = rig.kept().join("alpha");
    rig.a
        .d
        .registry
        .set_unpromote_stop(Some(UnpromoteStop::AfterMove));
    let reply = rig.unpromote();
    assert!(reply.get("error").is_some(), "{reply}");
    // As the kill leaves it: in kept-clones only, with a note.
    assert!(!clone.exists());
    assert_eq!(snapshot(&kept), before);
    assert_eq!(note_files(&rig).len(), 1);

    let Rig { a, .. } = rig;
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    d.wait_active(CHILD);
    // The transaction never committed: the child is a child, its clone is
    // back where it was, in exactly one place.
    assert_eq!(snapshot(&clone), before);
    assert!(!kept.exists());
    assert!(!dir
        .path()
        .join("remote")
        .join(SRC)
        .join("kept-clones")
        .exists());
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("remote"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".unpromote-"))
        .collect();
    assert!(leftovers.is_empty());
    d.close();
}

#[test]
fn a_kill_after_the_transaction_is_finished_at_the_next_start() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let kept = rig.kept().join("alpha");
    // A pinned copy in the clone's tree, as the child holds it.
    remote_support::exec_sql(
        &rig.a.d.cache_path,
        &format!(
            "UPDATE remote_items SET state = 'pinned' WHERE source = '{CHILD}' AND path = '{OLD}'; \
             INSERT INTO remote_pins (source, path, is_folder, created_at) VALUES ('{CHILD}', '{OLD}', 0, 1795132000); \
             INSERT INTO remote_copy_stamps (source, path, hash) VALUES ('{CHILD}', '{OLD}', 'h1')"
        ),
    );
    rig.a
        .d
        .registry
        .set_unpromote_stop(Some(UnpromoteStop::AfterCommit));
    let reply = rig.unpromote();
    assert!(reply.get("error").is_some(), "{reply}");
    assert_eq!(note_files(&rig).len(), 1);

    let Rig { a, .. } = rig;
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    // The rows are the parent's; the clone is kept, once; no note is left.
    assert!(d.source_row(CHILD).is_none());
    assert_eq!(snapshot(&kept), before);
    assert!(!clone.exists());
    assert!(
        note_files_in(dir.path()).is_empty(),
        "{:?}",
        note_files_in(dir.path())
    );
    let listed = d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    // The kill came after the commit, and the commit already said the parent
    // has no copy of the file that is in the kept clone: the pinned file is
    // downloaded again, and its pin is the parent's.
    let path = format!("{ALPHA}/{OLD}");
    let copy = dir
        .path()
        .join("remote")
        .join(SRC)
        .join("clone")
        .join(ALPHA)
        .join(OLD);
    d.wait_for("the pinned file downloaded again", || {
        let c = tephra_cache::Cache::open_read_only(&d.cache_path).unwrap();
        (c.remote_fetch_row(SRC, &path).unwrap().unwrap().state == "pinned"
            && std::fs::read_to_string(&copy).ok().as_deref() == Some(SETUP))
        .then_some(())
    });
    let c = tephra_cache::Cache::open_read_only(&d.cache_path).unwrap();
    assert_eq!(c.remote_pins(SRC).unwrap().len(), 1);
    let stale: i64 = c
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM remote_copy_stamps WHERE hash = 'h1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale, 0);
    drop(c);
    d.close();
}

fn note_files_in(data: &Path) -> Vec<String> {
    std::fs::read_dir(data.join("remote"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".unpromote-"))
        .collect()
}

// ---- E9: removing the parent, and the start-up sweep ------------------------

#[test]
fn removing_the_parent_keeps_the_kept_clones_and_the_sweep_leaves_them() {
    let rig = Rig::start();
    rig.promote();
    let clone = rig.dirty_clone();
    let before = snapshot(&clone);
    let reply = rig.unpromote();
    let kept = reply_path(&reply);

    let removed = rig.a.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(removed.get("error").is_none(), "{removed}");
    assert_eq!(
        snapshot(&kept),
        before,
        "removing the parent left the clone alone"
    );
    assert!(!rig.data().join("remote").join(SRC).join("clone").exists());

    // The start-up sweep: an orphan that is only a cache goes, a directory
    // holding a `.git` stays, and so does the one holding `kept-clones`.
    let Rig { a, .. } = rig;
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let remote = dir.path().join("remote");
    std::fs::create_dir_all(remote.join("ghost")).unwrap();
    std::fs::write(remote.join("ghost").join("note.md"), "a cache").unwrap();
    let stray = remote.join("stray").join("clone").join("o").join("r");
    std::fs::create_dir_all(stray.join(".git")).unwrap();
    std::fs::write(stray.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    // Nothing remote is left to wait for: the sweep runs at start, so wait for
    // the orphan cache to go.
    let started = Instant::now();
    while remote.join("ghost").exists() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(snapshot(&kept), before, "the sweep left the kept clone");
    assert!(
        stray.join(".git").join("HEAD").exists(),
        "a .git is never swept"
    );
    assert!(!remote.join("ghost").exists(), "an orphan cache is");
    d.close();
}
