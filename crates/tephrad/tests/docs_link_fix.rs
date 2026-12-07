//! PR-16 (G16, GP11, F6): when a file is renamed in Google Drive, the
//! `[[@gdrive:...]]` links to it in a native Google Doc are fixed in place:
//! the characters of the link, in the one paragraph it is in, changed by ONE
//! `documents:batchUpdate` of range edits at the revision that was read. The
//! Doc is never downloaded and never edited globally.
#![allow(dead_code)]

mod docs_rig;
mod remote_support;

use docs_rig::{start, start_with_notes, DOC, DOC_PATH};
use serde_json::json;
use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};

fn bold_link_doc() -> FakeDoc {
    FakeDoc::new()
        .paragraph(FakeParagraph::plain("Project Notes").heading(1))
        .paragraph(
            FakeParagraph::new()
                .run("Read the ", RunStyle::plain())
                .run("[[@gdrive:Plan.md]]", RunStyle::bold())
                .run(" before Monday.", RunStyle::plain()),
        )
        .paragraph(FakeParagraph::plain("Nothing to see here."))
}

#[test]
fn a_rename_changes_the_link_text_in_its_paragraph_and_nothing_else() {
    let rig = start(bold_link_doc());
    let before = rig.doc();
    rig.rename_plan();
    let entry = rig.wait_fix("applied");
    assert_eq!(entry["old"], json!("Plan.md"));
    assert_eq!(entry["new"], json!("Roadmap.md"));
    assert_eq!(entry["files_changed"], json!(1));

    // GP11: the link says the new name, in the style the old one had, and
    // only the changed characters differ.
    let after = rig.doc();
    assert_eq!(
        after.full_text(),
        before.full_text().replace("Plan.md", "Roadmap.md")
    );
    let runs = after.styled_paragraphs()[1].runs();
    let link = runs
        .iter()
        .find(|(t, _)| t.contains("Roadmap"))
        .expect("the new link text");
    assert_eq!(link.0, "[[@gdrive:Roadmap.md]]");
    assert_eq!(link.1, RunStyle::bold());
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert_eq!(
        after.styled_paragraphs()[0],
        before.styled_paragraphs()[0],
        "the heading is untouched"
    );
    assert_eq!(after.styled_paragraphs()[2], before.styled_paragraphs()[2]);

    // F6: one batchUpdate, of range edits, and no download or global edit.
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
    assert!(rig
        .request_kinds()
        .iter()
        .all(|k| k == "insertText" || k == "deleteContentRange"));
    assert_eq!(
        rig.writes(),
        vec![format!("POST /v1/documents/{DOC}:batchUpdate")]
    );
    assert_eq!(rig.dd.drive.upload_count("p1"), 0);

    // `fix.list` has it as written, and the index follows the new revision:
    // the next poll finds nothing to do and writes nothing.
    let files = rig.fix_files(entry["id"].as_i64().unwrap());
    assert!(
        format!("{files:?}").contains(DOC_PATH),
        "the Doc is in the entry: {files:?}"
    );
    rig.sync();
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
    assert_eq!(rig.fixes().len(), 1);
}

#[test]
fn several_links_in_one_paragraph_go_in_one_batch_highest_index_first() {
    let doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("A ", RunStyle::plain())
            .run("[[@gdrive:Plan.md]]", RunStyle::italic())
            .run(" and ", RunStyle::plain())
            .run("[[@gdrive:Plan.md|the plan]]", RunStyle::bold())
            .run(" and [[@gdrive:Plan.md#^abc123]].", RunStyle::plain()),
    );
    let rig = start(doc);
    rig.rename_plan();
    rig.wait_fix("applied");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1, "one batchUpdate");
    let after = rig.doc();
    assert_eq!(
        after.full_text(),
        "A [[@gdrive:Roadmap.md]] and [[@gdrive:Roadmap.md|the plan]] and [[@gdrive:Roadmap.md#^abc123]].\n"
    );
    // Each link keeps its own style.
    let runs = after.styled_paragraphs()[0].runs();
    assert_eq!(
        runs[1],
        ("[[@gdrive:Roadmap.md]]".to_string(), RunStyle::italic())
    );
    assert_eq!(
        runs[3],
        (
            "[[@gdrive:Roadmap.md|the plan]]".to_string(),
            RunStyle::bold()
        )
    );
    // Highest index first: every insert after the first is lower than the
    // one before it.
    let at: Vec<i64> = rig
        .dd
        .drive
        .doc_requests()
        .iter()
        .filter_map(|(_, r)| r["insertText"]["location"]["index"].as_i64())
        .collect();
    assert_eq!(at.len(), 3, "{at:?}");
    assert!(at.windows(2).all(|w| w[0] > w[1]), "{at:?}");
}

#[test]
fn list_items_and_table_cells_are_fixed() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("first [[@gdrive:Plan.md]]").bullet())
        .paragraph(FakeParagraph::plain("second [[@gdrive:Plan.md|p]]").bullet())
        .table(vec![
            vec![
                vec![FakeParagraph::plain("Doc")],
                vec![FakeParagraph::plain("Link")],
            ],
            vec![
                vec![FakeParagraph::plain("The plan")],
                vec![FakeParagraph::plain("[[@gdrive:Plan.md]]")],
            ],
        ]);
    let rig = start(doc);
    rig.rename_plan();
    rig.wait_fix("applied");
    let text = rig.doc().full_text();
    assert!(!text.contains("Plan.md"), "{text}");
    assert_eq!(text.matches("Roadmap.md").count(), 3, "{text}");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
}

#[test]
fn indexes_count_utf16_units_so_an_emoji_before_the_link_is_no_problem() {
    let doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("\u{1F600} caf\u{e9} ", RunStyle::plain())
            .run("[[@gdrive:Plan.md]]", RunStyle::bold())
            .run(" \u{1F680}", RunStyle::plain()),
    );
    let rig = start(doc);
    rig.rename_plan();
    rig.wait_fix("applied");
    assert_eq!(
        rig.doc().full_text(),
        "\u{1F600} caf\u{e9} [[@gdrive:Roadmap.md]] \u{1F680}\n"
    );
}

#[test]
fn links_in_code_and_in_a_quote_are_never_touched() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::new().run("[[@gdrive:Plan.md]]", RunStyle::mono()))
        .paragraph(FakeParagraph::plain("quoted [[@gdrive:Plan.md]]").quote())
        .paragraph(FakeParagraph::plain("fix [[@gdrive:Plan.md]]"));
    let rig = start(doc);
    rig.rename_plan();
    rig.wait_fix("applied");
    let text = rig.doc().full_text();
    assert_eq!(
        text,
        "[[@gdrive:Plan.md]]\nquoted [[@gdrive:Plan.md]]\nfix [[@gdrive:Roadmap.md]]\n"
    );
}

#[test]
fn a_link_in_a_footnote_is_left_and_reported_while_the_others_are_fixed() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("body [[@gdrive:Plan.md]]"))
        .paragraph(FakeParagraph::plain("[^1]: see [[@gdrive:Plan.md]]"));
    let rig = start(doc);
    rig.rename_plan();
    let entry = rig.wait_fix("needs_manual_fix");
    let text = rig.doc().full_text();
    assert!(text.contains("body [[@gdrive:Roadmap.md]]"), "{text}");
    assert!(text.contains("[^1]: see [[@gdrive:Plan.md]]"), "{text}");
    let files = format!("{:?}", rig.fix_files(entry["id"].as_i64().unwrap()));
    assert!(files.contains("footnote"), "{files}");
}

/// GP11 as the spec words it: a note of the vault (the local source `notes`)
/// is renamed, `link.rename_event` reports it, and the link in the Doc of
/// the Drive source `gdrive` that points at it is fixed.
#[test]
fn a_note_renamed_in_the_vault_fixes_the_link_in_the_doc_of_another_source() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("Project Notes").heading(1))
        .paragraph(
            FakeParagraph::new()
                .run("Some ", RunStyle::plain())
                .run("italic", RunStyle::italic())
                .run(" and ", RunStyle::plain())
                .run("a hyperlink", RunStyle::link("https://example.test/x"))
                .run(" and ", RunStyle::plain())
                .run("code", RunStyle::mono())
                .run(".", RunStyle::plain()),
        )
        .paragraph(
            FakeParagraph::new()
                .run("\u{1F600} Read the ", RunStyle::plain())
                .run("[[@notes:Plan]]", RunStyle::bold())
                .run(" before Monday.", RunStyle::plain()),
        )
        .paragraph(FakeParagraph::plain("A list item").bullet())
        .table(vec![
            vec![
                vec![FakeParagraph::plain("Doc")],
                vec![FakeParagraph::plain("Note")],
            ],
            vec![
                vec![FakeParagraph::plain("The plan")],
                vec![FakeParagraph::plain("no link here")],
            ],
        ]);
    let rig = start_with_notes(doc, &[("Plan.md", "# Plan\n\nSteps.\n")]);
    let before = rig.doc();

    let reply = rig.rename_note("Plan.md", "Roadmap.md");
    assert!(reply.get("error").is_none(), "{reply}");
    let entry = rig.wait_fix("applied");
    assert_eq!(entry["old"], json!("Plan.md"));
    assert_eq!(entry["new"], json!("Roadmap.md"));
    assert_eq!(entry["files_changed"], json!(1));
    let files = rig.fix_files(entry["id"].as_i64().unwrap());
    assert!(
        format!("{files:?}").contains(DOC_PATH),
        "the Doc is in the entry: {files:?}"
    );

    // Only the changed characters differ, and they carry the old link
    // text's style; every other paragraph is as it was, style for style.
    let after = rig.doc();
    assert_eq!(
        after.full_text(),
        before
            .full_text()
            .replace("[[@notes:Plan]]", "[[@notes:Roadmap]]")
    );
    let (b, a) = (before.styled_paragraphs(), after.styled_paragraphs());
    for i in (0..b.len()).filter(|i| *i != 2) {
        assert_eq!(a[i], b[i], "paragraph {i} is untouched");
    }
    let runs = a[2].runs();
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert_eq!(
        runs[1],
        ("[[@notes:Roadmap]]".to_string(), RunStyle::bold())
    );
    assert_eq!(runs[0], b[2].runs()[0]);
    assert_eq!(runs[2], b[2].runs()[2]);

    // F6: one batchUpdate of range edits; the Doc is never downloaded or
    // uploaded, and the vault's own renamed note is not touched by the fix.
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
    assert_eq!(
        rig.writes(),
        vec![format!("POST /v1/documents/{DOC}:batchUpdate")]
    );
    assert_eq!(
        std::fs::read_to_string(rig.notes_root().join("Roadmap.md")).unwrap(),
        "# Plan\n\nSteps.\n"
    );
    // The index follows the new revision: the next poll writes nothing.
    rig.sync();
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
    assert_eq!(rig.fixes().len(), 1);
}
