//! PR-16 (E19, E15, G16): anything uncertain in a native Doc writes NOTHING
//! and says why: a link that crosses a style boundary, a paragraph that is
//! not the only one with its text, a Doc that moved since it was read (the
//! check before the write, and Docs' own rejection of the revision). The
//! row stays pending, and at the next sync, after a fresh read (the fix
//! clock moves, nothing is waited for), it is tried again.
#![allow(dead_code)]

mod docs_rig;
mod remote_support;

use docs_rig::{start, DOC};
use serde_json::json;
use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};

fn assert_untouched(rig: &docs_rig::Rig, before: &FakeDoc) {
    assert_eq!(rig.doc().full_text(), before.full_text());
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0, "nothing was written");
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());
}

#[test]
fn two_identical_paragraphs_have_no_unique_match_and_nothing_is_written() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."))
        .paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc.clone());
    rig.rename_plan();
    let row = rig.wait_pending();
    let reason = row.reason.unwrap();
    assert!(reason.contains("needs attention"), "{reason}");
    assert!(reason.contains("no unique match"), "{reason}");
    assert_untouched(&rig, &doc);

    // E15: it stays pending; once the Doc has one such paragraph, the next
    // sync (after a fresh read) fixes it.
    rig.dd.drive.edit_doc(DOC, |d| {
        *d = FakeDoc::new()
            .paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."))
            .paragraph(FakeParagraph::plain("Read it again."));
    });
    rig.sync();
    rig.sync();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first.\nRead it again.\n"
    );
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
}

#[test]
fn a_link_that_crosses_a_style_boundary_is_not_written() {
    let doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("see ", RunStyle::plain())
            // Underline is a style the export draws nothing for: the index
            // sees the whole link, and the Doc has it in two styles.
            .run("[[@gdrive:", RunStyle::underline())
            .run("Plan.md]] now", RunStyle::plain()),
    );
    let rig = start(doc.clone());
    rig.rename_plan();
    let reason = rig.wait_pending().reason.unwrap();
    assert!(reason.contains("needs attention"), "{reason}");
    assert!(reason.contains("style"), "{reason}");
    assert_untouched(&rig, &doc);
}

#[test]
fn a_link_with_no_paragraph_in_the_doc_is_not_guessed() {
    // The index has the link (the export), but the structure the Docs API
    // reports does not have a paragraph with that text: nothing is written.
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc.clone());
    // The Doc changes under the index without a new revision the index saw:
    // only the structure answer differs.
    rig.dd.drive.replace_doc_structure(
        DOC,
        FakeDoc::new().paragraph(FakeParagraph::plain("Something else entirely.")),
    );
    rig.rename_plan();
    let reason = rig.wait_pending().reason.unwrap();
    assert!(reason.contains("no unique match"), "{reason}");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
}

#[test]
fn a_doc_edited_since_the_index_read_it_is_read_again_and_fixed_as_it_is_now() {
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc);
    // Somebody edits the Doc before the rename: the poll that brings the
    // rename brings the edit, and the fix is made on the new text, never on
    // what the index had before.
    rig.dd.drive.edit_doc(DOC, |d| {
        *d = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first!"));
    });
    rig.rename_plan();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first!\n"
    );
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
}

#[test]
fn a_doc_that_moves_while_the_fix_is_made_is_caught_before_the_write() {
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc);
    rig.dd.drive.rename_file("p1", "Roadmap.md");
    // The Doc is edited right after the fix has read its structure.
    rig.dd.drive.edit_doc_after_read(1, |d| {
        *d = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first?"));
    });
    rig.dd.poll_applied();
    let reason = rig.wait_pending().reason.unwrap();
    assert!(reason.contains("needs attention"), "{reason}");
    assert!(reason.contains("nothing was written"), "{reason}");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    rig.sync();
    rig.sync();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first?\n"
    );
}

#[test]
fn docs_own_rejection_of_a_stale_revision_writes_nothing_and_needs_attention() {
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc);
    rig.dd.drive.rename_file("p1", "Roadmap.md");
    // The check before the write reads the Doc twice; the edit lands after
    // the second read, so only Docs' own check can catch it.
    rig.dd.drive.edit_doc_after_read(2, |d| {
        *d = FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first?"));
    });
    rig.dd.poll_applied();
    let reason = rig.wait_pending().reason.unwrap();
    assert!(reason.contains("moved while the fix was made"), "{reason}");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0, "Docs took nothing");
    // The rejected request was sent: it carried the revision.
    assert!(rig
        .dd
        .drive
        .request_log()
        .all()
        .iter()
        .any(|r| r.method == "POST" && r.path.ends_with(":batchUpdate")));
    rig.sync();
    rig.sync();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first?\n"
    );
}

#[test]
fn a_refusal_that_does_not_clear_ends_as_needs_manual_fix_with_its_reason_and_no_token() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."))
        .paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."));
    let rig = start(doc.clone());
    rig.rename_plan();
    let mut shown = String::new();
    for _ in 0..6 {
        rig.sync();
        shown.push_str(&rig.dd.d.rpc("fix.list", serde_json::json!({})).to_string());
        if rig
            .fixes()
            .iter()
            .any(|f| f["status"] == "needs_manual_fix")
        {
            break;
        }
    }
    let entry = rig.wait_fix("needs_manual_fix");
    let files = format!("{:?}", rig.fix_files(entry["id"].as_i64().unwrap()));
    assert!(files.contains("no unique match"), "{files}");
    assert_untouched(&rig, &doc);
    shown.push_str(&files);
    shown.push_str(&format!("{:?}", rig.pending()));
    assert!(!shown.contains(remote_support::GOOGLE_TOKEN), "{shown}");
    assert!(!shown.contains("Bearer"), "{shown}");
}

fn source_status(rig: &docs_rig::Rig) -> String {
    rig.dd.d.source_row("gdrive").expect("the source")["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn one_link_doc() -> FakeDoc {
    FakeDoc::new().paragraph(FakeParagraph::plain("Read [[@gdrive:Plan.md]] first."))
}

#[test]
fn a_lost_reply_is_not_written_twice() {
    let rig = start(one_link_doc());
    // Docs takes the batch and the reply is lost: the same as a daemon
    // that stops between the write and recording it.
    rig.dd.drive.lose_next_batch_reply();
    rig.rename_plan();
    rig.dd.d.wait_for("the one batch", || {
        (rig.dd.drive.doc_batches(DOC) == 1).then_some(())
    });
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first.\n"
    );
    // The next syncs read the Doc again: the new text is already there, so
    // nothing is written again, and the row ends.
    for _ in 0..3 {
        rig.sync();
    }
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1, "never twice");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first.\n"
    );
    rig.dd.d.wait_for("nothing left pending", || {
        rig.pending().is_empty().then_some(())
    });
}

#[test]
fn a_doc_deleted_between_read_and_write_is_not_written_and_the_fix_is_dropped() {
    let rig = start(one_link_doc());
    rig.dd.drive.fail_next_writes(1, 404);
    rig.rename_plan();
    rig.dd.d.wait_for("the fix to end", || {
        (!rig.fixes().is_empty() && rig.pending().is_empty()).then_some(())
    });
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    assert_eq!(rig.doc().full_text(), "Read [[@gdrive:Plan.md]] first.\n");
}

#[test]
fn a_rate_limit_keeps_the_fix_pending_with_nothing_written_and_it_goes_through_after() {
    let rig = start(one_link_doc());
    rig.dd.drive.rate_limit_writes_for(
        std::time::Duration::from_secs(120),
        tephra_remote::testing::DriveLimit::Status429 { retry_after: true },
    );
    rig.rename_plan();
    rig.wait_pending();
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    assert_eq!(rig.doc().full_text(), "Read [[@gdrive:Plan.md]] first.\n");
    // The window passes on the fake clock; the next sync goes through.
    rig.dd.clock.advance(std::time::Duration::from_secs(600));
    rig.sync();
    rig.sync();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "Read [[@gdrive:Roadmap.md]] first.\n"
    );
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
}

#[test]
fn a_rejected_sign_in_is_auth_required_and_nothing_is_written() {
    let rig = start(one_link_doc());
    rig.dd.drive.fail_next_writes(1, 401);
    rig.rename_plan();
    rig.dd.d.wait_for("auth_required", || {
        (source_status(&rig) == "auth_required").then_some(())
    });
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    let shown = format!(
        "{}{:?}{}",
        rig.dd.d.rpc("source.list", json!({})),
        rig.pending(),
        rig.dd.d.rpc("fix.list", json!({}))
    );
    assert!(!shown.contains(remote_support::GOOGLE_TOKEN), "{shown}");
    assert!(!shown.contains("Bearer"), "{shown}");
}
