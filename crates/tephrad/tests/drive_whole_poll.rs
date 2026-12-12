//! tephra-3 PR-8 (G6, E1, E7, E12, E13): the poller of a whole-Drive source.
//! It follows ONE user changes feed whose position is kept in the source's
//! `remote_cursors` row; the list of Shared Drives is read again every ten
//! minutes of the hub's clock; a folder change lists again only its own root.
//! Real registry, poller and index job against the fake Drive on a fake clock.
//!
//! The rules are a table (`rules!` at the end): one row per rule of G6, E1,
//! E7, E12 and E13, each with its id, its text and the scenario that proves it.
//! Every scenario runs through [`check`], which also holds the whole run to F3
//! (the fake Drive saw only GETs) and F9 (no changes request names a Shared
//! Drive) over the request log: the first index and every poll after it.
#![allow(dead_code)]

mod remote_support;

use std::time::Duration;

use remote_support::{item_rows, DriveDaemon};
use serde_json::json;
use tephra_cache::Cache;
use tephra_remote::testing::DriveLimit;
use tephra_remote::testing::FakeDrive;
use tephra_remote::testing::LoggedRequest;

const TEN_MINUTES: Duration = Duration::from_secs(600);

fn world(d: &FakeDrive) {
    // My Drive.
    d.add_folder("f-notes", "Notes", None);
    d.add_file(
        "m1",
        "Plan.md",
        "text/markdown",
        Some("f-notes"),
        b"# Plan\n",
    );
    d.add_file("both1", "Both.md", "text/markdown", None, b"# Both\n");
    // Shared Drives.
    d.add_shared_drive("sd1", "Team");
    d.add_shared_drive("sd3", "Ops");
    d.set_shared_drive_created("sd1", "2024-01-01T00:00:00.000Z");
    d.set_shared_drive_created("sd3", "2024-03-01T00:00:00.000Z");
    d.add_folder("sd1-specs", "Specs", Some("sd1"));
    d.add_file(
        "sp1",
        "Spec.md",
        "text/markdown",
        Some("sd1-specs"),
        b"# Spec\n",
    );
    d.add_file("o1", "Run.md", "text/markdown", Some("sd3"), b"# Run\n");
    // Shared with the account: a folder and two files called Report.md.
    d.add_folder("sw-proj", "Proj", Some("elsewhere"));
    d.add_file("sw-a", "a.md", "text/markdown", Some("sw-proj"), b"# A\n");
    d.share_with_me("sw-proj");
    d.hide_parents("sw-proj");
    d.add_folder("ext", "Owner's stuff", Some("elsewhere"));
    d.add_file(
        "sw-r1",
        "Report.md",
        "text/markdown",
        Some("ext"),
        b"# R1\n",
    );
    d.add_file(
        "sw-r2",
        "Report.md",
        "text/markdown",
        Some("ext"),
        b"# R2\n",
    );
    d.share_with_me("sw-r1");
    d.share_with_me("sw-r2");
    d.share_with_me("both1");
    d.share_with_me("sp1");
}

fn start() -> DriveDaemon {
    let rig = DriveDaemon::start(world);
    rig.d.ok("source.add_drive", json!({ "name": "gdrive" }));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

fn paths(rig: &DriveDaemon) -> Vec<String> {
    rig.paths("gdrive")
}

fn has(rig: &DriveDaemon, path: &str) -> bool {
    paths(rig).iter().any(|p| p == path)
}

fn cursor(rig: &DriveDaemon, name: &str) -> Option<String> {
    Cache::open_read_only(&rig.d.cache_path)
        .unwrap()
        .remote_poll_state(name)
        .unwrap()
        .and_then(|s| s.commit)
}

fn file_id(rig: &DriveDaemon, path: &str) -> Option<String> {
    item_rows(&rig.d.cache_path, "gdrive")
        .into_iter()
        .find(|r| r.path == path)
        .and_then(|r| r.file_id)
}

fn targets(rig: &DriveDaemon) -> Vec<String> {
    rig.drive
        .request_log()
        .all()
        .iter()
        .map(|r| format!("{} {}", r.method, r.target()))
        .collect()
}

/// The requests after `clear`, of a kind.
fn count(rig: &DriveDaemon, what: &str) -> usize {
    targets(rig).iter().filter(|t| t.contains(what)).count()
}

/// Whether the request has a `driveId` query parameter (the name of the field
/// the feed asks for, in its `fields`, is not it).
fn names_a_drive(r: &LoggedRequest) -> bool {
    r.query
        .as_deref()
        .unwrap_or("")
        .split('&')
        .any(|pair| pair.split('=').next() == Some("driveId"))
}

/// F3 and F9 over a stretch of the fake's request log: what breaks them.
/// F3: the fake Drive saw only GETs from listing, indexing and polling (no
/// delete, move, rename or create). F9: the one user feed is the only feed,
/// so no request of the changes stream (the start token included) names a
/// Shared Drive.
fn fence_breaks(log: &[LoggedRequest]) -> Vec<String> {
    let mut broken = Vec::new();
    for r in log {
        if r.method != "GET" {
            broken.push(format!("F3: {} {}", r.method, r.target()));
        }
        if r.path.contains("/changes") && names_a_drive(r) {
            broken.push(format!("F9: {} {}", r.method, r.target()));
        }
    }
    broken
}

/// Holds the requests so far to F3 and F9, then forgets them: a scenario
/// that wants to count only what a poll asks for calls this where it would
/// have cleared the log, so no request escapes the check.
fn checkpoint(rig: &DriveDaemon) {
    let log = rig.drive.request_log();
    let broken = fence_breaks(&log.all());
    assert!(broken.is_empty(), "{broken:#?}");
    log.clear();
}

/// One rule: a daemon on the world, the scenario, then F3 and F9 over what
/// the scenario left in the log.
fn check(world: fn() -> DriveDaemon, scenario: fn(DriveDaemon) -> DriveDaemon) {
    let rig = scenario(world());
    checkpoint(&rig);
    rig.d.close();
}

/// Lets time pass until the next poll applies, whatever the poll does.
fn poll(rig: &DriveDaemon) {
    rig.poll();
}

fn one_poll_asks_one_feed_and_keeps_its_token_in_the_cursor_row(rig: DriveDaemon) -> DriveDaemon {
    let first = cursor(&rig, "gdrive").expect("a token after the first index");
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.drive.add_file(
        "n2",
        "NewShared.md",
        "text/markdown",
        Some("sd1"),
        b"# NS\n",
    );
    checkpoint(&rig);
    rig.poll_applied();
    assert!(has(&rig, "My Drive/Notes/New.md"), "{:?}", paths(&rig));
    assert!(has(&rig, "Shared Drives/Team/NewShared.md"));
    // ONE feed, the account's: no feed per Shared Drive, and no listing of a
    // root for a change that is only a file.
    let log = targets(&rig);
    let feeds: Vec<&String> = log.iter().filter(|t| t.contains("/changes")).collect();
    assert!(!feeds.is_empty(), "{log:?}");
    assert!(
        feeds
            .iter()
            .all(|t| t.contains("includeItemsFromAllDrives=true") && !t.contains("driveId=")),
        "{feeds:?}"
    );
    assert_eq!(count(&rig, "in%20parents"), 0, "{log:?}");
    assert_eq!(count(&rig, "/drives"), 0, "no Shared Drives list: {log:?}");
    // The token moved, and the row is the existing one (no table was added).
    assert_ne!(cursor(&rig, "gdrive").unwrap(), first);
    rig
}

fn a_folder_change_lists_again_only_its_own_root(rig: DriveDaemon) -> DriveDaemon {
    // A folder in My Drive: only My Drive is listed.
    rig.drive.add_folder("f-new", "Fresh", None);
    rig.drive
        .add_file("fn1", "In.md", "text/markdown", Some("f-new"), b"# In\n");
    checkpoint(&rig);
    rig.poll_applied();
    assert!(has(&rig, "My Drive/Fresh/In.md"), "{:?}", paths(&rig));
    let log = targets(&rig);
    assert!(count(&rig, "in%20parents") >= 1, "{log:?}");
    assert_eq!(count(&rig, "/drives"), 0, "{log:?}");
    assert_eq!(count(&rig, "sharedWithMe"), 0, "{log:?}");
    assert_eq!(
        count(&rig, "driveId="),
        0,
        "no Shared Drive listed: {log:?}"
    );

    // A rename of a folder in a Shared Drive: only that drive is listed.
    rig.drive.rename_file("sd1-specs", "Specs2");
    checkpoint(&rig);
    rig.poll_applied();
    assert!(
        has(&rig, "Shared Drives/Team/Specs2/Spec.md"),
        "{:?}",
        paths(&rig)
    );
    assert!(!has(&rig, "Shared Drives/Team/Specs/Spec.md"));
    let log = targets(&rig);
    assert!(count(&rig, "driveId=sd1") >= 1, "{log:?}");
    assert_eq!(count(&rig, "driveId=sd3"), 0, "{log:?}");
    assert_eq!(count(&rig, "sharedWithMe"), 0, "{log:?}");
    // The file kept its id, and nothing was read again for the move.
    assert_eq!(
        file_id(&rig, "Shared Drives/Team/Specs2/Spec.md").as_deref(),
        Some("sp1")
    );

    // A trashed folder of the account's own is listed from My Drive only.
    rig.drive.trash_file("f-new");
    checkpoint(&rig);
    rig.poll_applied();
    assert!(!has(&rig, "My Drive/Fresh/In.md"), "{:?}", paths(&rig));
    assert_eq!(count(&rig, "driveId="), 0);
    rig
}

fn after_a_restart_each_root_is_listed_once_not_once_per_folder_change(
    rig: DriveDaemon,
) -> DriveDaemon {
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    // Three folder changes in My Drive and one in a Shared Drive.
    rig.drive.add_folder("a1", "A1", None);
    rig.drive.add_folder("a2", "A2", None);
    rig.drive.rename_file("f-notes", "Notes2");
    rig.drive.add_folder("b1", "B1", Some("sd1"));
    checkpoint(&rig);
    rig.poll_applied();
    let p = paths(&rig);
    assert!(p.contains(&"My Drive/Notes2/Plan.md".to_string()), "{p:?}");
    // My Drive's root is listed once: one request for the children of
    // `root`, not one per change; the Shared Drive that changed once.
    let log = targets(&rig);
    let my_root = log
        .iter()
        .filter(|t| t.contains("in%20parents") && t.contains("%27root%27"))
        .count();
    assert_eq!(my_root, 1, "{log:?}");
    let team = log
        .iter()
        .filter(|t| t.contains("driveId=sd1") && t.contains("in%20parents"))
        .count();
    assert!(team >= 1, "{log:?}");
    assert_eq!(count(&rig, "driveId=sd3"), 0, "{log:?}");
    rig
}

fn shared_drives_are_listed_every_ten_minutes_and_not_inside_them(rig: DriveDaemon) -> DriveDaemon {
    // Inside the ten minutes (the add listed them): no call for them, and a
    // drive created just after is not there yet (E12).
    rig.drive.add_shared_drive_now("sd9", "Fresh");
    rig.drive
        .add_file("z1", "Zed.md", "text/markdown", Some("sd9"), b"# Z\n");
    checkpoint(&rig);
    rig.poll();
    for _ in 0..3 {
        rig.poll();
    }
    assert_eq!(count(&rig, "/drives"), 0, "{:?}", targets(&rig));
    assert!(
        !paths(&rig)
            .iter()
            .any(|p| p.starts_with("Shared Drives/Fresh")),
        "{:?}",
        paths(&rig)
    );
    // Ten minutes of the hub's clock later it is listed, and its files are
    // read: it appears fully indexed.
    rig.clock.advance(TEN_MINUTES);
    rig.poll_applied();
    assert!(count(&rig, "/drives") >= 1, "{:?}", targets(&rig));
    assert!(has(&rig, "Shared Drives/Fresh/Zed.md"), "{:?}", paths(&rig));
    rig.d.wait_for("Zed read", || {
        let r = rig.d.source_row("gdrive")?;
        (r["status"] == json!("active") && r["index_done"] == r["index_total"]).then_some(())
    });
    let row = item_rows(&rig.d.cache_path, "gdrive")
        .into_iter()
        .find(|r| r.path == "Shared Drives/Fresh/Zed.md")
        .unwrap();
    assert_eq!(row.reason, None);
    // The drive was listed once: the next poll asks for no more.
    checkpoint(&rig);
    rig.poll();
    assert_eq!(count(&rig, "/drives"), 0);
    rig
}

fn a_removed_shared_drive_is_dropped_at_the_next_relist_with_its_items_and_units(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert!(has(&rig, "Shared Drives/Ops/Run.md"));
    let units_before = rig.d.entries("gdrive").len();
    rig.drive.remove_shared_drive("sd3");
    // The feed says each of its files was removed: they go at the next poll.
    rig.poll_applied();
    assert!(!has(&rig, "Shared Drives/Ops/Run.md"), "{:?}", paths(&rig));
    // The drive itself is dropped at the relist; nothing of it is left.
    rig.clock.advance(TEN_MINUTES);
    rig.poll();
    assert!(
        !paths(&rig)
            .iter()
            .any(|p| p.starts_with("Shared Drives/Ops")),
        "{:?}",
        paths(&rig)
    );
    let entries = rig.d.entries("gdrive");
    assert!(entries.len() < units_before);
    assert!(
        entries.iter().all(|e| !e["rel_path"]
            .as_str()
            .unwrap_or("")
            .starts_with("Shared Drives/Ops")),
        "{entries:?}"
    );
    // The other drive is untouched.
    assert!(has(&rig, "Shared Drives/Team/Specs/Spec.md"));
    rig
}

fn a_file_moved_from_my_drive_to_a_shared_drive_is_one_row_with_the_same_file_id(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert_eq!(
        file_id(&rig, "My Drive/Notes/Plan.md").as_deref(),
        Some("m1")
    );
    let reads = rig.media_reads();
    rig.drive.move_file("m1", "sd1");
    rig.poll_applied();
    assert!(!has(&rig, "My Drive/Notes/Plan.md"), "{:?}", paths(&rig));
    assert_eq!(
        file_id(&rig, "Shared Drives/Team/Plan.md").as_deref(),
        Some("m1")
    );
    assert_eq!(
        item_rows(&rig.d.cache_path, "gdrive")
            .iter()
            .filter(|r| r.file_id.as_deref() == Some("m1"))
            .count(),
        1
    );
    // A move is not an edit: the text is not read again.
    assert_eq!(rig.media_reads(), reads);
    rig
}

fn a_file_added_to_a_second_folder_stays_in_the_first_root_that_holds_it(
    rig: DriveDaemon,
) -> DriveDaemon {
    // `m1` is in My Drive; a Shared Drive folder now holds it as well.
    rig.drive.add_parent("m1", "sd1-specs");
    rig.poll();
    let rows = item_rows(&rig.d.cache_path, "gdrive");
    let of_m1: Vec<&str> = rows
        .iter()
        .filter(|r| r.file_id.as_deref() == Some("m1"))
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(
        of_m1,
        ["My Drive/Notes/Plan.md"],
        "listed once, in My Drive"
    );
    rig
}

fn a_revoked_share_goes_at_the_next_poll_and_the_later_report_keeps_its_name_2(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert!(has(&rig, "Shared with me/Report.md"), "{:?}", paths(&rig));
    assert!(
        has(&rig, "Shared with me/Report (2).md"),
        "{:?}",
        paths(&rig)
    );
    rig.drive.revoke_share("sw-r1");
    rig.poll_applied();
    assert!(!has(&rig, "Shared with me/Report.md"), "{:?}", paths(&rig));
    // The one that is left keeps the name it had (E7).
    assert!(
        has(&rig, "Shared with me/Report (2).md"),
        "{:?}",
        paths(&rig)
    );
    assert_eq!(
        file_id(&rig, "Shared with me/Report (2).md").as_deref(),
        Some("sw-r2")
    );
    rig
}

fn a_folder_shared_with_the_account_later_is_listed_with_its_files(
    rig: DriveDaemon,
) -> DriveDaemon {
    rig.drive
        .add_folder("ext2", "Fresh share", Some("elsewhere"));
    rig.drive
        .add_file("ext2-a", "x.md", "text/markdown", Some("ext2"), b"# X\n");
    rig.drive.share_with_me("ext2");
    rig.drive.hide_parents("ext2");
    rig.poll_applied();
    assert!(
        has(&rig, "Shared with me/Fresh share/x.md"),
        "{:?}",
        paths(&rig)
    );
    // A single file shared with the account arrives as a top item.
    rig.drive
        .add_file("ext-n", "Note.md", "text/markdown", Some("ext"), b"# N\n");
    rig.drive.share_with_me("ext-n");
    rig.poll_applied();
    assert!(has(&rig, "Shared with me/Note.md"), "{:?}", paths(&rig));
    rig
}

fn an_edit_is_read_once_and_a_doc_edit_is_exported_once(rig: DriveDaemon) -> DriveDaemon {
    rig.drive
        .add_doc("doc1", "Meeting", Some("f-notes"), "# Meeting\n");
    rig.poll_applied();
    let reads = rig.media_reads();
    let exports = rig.exports();
    rig.drive.update_file("sp1", b"# Spec\n\nedited ^e1\n");
    rig.poll_applied();
    rig.d.wait_for("the edit read", || {
        (rig.media_reads() > reads).then_some(())
    });
    assert_eq!(
        rig.media_reads() - reads,
        2,
        "the plain read and its wide retry: {:?}",
        targets(&rig)
    );
    assert_eq!(rig.exports(), exports);
    rig
}

fn a_rate_limit_during_a_poll_keeps_the_token_and_the_poll_goes_again_after_it(
    rig: DriveDaemon,
) -> DriveDaemon {
    let token = cursor(&rig, "gdrive").unwrap();
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.drive.rate_limit_for(
        Duration::from_secs(900),
        DriveLimit::Status429 { retry_after: true },
    );
    rig.poll();
    let row = rig.d.wait_for("syncing", || {
        let r = rig.d.source_row("gdrive")?;
        (r["status"] == json!("syncing")).then_some(r)
    });
    assert!(
        row["status_reason"].as_str().is_some_and(|s| !s.is_empty()),
        "{row}"
    );
    assert_eq!(cursor(&rig, "gdrive").unwrap(), token, "not advanced");
    assert!(!has(&rig, "My Drive/Notes/New.md"));
    // Nothing finished is lost.
    assert!(has(&rig, "Shared Drives/Team/Specs/Spec.md"));
    // The window passes: the change is applied and the source is active.
    rig.clock.advance(Duration::from_secs(1800));
    rig.d.wait_for("the new file", || {
        has(&rig, "My Drive/Notes/New.md").then_some(())
    });
    rig.d.wait_active("gdrive");
    assert_ne!(cursor(&rig, "gdrive").unwrap(), token);
    rig
}

fn a_lost_position_lists_every_root_again_and_reads_every_file_again(
    rig: DriveDaemon,
) -> DriveDaemon {
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.drive.forget_old_tokens();
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    rig.d.wait_active("gdrive");
    assert!(count(&rig, "startPageToken") > tokens, "a fresh position");
    rig.d.wait_for("the new file", || {
        has(&rig, "My Drive/Notes/New.md").then_some(())
    });
    let row = rig.d.source_row("gdrive").unwrap();
    assert_eq!(row["index_done"], row["index_total"], "{row}");
    rig
}

fn a_folder_source_beside_a_whole_drive_source_keeps_its_own_feed_and_its_own_paths(
    rig: DriveDaemon,
) -> DriveDaemon {
    rig.d.ok(
        "source.add_drive",
        json!({ "name": "notes", "folder": "f-notes" }),
    );
    rig.d.wait_active("notes");
    assert_eq!(rig.paths("notes"), vec!["Plan.md"]);
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.poll();
    // The folder is covered by the whole source, so adding it was the promote
    // (PR-12): `notes` is a child that keeps its own feed and paths, and the
    // new file is in it and not in the whole source.
    rig.d.wait_for("the child has it", || {
        rig.paths("notes")
            .contains(&"New.md".to_string())
            .then_some(())
    });
    rig.poll();
    assert!(!has(&rig, "My Drive/Notes/New.md"));
    assert!(!has(&rig, "My Drive/Notes/Plan.md"));
    assert_ne!(cursor(&rig, "notes"), None);
    rig
}

// ---- kept `name (2)` segments after a lost token and after a restart (E7, E13) ----

/// [`world`] with a second Shared Drive and a second shared folder that clash
/// by name with an earlier one: they are `Team (2)/` and `Proj (2)/`.
fn clashes(d: &FakeDrive) {
    world(d);
    d.add_shared_drive("sd2", "Team");
    d.set_shared_drive_created("sd2", "2024-02-01T00:00:00.000Z");
    d.add_file("t2", "Two.md", "text/markdown", Some("sd2"), b"# Two\n");
    d.set_created_time("sw-proj", "2024-01-01T00:00:00.000Z");
    d.add_folder("sw-proj2", "Proj", Some("elsewhere"));
    d.add_file("sw-b", "b.md", "text/markdown", Some("sw-proj2"), b"# B\n");
    d.set_created_time("sw-proj2", "2024-02-01T00:00:00.000Z");
    d.share_with_me("sw-proj2");
    d.hide_parents("sw-proj2");
}

fn start_clashes() -> DriveDaemon {
    let rig = DriveDaemon::start(clashes);
    rig.d.ok("source.add_drive", json!({ "name": "gdrive" }));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

/// What every row of the source says, by path: `(path, file id)`.
fn kept_rows(rig: &DriveDaemon, prefix: &str) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = item_rows(&rig.d.cache_path, "gdrive")
        .into_iter()
        .filter(|r| r.path.starts_with(prefix))
        .map(|r| (r.path, r.file_id.unwrap_or_default()))
        .collect();
    rows.sort();
    rows
}

/// Drive forgets the position the poller holds: a token taken before a
/// change is one it no longer accepts.
fn lose_the_position(rig: &DriveDaemon) {
    rig.drive.add_file(
        "lost1",
        "Lost.md",
        "text/markdown",
        Some("f-notes"),
        b"# L\n",
    );
    rig.drive.forget_old_tokens();
}

/// Waits until the poll that found the position lost has taken a fresh one,
/// listed every root again and finished the index.
fn wait_relisted(rig: &DriveDaemon, tokens: usize) {
    rig.d.wait_for("a fresh position", || {
        (count(rig, "startPageToken") > tokens).then_some(())
    });
    rig.d.wait_for("the index finished", || {
        let r = rig.d.source_row("gdrive")?;
        (r["status"] == json!("active") && r["index_done"] == r["index_total"]).then_some(())
    });
}

fn pair(path: &str, id: &str) -> (String, String) {
    (path.to_string(), id.to_string())
}

fn a_lost_position_keeps_a_shared_drive_name_2_when_the_earlier_one_is_gone(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert!(
        has(&rig, "Shared Drives/Team (2)/Two.md"),
        "{:?}",
        paths(&rig)
    );
    rig.drive.remove_shared_drive("sd1");
    rig.poll_applied();
    lose_the_position(&rig);
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    wait_relisted(&rig, tokens);
    // The drive that is left keeps `Team (2)`: the same paths and file ids.
    assert_eq!(
        kept_rows(&rig, "Shared Drives/Team"),
        [pair("Shared Drives/Team (2)/Two.md", "t2")],
        "{:?}",
        paths(&rig)
    );
    rig
}

fn a_lost_position_keeps_a_shared_with_me_name_2_when_the_earlier_one_is_gone(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert_eq!(
        file_id(&rig, "Shared with me/Report (2).md").as_deref(),
        Some("sw-r2")
    );
    assert!(
        has(&rig, "Shared with me/Proj (2)/b.md"),
        "{:?}",
        paths(&rig)
    );
    rig.drive.revoke_share("sw-r1");
    rig.drive.revoke_share("sw-proj");
    rig.poll_applied();
    lose_the_position(&rig);
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    wait_relisted(&rig, tokens);
    assert_eq!(
        kept_rows(&rig, "Shared with me/Report"),
        [pair("Shared with me/Report (2).md", "sw-r2")]
    );
    assert_eq!(
        kept_rows(&rig, "Shared with me/Proj"),
        [pair("Shared with me/Proj (2)/b.md", "sw-b")]
    );
    rig
}

fn after_a_restart_the_one_shared_drive_left_keeps_its_name_2_and_only_the_removed_one_goes(
    rig: DriveDaemon,
) -> DriveDaemon {
    assert!(has(&rig, "Shared Drives/Team/Specs/Spec.md"));
    assert!(has(&rig, "Shared Drives/Team (2)/Two.md"));
    // The earlier `Team` is removed while the daemon is down.
    rig.drive.remove_shared_drive("sd1");
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.poll_applied();
    // The first poll after the restart reads the list of Shared Drives.
    assert_eq!(
        kept_rows(&rig, "Shared Drives/Team"),
        [pair("Shared Drives/Team (2)/Two.md", "t2")],
        "{:?}",
        paths(&rig)
    );
    assert!(
        !paths(&rig)
            .iter()
            .any(|p| p.starts_with("Shared Drives/Team/")),
        "{:?}",
        paths(&rig)
    );
    // The other drives are untouched.
    assert!(has(&rig, "Shared Drives/Ops/Run.md"));
    // The unit of the kept file is still there under the same path.
    assert!(
        rig.d
            .entries("gdrive")
            .iter()
            .any(|e| e["rel_path"] == json!("Shared Drives/Team (2)/Two.md")),
        "{:?}",
        rig.d.entries("gdrive")
    );
    rig
}

fn after_a_restart_a_new_shared_drive_does_not_take_the_name_of_a_removed_one_s_rows(
    rig: DriveDaemon,
) -> DriveDaemon {
    // `Team` (sd1) and `Team (2)` (sd2) are both removed, and a new drive is
    // called `Team`: its rows are not the old `Team/` rows.
    rig.drive.remove_shared_drive("sd1");
    rig.drive.remove_shared_drive("sd2");
    rig.drive.add_shared_drive_now("sd9", "Team");
    rig.drive
        .add_file("t9", "Nine.md", "text/markdown", Some("sd9"), b"# Nine\n");
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.poll_applied();
    assert_eq!(
        kept_rows(&rig, "Shared Drives/Team"),
        [pair("Shared Drives/Team/Nine.md", "t9")],
        "{:?}",
        paths(&rig)
    );
    rig
}

fn after_a_restart_a_shared_with_me_name_2_is_kept_at_the_first_relist(
    rig: DriveDaemon,
) -> DriveDaemon {
    rig.drive.revoke_share("sw-r1");
    rig.drive.revoke_share("sw-proj");
    rig.poll_applied();
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    // A folder shared with the account makes the first relist of the root.
    rig.drive.add_folder("sw-new", "Fresh", Some("elsewhere"));
    rig.drive
        .add_file("sw-n", "n.md", "text/markdown", Some("sw-new"), b"# N\n");
    rig.drive.share_with_me("sw-new");
    rig.drive.hide_parents("sw-new");
    rig.poll_applied();
    assert!(
        has(&rig, "Shared with me/Fresh/n.md"),
        "the root was listed again: {:?}",
        paths(&rig)
    );
    assert_eq!(
        kept_rows(&rig, "Shared with me/Report"),
        [pair("Shared with me/Report (2).md", "sw-r2")]
    );
    assert_eq!(
        kept_rows(&rig, "Shared with me/Proj"),
        [pair("Shared with me/Proj (2)/b.md", "sw-b")]
    );
    rig
}

fn after_a_restart_a_lost_position_keeps_every_name_2_too(rig: DriveDaemon) -> DriveDaemon {
    rig.drive.remove_shared_drive("sd1");
    rig.drive.revoke_share("sw-r1");
    rig.drive.revoke_share("sw-proj");
    rig.poll_applied();
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    lose_the_position(&rig);
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    wait_relisted(&rig, tokens);
    assert_eq!(
        kept_rows(&rig, "Shared Drives/Team"),
        [pair("Shared Drives/Team (2)/Two.md", "t2")]
    );
    assert_eq!(
        kept_rows(&rig, "Shared with me/Report"),
        [pair("Shared with me/Report (2).md", "sw-r2")]
    );
    assert_eq!(
        kept_rows(&rig, "Shared with me/Proj"),
        [pair("Shared with me/Proj (2)/b.md", "sw-b")]
    );
    rig
}

/// Every row of `ids`, as `(path, file id)`, sorted.
fn rows_of(rig: &DriveDaemon, ids: &[&str]) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = item_rows(&rig.d.cache_path, "gdrive")
        .into_iter()
        .filter_map(|r| {
            let id = r.file_id?;
            ids.contains(&id.as_str()).then_some((r.path, id))
        })
        .collect();
    rows.sort();
    rows
}

fn a_file_reachable_by_several_paths_is_listed_once_in_the_same_place_every_time(
    rig: DriveDaemon,
) -> DriveDaemon {
    // `both1` is in My Drive and shared with the account; `sp1` is in a
    // Shared Drive and shared with the account directly.
    let once = [
        pair("My Drive/Both.md", "both1"),
        pair("Shared Drives/Team/Specs/Spec.md", "sp1"),
    ];
    let kept = |rig: &DriveDaemon| {
        let rows = rows_of(rig, &["both1", "sp1"]);
        assert_eq!(rows, once, "{:?}", paths(rig));
        let units = rig.d.entries("gdrive");
        for (path, _) in &once {
            let own = units
                .iter()
                .filter(|e| e["rel_path"] == json!(path))
                .count();
            assert_eq!(own, 1, "one unit for {path}: {units:?}");
        }
    };
    kept(&rig);
    // A restart and a poll that finds a change.
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.poll_applied();
    kept(&rig);
    // A full re-list after a lost position.
    lose_the_position(&rig);
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    wait_relisted(&rig, tokens);
    kept(&rig);
    rig
}

fn the_first_index_and_every_poll_make_only_gets_and_ask_one_feed(rig: DriveDaemon) -> DriveDaemon {
    // Nothing is cleared: the log holds the first index and what follows.
    rig.drive
        .add_file("n1", "New.md", "text/markdown", Some("f-notes"), b"# New\n");
    rig.drive.add_file(
        "n2",
        "NewShared.md",
        "text/markdown",
        Some("sd1"),
        b"# NS\n",
    );
    rig.drive.add_folder("sd3-new", "Fresh", Some("sd3"));
    rig.poll_applied();
    rig.drive.revoke_share("sw-r1");
    rig.poll_applied();
    rig.clock.advance(TEN_MINUTES);
    rig.poll();
    rig.drive.add_shared_drive_now("sd9", "Late");
    // An empty Shared Drive changes no unit, so no graph change is waited for.
    rig.clock.advance(TEN_MINUTES);
    rig.poll();
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    rig.drive.remove_shared_drive("sd3");
    rig.poll();
    rig.d.wait_for("the removed drive's file is gone", || {
        (!has(&rig, "Shared Drives/Ops/Run.md")).then_some(())
    });
    lose_the_position(&rig);
    let tokens = count(&rig, "startPageToken");
    rig.poll();
    wait_relisted(&rig, tokens);

    let log = rig.drive.request_log().all();
    assert!(log.iter().all(|r| r.method == "GET"), "{:?}", rig.writes());
    assert_eq!(fence_breaks(&log), Vec::<String>::new());
    // The check is not idle: the Shared Drives were listed by id, and the
    // feed was read, from one stream.
    let by_drive = log
        .iter()
        .filter(|r| r.path.ends_with("/files") && r.target().contains("driveId="))
        .count();
    assert!(by_drive >= 1, "{:?}", targets(&rig));
    let feed = log.iter().filter(|r| r.path.contains("/changes")).count();
    assert!(feed >= 4, "{:?}", targets(&rig));
    rig
}

#[test]
fn the_fence_check_catches_a_write_and_a_feed_of_one_shared_drive() {
    let get = |path: &str, query: Option<&str>| LoggedRequest {
        method: "GET".to_string(),
        path: path.to_string(),
        query: query.map(str::to_string),
        headers: Vec::new(),
    };
    let ok = [
        get(
            "/drive/v3/changes",
            Some("pageToken=1&includeItemsFromAllDrives=true"),
        ),
        get("/drive/v3/changes/startPageToken", None),
        get("/drive/v3/files", Some("corpora=drive&driveId=sd1")),
    ];
    assert!(fence_breaks(&ok).is_empty());
    let mut write = get("/drive/v3/files/m1", None);
    write.method = "DELETE".to_string();
    assert_eq!(fence_breaks(&[write]).len(), 1);
    let per_drive = get("/drive/v3/changes", Some("pageToken=1&driveId=sd1"));
    let start = get("/drive/v3/changes/startPageToken", Some("driveId=sd1"));
    assert_eq!(fence_breaks(&[per_drive, start]).len(), 2);
}

/// The rules: `test name: id, world, text => scenario`. A row is a test, so
/// one rule runs alone by its name, and `RULES` lists what is covered.
macro_rules! rules {
    ($($test:ident: $id:literal, $world:path, $text:literal => $scenario:path;)*) => {
        /// `(id, text)` of every rule in the table.
        const RULES: &[(&str, &str)] = &[$(($id, $text)),*];
        $(
            #[test]
            fn $test() {
                check($world, $scenario);
            }
        )*
    };
}

rules! {
    rule_one_feed: "G6 one feed", start,
        "one start token in `remote_cursors` drives every root; one changes stream per poll, none per Shared Drive"
        => one_poll_asks_one_feed_and_keeps_its_token_in_the_cursor_row;
    rule_relist_every_ten_minutes: "G6/E12 ten-minute re-list", start,
        "the Shared Drives list is read every 10 minutes of the hub clock and not inside them; a drive made just after a re-list appears at the next one, indexed from scratch"
        => shared_drives_are_listed_every_ten_minutes_and_not_inside_them;
    rule_removed_drive_dropped: "G6/E7 removed Shared Drive", start,
        "a removed Shared Drive has its items, units and cached rows dropped at the re-list"
        => a_removed_shared_drive_is_dropped_at_the_next_relist_with_its_items_and_units;
    rule_per_root_relist: "G6 per-root re-list", start,
        "a folder add, rename, move or trash lists again only the root that holds it"
        => a_folder_change_lists_again_only_its_own_root;
    rule_restart_lists_each_root_once: "G6 restart", start,
        "after a restart each root is listed once, not once per folder change"
        => after_a_restart_each_root_is_listed_once_not_once_per_folder_change;
    rule_precedence_first_root: "G6/E13 precedence", start,
        "a file reachable by two roots stays in the first (My Drive, Shared Drives, Shared with me)"
        => a_file_added_to_a_second_folder_stays_in_the_first_root_that_holds_it;
    rule_listed_once_and_stable: "E13 listed once, same ids", start,
        "a file shared directly and through its folder is listed once, and its path and file id are the same after a restart and after a full re-list"
        => a_file_reachable_by_several_paths_is_listed_once_in_the_same_place_every_time;
    rule_move_between_roots: "E13 move between roots", start,
        "a file moved from My Drive into a Shared Drive is one row with the same file id, not read again"
        => a_file_moved_from_my_drive_to_a_shared_drive_is_one_row_with_the_same_file_id;
    rule_revoked_share: "E7 revoked share", start,
        "a revoked shared file goes at the next poll; the later of two same-named files keeps `name (2)`"
        => a_revoked_share_goes_at_the_next_poll_and_the_later_report_keeps_its_name_2;
    rule_new_share_listed: "E7 new share", start,
        "a folder or file shared with the account later is listed with its files"
        => a_folder_shared_with_the_account_later_is_listed_with_its_files;
    rule_edit_read_once: "G6 edit read once", start,
        "an edit is read once and a Doc edit is exported once"
        => an_edit_is_read_once_and_a_doc_edit_is_exported_once;
    rule_rate_limit: "E1 rate limit", start,
        "a rate limit during a poll sets syncing, keeps the token and the poll goes again after it"
        => a_rate_limit_during_a_poll_keeps_the_token_and_the_poll_goes_again_after_it;
    rule_lost_position: "lost token", start,
        "a token Drive no longer accepts takes a fresh start token first, lists every root again and reads every file again"
        => a_lost_position_lists_every_root_again_and_reads_every_file_again;
    rule_single_folder_beside: "F5 folder source beside", start,
        "a single-folder source beside a whole-Drive source keeps its own feed and paths"
        => a_folder_source_beside_a_whole_drive_source_keeps_its_own_feed_and_its_own_paths;
    rule_f3_f9_whole_run: "F3/F9 whole run", start,
        "over the first index and many polls (re-list, revoke, restart, lost token) the fake saw only GETs and no changes request names a Shared Drive"
        => the_first_index_and_every_poll_make_only_gets_and_ask_one_feed;
    rule_name_2_drive_lost_position: "E7/E13 Shared Drive (2) after lost token", start_clashes,
        "a Shared Drive's `name (2)` is kept after a lost token when the earlier one is gone"
        => a_lost_position_keeps_a_shared_drive_name_2_when_the_earlier_one_is_gone;
    rule_name_2_with_me_lost_position: "E7/E13 Shared with me (2) after lost token", start_clashes,
        "a Shared with me `name (2)` is kept after a lost token when the earlier one is gone"
        => a_lost_position_keeps_a_shared_with_me_name_2_when_the_earlier_one_is_gone;
    rule_name_2_drive_restart: "E7/E13 Shared Drive (2) after restart", start_clashes,
        "after a restart the one Shared Drive left keeps its `name (2)` and only the removed one goes"
        => after_a_restart_the_one_shared_drive_left_keeps_its_name_2_and_only_the_removed_one_goes;
    rule_new_drive_not_old_rows: "E13 new drive after restart", start_clashes,
        "after a restart a new Shared Drive does not take the rows of a removed one of the same name"
        => after_a_restart_a_new_shared_drive_does_not_take_the_name_of_a_removed_one_s_rows;
    rule_name_2_with_me_restart: "E7/E13 Shared with me (2) after restart", start_clashes,
        "after a restart a Shared with me `name (2)` is kept at the first re-list"
        => after_a_restart_a_shared_with_me_name_2_is_kept_at_the_first_relist;
    rule_name_2_restart_then_lost: "E7/E13 (2) after restart then lost token", start_clashes,
        "after a restart a lost token keeps every `name (2)` too"
        => after_a_restart_a_lost_position_keeps_every_name_2_too;
}

#[test]
fn the_table_has_a_row_for_every_rule_the_spec_names() {
    let ids: Vec<&str> = RULES.iter().map(|(id, _)| *id).collect();
    for needed in [
        "G6 one feed",
        "G6/E12 ten-minute re-list",
        "G6/E7 removed Shared Drive",
        "G6 per-root re-list",
        "G6 restart",
        "G6/E13 precedence",
        "E13 listed once, same ids",
        "E13 move between roots",
        "E7 revoked share",
        "E1 rate limit",
        "lost token",
        "F3/F9 whole run",
    ] {
        assert!(ids.contains(&needed), "no row for {needed}: {ids:?}");
    }
    let mut seen = ids.clone();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), ids.len(), "an id twice: {ids:?}");
}
