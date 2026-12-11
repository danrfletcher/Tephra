//! tephra-3 PR-9 (G7, E1, E4, E13, F7): every refusal of `source.promote
//! {name, source, folder}` carries its own stable `data.reason` and a plain
//! message, changes nothing, and makes no remote request. Real registry and
//! RPC server against the fake GitHub and the fake Drive.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::{seed_queued_upload, DriveDaemon};
use serde_json::{json, Value};
use tephra_cache::Cache;

const SOURCE_ERROR: i64 = -32011;

fn reason(reply: &Value) -> &str {
    reply["error"]["data"]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal with a reason: {reply}"))
}

fn message(reply: &Value) -> &str {
    reply["error"]["message"].as_str().unwrap_or("")
}

fn promote(a: &Acct, name: &str, source: &str, folder: &str) -> Value {
    a.d.rpc(
        "source.promote",
        json!({"name": name, "source": source, "folder": folder}),
    )
}

/// `folder` is refused with `want`, with a message that names no code and no
/// token, and nothing moved: the same rows, the same log, no request to
/// GitHub, no write.
fn refused(a: &Acct, name: &str, source: &str, folder: &str, want: &str) {
    let before = (
        remote_support::index_snapshot(&a.d.cache_path),
        a.fake.requests(),
        a.fixes().len(),
        a.d.ok("source.list", json!({})).as_array().unwrap().len(),
        a.writes(),
    );
    let reply = promote(a, name, source, folder);
    assert_eq!(reply["error"]["code"], SOURCE_ERROR, "{folder}: {reply}");
    assert_eq!(reason(&reply), want, "{folder}: {reply}");
    assert!(!message(&reply).is_empty(), "{reply}");
    assert!(!message(&reply).contains(remote_support::TOKEN), "{reply}");
    assert_eq!(
        remote_support::index_snapshot(&a.d.cache_path),
        before.0,
        "{folder}: the index is as it was"
    );
    assert_eq!(a.fake.requests(), before.1, "{folder}: no request was made");
    assert_eq!(a.fixes().len(), before.2, "{folder}: nothing was logged");
    let listed = a.d.ok("source.list", json!({})).as_array().unwrap().len();
    assert_eq!(listed, before.3, "{folder}: no source made");
    assert_eq!(a.writes(), before.4, "{folder}: nothing was written");
}

#[test]
fn github_text_that_is_not_one_repo_is_refused_before_any_request() {
    let a = Acct::start();
    refused(&a, "x", SRC, "danrfletcher", "bare_owner");
    refused(&a, "x", SRC, "danrfletcher/", "bare_owner");
    refused(&a, "x", SRC, "danrfletcher/alpha/README.md", "not_a_folder");
    refused(
        &a,
        "x",
        SRC,
        "danrfletcher/alpha/docs/guide.md",
        "not_a_folder",
    );
    refused(&a, "x", SRC, "danrfletcher/alpha/doc", "not_found");
    refused(&a, "x", SRC, "danrfletcher/alpha/nope/deeper", "not_found");
    refused(&a, "x", SRC, "danrfletcher/nope", "not_found");
    refused(&a, "x", SRC, "danrfletcher/../beta", "invalid_folder");
    refused(&a, "x", SRC, "danrfletcher//alpha", "invalid_folder");
    a.d.close();
}

#[test]
fn a_bad_or_taken_name_is_refused_whatever_its_case() {
    let a = Acct::start();
    for bad in ["has space", "a@b", "a:b", "a*b"] {
        refused(&a, bad, SRC, ALPHA, "invalid_name");
    }
    // Taken by the remote source `gh`, in any case.
    for taken in ["gh", "GH", "Gh"] {
        refused(&a, taken, SRC, ALPHA, "name_taken");
    }
    // Taken by a local source, in any case.
    let local = tempfile::tempdir().unwrap();
    a.d.ok(
        "source.register",
        json!({"name": "Notes", "root": local.path().to_str().unwrap()}),
    );
    for taken in ["Notes", "notes", "NOTES"] {
        refused(&a, taken, SRC, ALPHA, "name_taken");
    }
    a.d.close();
}

#[test]
fn a_parent_that_is_indexing_or_offline_is_refused() {
    let a = Acct::start();
    let set = |status: &str| {
        Cache::open(&a.d.cache_path)
            .unwrap()
            .set_remote_status(SRC, status, None, None)
            .unwrap();
    };
    set("offline");
    refused(&a, "x", SRC, ALPHA, "source_offline");
    set("indexing");
    refused(&a, "x", SRC, ALPHA, "parent_indexing");
    set("active");
    let reply = promote(&a, "x", SRC, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    a.d.close();
}

#[test]
fn a_prefix_with_queued_uploads_is_refused_and_another_is_not() {
    let a = Acct::start();
    seed_queued_upload(&a.d.cache_path, SRC, "danrfletcher/alpha/README.md");
    refused(&a, "x", SRC, ALPHA, "queued_uploads");
    // The other repos have none queued.
    let reply = promote(&a, "beta-src", SRC, BETA);
    assert!(reply.get("error").is_none(), "{reply}");
    a.d.close();
}

#[test]
fn a_source_that_is_not_a_whole_account_source_is_refused() {
    let a = Acct::start();
    refused(&a, "x", "nope", ALPHA, "not_found");
    let reply = promote(&a, "alpha-src", SRC, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    // The child is the source of one repo.
    refused(&a, "x", "alpha-src", "docs", "not_whole_account");
    // A local source has a folder path, not a repo.
    let local = tempfile::tempdir().unwrap();
    a.d.ok(
        "source.register",
        json!({"name": "loc", "root": local.path().to_str().unwrap()}),
    );
    refused(&a, "x", "loc", "docs", "not_whole_account");
    a.d.close();
}

#[test]
fn a_repo_already_promoted_is_refused_under_any_spelling() {
    let a = Acct::start();
    let reply = promote(&a, "alpha-src", SRC, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    // The repo is no longer in the account listing, so it is named by the
    // promote that took it.
    for again in [ALPHA, "DanRFletcher/Alpha", "danrfletcher/alpha"] {
        refused(&a, "two", SRC, again, "already_promoted");
    }
    a.d.close();
}

// ---- Drive ----------------------------------------------------------------

fn world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_file(
        "m1",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\nA note.\n",
    );
    d.add_file(
        "m2",
        "Plan.md",
        "text/markdown",
        Some("f-notes"),
        b"# Plan\n",
    );
    d.add_shared_drive("sd1", "Team");
    d.add_file("t1", "Two.md", "text/markdown", Some("sd1"), b"# Two\n");
}

fn start_drive() -> DriveDaemon {
    let rig = DriveDaemon::start(world);
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

fn drive_refused(rig: &DriveDaemon, folder: &str, want: &str) {
    let before = (
        remote_support::index_snapshot(&rig.d.cache_path),
        rig.drive.request_log().all().len(),
    );
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "x", "source": "gdrive", "folder": folder}),
    );
    assert_eq!(reply["error"]["code"], SOURCE_ERROR, "{folder}: {reply}");
    assert_eq!(reason(&reply), want, "{folder}: {reply}");
    assert!(!message(&reply).is_empty(), "{reply}");
    assert_eq!(
        remote_support::index_snapshot(&rig.d.cache_path),
        before.0,
        "{folder}"
    );
    assert_eq!(
        rig.drive.request_log().all().len(),
        before.1,
        "{folder}: no request was made"
    );
    assert!(rig.d.source_row("x").is_none());
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());
}

#[test]
fn the_roots_of_a_whole_drive_and_a_file_are_refused_before_any_request() {
    let rig = start_drive();
    drive_refused(&rig, "My Drive", "my_drive_root");
    drive_refused(&rig, "My Drive/", "my_drive_root");
    drive_refused(&rig, "Shared Drives", "shared_drives_root");
    drive_refused(&rig, "Shared with me", "shared_with_me_root");
    drive_refused(&rig, "My Drive/Notes/Plan.md", "not_a_folder");
    drive_refused(&rig, "My Drive/Notes/2026/x.md", "not_a_folder");
    drive_refused(&rig, "Elsewhere/Notes", "invalid_folder");
    drive_refused(&rig, "My Drive/../Notes", "invalid_folder");
    rig.d.close();
}

#[test]
fn a_drive_folder_in_a_source_that_is_not_the_whole_drive_is_refused() {
    let rig = DriveDaemon::start(world);
    rig.add_active("one", "f-notes");
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "x", "source": "one", "folder": "2026"}),
    );
    assert_eq!(reason(&reply), "not_whole_account", "{reply}");
    rig.d.close();
}

#[test]
fn a_folder_is_refused_when_its_parent_is_offline_or_has_queued_uploads() {
    let rig = start_drive();
    seed_queued_upload(&rig.d.cache_path, "gdrive", "My Drive/Notes/2026/x.md");
    drive_refused(&rig, "My Drive/Notes/2026", "queued_uploads");
    drive_refused(&rig, "My Drive/Notes", "queued_uploads");
    Cache::open(&rig.d.cache_path)
        .unwrap()
        .set_remote_status("gdrive", "offline", None, None)
        .unwrap();
    drive_refused(&rig, "My Drive/Notes/2026", "source_offline");
    rig.d.close();
}

// ---- the reasons and the docs ---------------------------------------------

#[test]
fn every_promote_reason_is_unique_snake_case_and_named_in_the_docs() {
    let words: std::collections::BTreeSet<&str> = tephrad::remote::reasons::PROMOTE_ALL
        .iter()
        .copied()
        .collect();
    assert_eq!(words.len(), tephrad::remote::reasons::PROMOTE_ALL.len());
    let docs = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ARCHITECTURE.md"),
    )
    .unwrap();
    let section = docs
        .split("### Promoting a repo or a Drive folder")
        .nth(1)
        .expect("the section")
        .split("\n### ")
        .next()
        .unwrap();
    for word in tephrad::remote::reasons::PROMOTE_ALL {
        assert!(word.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        assert!(section.contains(&format!("`{word}`")), "{word}");
    }
}
