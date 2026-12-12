//! tephra-3 PR-8 (G6, GP3, E1, E7, E13): the first index of a whole-Drive
//! source. `source add drive gdrive` answers `indexing` once the listing is
//! stored; a background pass then reads each text file and native Doc once,
//! across My Drive, every Shared Drive and Shared with me, parses it, drops
//! the bytes and moves the source to `active`. Real registry, RPC server and
//! index job against the fake Drive on a fake clock.
#![allow(dead_code)]

mod remote_support;

use remote_support::{DriveDaemon, QUIET};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::{DriveLimit, FakeDrive};

const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";

/// A Drive with text files, Docs and name-only things in every root.
fn world(d: &FakeDrive) {
    // My Drive.
    d.add_folder("f-notes", "Notes", None);
    d.add_file(
        "m1",
        "Plan.md",
        "text/markdown",
        Some("f-notes"),
        b"# Plan\n\nMy plan ^m1blk\n",
    );
    d.add_doc("doc1", "Meeting", Some("f-notes"), "# Meeting\n\nAgenda\n");
    d.add_native("sh1", "Budget", SHEET, Some("f-notes"));
    d.add_native("sc1", "Link to Team", SHORTCUT, None);
    d.add_file(
        "png1",
        "pic.png",
        "image/png",
        Some("f-notes"),
        &[0x89, b'P', b'N', b'G'],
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
        b"# Spec\n\nThe spec ^spec1\n",
    );
    d.add_file("o1", "Run.md", "text/markdown", Some("sd3"), b"# Run\n");
    // Shared with the account.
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
    d.share_with_me("sw-r1");
    // Reachable by several paths: listed (and read) once.
    d.share_with_me("both1");
    d.share_with_me("sp1");
}

/// The text files and Docs of `world`, each of which is read once.
const TEXT_FILES: usize = 7;
const DOCS: usize = 1;

/// Every content read (media or export) the fake saw, by file id: what was
/// asked of each. A file of a Shared Drive is first asked for plainly and
/// then, once Drive says not found, with `supportsAllDrives` (F5): that
/// second request is the same read.
fn reads_by_file(rig: &DriveDaemon) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for r in rig.drive.request_log().all() {
        let target = r.target();
        if r.method != "GET" || !(target.contains("alt=media") || target.contains("/export")) {
            continue;
        }
        let id = target
            .trim_start_matches("/drive/v3/files/")
            .split(['/', '?'])
            .next()
            .unwrap_or_default()
            .to_string();
        out.entry(id).or_default().push(target);
    }
    out
}

/// How many reads were asked for plainly: one per file, plus a read that was
/// asked again.
fn plain_reads(rig: &DriveDaemon) -> usize {
    reads_by_file(rig)
        .values()
        .flatten()
        .filter(|t| !t.contains("supportsAllDrives"))
        .count()
}

fn add_all(rig: &DriveDaemon) -> Value {
    rig.d.ok("source.add_drive", json!({ "name": "gdrive" }))
}

fn row(rig: &DriveDaemon) -> Value {
    rig.d.source_row("gdrive").expect("the source is listed")
}

#[test]
fn add_answers_indexing_then_the_background_pass_reads_each_file_once_and_goes_active() {
    let rig = DriveDaemon::start(world);
    // The index is held before its first read, so the add's own answer and
    // the state right after it can be looked at.
    rig.drive.hold_content_after(0);
    let reply = add_all(&rig);
    assert_eq!(reply["status"], json!("indexing"), "{reply}");
    assert_eq!(reply["index_done"], json!(0), "{reply}");
    assert_eq!(row(&rig)["status"], json!("indexing"));
    let total = reply["index_total"].as_u64().expect("a total");
    assert_eq!(total, TEXT_FILES as u64, "{reply}");
    // The listing is stored and no text is yet.
    assert!(reply["files"].as_u64().unwrap_or(0) >= 10, "{reply}");
    assert!(rig.media_reads() + rig.exports() <= 1, "nothing read yet");

    rig.drive.release_content();
    let done = rig.d.wait_active("gdrive");
    assert_eq!(done["index_done"], done["index_total"], "{done}");
    assert_eq!(done["index_total"], json!(total));

    // GP3: each text file and Doc is read once, across the roots: not twice
    // for a file that is in two roots, and nothing for a shortcut, a Sheet or
    // a binary.
    let reads = reads_by_file(&rig);
    assert_eq!(reads.len(), TEXT_FILES, "{reads:?}");
    assert_eq!(plain_reads(&rig), TEXT_FILES, "{reads:?}");
    assert_eq!(rig.exports(), DOCS, "exports");
    for (id, asked) in &reads {
        assert!(asked.len() <= 2, "{id}: {asked:?}");
        assert!(
            asked
                .iter()
                .skip(1)
                .all(|t| t.contains("supportsAllDrives")),
            "{id}: {asked:?}"
        );
    }
    let log = rig.drive.request_log().all();
    for id in ["sc1", "sh1", "png1"] {
        assert!(
            log.iter()
                .filter(|r| r.target().contains("alt=media") || r.target().contains("/export"))
                .all(|r| !r.target().contains(&format!("/files/{id}"))),
            "{id} was read"
        );
    }
    // The bytes are dropped: nothing stays cached.
    let cache = Cache::open(&rig.d.cache_path).unwrap();
    assert_eq!(cache.remote_cache_bytes("gdrive").unwrap(), 0);
    // Nothing is written to Drive.
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());
    rig.d.close();
}

#[test]
fn the_three_roots_are_all_listed_and_a_block_in_each_is_found() {
    let rig = DriveDaemon::start(world);
    add_all(&rig);
    rig.d.wait_active("gdrive");
    let paths = rig.paths("gdrive");
    for want in [
        "My Drive/Notes/Plan.md",
        "My Drive/Notes/Meeting.md",
        "My Drive/Both.md",
        "Shared Drives/Team/Specs/Spec.md",
        "Shared Drives/Ops/Run.md",
        "Shared with me/Proj/a.md",
        "Shared with me/Report.md",
    ] {
        assert!(paths.contains(&want.to_string()), "{want} in {paths:?}");
    }
    // Reachable by several paths: one row, in the first root.
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("Both.md")).count(),
        1,
        "{paths:?}"
    );
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("Spec.md")).count(),
        1,
        "{paths:?}"
    );
    // The three roots are the top of the source.
    let top: std::collections::BTreeSet<String> = rig
        .d
        .entries("gdrive")
        .iter()
        .filter_map(|e| e["rel_path"].as_str())
        .filter_map(|p| p.split('/').next())
        .map(str::to_string)
        .collect();
    assert_eq!(
        top.into_iter().collect::<Vec<_>>(),
        ["My Drive", "Shared Drives", "Shared with me"]
    );
    // The text was parsed: a block of each root is a unit of the graph.
    for (unit, block) in [
        ("@gdrive:My Drive/Notes/Plan", "m1blk"),
        ("@gdrive:Shared Drives/Team/Specs/Spec", "spec1"),
    ] {
        let reply = rig.d.rpc(
            "unit.resolve_link",
            json!({ "link": format!("[[{unit}#^{block}]]"), "from": "@gdrive:My Drive/Both" }),
        );
        assert!(reply.get("error").is_none(), "{unit}: {reply}");
    }
    rig.d.close();
}

#[test]
fn the_unit_id_of_a_file_shared_twice_is_the_same_after_a_restart_and_a_full_relist() {
    let rig = DriveDaemon::start(world);
    add_all(&rig);
    rig.d.wait_active("gdrive");
    let before = rig.listing("gdrive");
    let units = |rig: &DriveDaemon| -> Vec<String> {
        let mut u: Vec<String> = rig
            .d
            .entries("gdrive")
            .iter()
            .map(|e| format!("{}", e["unit"]))
            .collect();
        u.sort();
        u
    };
    let units_before = units(&rig);
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    assert_eq!(rig.listing("gdrive"), before);
    assert_eq!(units(&rig), units_before);
    // A lost feed position lists every root again from scratch.
    let read_before = plain_reads(&rig);
    // Something happened since the position was kept, then Drive forgot it.
    rig.drive.update_file("o1", b"# Run\n");
    rig.drive.forget_old_tokens();
    rig.poll();
    rig.d.wait_for("the index to start over and finish", || {
        (row(&rig)["status"] == json!("active") && plain_reads(&rig) >= read_before + TEXT_FILES)
            .then_some(())
    });
    assert_eq!(rig.listing("gdrive"), before);
    assert_eq!(units(&rig), units_before);
    rig.d.close();
}

#[test]
fn a_rate_limit_during_the_first_index_waits_resumes_and_reads_each_file_once() {
    let rig = DriveDaemon::start(world);
    // Drive limits every request for ten minutes from the first read.
    rig.drive.hold_content_after(0);
    add_all(&rig);
    rig.drive.rate_limit_for(
        std::time::Duration::from_secs(600),
        DriveLimit::Status429 { retry_after: true },
    );
    rig.drive.release_content();
    let syncing = rig.d.wait_for("syncing with a reset time", || {
        let r = row(&rig);
        (r["status"] == json!("syncing")).then_some(r)
    });
    assert!(
        syncing["status_reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{syncing}"
    );
    // The window passes on the fake clock; the index resumes where it was.
    rig.clock.advance(std::time::Duration::from_secs(3600));
    let done = rig.d.wait_active("gdrive");
    assert_eq!(done["index_done"], done["index_total"], "{done}");
    // Every text file was read; a limited read was tried again.
    let log = rig.drive.request_log().all();
    let mut seen = std::collections::HashMap::new();
    for r in log.iter().filter(|r| {
        r.method == "GET" && (r.target().contains("alt=media") || r.target().contains("/export"))
    }) {
        *seen.entry(r.path.clone()).or_insert(0usize) += 1;
    }
    assert_eq!(seen.len(), TEXT_FILES, "{seen:?}");
    rig.d.close();
}

#[test]
fn a_restart_in_the_middle_of_the_first_index_reads_only_what_was_not_read() {
    let rig = DriveDaemon::start(world);
    rig.drive.hold_content_after(3);
    add_all(&rig);
    rig.d.wait_for("three files read", || {
        (rig.d
            .source_row("gdrive")
            .and_then(|r| r["index_done"].as_u64())
            == Some(3))
        .then_some(())
    });
    let rig = rig.restart();
    rig.drive.release_content();
    let done = rig.d.wait_active("gdrive");
    assert_eq!(done["index_done"], done["index_total"], "{done}");
    // A read that finished before the restart is not made again: only the
    // one that was in flight is asked for twice.
    let reads = reads_by_file(&rig);
    assert_eq!(reads.len(), TEXT_FILES, "{reads:?}");
    assert!(plain_reads(&rig) <= TEXT_FILES + 1, "{reads:?}");
    rig.d.close();
}

#[test]
fn a_view_only_file_refuses_a_block_id_as_read_only_before_any_write_request() {
    let rig = DriveDaemon::start(world);
    add_all(&rig);
    rig.d.wait_active("gdrive");
    rig.drive.set_view_only("sp1", true);
    let writes = rig.writes().len();
    let heads = rig.drive.request_log().count();
    // block.ensure_id on a view-only file. The refusal comes from the live
    // read of the file's head: the same read gives the ETag a write sends as
    // `If-Match`, and Drive's word on what the account may do now (listings
    // do not carry it, and the cache has no column for it). That read is the
    // only request before the refusal, and no write request follows.
    let reply = rig.d.rpc(
        "block.ensure_id",
        json!({"unit": "@gdrive:Shared Drives/Team/Specs/Spec.md", "line": 3}),
    );
    assert_eq!(
        reply["error"]["data"]["reason"],
        json!("read_only"),
        "{reply}"
    );
    assert_eq!(rig.writes().len(), writes, "no write request");
    // Nothing but reads of the file itself came after.
    let log = rig.drive.request_log().all();
    assert!(
        log.iter().skip(heads).all(|r| r.method == "GET"),
        "{:?}",
        log.iter().skip(heads).collect::<Vec<_>>()
    );
    // Browse, search and fetch still work on it.
    let fetched = rig.d.ok(
        "unit.fetch",
        json!({"unit": "@gdrive:Shared Drives/Team/Specs/Spec.md"}),
    );
    assert!(fetched["path"].as_str().is_some(), "{fetched}");
    std::thread::sleep(QUIET);
    // A file the account can edit is not refused.
    let ok = rig.d.rpc(
        "block.ensure_id",
        json!({"unit": "@gdrive:My Drive/Notes/Plan.md", "line": 3}),
    );
    assert!(ok.get("error").is_none(), "{ok}");
    rig.d.close();
}

#[test]
fn a_saved_edit_of_a_view_only_file_is_held_as_read_only_and_no_byte_is_sent() {
    let rig = DriveDaemon::start(world);
    add_all(&rig);
    rig.d.wait_active("gdrive");
    let path = "My Drive/Notes/Plan.md";
    let file = rig.fetch_file(path);
    rig.drive.set_view_only("m1", true);
    let revision = rig.drive.head_revision("m1");
    remote_support::save(&file, b"# Plan\n\nedited by Dan\n");
    let held = rig.d.wait_for("the edit is held", || {
        let r = rig.row(path);
        let held = r.reason.as_deref().is_some_and(|w| w.contains("read_only"));
        held.then_some(r)
    });
    assert_eq!(held.state, "needs_attention", "{held:?}");
    // No upload (any request that is not a GET) was made, and Drive's copy
    // is what it was.
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());
    assert_eq!(rig.drive.upload_count("m1"), 0);
    assert_eq!(rig.drive.head_revision("m1"), revision);
    // The file is still browsable, fetchable and listed.
    assert!(rig.paths("gdrive").contains(&path.to_string()));
    rig.d.close();
}
