//! PR-15 (G16, E3, E15, E25, F2): when a file is renamed in Google Drive, the
//! `[[@gdrive:...]]` links to it in the source's other text files are fixed by
//! ONE new revision of each linking file (`replace_media`, Drive's only
//! write), the renamed file itself untouched. A linking file that has an edit
//! waiting to be sent waits until it is clean; a refused upload is tried again
//! at the next sync.
#![allow(dead_code)]

mod remote_support;

use remote_support::{save, DriveDaemon, MemStore, Tuning, GOOGLE_TOKEN};
use std::time::Duration;

use serde_json::{json, Value};
use tephra_remote::testing::UploadHold;

const SETUP: &[u8] = b"# Setup\n\nSteps.\n";
const README: &[u8] = b"# Atlas\r\n\r\nInstall: [[@gdrive:Setup.md]]\r\n";
const OTHER: &[u8] =
    "# Other\n\ncaf\u{e9} [[@gdrive:Setup.md|the setup]] and [[@gdrive:Setup.md#^abc123]]"
        .as_bytes();
const QUIET: &[u8] = b"# Quiet\n\nNo links here.\n";

fn drive(f: &tephra_remote::testing::FakeDrive) {
    f.add_folder("fld", "Atlas", None);
    f.add_file("s1", "Setup.md", "text/markdown", Some("fld"), SETUP);
    f.add_file("r1", "README.md", "text/markdown", Some("fld"), README);
    f.add_file("o1", "Other.md", "text/markdown", Some("fld"), OTHER);
    f.add_file("q1", "Quiet.md", "text/markdown", Some("fld"), QUIET);
}

fn start() -> DriveDaemon {
    start_with(drive)
}

fn start_with(build: fn(&tephra_remote::testing::FakeDrive)) -> DriveDaemon {
    let dd = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        build,
    );
    dd.add_active("gdrive", "fld");
    dd
}

fn fixes(dd: &DriveDaemon) -> Vec<Value> {
    dd.d.ok("fix.list", json!({})).as_array().unwrap().clone()
}

fn fix_files(dd: &DriveDaemon, id: i64) -> Vec<tephrad::fixes::log::FileEntry> {
    let entry = tephra_cache::Cache::open_read_only(&dd.d.cache_path)
        .unwrap()
        .get_fix_log(id)
        .unwrap()
        .expect("the entry is in the log");
    tephrad::fixes::FixDetail::parse(entry.detail_json.as_deref()).files
}

fn wait_fix(dd: &DriveDaemon, status: &str) -> Value {
    dd.d.wait_for(&format!("a fix that is {status}"), || {
        fixes(dd).into_iter().find(|f| f["status"] == json!(status))
    })
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}

#[test]
fn a_rename_in_drive_fixes_each_linking_file_by_one_new_revision() {
    let dd = start();
    let setup_rev = dd.drive.head_revision("s1");
    let quiet_rev = dd.drive.head_revision("q1");
    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    let entry = wait_fix(&dd, "applied");

    assert_eq!(entry["old"], json!("Setup.md"));
    assert_eq!(entry["new"], json!("Install.md"));
    assert_eq!(entry["files_changed"], json!(2));
    // One revision each for the two linking files, and CRLF, multibyte text,
    // the alias, the missing final newline and the block link are kept.
    assert_eq!(dd.drive.upload_count("r1"), 1);
    assert_eq!(dd.drive.upload_count("o1"), 1);
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\r\n\r\nInstall: [[@gdrive:Install.md]]\r\n"
    );
    assert_eq!(
        text(dd.drive.content("o1")),
        "# Other\n\ncaf\u{e9} [[@gdrive:Install.md|the setup]] and [[@gdrive:Install.md#^abc123]]"
    );
    // F2: nothing else was written: not the renamed file, not a file with no
    // link to it, and nothing was moved, renamed or deleted.
    assert_eq!(dd.drive.upload_count("s1"), 0);
    assert_eq!(dd.drive.upload_count("q1"), 0);
    assert_eq!(dd.drive.head_revision("s1"), setup_rev);
    assert_eq!(dd.drive.head_revision("q1"), quiet_rev);
    let mut writes = dd.writes();
    writes.sort();
    assert_eq!(
        writes,
        vec![
            "PATCH /upload/drive/v3/files/o1".to_string(),
            "PATCH /upload/drive/v3/files/r1".to_string()
        ]
    );
    // The index and the items follow the new revisions at once: nothing is
    // queued and a poll finds nothing to read again.
    assert!(dd.queue().is_empty());
    for (path, id) in [("README.md", "r1"), ("Other.md", "o1")] {
        let row = dd.row(path);
        assert_eq!(row.state, "remote", "{path}");
        assert_eq!(
            row.revision.as_deref(),
            Some(dd.drive.head_revision(id).as_str())
        );
    }
    let reads = dd.media_reads();
    dd.poll();
    assert_eq!(dd.media_reads(), reads, "the next poll reads nothing");
    assert_eq!(fixes(&dd).len(), 1);
    let shown = dd.d.rpc("fix.list", json!({})).to_string();
    assert!(!shown.contains(GOOGLE_TOKEN));
}

#[test]
fn a_cached_linking_file_is_refreshed_and_stays_cached() {
    let dd = start();
    let copy = dd.fetch_file("README.md");
    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    wait_fix(&dd, "applied");
    assert_eq!(std::fs::read(&copy).unwrap(), dd.drive.content("r1"));
    assert_eq!(dd.row("README.md").state, "cached");
    // The watcher does not take the new copy for an edit of Dan's.
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(dd.queue().is_empty());
    assert_eq!(dd.drive.upload_count("r1"), 1);
}

/// Only README.md links to Setup.md: the fake holds EVERY upload while one is
/// held, so a second linking file would be held with it.
fn drive_one_linker(f: &tephra_remote::testing::FakeDrive) {
    drive(f);
    f.update_file("o1", b"# Other\n\nNo links.\n");
}

#[test]
fn a_linking_file_with_an_edit_waiting_to_be_sent_waits_and_is_fixed_when_clean() {
    let dd = start_with(drive_one_linker);
    let copy = dd.fetch_file("README.md");
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    save(&copy, b"# Atlas\n\nMy words [[@gdrive:Setup.md]]\n");
    dd.wait_state("README.md", "pending_upload");

    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    // README.md waits, and its upload is not disturbed.
    let waiting = wait_fix(&dd, "partial");
    let files = fix_files(&dd, waiting["id"].as_i64().unwrap());
    let reason = format!("{files:?}");
    assert!(reason.contains("not sent yet"), "{reason}");
    assert_eq!(dd.drive.upload_count("r1"), 0);

    // The upload goes; the next sync fixes the file on top of it, with its
    // own revision check.
    dd.drive.release_uploads();
    dd.wait_state("README.md", "cached");
    assert_eq!(dd.drive.upload_count("r1"), 1, "Dan's edit");
    dd.poll();
    dd.d.wait_for("the fix on top of the edit", || {
        (dd.drive.upload_count("r1") == 2).then_some(())
    });
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\n\nMy words [[@gdrive:Install.md]]\n"
    );
    let entry = wait_fix(&dd, "applied");
    assert_eq!(entry["new"], json!("Install.md"));
}

#[test]
fn drive_refusing_the_revision_leaves_the_file_and_the_fix_is_tried_at_the_next_sync() {
    let dd = start();
    dd.drive.fail_uploads(1, 500);
    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    // The failed file keeps its old text; no half of a fix is claimed.
    let first = fixes(&dd);
    assert!(
        first.iter().all(|f| f["status"] != json!("applied")),
        "{first:?}"
    );
    assert!(dd.queue().is_empty(), "a link fix is never queued");

    dd.poll();
    wait_fix(&dd, "applied");
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\r\n\r\nInstall: [[@gdrive:Install.md]]\r\n"
    );
    assert_eq!(
        text(dd.drive.content("o1")),
        "# Other\n\ncaf\u{e9} [[@gdrive:Install.md|the setup]] and [[@gdrive:Install.md#^abc123]]"
    );
}

#[test]
fn a_linking_file_that_changed_in_the_same_sync_is_fixed_on_its_new_text() {
    let dd = start();
    // README.md moves on under the rename: the sync reads its new text and
    // the rename together, and the fix is made on that revision.
    dd.drive
        .update_file("r1", b"# Atlas\n\nNew words [[@gdrive:Setup.md]]\n");
    dd.drive.rename_file("s1", "Install.md");
    dd.poll_applied();
    wait_fix(&dd, "applied");
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\n\nNew words [[@gdrive:Install.md]]\n"
    );
    // Someone's text was never replaced by an older fix.
    assert_eq!(dd.drive.upload_count("r1"), 1);
}

// ---------------------------------------------------------------------------
// Every kind of change of a Drive file's place (G9): a rename, a move to
// another folder, a rename of the folder it is in.
// ---------------------------------------------------------------------------

struct Kind {
    name: &'static str,
    build: fn(&tephra_remote::testing::FakeDrive),
    act: fn(&tephra_remote::testing::FakeDrive),
    old: &'static str,
    new: &'static str,
}

fn linkers(f: &tephra_remote::testing::FakeDrive, old: &str) {
    let text = format!("# Atlas\n\nSee [[@gdrive:{old}]] and [[@gdrive:{old}|it]].\n");
    f.add_file(
        "r1",
        "README.md",
        "text/markdown",
        Some("fld"),
        text.as_bytes(),
    );
    let text = format!("# Other\n\nAlso [[@gdrive:{old}#^abc123]]\n");
    f.add_file(
        "o1",
        "Other.md",
        "text/markdown",
        Some("fld"),
        text.as_bytes(),
    );
}

#[test]
fn every_kind_of_change_of_place_fixes_every_referrer_by_one_revision_each() {
    let kinds = [
        Kind {
            name: "rename",
            build: |f| {
                f.add_folder("fld", "Atlas", None);
                f.add_file("s1", "Setup.md", "text/markdown", Some("fld"), SETUP);
                linkers(f, "Setup.md");
            },
            act: |f| f.rename_file("s1", "Install.md"),
            old: "Setup.md",
            new: "Install.md",
        },
        Kind {
            name: "move to another folder",
            build: |f| {
                f.add_folder("fld", "Atlas", None);
                f.add_folder("dd", "Docs", Some("fld"));
                f.add_folder("ar", "Archive", Some("fld"));
                f.add_file("s1", "Setup.md", "text/markdown", Some("dd"), SETUP);
                linkers(f, "Docs/Setup.md");
            },
            act: |f| f.move_file("s1", "ar"),
            old: "Docs/Setup.md",
            new: "Archive/Setup.md",
        },
        Kind {
            name: "rename of its folder",
            build: |f| {
                f.add_folder("fld", "Atlas", None);
                f.add_folder("dd", "Docs", Some("fld"));
                f.add_file("s1", "Setup.md", "text/markdown", Some("dd"), SETUP);
                linkers(f, "Docs/Setup.md");
            },
            act: |f| f.rename_file("dd", "Guides"),
            old: "Docs/Setup.md",
            new: "Guides/Setup.md",
        },
    ];
    for kind in kinds {
        let dd = start_with(kind.build);
        (kind.act)(&dd.drive);
        dd.poll_applied();
        let entry = wait_fix(&dd, "applied");
        assert_eq!(entry["old"], json!(kind.old), "{}", kind.name);
        assert_eq!(entry["new"], json!(kind.new), "{}", kind.name);
        assert_eq!(entry["files_changed"], json!(2), "{}", kind.name);
        assert_eq!(
            text(dd.drive.content("r1")),
            format!(
                "# Atlas\n\nSee [[@gdrive:{0}]] and [[@gdrive:{0}|it]].\n",
                kind.new
            ),
            "{}",
            kind.name
        );
        assert_eq!(
            text(dd.drive.content("o1")),
            format!("# Other\n\nAlso [[@gdrive:{}#^abc123]]\n", kind.new),
            "{}",
            kind.name
        );
        assert_eq!(dd.drive.upload_count("r1"), 1, "{}", kind.name);
        assert_eq!(dd.drive.upload_count("o1"), 1, "{}", kind.name);
        assert_eq!(
            dd.drive.upload_count("s1"),
            0,
            "{}: the moved file",
            kind.name
        );
        dd.d.close();
    }
}

// ---------------------------------------------------------------------------
// E14: the daemon stops in the middle of a fix's upload
// ---------------------------------------------------------------------------

#[test]
fn e14_stopped_after_the_revision_landed_the_fix_is_not_made_twice() {
    let dd = start_with(drive_one_linker);
    dd.drive.hold_uploads(UploadHold::AfterApply);
    dd.drive.rename_file("s1", "Install.md");
    // The poll that sees the rename starts the fix; its upload is applied
    // and held before the answer.
    dd.clock.advance(std::time::Duration::from_secs(61));
    dd.d.wait_for("the revision to land", || {
        (dd.drive.upload_count("r1") == 1).then_some(())
    });
    let landed = dd.drive.head_revision("r1");

    let dd = dd.restart_tuned(
        |_| {},
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
    );
    dd.drive.release_uploads();
    dd.poll();
    dd.poll();
    // The file Drive holds is the fixed one, with one revision of ours.
    assert_eq!(dd.drive.upload_count("r1"), 1, "no second revision");
    assert_eq!(dd.drive.head_revision("r1"), landed);
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\r\n\r\nInstall: [[@gdrive:Install.md]]\r\n"
    );
    // The fix is not left waiting for ever.
    let open = fixes(&dd)
        .into_iter()
        .filter(|f| f["status"] == json!("pending") || f["status"] == json!("partial"))
        .count();
    assert_eq!(open, 0, "{:?}", fixes(&dd));
    dd.d.close();
}

#[test]
fn e14_stopped_before_the_bytes_were_applied_the_fix_is_made_once_after_restart() {
    let dd = start_with(drive_one_linker);
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    dd.drive.rename_file("s1", "Install.md");
    dd.clock.advance(std::time::Duration::from_secs(61));
    dd.d.wait_for("the request to be at Drive", || {
        (dd.drive.uploads_held() == 1).then_some(())
    });
    assert_eq!(dd.drive.upload_count("r1"), 0);

    let dd = dd.restart_tuned(
        |_| {},
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
    );
    dd.drive.release_uploads();
    dd.poll();
    dd.poll();
    dd.d.wait_for("the fix", || {
        (dd.drive.upload_count("r1") == 1).then_some(())
    });
    assert_eq!(
        text(dd.drive.content("r1")),
        "# Atlas\r\n\r\nInstall: [[@gdrive:Install.md]]\r\n"
    );
    dd.poll();
    assert_eq!(dd.drive.upload_count("r1"), 1, "made once");
    dd.d.close();
}

// ---------------------------------------------------------------------------
// A block ID and a link fix on one file at once
// ---------------------------------------------------------------------------

#[test]
fn a_block_id_racing_a_link_fix_on_one_file_loses_neither_change() {
    let dd = std::sync::Arc::new(start_with(drive_one_linker));
    dd.drive.rename_file("s1", "Install.md");
    let asker = {
        let dd = dd.clone();
        std::thread::spawn(move || {
            dd.d.rpc(
                "block.ensure_id",
                json!({"unit": "@gdrive:README.md", "line": 3}),
            )
        })
    };
    dd.poll();
    let reply = asker.join().unwrap();
    // Whichever of the block ID and the fix took the file's lock first, the
    // other reads the revision it left: the block ID is made at once, with
    // no second ask.
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["result"]["id"].as_str().expect("an id").to_string();
    // And the fix, if it waited, is made at the next sync.
    for _ in 0..3 {
        dd.poll();
    }
    let now = text(dd.drive.content("r1"));
    assert!(now.contains("[[@gdrive:Install.md]]"), "{now:?}");
    assert_eq!(now.matches(&format!(" ^{id}")).count(), 1, "{now:?}");
    assert_eq!(now.matches(" ^").count(), 1, "{now:?}");
}

/// T9: a fix that is waiting for the file's lock starts from what the write
/// ahead of it left. The block ID's upload is held, the rename is seen by a
/// poll (its fix waits for the lock), the upload goes: the fix reads the
/// revision the block ID made, not the one it had before it waited, so it
/// is made at once and no round is used up waiting for a sync that has
/// nothing new to read.
#[test]
fn a_link_fix_waiting_for_a_block_id_starts_from_the_revision_it_left() {
    let dd = std::sync::Arc::new(start_with(drive_one_linker));
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    let asker = {
        let dd = dd.clone();
        std::thread::spawn(move || {
            dd.d.rpc(
                "block.ensure_id",
                json!({"unit": "@gdrive:README.md", "line": 3}),
            )
        })
    };
    let started = std::time::Instant::now();
    while dd.drive.uploads_held() == 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "no upload");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The block ID holds the file's lock, its upload at Drive. The poll
    // that sees the rename starts the fix, which reads the file's row and
    // then waits for the lock.
    dd.drive.rename_file("s1", "Install.md");
    let poll = {
        let dd = dd.clone();
        std::thread::spawn(move || dd.poll())
    };
    std::thread::sleep(Duration::from_millis(700));
    dd.drive.release_uploads();
    let reply = asker.join().unwrap();
    poll.join().unwrap();
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["result"]["id"].as_str().expect("an id").to_string();

    // The fix was made by that same poll, on top of the block ID.
    let now = text(dd.drive.content("r1"));
    assert!(now.contains("[[@gdrive:Install.md]]"), "{now:?}");
    assert_eq!(now.matches(&format!(" ^{id}")).count(), 1, "{now:?}");
    assert_eq!(dd.drive.upload_count("r1"), 2, "the block ID, then the fix");
}

/// E3: an edit that lands while a link fix's upload is held is not
/// overwritten: Drive refuses the write (the ETag it carries is stale), the
/// other edit stays, and the fix is made on the new text at a later sync.
#[test]
fn an_edit_that_lands_while_a_fix_upload_is_held_is_kept_and_the_fix_waits() {
    let dd = std::sync::Arc::new(start_with(drive_one_linker));
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    dd.drive.rename_file("s1", "Install.md");
    let poll = {
        let dd = dd.clone();
        std::thread::spawn(move || dd.poll())
    };
    let started = std::time::Instant::now();
    while dd.drive.uploads_held() == 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "no upload");
        std::thread::sleep(Duration::from_millis(20));
    }
    let theirs = b"# Atlas\n\nSomeone else wrote this [[@gdrive:Setup.md]]\n";
    dd.drive.update_file("r1", theirs);
    dd.drive.release_uploads();
    poll.join().unwrap();

    // Drive refused the held write: the other edit is what Drive has, with
    // no new revision, and the row waits to be tried again at a later sync.
    assert_eq!(dd.drive.upload_count("r1"), 0, "no write made it");
    assert_eq!(dd.drive.content("r1"), theirs, "the other edit is kept");
    let files = fix_files(&dd, 1);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].status, "pending", "{files:?}");
    assert!(
        files[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("moved while the fix was made"),
        "{files:?}"
    );
}

/// R10: on a Drive that does not honour `If-Match`, the fix's upload goes
/// through over the other edit. The revision list shows it afterwards: the
/// fix stays in Drive, and its row needs a person, with the version history
/// named.
#[test]
fn a_drive_that_ignores_if_match_has_the_overwrite_of_a_fix_reported() {
    let dd = std::sync::Arc::new(start_with(drive_one_linker));
    dd.drive.ignore_if_match();
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    dd.drive.rename_file("s1", "Install.md");
    let poll = {
        let dd = dd.clone();
        std::thread::spawn(move || dd.poll())
    };
    let started = std::time::Instant::now();
    while dd.drive.uploads_held() == 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "no upload");
        std::thread::sleep(Duration::from_millis(20));
    }
    dd.drive.update_file(
        "r1",
        b"# Atlas\n\nSomeone else wrote this [[@gdrive:Setup.md]]\n",
    );
    dd.drive.release_uploads();
    poll.join().unwrap();

    // The upload made its revision over the other edit...
    assert_eq!(dd.drive.upload_count("r1"), 1);
    assert!(text(dd.drive.content("r1")).contains("[[@gdrive:Install.md]]"));
    // ...and the entry says a person has to look.
    let files = fix_files(&dd, 1);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].status, "needs_manual_fix", "{files:?}");
    assert!(
        files[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("version history"),
        "{files:?}"
    );
}
