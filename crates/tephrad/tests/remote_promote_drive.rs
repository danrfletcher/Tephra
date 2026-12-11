//! tephra-3 PR-9 (G7, E1, E13): `source.promote {name, source, folder}` of a
//! folder of a whole-Drive source. Real registry, RPC server and fix engine
//! against the fake Drive.
//!
//! Any real folder promotes: one under My Drive, a Shared Drive including its
//! root, and one under Shared with me. The target of the new source is the
//! folder's id. The parent never lists the folder again: not at its next
//! poll, not at its full re-list, not after a restart.
#![allow(dead_code)]

mod fixtures;
mod remote_support;

use remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};

fn world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_folder("f-deep", "Deep", Some("f-2026"));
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
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#Top|the note]].\n",
    );
    d.add_shared_drive("sd1", "Team");
    d.add_file("t1", "Two.md", "text/markdown", Some("sd1"), b"# Two\n");
    d.add_file("t2", "Three.md", "text/markdown", Some("sd1"), b"# Three\n");
    // A folder somebody else shared with the account: it has no parent the
    // account can see, so it is a top of "Shared with me". A vault-style
    // note of the parent links into it.
    d.add_folder("sw-proj", "Proj", Some("elsewhere"));
    d.add_folder("sw-sub", "Sub", Some("sw-proj"));
    d.add_file(
        "sw-a",
        "a.md",
        "text/markdown",
        Some("sw-proj"),
        b"# A\n\nA shared note.\n",
    );
    d.add_file(
        "sw-b",
        "b.md",
        "text/markdown",
        Some("sw-sub"),
        b"# B\n\nSee [[@gdrive:Shared with me/Proj/a.md#Top|a]].\n",
    );
    d.share_with_me("sw-proj");
    d.hide_parents("sw-proj");
    d.add_file(
        "r2",
        "Shared Ref.md",
        "text/markdown",
        Some("f-notes"),
        b"# Shared Ref\n\nSee [[@gdrive:Shared with me/Proj/a.md]].\n",
    );
}

fn start() -> DriveDaemon {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        world,
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

fn promote(rig: &DriveDaemon, name: &str, folder: &str) -> Value {
    rig.d.rpc(
        "source.promote",
        json!({"name": name, "source": "gdrive", "folder": folder}),
    )
}

#[test]
fn a_folder_of_my_drive_becomes_a_source_whose_target_is_its_id() {
    let rig = start();
    let reply = promote(&rig, "notes", "My Drive/Notes/2026");
    assert!(reply.get("error").is_none(), "{reply}");
    let r = &reply["result"];
    assert_eq!(r["kind"], "drive", "{reply}");
    assert_eq!(r["target"], "f-2026", "{reply}");
    assert_eq!(r["skipped"], json!([]), "{reply}");

    let mut moved = rig.paths("notes");
    moved.sort();
    assert!(moved.contains(&"x.md".to_string()), "{moved:?}");
    assert!(moved.contains(&"Deep/y.md".to_string()), "{moved:?}");
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("My Drive/Notes/2026")));
    // Its folder is gone from the parent too, and the rest stays.
    assert!(rig
        .paths("gdrive")
        .contains(&"My Drive/Notes/Ref.md".to_string()));

    // The links follow: from the parent's file and from inside the folder
    // (anchor and alias kept).
    let r1 = String::from_utf8(rig.drive.content("r1")).unwrap();
    assert!(r1.contains("[[@notes:x.md#Top|the note]]"), "{r1}");
    let m2 = String::from_utf8(rig.drive.content("m2")).unwrap();
    assert!(!m2.contains("@gdrive:"), "{m2}");
    let entries = rig.d.ok("fix.list", json!({}));
    let promoted = entries
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "promote")
        .count();
    assert_eq!(promoted, 1, "{entries}");
    rig.d.close();
}

#[test]
fn the_parent_never_lists_the_folder_again_at_a_poll_a_relist_or_a_restart() {
    let rig = start();
    let reply = promote(&rig, "notes", "My Drive/Notes/2026");
    assert!(reply.get("error").is_none(), "{reply}");

    // A new file in the folder arrives in the child, not in the parent.
    rig.drive
        .add_file("m3", "z.md", "text/markdown", Some("f-2026"), b"# Z\n");
    rig.poll();
    rig.d.wait_for("z.md reaches the child", || {
        rig.paths("notes")
            .contains(&"z.md".to_string())
            .then_some(())
    });
    assert!(rig.paths("gdrive").iter().all(|p| !p.ends_with("z.md")));

    // The ten-minute full list of the whole Drive leaves it out as well.
    rig.clock.advance(std::time::Duration::from_secs(11 * 60));
    rig.poll();
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("My Drive/Notes/2026")));

    // And so does a restart.
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.poll();
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("My Drive/Notes/2026")));
    assert!(rig.paths("notes").contains(&"x.md".to_string()));
    rig.d.close();
}

#[test]
fn a_shared_drive_and_its_root_promote() {
    let rig = start();
    let reply = promote(&rig, "team", "Shared Drives/Team");
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["kind"], "drive", "{reply}");
    assert_eq!(reply["result"]["target"], "sd1", "{reply}");
    let mut moved = rig.paths("team");
    moved.sort();
    assert_eq!(moved, ["Three.md", "Two.md"], "{moved:?}");
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("Shared Drives/Team/")));
    rig.d.close();
}

#[test]
fn a_folder_shared_with_me_promotes_to_a_source_whose_target_is_its_id() {
    let rig = start();
    assert!(
        rig.paths("gdrive")
            .contains(&"Shared with me/Proj/a.md".to_string()),
        "{:?}",
        rig.paths("gdrive")
    );
    let reply = promote(&rig, "proj", "Shared with me/Proj");
    assert!(reply.get("error").is_none(), "{reply}");
    let r = &reply["result"];
    assert_eq!(r["kind"], "drive", "{reply}");
    assert_eq!(r["target"], "sw-proj", "{reply}");
    assert_eq!(r["skipped"], json!([]), "{reply}");

    // Paths are relative to the folder, and the parent gives it up.
    let mut moved = rig.paths("proj");
    moved.sort();
    assert_eq!(moved, ["Sub/b.md", "a.md"], "{moved:?}");
    assert!(
        rig.paths("gdrive")
            .iter()
            .all(|p| !p.starts_with("Shared with me/Proj")),
        "{:?}",
        rig.paths("gdrive")
    );

    // The links follow, from the parent's file and from inside the folder.
    let r2 = String::from_utf8(rig.drive.content("r2")).unwrap();
    assert!(r2.contains("[[@proj:a.md]]"), "{r2}");
    let b = String::from_utf8(rig.drive.content("sw-b")).unwrap();
    // Inside the folder the link loses its source, anchor and alias kept
    // (the fix engine's shortest spelling that resolves in the same source).
    assert!(b.contains("[[a#Top|a]]"), "{b}");
    assert!(!b.contains("@gdrive:"), "{b}");

    // The parent does not list it again, not at a poll, not after a restart.
    rig.drive
        .add_file("sw-c", "c.md", "text/markdown", Some("sw-proj"), b"# C\n");
    rig.poll();
    rig.d.wait_for("c.md reaches the child", || {
        rig.paths("proj")
            .contains(&"c.md".to_string())
            .then_some(())
    });
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.poll();
    assert!(
        rig.paths("gdrive")
            .iter()
            .all(|p| !p.starts_with("Shared with me/Proj")),
        "{:?}",
        rig.paths("gdrive")
    );
    assert!(rig.paths("proj").contains(&"a.md".to_string()));
    rig.d.close();
}

#[test]
fn a_folder_that_holds_a_promoted_folder_is_refused_and_so_is_the_same_one_twice() {
    let rig = start();
    assert!(promote(&rig, "notes", "My Drive/Notes/2026")
        .get("error")
        .is_none());
    let again = promote(&rig, "two", "My Drive/Notes/2026");
    assert_eq!(
        again["error"]["data"]["reason"], "already_promoted",
        "{again}"
    );
    rig.d.close();
}

/// What the parent holds under the folder: nothing.
fn parent_has_nothing_under(rig: &DriveDaemon, prefix: &str) -> bool {
    rig.paths("gdrive").iter().all(|p| !p.starts_with(prefix))
}

/// C5: a poll that was reading when the promote committed is thrown away
/// whole. The feed holds a change inside the folder and one outside it; the
/// poll has read both and is waiting for the content of the changed file
/// when the promote commits. Nothing of that poll may be written: not the
/// folder's rows (they are the child's now) and not the unrelated change
/// either (the token has not moved, so the next poll reads it again).
#[test]
fn a_feed_poll_running_when_the_folder_is_promoted_is_discarded() {
    let rig = start();
    rig.drive.hold_content_after(0);
    rig.drive
        .update_file("m1", b"# X\n\nEdited while the poll ran.\n");
    rig.drive.add_file(
        "o1",
        "Outside.md",
        "text/markdown",
        Some("f-notes"),
        b"# Outside\n",
    );
    let reads_before = rig.media_reads();
    let polls_before = rig.d.registry.remote_polls_done();
    rig.clock.advance(remote_support::INTERVAL);
    rig.d.wait_for("the poll to ask for the changed file", || {
        (rig.media_reads() > reads_before).then_some(())
    });
    assert_eq!(
        rig.d.registry.remote_polls_done(),
        polls_before,
        "the poll is still running"
    );

    // The promote commits while the poll waits. Its link rewrite reads the
    // linking files through the same held reads, so it is released once the
    // promote's transaction is in: from then on the folder is the child's.
    let child_rows = std::thread::scope(|scope| {
        let promoted = scope.spawn(|| promote(&rig, "notes", "My Drive/Notes/2026"));
        let rows = rig.d.wait_for("the promote to commit", || {
            let mut rows = rig.paths("notes");
            rows.sort();
            (!rows.is_empty()).then_some(rows)
        });
        rig.drive.release_content();
        let reply = promoted.join().expect("the promote did not panic");
        assert!(reply.get("error").is_none(), "{reply}");
        rows
    });
    assert_eq!(child_rows, ["Deep/y.md", "x.md"], "{child_rows:?}");

    rig.d.wait_for("the discarded poll to end", || {
        (rig.d.registry.remote_polls_done() > polls_before).then_some(())
    });
    // Nothing of it was written.
    assert!(
        parent_has_nothing_under(&rig, "My Drive/Notes/2026"),
        "{:?}",
        rig.paths("gdrive")
    );
    assert!(
        !rig.paths("gdrive")
            .contains(&"My Drive/Notes/Outside.md".to_string()),
        "the discarded poll wrote a row: {:?}",
        rig.paths("gdrive")
    );
    let mut now = rig.paths("notes");
    now.sort();
    assert_eq!(
        now, child_rows,
        "the child's rows are not the parent's to touch"
    );

    // The next poll reads the same feed again and applies what is the
    // parent's: the file outside the folder, and still nothing of the folder.
    rig.poll();
    rig.d.wait_for("Outside.md reaches the parent", || {
        rig.paths("gdrive")
            .contains(&"My Drive/Notes/Outside.md".to_string())
            .then_some(())
    });
    assert!(
        parent_has_nothing_under(&rig, "My Drive/Notes/2026"),
        "{:?}",
        rig.paths("gdrive")
    );
    rig.d.close();
}

/// C5, the full re-list: a poll that lost its feed position lists the whole
/// Drive again; the promote commits while it waits for a page.
#[test]
fn a_relist_running_when_the_folder_is_promoted_is_discarded() {
    let rig = start();
    // A change after the token was issued, then the token is forgotten: the
    // saved feed position is no good and the poll lists everything again.
    rig.drive.add_file(
        "o2",
        "Later.md",
        "text/markdown",
        Some("f-notes"),
        b"# Later\n",
    );
    rig.drive.forget_old_tokens();
    rig.drive.hold_listing_after(0);
    let listings_before = rig.drive.request_log().matching("files?").len();
    let polls_before = rig.d.registry.remote_polls_done();
    rig.clock.advance(remote_support::INTERVAL);
    rig.d.wait_for("the re-list to ask for a page", || {
        (rig.drive.request_log().matching("files?").len() > listings_before).then_some(())
    });

    let reply = promote(&rig, "notes", "My Drive/Notes/2026");
    assert!(reply.get("error").is_none(), "{reply}");

    rig.drive.release_listing();
    rig.d.wait_for("the discarded re-list to end", || {
        (rig.d.registry.remote_polls_done() > polls_before).then_some(())
    });
    assert!(
        parent_has_nothing_under(&rig, "My Drive/Notes/2026"),
        "{:?}",
        rig.paths("gdrive")
    );
    let mut child = rig.paths("notes");
    child.sort();
    assert_eq!(child, ["Deep/y.md", "x.md"], "{child:?}");

    // The next poll starts again, leaves the folder out, and ends active.
    rig.poll();
    assert!(
        parent_has_nothing_under(&rig, "My Drive/Notes/2026"),
        "{:?}",
        rig.paths("gdrive")
    );
    assert!(rig
        .paths("gdrive")
        .contains(&"My Drive/Notes/Ref.md".to_string()));
    rig.d.close();
}
