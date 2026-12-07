//! PR-16 fence (F2, F6): what Tephra does to a native Google Doc is two
//! kinds of range edit and nothing else, and Docs is never downloaded and
//! never edited globally.
//!
//! - Behaviour: a rename fix and a block ID on a Doc leave only
//!   `documents:batchUpdate` POSTs of the three request kinds that were
//!   built for it, one per write, every one at the revision it was read at;
//!   no Drive write, no upload, no trash, no move.
//! - Source: nothing in the daemon names a global replace, and only the two
//!   write paths (`remote::docs_fix`, `remote::block_id`) call the one
//!   method that writes to a Doc.
#![allow(dead_code)]

mod docs_rig;
mod remote_support;

use docs_rig::{start, DOC, DOC_PATH};
use serde_json::json;
use tephra_remote::testing::{FakeDoc, FakeParagraph, RunStyle};

#[test]
fn a_fix_and_a_block_id_leave_only_range_edits_at_a_known_revision() {
    let rig = start(
        FakeDoc::new()
            .paragraph(
                FakeParagraph::new()
                    .run("see ", RunStyle::plain())
                    .run("[[@gdrive:Plan.md]]", RunStyle::bold()),
            )
            .paragraph(FakeParagraph::plain("A paragraph to pick.")),
    );
    let reply = rig.dd.d.rpc(
        "block.ensure_id",
        json!({"unit": format!("@gdrive:{DOC_PATH}"), "line": 3}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    rig.rename_plan();
    rig.wait_fix("applied");

    // Two writes, two POSTs of `batchUpdate`, and nothing else that writes.
    assert_eq!(
        rig.writes(),
        vec![format!("POST /v1/documents/{DOC}:batchUpdate"); 2]
    );
    let kinds = rig.request_kinds();
    assert!(!kinds.is_empty());
    for kind in &kinds {
        assert!(
            ["insertText", "deleteContentRange", "updateTextStyle"].contains(&kind.as_str()),
            "{kind}"
        );
    }
    assert_eq!(rig.dd.drive.upload_count("p1"), 0);
    assert_eq!(rig.dd.drive.upload_count(DOC), 0);
    // A Doc is read, never downloaded as a file: the only way its content
    // is asked for is the Markdown export, which is a read.
    for r in rig.dd.drive.request_log().all() {
        assert!(
            !r.path.contains("alt=media") || !r.path.contains(DOC),
            "{}",
            r.path
        );
        if r.method == "GET" && r.path.contains(DOC) {
            assert!(
                r.path.contains("/export")
                    || r.path.starts_with("/v1/documents/")
                    || r.path.starts_with("/drive/v3/files/"),
                "{}",
                r.path
            );
        }
    }
}

fn sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.display().to_string(),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

#[test]
fn no_source_names_a_global_replace_and_two_paths_write_to_a_doc() {
    let mut files = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let remote = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tephra-remote/src");
    sources(&remote, &mut files);
    let code = |text: &str| -> String {
        text.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut writers = Vec::new();
    for (path, text) in &files {
        // The fakes name it to refuse it.
        if path.contains("/testing/") {
            continue;
        }
        let text = code(text);
        for forbidden in ["replaceAllText", "replace_all_text"] {
            assert!(
                !text.contains(forbidden),
                "{path} names `{forbidden}`: a Doc is never edited globally"
            );
        }
        if text.contains(".batch_update(") && path.contains("/tephrad/src/") {
            writers.push(path.rsplit("/src/").next().unwrap().to_string());
        }
    }
    writers.sort();
    assert_eq!(
        writers,
        ["remote/block_id.rs", "remote/docs_fix.rs"],
        "the only calls that write to a Doc"
    );
}

fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn a_doc_is_never_a_file_after_a_fix_and_a_block_id_and_the_text_differs_by_exactly_the_change() {
    let doc = FakeDoc::new()
        .paragraph(FakeParagraph::plain("Project Notes").heading(1))
        .paragraph(
            FakeParagraph::new()
                .run("see ", RunStyle::plain())
                .run("[[@gdrive:Plan.md]]", RunStyle::italic()),
        )
        .paragraph(FakeParagraph::plain("A paragraph to pick."));
    let rig = start(doc);
    let before = rig.doc().full_text();
    let reply = rig.dd.d.rpc(
        "block.ensure_id",
        json!({"unit": format!("@gdrive:{DOC_PATH}"), "line": 5}),
    );
    let id = reply["result"]["id"].as_str().expect("an id").to_string();
    rig.rename_plan();
    rig.wait_fix("applied");

    // F6 only links and block IDs: the full text differs by the new link
    // target and ` ^id`, nothing else.
    assert_eq!(
        rig.doc().full_text(),
        before
            .replace("Plan.md", "Roadmap.md")
            .replace("to pick.\n", &format!("to pick. ^{id}\n"))
    );

    // F6 never a file: nothing under the source's folder, nothing counted,
    // the item still remote, and the Doc still answers `not_fetchable` with
    // where to open it.
    assert!(files_under(&rig.dd.d.data_dir.join("remote").join("gdrive")).is_empty());
    assert_eq!(
        remote_support::cache_status(&rig.dd.d)["bytes"]
            .as_u64()
            .unwrap_or(0),
        0
    );
    assert_eq!(rig.dd.row(DOC_PATH).state, "remote");
    let reply = rig
        .dd
        .d
        .rpc("unit.fetch", json!({"unit": format!("@gdrive:{DOC_PATH}")}));
    assert_eq!(
        reply["error"]["data"]["reason"],
        json!("not_fetchable"),
        "{reply}"
    );
    assert!(reply["error"]["data"]["url"].as_str().is_some(), "{reply}");

    // F2: the only writes are the two batchUpdates.
    assert_eq!(rig.writes().len(), 2);
}
