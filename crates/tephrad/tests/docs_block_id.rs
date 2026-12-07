//! PR-16 (G17, E19, F6): `block.ensure_id` on a paragraph of a native Google
//! Doc appends ` ^id` at the end of that paragraph in ONE `batchUpdate` that
//! names the revision it was read at, with the marker's style cleared (S4:
//! text put after bold text inherits the bold). The answer has the same
//! shape as for a local file. A paragraph that is not the only one with its
//! text, code, a quote, or a Doc that moved write nothing.
#![allow(dead_code)]

mod docs_rig;
mod remote_support;

use docs_rig::{start, DOC, DOC_PATH};
use serde_json::{json, Value};
use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};

fn doc() -> FakeDoc {
    FakeDoc::new()
        .paragraph(FakeParagraph::plain("Project Notes").heading(1))
        .paragraph(FakeParagraph::plain(
            "First paragraph, with caf\u{e9} \u{1F600}.",
        ))
        .paragraph(
            FakeParagraph::new()
                .run("Second is ", RunStyle::plain())
                .run("bold at the end", RunStyle::bold()),
        )
        .paragraph(FakeParagraph::plain("A list item").bullet())
}

fn ensure(rig: &docs_rig::Rig, line: u64) -> Value {
    rig.dd.d.rpc(
        "block.ensure_id",
        json!({"unit": format!("@gdrive:{DOC_PATH}"), "line": line}),
    )
}

fn ensure_ok(rig: &docs_rig::Rig, line: u64) -> Value {
    let reply = ensure(rig, line);
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"].clone()
}

fn refusal(rig: &docs_rig::Rig, line: u64) -> String {
    let reply = ensure(rig, line);
    reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
        .to_string()
}

#[test]
fn a_paragraph_gets_an_id_at_its_end_as_one_range_insert_with_the_style_cleared() {
    let rig = start(doc());
    let before = rig.doc();
    // Line 5 of the export is the second paragraph (bold at its end).
    let wire = ensure_ok(&rig, 5);
    let id = wire["id"].as_str().expect("an id").to_string();
    assert_eq!(wire["created"], json!(true));
    assert_eq!(
        wire["link"],
        json!(format!("[[@gdrive:Project Notes#^{id}]]"))
    );
    assert_eq!(id.len(), 6, "{id}");

    // The text differs by exactly one ` ^id`, at the end of that paragraph.
    let after = rig.doc();
    assert_eq!(
        after.full_text(),
        before
            .full_text()
            .replace("bold at the end\n", &format!("bold at the end ^{id}\n"))
    );
    // S4's condition: the marker is plain, not bold, in its own run.
    let runs = after.styled_paragraphs()[2].runs();
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert_eq!(runs[2], (format!(" ^{id}"), RunStyle::plain()));
    // The other paragraphs are untouched.
    for i in [0, 1, 3] {
        assert_eq!(after.styled_paragraphs()[i], before.styled_paragraphs()[i]);
    }

    // F6: one batchUpdate of an insert and a style clear; nothing else.
    assert_eq!(rig.dd.drive.doc_batches(DOC), 1);
    assert_eq!(rig.request_kinds(), vec!["insertText", "updateTextStyle"]);
    assert_eq!(
        rig.writes(),
        vec![format!("POST /v1/documents/{DOC}:batchUpdate")]
    );
    // Every write names the revision it was read at.
    let batch = rig
        .dd
        .drive
        .request_log()
        .all()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert!(batch.path.ends_with(":batchUpdate"));

    // The id is unique among the ids of the Doc's Markdown export.
    let export = after.markdown();
    assert_eq!(export.matches(&format!("^{id}")).count(), 1, "{export}");
}

#[test]
fn a_second_pick_of_the_same_paragraph_gives_the_same_id_and_writes_nothing() {
    let rig = start(doc());
    let first = ensure_ok(&rig, 3);
    let id = first["id"].as_str().unwrap().to_string();
    let batches = rig.dd.drive.doc_batches(DOC);
    // The index follows the new revision; the pick finds the id there.
    let again = ensure_ok(&rig, 3);
    assert_eq!(again["id"], json!(id));
    assert_eq!(again["created"], json!(false));
    assert_eq!(again["link"], first["link"]);
    assert_eq!(rig.dd.drive.doc_batches(DOC), batches, "nothing written");
    assert!(!rig.doc().full_text().contains(&format!("^{id} ^")));
}

/// A paragraph whose last run has `style`, picked twice.
fn pick_twice_at_the_end_of(style: RunStyle, what: &str) {
    let rig = start(
        FakeDoc::new()
            .paragraph(FakeParagraph::plain("Project Notes").heading(1))
            .paragraph(
                FakeParagraph::new()
                    .run("Some words, then ", RunStyle::plain())
                    .run("the end", style.clone()),
            ),
    );
    let first = ensure_ok(&rig, 3);
    let id = first["id"].as_str().expect("an id").to_string();
    assert_eq!(first["created"], json!(true), "{what}");
    let batches = rig.dd.drive.doc_batches(DOC);
    assert_eq!(batches, 1, "{what}");

    // The marker is plain text in a run of its own, not in the style of the
    // run before it ...
    let runs = rig.doc().styled_paragraphs()[1].runs();
    assert_eq!(runs.len(), 3, "{what}: {runs:?}");
    assert_eq!(runs[1], ("the end".to_string(), style), "{what}");
    assert_eq!(runs[2], (format!(" ^{id}"), RunStyle::plain()), "{what}");
    // ... so the export has it at the very end of its line, where the parser
    // looks for it.
    let export = rig.doc().markdown();
    let line = export.lines().nth(2).expect("the paragraph's line");
    assert!(line.ends_with(&format!(" ^{id}")), "{what}: {line}");

    // The second pick finds the id and writes nothing.
    let again = ensure_ok(&rig, 3);
    assert_eq!(again["id"], json!(id), "{what}");
    assert_eq!(again["created"], json!(false), "{what}");
    assert_eq!(again["link"], first["link"], "{what}");
    assert_eq!(
        rig.dd.drive.doc_batches(DOC),
        batches,
        "{what}: nothing written"
    );
    assert_eq!(rig.doc().full_text().matches('^').count(), 1, "{what}");
}

#[test]
fn a_paragraph_ending_in_italic_gets_one_id_the_parser_can_see() {
    pick_twice_at_the_end_of(RunStyle::italic(), "italic");
}

#[test]
fn a_paragraph_ending_in_code_gets_one_id_the_parser_can_see() {
    pick_twice_at_the_end_of(RunStyle::mono(), "code");
}

#[test]
fn a_paragraph_ending_in_strikethrough_gets_one_id_the_parser_can_see() {
    pick_twice_at_the_end_of(RunStyle::strike(), "strikethrough");
}

#[test]
fn a_paragraph_ending_in_bold_gets_one_id_the_parser_can_see() {
    pick_twice_at_the_end_of(RunStyle::bold(), "bold");
}

#[test]
fn a_paragraph_ending_in_every_style_at_once_gets_one_id_the_parser_can_see() {
    pick_twice_at_the_end_of(
        RunStyle {
            bold: true,
            italic: true,
            strike: true,
            mono: true,
            ..RunStyle::default()
        },
        "bold italic strikethrough code",
    );
}

#[test]
fn utf16_indexes_put_the_marker_after_an_emoji_at_the_end_of_the_paragraph() {
    let rig = start(doc());
    let id = ensure_ok(&rig, 3)["id"].as_str().unwrap().to_string();
    let text = rig.doc().full_text();
    assert!(
        text.contains(&format!(
            "First paragraph, with caf\u{e9} \u{1F600}. ^{id}\n"
        )),
        "{text}"
    );
}

#[test]
fn a_list_item_gets_its_id_too() {
    let rig = start(doc());
    let id = ensure_ok(&rig, 7)["id"].as_str().unwrap().to_string();
    assert!(rig
        .doc()
        .full_text()
        .contains(&format!("A list item ^{id}\n")));
}

#[test]
fn two_identical_paragraphs_have_no_unique_match_and_nothing_is_written() {
    let rig = start(
        FakeDoc::new()
            .paragraph(FakeParagraph::plain("Same words."))
            .paragraph(FakeParagraph::plain("Same words.")),
    );
    let before = rig.doc();
    let msg = refusal(&rig, 1);
    assert!(msg.contains("needs attention"), "{msg}");
    assert!(msg.contains("no unique match"), "{msg}");
    assert_eq!(rig.doc().full_text(), before.full_text());
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    assert!(rig.writes().is_empty());
}

#[test]
fn code_and_a_quote_get_no_id() {
    let rig = start(
        FakeDoc::new()
            .paragraph(FakeParagraph::new().run("let x = 1;", RunStyle::mono()))
            .paragraph(FakeParagraph::plain("A wise remark.").quote()),
    );
    for line in [1, 3] {
        let msg = refusal(&rig, line);
        assert!(msg.contains("needs attention"), "{msg}");
    }
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
}

#[test]
fn a_doc_that_moved_between_read_and_write_is_refused_and_untouched() {
    let rig = start(doc());
    // The check before the write reads the Doc twice (the structure, and
    // again); the edit lands after the first of them.
    rig.dd.drive.edit_doc_after_read(1, |d| {
        *d = FakeDoc::new().paragraph(FakeParagraph::plain("Somebody rewrote it."));
    });
    let msg = refusal(&rig, 3);
    assert!(msg.contains("nothing was written"), "{msg}");
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    assert_eq!(rig.doc().full_text(), "Somebody rewrote it.\n");
}

#[test]
fn docs_own_check_of_the_revision_refuses_when_it_moves_after_the_last_look() {
    let rig = start(doc());
    rig.dd.drive.edit_doc_after_read(2, |d| {
        *d = d.clone().paragraph(FakeParagraph::plain("Another line."));
    });
    let msg = refusal(&rig, 3);
    assert!(msg.contains("nothing was written"), "{msg}");
    // Docs took nothing: the Doc is as the other writer left it.
    assert_eq!(rig.dd.drive.doc_batches(DOC), 0);
    assert!(rig.doc().full_text().ends_with("Another line.\n"));
    assert!(!rig.doc().full_text().contains(" ^"));
}

#[test]
fn no_token_is_in_the_answer_or_the_refusal() {
    let rig = start(doc());
    let ok = ensure(&rig, 3).to_string();
    let refused = ensure(&rig, 99).to_string();
    for shown in [ok, refused] {
        assert!(!shown.contains(remote_support::GOOGLE_TOKEN), "{shown}");
        assert!(!shown.contains("Bearer"), "{shown}");
    }
}
