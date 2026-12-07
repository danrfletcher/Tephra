//! PR-15 (G17, E3, E25, F2, F12): `block.ensure_id` on a Drive text file is
//! ONE new revision made with `replace_media`, after a last look at the head
//! revision. A head that moved refuses it (`file changed, try again`); a file
//! with an edit of Dan's waiting to be sent is refused, with nothing queued.
//! A cached copy is refreshed and stays `cached`; an uncached file stays
//! `remote` with nothing kept.
//!
//! Real registry, RPC server and watcher against the PR-3 fake Drive on a
//! fake clock.
#![allow(dead_code)]

mod remote_support;

use std::time::Duration;

use remote_support::{item_rows, save, DriveDaemon, GOOGLE_TOKEN};
use serde_json::{json, Value};
use tephra_remote::testing::UploadHold;

const NOTES: &[u8] = "# Notes\n\nFirst paragraph here.\n\nSecond, with café.".as_bytes();
const CODE: &[u8] = b"def add(a, b):\n    return a + b\n";

fn drive(f: &tephra_remote::testing::FakeDrive) {
    f.add_folder("fld", "Notes", None);
    f.add_file("n1", "Notes.md", "text/markdown", Some("fld"), NOTES);
    f.add_file("c1", "calc.py", "text/x-python", Some("fld"), CODE);
    f.add_file(
        "b1",
        "logo.png",
        "image/png",
        Some("fld"),
        &[0x89, b'P', b'N', b'G'],
    );
    f.add_doc("d1", "Doc", Some("fld"), "# Doc\n\nA Google document.\n");
}

fn start() -> DriveDaemon {
    let dd = DriveDaemon::start(drive);
    dd.add_active("gdrive", "fld");
    dd
}

fn ensure(dd: &DriveDaemon, path: &str, line: u64) -> Value {
    dd.d.rpc(
        "block.ensure_id",
        json!({"unit": format!("@gdrive:{path}"), "line": line}),
    )
}

fn ensure_ok(dd: &DriveDaemon, path: &str, line: u64) -> Value {
    let reply = ensure(dd, path, line);
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"].clone()
}

fn refusal(dd: &DriveDaemon, path: &str, line: u64) -> String {
    let reply = ensure(dd, path, line);
    reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
        .to_string()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn a_paragraph_of_a_drive_file_gets_an_id_as_one_new_revision() {
    let dd = start();
    let first = dd.drive.head_revision("n1");
    let wire = ensure_ok(&dd, "Notes.md", 3);
    let id = wire["id"].as_str().expect("an id").to_string();
    assert_eq!(wire["created"], json!(true));
    assert_eq!(wire["link"], json!(format!("[[@gdrive:Notes#^{id}]]")));

    // One revision, with the text differing by exactly one ` ^id`.
    let head = dd.drive.head_revision("n1");
    assert_ne!(head, first, "Drive has a new revision");
    assert_eq!(dd.drive.upload_count("n1"), 1);
    let now = text(&dd.drive.content("n1"));
    assert_eq!(now.replacen(&format!(" ^{id}"), "", 1), text(NOTES));
    assert!(
        now.contains(&format!("First paragraph here. ^{id}\n")),
        "{now:?}"
    );
    // No final newline, multibyte text: untouched.
    assert!(now.ends_with("with café."), "{now:?}");
    // The only write there is: a media PATCH of that one file (F2).
    assert_eq!(
        dd.writes(),
        vec!["PATCH /upload/drive/v3/files/n1".to_string()]
    );

    // The item is the new revision's, and stays `remote` with nothing kept.
    let row = dd.row("Notes.md");
    assert_eq!(row.state, "remote");
    assert_eq!(row.revision.as_deref(), Some(head.as_str()));
    assert!(dd.queue().is_empty(), "nothing is queued");
    assert_eq!(
        remote_support::cache_status(&dd.d)["bytes"]
            .as_u64()
            .unwrap_or(0),
        0
    );
    // The index has it.
    let hits = dd.d.ok(
        "unit.search",
        json!({"query": "First paragraph", "scope": "all_blocks", "limit": 10}),
    );
    assert!(
        hits.as_array()
            .unwrap()
            .iter()
            .any(|h| { h["unit"] == json!("@gdrive:Notes.md") && h["block_id"] == json!(id) }),
        "{hits}"
    );
    let shown = format!(
        "{reply}{}",
        dd.d.rpc("source.list", json!({})),
        reply = wire
    );
    assert!(!shown.contains(GOOGLE_TOKEN));
}

#[test]
fn a_repeat_call_makes_no_new_revision() {
    let dd = start();
    let first = ensure_ok(&dd, "Notes.md", 3);
    let head = dd.drive.head_revision("n1");
    let again = ensure_ok(&dd, "Notes.md", 3);
    assert_eq!(again["id"], first["id"]);
    assert_eq!(again["created"], json!(false));
    assert_eq!(dd.drive.head_revision("n1"), head);
    assert_eq!(dd.drive.upload_count("n1"), 1);
}

#[test]
fn a_heading_gets_no_id_and_nothing_is_sent() {
    let dd = start();
    let wire = ensure_ok(&dd, "Notes.md", 1);
    assert_eq!(wire["id"], Value::Null);
    assert_eq!(dd.drive.upload_count("n1"), 0);
    assert!(dd.writes().is_empty());
}

#[test]
fn a_code_file_gets_its_comment_marker() {
    let dd = start();
    let reply = dd.d.rpc(
        "block.ensure_id",
        json!({"unit": "@gdrive:calc.py", "symbol": "add"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["result"]["id"].as_str().unwrap();
    let now = text(&dd.drive.content("c1"));
    assert_eq!(
        now,
        format!("def add(a, b): # ^{id}\n    return a + b\n"),
        "{now:?}"
    );
}

#[test]
fn a_cached_copy_is_refreshed_stays_cached_and_is_not_taken_for_an_edit() {
    let dd = start();
    let copy = dd.fetch_file("Notes.md");
    assert_eq!(dd.row("Notes.md").state, "cached");

    let id = ensure_ok(&dd, "Notes.md", 3)["id"]
        .as_str()
        .unwrap()
        .to_string();
    let head = dd.drive.head_revision("n1");
    // The copy holds what Drive holds, and stays cached on the new revision.
    assert_eq!(std::fs::read(&copy).unwrap(), dd.drive.content("n1"));
    assert!(text(&std::fs::read(&copy).unwrap()).contains(&format!(" ^{id}")));
    let row = dd.row("Notes.md");
    assert_eq!(row.state, "cached");
    assert_eq!(row.revision.as_deref(), Some(head.as_str()));

    // The watcher sees the copy change, and finds nothing of Dan's in it.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(dd.queue().is_empty(), "{:?}", dd.queue());
    assert_eq!(dd.row("Notes.md").state, "cached");
    assert_eq!(dd.drive.upload_count("n1"), 1, "no second upload");

    // A save of Dan's after that is an edit based on the new revision.
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    save(&copy, b"# Notes\n\nDan's text\n");
    dd.wait_state("Notes.md", "pending_upload");
    assert_eq!(
        dd.queue()[0].base_revision.as_deref(),
        Some(head.as_str()),
        "based on the revision Tephra's write made"
    );
    dd.drive.release_uploads();
    dd.wait_state("Notes.md", "cached");
}

#[test]
fn a_file_changed_on_drive_since_it_was_read_is_refused() {
    let dd = start();
    dd.drive
        .update_file("n1", b"# Notes\n\nSomeone else's text.\n");
    let head = dd.drive.head_revision("n1");
    assert_eq!(refusal(&dd, "Notes.md", 3), "file changed, try again");
    assert_eq!(dd.drive.head_revision("n1"), head, "nothing was sent");
    assert_eq!(dd.drive.upload_count("n1"), 0);
    assert!(dd.writes().is_empty());
}

#[test]
fn a_file_with_an_edit_waiting_to_be_sent_is_refused_and_nothing_is_queued() {
    let dd = start();
    let copy = dd.fetch_file("Notes.md");
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    save(&copy, b"# Notes\n\nDan's edit\n");
    dd.wait_state("Notes.md", "pending_upload");
    let queued = dd.queue().len();

    let msg = refusal(&dd, "Notes.md", 3);
    assert!(msg.contains("not sent yet"), "{msg}");
    assert_eq!(dd.queue().len(), queued, "nothing was queued");
    assert_eq!(dd.row("Notes.md").state, "pending_upload");
    dd.drive.release_uploads();
    dd.wait_state("Notes.md", "cached");
    // Drive holds Dan's text, not an ID.
    assert_eq!(dd.drive.content("n1"), b"# Notes\n\nDan's edit\n");
}

#[test]
fn a_copy_that_is_not_what_drive_gave_is_refused() {
    let dd = start();
    let copy = dd.fetch_file("Notes.md");
    // A save the watcher has not queued yet is still an edit of Dan's.
    std::fs::write(&copy, b"# Notes\n\nunsaved\n").unwrap();
    let msg = refusal(&dd, "Notes.md", 3);
    assert!(
        msg.contains("not sent yet") || msg.contains("file changed"),
        "{msg}"
    );
    assert_eq!(dd.drive.upload_count("n1"), 0);
}

#[test]
fn a_google_document_and_a_binary_file_are_refused() {
    let dd = start();
    let msg = refusal(&dd, "Doc.md", 1);
    assert!(
        msg.contains("Docs block IDs are not available yet"),
        "{msg}"
    );
    let msg = refusal(&dd, "logo.png", 1);
    assert!(
        msg.contains("binary") || msg.contains("no such unit"),
        "{msg}"
    );
    assert!(dd.writes().is_empty());
    let _ = item_rows(&dd.d.cache_path, "gdrive");
}

#[test]
fn drive_refusing_the_upload_leaves_everything_as_it_was() {
    let dd = start();
    dd.drive.fail_uploads(1, 500);
    let before = dd.row("Notes.md");
    let msg = refusal(&dd, "Notes.md", 3);
    assert!(
        msg.contains("nothing was written") || msg.contains("Google Drive"),
        "{msg}"
    );
    assert_eq!(dd.drive.content("n1"), NOTES);
    assert_eq!(dd.row("Notes.md").revision, before.revision);
    assert!(dd.queue().is_empty(), "a block ID is never queued");
    // A second try, with Drive well again, works.
    let wire = ensure_ok(&dd, "Notes.md", 3);
    assert_eq!(wire["created"], json!(true));
}

// ---------------------------------------------------------------------------
// Kinds, names, and writers at once
// ---------------------------------------------------------------------------

fn path_of(dd: &DriveDaemon, prefix: &str) -> String {
    dd.paths("gdrive")
        .into_iter()
        .find(|p| p.starts_with(prefix))
        .unwrap_or_else(|| panic!("no path starting {prefix}: {:?}", dd.paths("gdrive")))
}

fn kinds(f: &tephra_remote::testing::FakeDrive) {
    drive(f);
    f.add_native(
        "sh",
        "Sheet",
        "application/vnd.google-apps.spreadsheet",
        Some("fld"),
    );
    f.add_native(
        "sl",
        "Slides",
        "application/vnd.google-apps.presentation",
        Some("fld"),
    );
    f.add_native(
        "fm",
        "Form",
        "application/vnd.google-apps.form",
        Some("fld"),
    );
    f.add_native(
        "sc",
        "Short",
        "application/vnd.google-apps.shortcut",
        Some("fld"),
    );
    f.add_file(
        "big",
        "Big.md",
        "text/markdown",
        Some("fld"),
        b"# Big\n\nText.\n",
    );
    f.claim_size("big", 21 * 1024 * 1024);
    f.add_file(
        "lat",
        "Latin.md",
        "text/markdown",
        Some("fld"),
        &[b'c', b'a', b'f', 0xe9, b'\n'],
    );
}

#[test]
fn kinds_with_no_text_write_are_refused_and_nothing_is_sent() {
    let dd = DriveDaemon::start(kinds);
    dd.add_active("gdrive", "fld");
    for prefix in [
        "Sheet", "Slides", "Form", "Short", "Big.md", "Latin.md", "logo.png", "Doc",
    ] {
        let path = path_of(&dd, prefix);
        let reply = ensure(&dd, &path, 1);
        assert!(
            reply["error"]["message"].is_string(),
            "{path} was not refused: {reply}"
        );
    }
    assert!(dd.writes().is_empty());
}

#[test]
fn a_native_document_is_refused_with_the_reason_and_no_google_api_is_called() {
    let dd = start();
    let before = dd.drive.request_log().count();
    let msg = refusal(&dd, "Doc.md", 1);
    assert!(msg.contains("Google Doc"), "{msg}");
    assert!(
        msg.contains("Docs block IDs are not available yet"),
        "{msg}"
    );
    assert_eq!(
        dd.drive.request_log().count(),
        before,
        "no request was made"
    );
}

#[test]
fn a_sheet_is_refused_as_a_file_with_no_text_not_as_a_doc_to_come() {
    let dd = DriveDaemon::start(kinds);
    dd.add_active("gdrive", "fld");
    let path = path_of(&dd, "Sheet");
    let msg = refusal(&dd, &path, 1);
    assert!(msg.contains("not a file"), "{msg}");
    assert!(!msg.contains("not available yet"), "{msg}");
}

#[test]
fn a_drive_that_cannot_be_reached_is_refused_as_offline_and_the_cached_file_still_opens() {
    let dd = DriveDaemon::start_gated(drive);
    dd.add_active("gdrive", "fld");
    let cached = dd.fetch_file("Notes.md");
    let before = text(&dd.drive.content("n1"));
    dd.network_down();
    let msg = refusal(&dd, "Notes.md", 3);
    assert!(msg.starts_with("offline: "), "{msg}");
    assert!(msg.contains("nothing was written"), "{msg}");
    assert!(dd.writes().is_empty());
    assert_eq!(text(&dd.drive.content("n1")), before);
    assert_eq!(text(&std::fs::read(&cached).unwrap()), before);
    // It is back: the same call is made.
    dd.network_up();
    assert_eq!(ensure_ok(&dd, "Notes.md", 3)["created"], json!(true));
    assert_eq!(dd.drive.upload_count("n1"), 1);
}

#[test]
fn two_files_with_one_name_each_get_their_own_id() {
    let dd = DriveDaemon::start(|f| {
        f.add_folder("fld", "Notes", None);
        f.add_file(
            "p1",
            "Plan.md",
            "text/markdown",
            Some("fld"),
            b"# One\n\nFirst plan.\n",
        );
        f.add_file(
            "p2",
            "Plan.md",
            "text/markdown",
            Some("fld"),
            b"# Two\n\nSecond plan.\n",
        );
    });
    dd.add_active("gdrive", "fld");
    let paths = dd.paths("gdrive");
    assert_eq!(paths.len(), 2, "{paths:?}");
    let unit_of = |id: &str| -> String {
        // The path the index gave the file with this Drive id.
        remote_support::item_rows(&dd.d.cache_path, "gdrive")
            .into_iter()
            .find(|r| r.file_id.as_deref() == Some(id))
            .map(|r| r.path)
            .unwrap()
    };
    for (id, words) in [("p1", "First plan."), ("p2", "Second plan.")] {
        let path = unit_of(id);
        let wire = ensure_ok(&dd, &path, 3);
        let new_id = wire["id"].as_str().unwrap().to_string();
        assert!(
            text(&dd.drive.content(id)).contains(&format!("{words} ^{new_id}")),
            "{id}: {:?}",
            text(&dd.drive.content(id))
        );
    }
    assert_eq!(dd.drive.upload_count("p1"), 1);
    assert_eq!(dd.drive.upload_count("p2"), 1);
}

#[test]
fn an_unsafe_name_is_written_by_its_id_and_nothing_lands_outside_the_cache() {
    let long = format!("{}.md", "n".repeat(300));
    let dd = DriveDaemon::start(move |f| {
        f.add_folder("fld", "Notes", None);
        f.add_file(
            "u1",
            "../escape.md",
            "text/markdown",
            Some("fld"),
            b"# Dots\n\nA paragraph.\n",
        );
        f.add_file(
            "u2",
            &long,
            "text/markdown",
            Some("fld"),
            b"# Long\n\nA paragraph.\n",
        );
    });
    dd.add_active("gdrive", "fld");
    let before = remote_support::cache_status(&dd.d)["bytes"]
        .as_u64()
        .unwrap_or(0);
    let path_of_id = |id: &str| {
        remote_support::item_rows(&dd.d.cache_path, "gdrive")
            .into_iter()
            .find(|r| r.file_id.as_deref() == Some(id))
            .map(|r| r.path)
            .unwrap()
    };
    // `../escape.md` is one safe name, and the ID goes into that file by its
    // Drive id.
    let wire = ensure_ok(&dd, &path_of_id("u1"), 3);
    assert_eq!(wire["created"], json!(true));
    assert_eq!(dd.drive.upload_count("u1"), 1);
    assert!(text(&dd.drive.content("u1")).contains(" ^"));
    // A name over 255 bytes is shortened with a hash, which drops its
    // extension: the file is then a file of another type, and is refused
    // with nothing sent. Either way nothing is written by a local path.
    let reply = ensure(&dd, &path_of_id("u2"), 3);
    assert!(
        reply["error"]["message"].is_string() || reply["result"]["created"] == json!(true),
        "{reply}"
    );
    assert_eq!(
        remote_support::cache_status(&dd.d)["bytes"]
            .as_u64()
            .unwrap_or(0),
        before,
        "nothing was kept"
    );
    // Nothing was written beside the daemon's data but its own cache.
    let only_uploads = dd.writes();
    assert!(
        only_uploads
            .iter()
            .all(|w| w == "PATCH /upload/drive/v3/files/u1"
                || w == "PATCH /upload/drive/v3/files/u2"),
        "{only_uploads:?}"
    );
}

#[test]
fn two_calls_at_once_on_one_file_lose_neither_id() {
    let dd = std::sync::Arc::new(start());
    let first = {
        let dd = dd.clone();
        std::thread::spawn(move || ensure(&dd, "Notes.md", 3))
    };
    let second = {
        let dd = dd.clone();
        std::thread::spawn(move || ensure(&dd, "Notes.md", 5))
    };
    let (a, b) = (first.join().unwrap(), second.join().unwrap());
    // The second to take the file's lock reads the revision the first left,
    // so both are made, neither is lost and neither is asked again.
    let mut ids = Vec::new();
    for reply in [a, b] {
        assert!(reply.get("error").is_none(), "{reply}");
        ids.push(reply["result"]["id"].as_str().unwrap().to_string());
    }
    assert_eq!(dd.drive.upload_count("n1"), 2);
    let now = text(&dd.drive.content("n1"));
    assert_eq!(now.matches(" ^").count(), 2, "{now:?}");
    assert!(
        now.contains(&format!("First paragraph here. ^{}", ids[0])),
        "{now:?}"
    );
    assert!(now.contains(&format!("with café. ^{}", ids[1])), "{now:?}");
    assert_ne!(ids[0], ids[1]);
}

/// E3 (G17 "it changes between the read and the write"): an edit that lands
/// while the upload is on its way is not overwritten. The write carries the
/// ETag it was planned on, Drive refuses it, and the other edit is what is
/// left.
#[test]
fn an_edit_that_lands_while_the_upload_is_held_is_not_overwritten() {
    let dd = std::sync::Arc::new(start());
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    let call = {
        let dd = dd.clone();
        std::thread::spawn(move || ensure(&dd, "Notes.md", 3))
    };
    // The call has read the file, planned, checked the revision and sent.
    let start_wait = std::time::Instant::now();
    while dd.drive.uploads_held() == 0 {
        assert!(start_wait.elapsed() < Duration::from_secs(20), "no upload");
        std::thread::sleep(Duration::from_millis(20));
    }
    let theirs = b"# Notes\n\nFirst paragraph here.\n\nSecond paragraph changed by someone else.";
    dd.drive.update_file("n1", theirs);
    let head = dd.drive.head_revision("n1");
    dd.drive.release_uploads();

    let reply = call.join().unwrap();
    assert_eq!(
        reply["error"]["message"].as_str(),
        Some("file changed, try again"),
        "{reply}"
    );
    assert_eq!(dd.drive.content("n1"), theirs, "the other edit is kept");
    assert_eq!(dd.drive.head_revision("n1"), head, "no new revision");
    assert_eq!(dd.drive.upload_count("n1"), 0);
    // The one PATCH went out and Drive refused it.
    assert_eq!(dd.writes(), ["PATCH /upload/drive/v3/files/n1"]);
    assert!(!text(&dd.drive.content("n1")).contains(" ^"));

    // Asked again after the next sync, it is made on the new text.
    dd.poll_applied();
    assert_eq!(dd.row("Notes.md").revision.as_deref(), Some(head.as_str()));
    let id = ensure_ok(&dd, "Notes.md", 5)["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text(&dd.drive.content("n1")).contains(&format!("someone else. ^{id}")));
}

/// R10: on a Drive that does not honour `If-Match`, the write goes through
/// over the other edit. The revision list shows it afterwards (another
/// revision between the one planned on and the one made), and the answer
/// says so, with the version history named; the block ID is in the file and
/// the copy and the index follow it.
#[test]
fn a_drive_that_ignores_if_match_has_the_overwrite_reported() {
    let dd = std::sync::Arc::new(start());
    dd.drive.ignore_if_match();
    dd.drive.hold_uploads(UploadHold::BeforeApply);
    let call = {
        let dd = dd.clone();
        std::thread::spawn(move || ensure(&dd, "Notes.md", 3))
    };
    let start_wait = std::time::Instant::now();
    while dd.drive.uploads_held() == 0 {
        assert!(start_wait.elapsed() < Duration::from_secs(20), "no upload");
        std::thread::sleep(Duration::from_millis(20));
    }
    dd.drive.update_file(
        "n1",
        b"# Notes\n\nFirst paragraph here.\n\nChanged by someone else.",
    );
    let theirs = dd.drive.head_revision("n1");
    dd.drive.release_uploads();

    let reply = call.join().unwrap();
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| {
        panic!("an overwrite is reported, not answered as a plain success: {reply}")
    });
    assert!(message.contains("version history"), "{message}");
    assert!(message.contains("@gdrive:Notes.md"), "{message}");
    // What Drive has is the write; the other edit is the revision before it.
    assert_eq!(dd.drive.upload_count("n1"), 1);
    assert!(text(&dd.drive.content("n1")).contains("First paragraph here. ^"));
    assert_ne!(dd.drive.head_revision("n1"), theirs);
    // The cache follows what Drive has, so the next sync does not see a
    // change of ours as someone else's.
    let head = dd.drive.head_revision("n1");
    assert_eq!(dd.row("Notes.md").revision.as_deref(), Some(head.as_str()));
}

/// R10, the other side: where `If-Match` is honoured the check after the
/// write finds nothing to report, and a write with no other edit is a plain
/// success on a Drive that ignores the header too.
#[test]
fn a_write_with_no_other_edit_is_not_reported_as_an_overwrite() {
    let dd = start();
    dd.drive.ignore_if_match();
    let wire = ensure_ok(&dd, "Notes.md", 3);
    assert_eq!(wire["created"], json!(true));
    // A second revision in a row: still in order.
    let wire = ensure_ok(&dd, "Notes.md", 5);
    assert_eq!(wire["created"], json!(true));
    assert_eq!(dd.drive.upload_count("n1"), 2);
}
