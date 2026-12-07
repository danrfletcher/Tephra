//! PR-16 (E19): which paragraph of a Doc a link or a block is in, from the
//! structure alone, and every refusal: no match, two matches, a style
//! boundary, code, a quote, something that is not text.

use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};
use tephrad::remote::docs_edit::{
    block_key, line_key, marker_requests, plan_edits, squash, strip_marker, DocMap, Refusal, Want,
};

fn map(doc: &FakeDoc) -> DocMap {
    DocMap::parse("rev", &doc.to_json("d")).expect("the structure")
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
fn the_markdown_of_a_line_and_the_text_of_a_paragraph_squash_to_the_same_key() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("Title").heading(2))
        .paragraph(
            FakeParagraph::new()
                .run("Read ", RunStyle::plain())
                .run("the plan", RunStyle::link("https://x.test/p"))
                .run(" and ", RunStyle::plain())
                .run("[[@n:Plan]]", RunStyle::bold()),
        )
        .paragraph(FakeParagraph::plain("item one").bullet());
    let export = doc.markdown();
    for (n, text) in [
        (1, "Title"),
        (3, "Readtheplanand[[@n:Plan]]"),
        (5, "itemone"),
    ] {
        assert_eq!(line_key(&export, n, 0).unwrap(), text, "{export}");
    }
    let keys: Vec<String> = map(&doc).paras.iter().map(|p| squash(&p.text())).collect();
    assert_eq!(keys, ["Title", "Readtheplanand[[@n:Plan]]", "itemone"]);
}

#[test]
fn every_mark_the_export_draws_around_text_squashes_away() {
    let doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("a ", RunStyle::plain())
            .run("b", RunStyle::strike())
            .run(" c ", RunStyle::plain())
            .run("d", RunStyle::mono())
            .run(" e", RunStyle::italic()),
    );
    assert_eq!(doc.markdown(), "a ~~b~~ c `d`* e*\n");
    assert_eq!(line_key(&doc.markdown(), 1, 0).unwrap(), "abcde");
    assert_eq!(squash(&doc.styled_paragraphs()[0].text()), "abcde");
}

#[test]
fn block_marks_come_off_a_line() {
    for (line, bare) in [
        ("# Head", "Head"),
        ("### Head", "Head"),
        ("- item", "item"),
        ("  * item", "item"),
        ("12. item", "item"),
        ("> quote", "quote"),
        ("plain", "plain"),
    ] {
        assert_eq!(strip_marker(line), bare);
    }
}

#[test]
fn a_table_cell_is_found_by_its_column_in_the_row() {
    let doc = FakeDoc::new().table(vec![
        vec![
            vec![FakeParagraph::plain("A")],
            vec![FakeParagraph::plain("B")],
        ],
        vec![
            vec![FakeParagraph::plain("left cell")],
            vec![FakeParagraph::plain("right [[@n:Plan]]")],
        ],
    ]);
    let export = doc.markdown();
    let row = export.lines().nth(2).unwrap();
    let col = row.find("[[@n:Plan]]").unwrap();
    assert_eq!(line_key(&export, 3, col).unwrap(), "right[[@n:Plan]]");
    assert_eq!(line_key(&export, 3, 3).unwrap(), "leftcell");
    let m = map(&doc);
    assert!(m.paras.iter().all(|p| p.in_table));
    assert!(plan_edits(
        &m,
        &[want("right[[@n:Plan]]", "[[@n:Plan]]", "[[@n:Roadmap]]", 1)]
    )
    .is_ok());
}

#[test]
fn a_block_over_several_export_lines_has_one_key() {
    let export = "first line\nsecond line\n\nnext\n";
    assert_eq!(block_key(export, 1, 2).unwrap(), "firstlinesecondline");
    assert!(block_key("| a | b |\n", 1, 1).is_none());
}

#[test]
fn zero_matches_and_two_matches_are_refused_as_no_unique_match() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("same [[@n:Plan]]"))
        .paragraph(FakeParagraph::plain("same [[@n:Plan]]"))
        .paragraph(FakeParagraph::plain("alone"));
    let m = map(&doc);
    let w = want("same[[@n:Plan]]", "[[@n:Plan]]", "[[@n:Roadmap]]", 1);
    assert!(matches!(plan_edits(&m, &[w]), Err(Refusal::NoMatch(r)) if r.contains("2 paragraphs")));
    let w = want("absent", "[[@n:Plan]]", "[[@n:Roadmap]]", 1);
    assert!(matches!(plan_edits(&m, &[w]), Err(Refusal::NoMatch(_))));
    assert!(matches!(
        marker_requests(&m, "same[[@n:Plan]]", " ^abc123"),
        Err(Refusal::NoMatch(_))
    ));
    assert!(marker_requests(&m, "alone", " ^abc123").is_ok());
}

#[test]
fn a_link_count_that_differs_from_the_index_is_refused() {
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("a [[@n:Plan]] b [[@n:Plan]]"));
    let w = want(
        "a[[@n:Plan]]b[[@n:Plan]]",
        "[[@n:Plan]]",
        "[[@n:Roadmap]]",
        1,
    );
    assert!(matches!(
        plan_edits(&map(&doc), &[w]),
        Err(Refusal::NoMatch(_))
    ));
}

#[test]
fn a_link_over_two_styles_is_a_formatting_refusal() {
    let doc = FakeDoc::new().paragraph(
        FakeParagraph::new()
            .run("[[@n:", RunStyle::underline())
            .run("Plan]]", RunStyle::plain()),
    );
    let w = want("[[@n:Plan]]", "[[@n:Plan]]", "[[@n:Roadmap]]", 1);
    assert!(
        matches!(plan_edits(&map(&doc), &[w]), Err(Refusal::Formatting(r)) if r.contains("style"))
    );
}

#[test]
fn code_and_quotes_are_not_candidates_for_a_link_and_get_no_marker() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::new().run("[[@n:Plan]]", RunStyle::mono()))
        .paragraph(FakeParagraph::plain("quoted [[@n:Plan]]").quote());
    let m = map(&doc);
    let w = want("[[@n:Plan]]", "[[@n:Plan]]", "[[@n:Roadmap]]", 1);
    assert!(matches!(plan_edits(&m, &[w]), Err(Refusal::NoMatch(_))));
    let w = want("quoted[[@n:Plan]]", "[[@n:Plan]]", "[[@n:Roadmap]]", 1);
    assert!(matches!(plan_edits(&m, &[w]), Err(Refusal::NoMatch(_))));
    assert!(matches!(
        marker_requests(&m, "[[@n:Plan]]", " ^abc123"),
        Err(Refusal::Formatting(_))
    ));
    assert!(matches!(
        marker_requests(&m, "quoted[[@n:Plan]]", " ^abc123"),
        Err(Refusal::Formatting(_))
    ));
}

#[test]
fn indexes_are_utf16_so_the_paragraph_end_is_after_the_surrogates() {
    let doc = FakeDoc::new().paragraph(FakeParagraph::plain("\u{1F600}\u{1F600}"));
    let m = map(&doc);
    // Index 1 is the start of the body; two emoji are four units.
    assert_eq!(m.paras[0].end, 5);
    let r = marker_requests(&m, &squash("\u{1F600}\u{1F600}"), " ^abc123").unwrap();
    assert_eq!(r[0].at(), 5);
}

#[test]
fn an_unreadable_structure_is_an_error_not_a_guess() {
    assert!(DocMap::parse("r", &serde_json::json!({})).is_err());
    assert!(DocMap::parse(
        "r",
        &serde_json::json!({"body": {"content": [{"paragraph": {"elements": [{"endIndex": 3}]}}]}})
    )
    .is_err());
}
