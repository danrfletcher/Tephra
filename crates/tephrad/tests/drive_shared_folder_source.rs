//! tephra-3 PR-7 (G5 single folder): a source whose ONE folder is inside a
//! Shared Drive is followed end to end with the calls a Shared Drive needs
//! (`supportsAllDrives`, `includeItemsFromAllDrives`, `driveId`): its text is
//! indexed, `unit.fetch` reads its files, the changes feed brings in what
//! changes in it, a folder change re-lists it, and a lost feed position starts
//! it over without dropping a row. The fake Drive answers 404 to any of these
//! calls that leaves the wide words out, as the real one does.
#![allow(dead_code)]

mod remote_support;

use remote_support::{item_rows, DriveDaemon};
use serde_json::json;
use tephra_cache::Cache;
use tephra_remote::testing::FakeDrive;

fn team(d: &FakeDrive) {
    d.add_shared_drive("sd1", "Team");
    d.add_shared_drive("sd2", "Other");
    d.add_folder("sd1-notes", "Notes", Some("sd1"));
    d.add_file(
        "sd1-plan",
        "Plan.md",
        "text/markdown",
        Some("sd1-notes"),
        b"# Plan\n\n[[deep]]\n",
    );
    d.add_doc("sd1-doc", "Brief", Some("sd1-notes"), "# Brief\n");
    d.add_folder("sd1-sub", "Sub", Some("sd1-notes"));
    d.add_file(
        "sd1-deep",
        "deep.md",
        "text/markdown",
        Some("sd1-sub"),
        b"# Deep\n",
    );
    d.add_file(
        "sd1-bin",
        "data.bin",
        "application/octet-stream",
        Some("sd1-notes"),
        b"\x00\x01\x02 shared drive bytes",
    );
    // Elsewhere: another Shared Drive, and My Drive.
    d.add_folder("sd2-x", "X", Some("sd2"));
    d.add_file("sd2-f", "x.md", "text/markdown", Some("sd2-x"), b"# x\n");
    d.add_folder("mine", "Mine", None);
}

fn started() -> DriveDaemon {
    let rig = DriveDaemon::start(team);
    rig.add_active("team", "sd1-notes");
    rig
}

fn reasons(rig: &DriveDaemon) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = item_rows(&rig.d.cache_path, "team")
        .into_iter()
        .map(|r| (r.path, r.reason))
        .collect();
    out.sort();
    out
}

fn resolved(rig: &DriveDaemon, from: &str, to_raw: &str) -> bool {
    rig.d
        .ok("graph.get_forward_links", json!({ "id": from }))
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["to_raw"] == json!(to_raw))
        .is_some_and(|e| e["to"].get("resolved").is_some())
}

fn targets(rig: &DriveDaemon) -> Vec<String> {
    rig.drive
        .request_log()
        .all()
        .iter()
        .map(|r| r.target())
        .collect()
}

#[test]
fn the_folder_is_indexed_and_no_file_is_marked_not_found() {
    let rig = started();
    assert_eq!(
        reasons(&rig),
        [
            ("Brief.md".to_string(), None),
            ("Plan.md".to_string(), None),
            ("Sub/deep.md".to_string(), None),
            ("data.bin".to_string(), None),
        ]
    );
    // The text was read and parsed: the link in Plan.md resolves.
    assert!(resolved(&rig, "@team:Plan.md", "deep"));
    // Each read was asked the wide way after the plain one said not found.
    let wide_reads = targets(&rig)
        .iter()
        .filter(|t| {
            (t.contains("alt=media") || t.contains("/export"))
                && t.contains("supportsAllDrives=true")
        })
        .count();
    assert_eq!(wide_reads, 3, "{:?}", targets(&rig));
    // The source says active and has its Shared Drive in no branch field.
    let row = rig.d.source_row("team").unwrap();
    assert_eq!(row["status"], json!("active"), "{row}");
    assert_eq!(row["remote"]["branch"], json!(null), "{row}");
    rig.d.close();
}

#[test]
fn unit_fetch_reads_a_file_of_the_shared_drive() {
    let rig = started();
    let reply = rig.d.rpc("unit.fetch", json!({ "unit": "@team:data.bin" }));
    assert!(reply.get("error").is_none(), "{reply}");
    let copy = rig.d.data_dir.join("remote").join("team").join("data.bin");
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        b"\x00\x01\x02 shared drive bytes"
    );
    rig.d.close();
}

#[test]
fn the_poller_brings_in_what_changes_in_the_folder_and_ignores_the_rest() {
    let rig = started();
    // A new file in a subfolder, read and indexed.
    rig.drive.add_file(
        "sd1-new",
        "new.md",
        "text/markdown",
        Some("sd1-sub"),
        b"# New\n\n[[Plan]]\n",
    );
    rig.poll_applied();
    assert!(rig.paths("team").contains(&"Sub/new.md".to_string()));
    assert!(resolved(&rig, "@team:Sub/new.md", "Plan"));
    assert!(reasons(&rig).iter().all(|(_, why)| why.is_none()));

    // An edit replaces what was indexed.
    rig.drive.update_file("sd1-plan", b"# Plan\n\n[[new]]\n");
    rig.poll_applied();
    assert!(resolved(&rig, "@team:Plan.md", "new"));

    // A rename of a folder is a re-list: nothing is dropped.
    rig.drive.rename_file("sd1-sub", "Renamed");
    rig.poll();
    assert_eq!(
        rig.paths("team"),
        [
            "Brief.md",
            "Plan.md",
            "Renamed/deep.md",
            "Renamed/new.md",
            "data.bin"
        ]
    );

    // A file of another Shared Drive or of My Drive is not this source's.
    rig.drive
        .add_file("sd2-new", "n.md", "text/markdown", Some("sd2-x"), b"# n\n");
    rig.drive
        .add_file("mine-new", "m.md", "text/markdown", Some("mine"), b"# m\n");
    rig.poll();
    assert_eq!(rig.paths("team").len(), 5);

    // A file trashed in the folder goes.
    rig.drive.trash_file("sd1-plan");
    rig.poll();
    assert!(!rig.paths("team").contains(&"Plan.md".to_string()));

    // From the start position on, every request for the feed and every
    // listing was the wide kind. (Before it, the add looks the folder up by
    // id the plain way and by name.)
    let all = targets(&rig);
    let from = all
        .iter()
        .position(|t| t.contains("startPageToken"))
        .unwrap();
    for target in &all[from..] {
        if target.contains("/changes?") || target.contains("in%20parents") {
            assert!(target.contains("supportsAllDrives=true"), "{target}");
        }
    }
    let row = rig.d.source_row("team").unwrap();
    assert_eq!(row["status"], json!("active"), "{row}");
    rig.d.close();
}

#[test]
fn a_lost_feed_position_starts_over_wide_and_drops_no_row() {
    let rig = started();
    let before = rig.paths("team");
    // A change moves the feed on, then Drive forgets the position kept.
    rig.drive.add_file(
        "sd1-n",
        "n.md",
        "text/markdown",
        Some("sd1-notes"),
        b"# n\n",
    );
    let before: Vec<String> = before
        .into_iter()
        .chain(["n.md".to_string()])
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    rig.drive.forget_old_tokens();
    let tokens = rig.drive.request_log().matching("startPageToken").len();
    rig.poll();
    rig.d.wait_active("team");
    let asked: Vec<String> = targets(&rig)
        .into_iter()
        .filter(|t| t.contains("startPageToken"))
        .collect();
    assert!(asked.len() > tokens, "a fresh position: {asked:?}");
    assert!(
        asked.last().unwrap().contains("supportsAllDrives=true"),
        "{asked:?}"
    );
    assert_eq!(rig.paths("team"), before, "no row was dropped");
    // The text was read again and nothing is marked not found.
    rig.d.wait_for("the index again", || {
        reasons(&rig)
            .iter()
            .all(|(_, why)| why.is_none())
            .then_some(())
    });
    assert!(resolved(&rig, "@team:Plan.md", "deep"));
    rig.d.close();
}

#[test]
fn a_restart_keeps_following_the_shared_drive() {
    let rig = started();
    let rig = rig.restart();
    rig.d.wait_active("team");
    rig.drive.add_file(
        "sd1-later",
        "later.md",
        "text/markdown",
        Some("sd1-notes"),
        b"# Later\n",
    );
    rig.poll_applied();
    assert!(rig.paths("team").contains(&"later.md".to_string()));
    // What the cache keeps is the folder's Shared Drive, which a restart reads
    // back from the row.
    let cache = Cache::open_read_only(&rig.d.cache_path).unwrap();
    let row = cache.remote_source("team").unwrap().unwrap();
    assert_eq!(row.branch.as_deref(), Some("sd1"));
    rig.d.close();
}

#[test]
fn a_folder_of_my_drive_has_no_shared_drive_and_keeps_its_plain_requests() {
    let rig = DriveDaemon::start(team);
    rig.drive
        .add_file("m1", "a.md", "text/markdown", Some("mine"), b"# a\n");
    rig.add_active("mine", "mine");
    let cache = Cache::open_read_only(&rig.d.cache_path).unwrap();
    assert_eq!(cache.remote_source("mine").unwrap().unwrap().branch, None);
    rig.drive
        .add_file("m2", "b.md", "text/markdown", Some("mine"), b"# b\n");
    rig.poll_applied();
    assert_eq!(rig.paths("mine"), ["a.md", "b.md"]);
    for target in targets(&rig) {
        assert!(!target.contains("supportsAllDrives"), "{target}");
        assert!(!target.contains("driveId"), "{target}");
    }
    rig.d.close();
}
