//! PR-16: the requests the Docs writes are made of, from `docs_edit`'s plan
//! to the JSON that goes to `documents:batchUpdate`. Run on the fake Doc,
//! which applies them as Docs does (UTF-16 indexes, the style of the text
//! before an insert), so the result is read back from a Doc, not from a
//! string.

use serde_json::json;
use tephra_remote::docs::batch_body;
use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};
use tephrad::remote::docs_edit::{link_requests, marker_requests, plan_edits, DocMap, Want};

fn map(doc: &FakeDoc) -> DocMap {
    DocMap::parse("rev", &doc.to_json("d")).expect("the structure")
}

fn apply(doc: &mut FakeDoc, requests: &[tephra_remote::docs::DocsRequest]) {
    let body = batch_body("rev", requests);
    for r in body["requests"].as_array().unwrap() {
        doc.apply(r).expect("the Doc takes it");
    }
}

fn want(key: &str, before: &str, after: &str, expected: usize) -> Want {
    Want {
        key: key.to_string(),
        before: before.to_string(),
        after: after.to_string(),
        expected,
    }
}

#[test]
fn the_body_always_names_the_revision_and_the_requests_in_order() {
    let body = batch_body(
        "abc",
        &[
            tephra_remote::docs::DocsRequest::InsertText {
                index: 4,
                text: "x".into(),
            },
            tephra_remote::docs::DocsRequest::DeleteContentRange { start: 1, end: 2 },
        ],
    );
    assert_eq!(body["writeControl"], json!({"requiredRevisionId": "abc"}));
    let kinds: Vec<_> = body["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_object().unwrap().keys().next().unwrap().clone())
        .collect();
    assert_eq!(kinds, ["insertText", "deleteContentRange"]);
}

#[test]
fn the_style_clear_names_the_styles_the_export_marks_and_nothing_else() {
    let body = batch_body(
        "r",
        &[tephra_remote::docs::DocsRequest::ClearTextStyle { start: 3, end: 7 }],
    );
    let r = &body["requests"][0]["updateTextStyle"];
    assert_eq!(
        r["fields"],
        json!("bold,italic,strikethrough,baselineOffset,weightedFontFamily,link")
    );
    assert_eq!(r["textStyle"], json!({}));
    assert_eq!(r["range"], json!({"startIndex": 3, "endIndex": 7}));
}

#[test]
fn a_changed_link_text_keeps_its_style_and_changes_only_the_middle() {
    let mut doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("go ", RunStyle::plain())
            .run("[[@notes:Plan]]", RunStyle::bold())
            .run(" now", RunStyle::plain()),
    );
    let edits = plan_edits(
        &map(&doc),
        &[want(
            "go[[@notes:Plan]]now",
            "[[@notes:Plan]]",
            "[[@notes:Roadmap]]",
            1,
        )],
    )
    .unwrap();
    // `Plan` -> `Roadmap`: the characters both texts share stay.
    assert_eq!(edits.len(), 1);
    assert_eq!((edits[0].start, edits[0].old_len), (13, 4));
    assert_eq!(edits[0].new, "Roadmap");
    apply(&mut doc, &link_requests(&edits));
    let runs = doc.styled_paragraphs()[0].runs();
    assert_eq!(
        runs[1],
        ("[[@notes:Roadmap]]".to_string(), RunStyle::bold())
    );
    assert_eq!(doc.full_text(), "go [[@notes:Roadmap]] now\n");
}

#[test]
fn a_pure_insert_and_a_pure_delete_need_one_request_each() {
    let mut doc = FakeDoc::new().paragraph(FakeParagraph::plain("a [[@n:Plan]] b"));
    let edits = plan_edits(
        &map(&doc),
        &[want("a[[@n:Plan]]b", "[[@n:Plan]]", "[[@n:Plan2]]", 1)],
    )
    .unwrap();
    let requests = link_requests(&edits);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].kind(), "insertText");
    apply(&mut doc, &requests);
    assert_eq!(doc.full_text(), "a [[@n:Plan2]] b\n");

    let edits = plan_edits(
        &map(&doc),
        &[want("a[[@n:Plan2]]b", "[[@n:Plan2]]", "[[@n:Plan]]", 1)],
    )
    .unwrap();
    let requests = link_requests(&edits);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].kind(), "deleteContentRange");
}

#[test]
fn an_emoji_in_the_changed_characters_is_counted_in_utf16_units() {
    let mut doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("\u{1F600} ", RunStyle::plain())
            .run("[[@n:\u{1F680}a]]", RunStyle::bold()),
    );
    let edits = plan_edits(
        &map(&doc),
        &[want(
            "\u{1F600}[[@n:\u{1F680}a]]",
            "[[@n:\u{1F680}a]]",
            "[[@n:\u{1F4A5}b]]",
            1,
        )],
    )
    .unwrap();
    apply(&mut doc, &link_requests(&edits));
    assert_eq!(doc.full_text(), "\u{1F600} [[@n:\u{1F4A5}b]]\n");
    assert_eq!(
        doc.styled_paragraphs()[0].runs()[1],
        ("[[@n:\u{1F4A5}b]]".to_string(), RunStyle::bold())
    );
}

#[test]
fn edits_come_highest_index_first_and_apply_on_the_doc_the_one_before_left() {
    let mut doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("one [[@n:Plan]] one"))
        .paragraph(FakeParagraph::plain("two [[@n:Plan]] and [[@n:Plan]] two"));
    let edits = plan_edits(
        &map(&doc),
        &[
            want("one[[@n:Plan]]one", "[[@n:Plan]]", "[[@n:Roadmap]]", 1),
            want(
                "two[[@n:Plan]]and[[@n:Plan]]two",
                "[[@n:Plan]]",
                "[[@n:Roadmap]]",
                2,
            ),
        ],
    )
    .unwrap();
    assert_eq!(edits.len(), 3);
    assert!(edits.windows(2).all(|w| w[0].start > w[1].start));
    apply(&mut doc, &link_requests(&edits));
    assert_eq!(
        doc.full_text(),
        "one [[@n:Roadmap]] one\ntwo [[@n:Roadmap]] and [[@n:Roadmap]] two\n"
    );
}

#[test]
fn a_marker_is_an_insert_at_the_end_of_the_paragraph_and_a_clear_over_it() {
    let mut doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("ends ", RunStyle::plain())
            .run("bold", RunStyle::bold()),
    );
    let requests = marker_requests(&map(&doc), "endsbold", " ^abc123").unwrap();
    assert_eq!(
        requests.iter().map(|r| r.kind()).collect::<Vec<_>>(),
        ["insertText", "updateTextStyle"]
    );
    apply(&mut doc, &requests);
    let runs = doc.styled_paragraphs()[0].runs();
    assert_eq!(
        runs.last().unwrap(),
        &(" ^abc123".to_string(), RunStyle::plain())
    );
}
