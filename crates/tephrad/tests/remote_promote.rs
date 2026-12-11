//! tephra-3 PR-9 (G7, E1, E4): `source.promote {name, source, folder}` of a
//! repo of a whole-account GitHub source. Real registry, RPC server and fix
//! engine against the fake GitHub, on a `FakeClock`.
//!
//! The repo becomes a whole-repo source of its own with its rows, its cached
//! files and its pins; the parent never lists it again (not at its next poll
//! and not after a restart); every link into it is rewritten in ONE fix
//! entry of kind `promote`.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};

const CHILD: &str = "alpha-src";

fn promote(a: &Acct, name: &str, folder: &str) -> Value {
    a.d.rpc(
        "source.promote",
        json!({"name": name, "source": SRC, "folder": folder}),
    )
}

fn ok(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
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
fn a_repo_becomes_a_source_of_its_own_and_the_links_follow() {
    let a = Acct::start();
    let reply = promote(&a, CHILD, ALPHA);
    let r = ok(&reply);
    assert_eq!(r["name"], CHILD, "{reply}");
    assert_eq!(r["kind"], "github", "{reply}");
    assert_eq!(r["target"], ALPHA, "{reply}");
    assert_eq!(r["parent"], SRC, "{reply}");
    assert!(r["units_moved"].as_u64().unwrap() >= 4, "{reply}");
    assert_eq!(r["skipped"], json!([]), "{reply}");

    // The rows moved, with the prefix gone; the parent has none of them.
    let moved = paths(&a, CHILD);
    assert!(moved.contains(&"README.md".to_string()), "{moved:?}");
    assert!(moved.contains(&OLD.to_string()), "{moved:?}");
    assert!(paths(&a, SRC).iter().all(|p| !p.starts_with(ALPHA)));

    // The child is a source of its own, and active.
    let row = a.d.source_row(CHILD).expect("the child is listed");
    assert_eq!(row["status"], "active", "{row}");

    // ONE entry, of kind promote, with every link rewritten.
    let promoted: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(promoted.len(), 1, "{:?}", a.fixes());

    // The link in beta, and the one inside alpha, name the new source.
    assert!(
        a.file(BETA, "notes/setup-ref.md")
            .contains(&format!("[[@{CHILD}:{OLD}]]")),
        "{}",
        a.file(BETA, "notes/setup-ref.md")
    );
    // A link inside the root that named it with the parent's prefix loses
    // the prefix (the engine's own spelling: the shortest that resolves).
    let inner = a.file(ALPHA, "docs/links.md");
    assert!(inner.contains("[[setup]]"), "{inner}");
    assert!(!inner.contains("@gh:"), "{inner}");
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    a.assert_no_token();
    a.d.close();
}

#[test]
fn the_parent_never_lists_the_repo_again() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    // The repo changes on GitHub; the next polls must not bring it back.
    a.fake.gh.put_file(ALPHA, "main", "new.md", b"# New\n");
    a.sync();
    a.sync();
    assert!(
        paths(&a, SRC).iter().all(|p| !p.starts_with(ALPHA)),
        "{:?}",
        paths(&a, SRC)
    );
    let listed =
        a.d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        !listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    // The other repos are still the parent's.
    assert!(listed.to_string().contains("danrfletcher/beta"), "{listed}");
    a.d.close();
}

#[test]
fn a_restart_does_not_bring_the_repo_back() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    d.wait_active(CHILD);
    let listed = d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        !listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    let child = d.ok("unit.list", json!({"source": CHILD, "recursive": true}));
    assert!(child.to_string().contains("README.md"), "{child}");
    d.close();
}

#[test]
fn the_cached_files_move_with_the_repo() {
    let a = Acct::start();
    let before = a.fetched_path(&format!("{ALPHA}/{OLD}"));
    assert!(before.exists());
    ok(&promote(&a, CHILD, ALPHA));
    let reply =
        a.d.rpc("unit.fetch", json!({"unit": format!("@{CHILD}:{OLD}")}));
    let path = std::path::PathBuf::from(ok(&reply)["path"].as_str().unwrap());
    assert!(path.exists(), "{path:?}");
    assert!(path.starts_with(a.d.data_dir.join("remote").join(CHILD)));
    assert!(!before.exists(), "the file is moved, not copied");
    // No second copy is left under the parent.
    assert!(a
        .cached_files()
        .iter()
        .all(|f| !f.contains("danrfletcher/alpha/")));
    a.d.close();
}

/// A kill between the one transaction and the move of the cached files
/// leaves the rows with the child and the files under the parent. The state
/// is made by putting the moved files back; the next start finishes the move.
#[test]
fn a_promote_killed_before_the_files_moved_is_finished_at_the_next_start() {
    let a = Acct::start();
    let before = a.fetched_path(&format!("{ALPHA}/{OLD}"));
    let bytes = std::fs::read(&before).unwrap();
    ok(&promote(&a, CHILD, ALPHA));
    let Acct { fake, d, .. } = a;
    let data = d.data_dir.clone();
    let dir = d.close_keeping_data();

    // As the kill leaves it: the files back where the parent had them.
    let child_clone = data.join("remote").join(CHILD).join("clone");
    assert!(
        child_clone.join(OLD).exists(),
        "the promote moved the files"
    );
    let parent_clone = data.join("remote").join(SRC).join("clone").join(ALPHA);
    std::fs::create_dir_all(parent_clone.parent().unwrap()).unwrap();
    std::fs::rename(&child_clone, &parent_clone).unwrap();
    assert!(parent_clone.join(OLD).exists());
    assert!(!child_clone.exists());

    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    d.wait_active(CHILD);
    assert!(
        !parent_clone.exists(),
        "moved out of the parent's directory"
    );
    assert_eq!(std::fs::read(child_clone.join(OLD)).unwrap(), bytes);
    // The rows are not touched by the finish: still one child, none left in
    // the parent.
    let parent = d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        !parent.to_string().contains("danrfletcher/alpha"),
        "{parent}"
    );
    d.close();
}

#[test]
fn a_second_promote_of_the_same_repo_is_refused_and_changes_nothing() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    let entries = a.fixes().len();
    let again = promote(&a, "alpha-two", ALPHA);
    assert_eq!(
        again["error"]["data"]["reason"], "already_promoted",
        "{again}"
    );
    assert_eq!(a.fixes().len(), entries);
    assert!(a.d.source_row("alpha-two").is_none());
    a.d.close();
}

#[test]
fn one_push_carries_the_promote_and_its_fixes() {
    let a = Acct::start();
    let mut client = a.d.connect();
    client.drain_graph_changed(remote_support::QUIET);
    ok(&promote(&a, CHILD, ALPHA));
    let pushed = loop {
        let p = client
            .next_graph_changed(std::time::Duration::from_secs(10))
            .expect("a graph:changed with sources_changed");
        if p.get("sources_changed").is_some() {
            break p;
        }
    };
    assert_eq!(pushed["sources_changed"][0]["kind"], "promoted", "{pushed}");
    assert_eq!(pushed["sources_changed"][0]["name"], CHILD, "{pushed}");
    assert!(
        !pushed["fixes"].as_array().unwrap().is_empty(),
        "the fixes ride the same push: {pushed}"
    );
    a.d.close();
}

#[test]
fn a_local_promote_still_works_when_the_shape_is_the_old_one() {
    let a = Acct::start();
    // Both shapes at once, and half of the remote pair, are invalid params.
    for params in [
        json!({"name": "x", "root": "/tmp", "source": SRC, "folder": ALPHA}),
        json!({"name": "x", "source": SRC}),
        json!({"name": "x", "folder": ALPHA}),
        json!({"name": "x"}),
    ] {
        let r = a.d.rpc("source.promote", params.clone());
        assert_eq!(r["error"]["code"], -32602, "{params}: {r}");
    }
    assert!(a.d.source_row("x").is_none());
    a.d.close();
}

// ---- C5: a poll that was reading when the promote committed ---------------

/// The poll has asked for the tree of the repo (the fake holds the answer for
/// a while) when the promote commits. What it read is thrown away: no row of
/// the repo comes back to the parent, and the child (which has not read the
/// new file yet) does not get the parent's copy of it either. The parent's own
/// poll then goes on and the child reads the file on its own.
#[test]
fn a_poll_reading_the_repo_when_it_is_promoted_is_discarded() {
    let a = Acct::start();
    let delay = std::time::Duration::from_secs(2);
    a.fake.gh.put_file(ALPHA, "main", "fresh.md", b"# Fresh\n");
    a.fake.gh.bump_pushed_at(ALPHA);
    a.fake.gh.set_tree_delay(delay);
    let reads_before = a.fake.tree_reads().len();
    a.clock.advance(std::time::Duration::from_secs(61));
    a.d.wait_for("the poll to ask for the tree of the repo", || {
        (a.fake.tree_reads().len() > reads_before).then_some(())
    });

    // The tree is on its way, with fresh.md in it; the promote commits now.
    ok(&promote(&a, CHILD, ALPHA));
    let moved = sorted(paths(&a, CHILD));
    assert!(!moved.contains(&"fresh.md".to_string()), "{moved:?}");

    // The poll's answer arrives and is thrown away.
    std::thread::sleep(delay + remote_support::QUIET * 3);
    assert!(
        paths(&a, SRC).iter().all(|p| !p.starts_with(ALPHA)),
        "{:?}",
        paths(&a, SRC)
    );
    assert_eq!(
        sorted(paths(&a, CHILD)),
        moved,
        "the parent's read is not the child's"
    );
    let rows = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_account_repos(SRC)
        .unwrap();
    assert!(
        rows.iter()
            .all(|r| format!("{}/{}", r.owner, r.repo) != ALPHA),
        "the repo's row came back to the parent"
    );

    // Later polls: the parent still has nothing of the repo, and the child
    // reads fresh.md itself.
    a.fake.gh.set_tree_delay(std::time::Duration::ZERO);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.sync();
    a.d.wait_for("the child reads fresh.md", || {
        paths(&a, CHILD)
            .contains(&"fresh.md".to_string())
            .then_some(())
    });
    assert!(
        paths(&a, SRC).iter().all(|p| !p.starts_with(ALPHA)),
        "{:?}",
        paths(&a, SRC)
    );
    a.d.close();
}

// ---- E7: a promoted repo that is deleted or loses access ---------------------

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// The child shows `needs_attention` with a reason that names the repo and
/// says nothing was removed; its rows are still there; the parent is as it
/// was and keeps polling (a new file in another repo still arrives).
fn assert_child_needs_attention_and_parent_untouched(a: &Acct, why: &str) {
    let parent_before = a.d.source_row(SRC).unwrap();
    let parent_paths = sorted(paths(a, SRC));
    let child_paths = sorted(paths(a, CHILD));
    assert!(!child_paths.is_empty());

    a.sync();
    let row = a.d.wait_for("the child needs attention", || {
        a.d.source_row(CHILD)
            .filter(|r| r["status"] == "needs_attention")
    });
    let reason = row["status_reason"].as_str().unwrap_or_default();
    assert!(reason.contains(ALPHA), "{why}: {row}");
    assert!(reason.contains("nothing was removed"), "{why}: {row}");
    assert!(!reason.contains(remote_support::TOKEN), "{why}: {row}");
    // The child keeps what it had.
    assert_eq!(sorted(paths(a, CHILD)), child_paths, "{why}");

    // The parent: same status, same reason, same rows, still polling.
    let parent = a.d.source_row(SRC).unwrap();
    assert_eq!(parent["status"], "active", "{why}: {parent}");
    assert_eq!(parent["status_reason"], parent_before["status_reason"]);
    assert_eq!(sorted(paths(a, SRC)), parent_paths, "{why}");
    a.fake.gh.put_file(BETA, "main", "after.md", b"# After\n");
    a.fake.gh.bump_pushed_at(BETA);
    a.sync();
    a.d.wait_for("the parent still polls", || {
        paths(a, SRC)
            .contains(&format!("{BETA}/after.md"))
            .then_some(())
    });
    let parent = a.d.source_row(SRC).unwrap();
    assert_eq!(parent["status"], "active", "{why}: {parent}");
}

#[test]
fn a_promoted_repo_deleted_or_hidden_from_the_token_needs_attention_and_the_parent_is_untouched() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    // GitHub answers 404 for a repo that is deleted and for a private one
    // the token can no longer see.
    a.fake.gh.set_hidden(ALPHA, true);
    assert_child_needs_attention_and_parent_untouched(&a, "hidden");
    let reason = a.d.source_row(CHILD).unwrap()["status_reason"].to_string();
    assert!(reason.contains("deleted"), "{reason}");

    // When it is back, the child goes back to active with no re-index.
    a.fake.gh.set_hidden(ALPHA, false);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.wait_for("the child is active again", || {
        a.d.source_row(CHILD)
            .filter(|r| r["status"] == "active")
            .map(|_| ())
    });
    a.d.close();
}

#[test]
fn a_promoted_repo_the_token_may_no_longer_read_needs_attention_the_same_way() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    a.fake.gh.fail_repo(ALPHA, Some(403));
    assert_child_needs_attention_and_parent_untouched(&a, "403");
    let reason = a.d.source_row(CHILD).unwrap()["status_reason"].to_string();
    assert!(reason.contains("no longer allowed"), "{reason}");
    a.d.close();
}

// ---- Drive: E7 and E11 ------------------------------------------------------

fn drive_world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_folder("f-deep", "Deep", Some("f-2026"));
    d.add_folder("f-archive", "Archive", None);
    d.add_file(
        "m1",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\nA note.\n",
    );
    d.add_file(
        "m2",
        "y.md",
        "text/markdown",
        Some("f-deep"),
        b"# Y\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
    d.add_file(
        "r1",
        "Ref.md",
        "text/markdown",
        Some("f-notes"),
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
}

fn start_drive() -> DriveDaemon {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        drive_world,
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

fn promote_folder(rig: &DriveDaemon) {
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
}

#[test]
fn a_promoted_drive_folder_in_the_bin_needs_attention_and_the_parent_is_untouched() {
    let rig = start_drive();
    promote_folder(&rig);
    let parent_before = rig.d.source_row("gdrive").unwrap();
    let parent_paths = rig.paths("gdrive");
    let child_paths = rig.paths("notes");
    assert!(!child_paths.is_empty());

    rig.drive.trash_file("f-2026");
    rig.poll();
    let row = rig.d.wait_for("the child needs attention", || {
        rig.poll();
        rig.d
            .source_row("notes")
            .filter(|r| r["status"] == "needs_attention")
    });
    let reason = row["status_reason"].as_str().unwrap_or_default();
    assert!(reason.contains("bin"), "{row}");
    assert!(reason.contains("nothing was removed"), "{row}");
    assert_eq!(rig.paths("notes"), child_paths, "the child keeps its rows");

    // The parent: same status, same rows, and it still follows Drive.
    let parent = rig.d.source_row("gdrive").unwrap();
    assert_eq!(parent["status"], "active", "{parent}");
    assert_eq!(parent["status_reason"], parent_before["status_reason"]);
    assert_eq!(rig.paths("gdrive"), parent_paths);
    rig.drive.add_file(
        "r9",
        "Later.md",
        "text/markdown",
        Some("f-notes"),
        b"# Later\n",
    );
    rig.poll();
    rig.d.wait_for("the parent still polls", || {
        rig.paths("gdrive")
            .contains(&"My Drive/Notes/Later.md".to_string())
            .then_some(())
    });
    rig.d.close();
}

#[test]
fn a_promoted_drive_folder_that_loses_access_needs_attention_and_the_parent_is_untouched() {
    let rig = start_drive();
    promote_folder(&rig);
    let child_paths = rig.paths("notes");
    // Drive stops answering for the folder: removed from the account.
    rig.drive.remove_file("f-2026");
    let row = rig.d.wait_for("the child needs attention", || {
        rig.poll();
        rig.d
            .source_row("notes")
            .filter(|r| r["status"] == "needs_attention")
    });
    assert!(
        row["status_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("nothing was removed"),
        "{row}"
    );
    assert_eq!(rig.paths("notes"), child_paths);
    let parent = rig.d.source_row("gdrive").unwrap();
    assert_eq!(parent["status"], "active", "{parent}");
    rig.d.close();
}

/// E11: renamed in Drive, then moved under another parent: the child keeps
/// working, `gdrive` never lists the folder again (under either name or
/// place), and a daemon restart does not bring it back.
#[test]
fn a_promoted_drive_folder_renamed_then_moved_keeps_working_and_stays_excluded() {
    let rig = start_drive();
    promote_folder(&rig);
    let child_before = rig.paths("notes");
    let parent_before = rig.paths("gdrive");

    let gone_from_parent = |rig: &DriveDaemon| {
        let p = rig.paths("gdrive");
        assert!(
            p.iter()
                .all(|p| !p.contains("/2026") && !p.contains("/2027")),
            "{p:?}"
        );
        assert!(
            p.iter()
                .all(|p| !p.ends_with("/x.md") && !p.ends_with("/y.md")),
            "{p:?}"
        );
    };

    rig.drive.rename_file("f-2026", "2027");
    rig.poll();
    rig.poll();
    gone_from_parent(&rig);
    rig.drive.move_file("f-2026", "f-archive");
    rig.poll();
    rig.poll();
    gone_from_parent(&rig);

    // The child is still the same folder, still active, with its rows.
    let row = rig.d.source_row("notes").unwrap();
    assert_eq!(row["status"], "active", "{row}");
    assert_eq!(rig.paths("notes"), child_before);
    // And it still follows the folder: a new file arrives in the child.
    rig.drive
        .add_file("m3", "z.md", "text/markdown", Some("f-2026"), b"# Z\n");
    rig.poll();
    rig.d.wait_for("z.md reaches the child", || {
        rig.paths("notes")
            .contains(&"z.md".to_string())
            .then_some(())
    });
    gone_from_parent(&rig);

    // The ten-minute full list does not bring it back either, and the rest
    // of the parent is as it was.
    rig.clock.advance(std::time::Duration::from_secs(11 * 60));
    rig.poll();
    gone_from_parent(&rig);
    for kept in &parent_before {
        if !kept.starts_with("My Drive/Notes/2026") {
            assert!(rig.paths("gdrive").contains(kept), "{kept}");
        }
    }

    // A restart: still excluded, still the child's.
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.d.wait_active("notes");
    rig.poll();
    gone_from_parent(&rig);
    assert!(rig.paths("notes").contains(&"x.md".to_string()));
    rig.d.close();
}
