//! PR-1 of the whole-account ticket: `tephrad::remote::reasons` is the one
//! list of the `data.reason` words of a refused source add.
//!
//! Part one is table-driven over `reasons::ALL`: the exact strings, no
//! duplicates, `read_only` and `already_covered` present, and the dropped
//! word for a taken name absent. Part two takes each of the sixteen reasons the add calls answer today through the real code path (a real daemon in front of the fake
//! GitHub and Drive, a real refusal) and checks that the word on the wire is
//! the constant's string, so a constant cannot drift from the literal the
//! code returns; `already_covered` is one of them since the whole-account
//! GitHub add (a second one for one login). `read_only` has no code path yet.
#![allow(dead_code)]

mod remote_support;

use std::collections::BTreeSet;
use std::time::Duration;

use remote_support::{Daemon, DriveDaemon, Fake, REPO};
use serde_json::{json, Value};
use tephra_remote::testing::{DriveLimit, GithubLimit};
use tephrad::remote::reasons;

fn reason_of(reply: &Value) -> String {
    reply["error"]["data"]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal with a reason: {reply}"))
        .to_string()
}

// ---- part one: the list itself ----------------------------------------------

/// The sixteen words, spelled out here so that a changed constant fails.
const EXPECTED: [(&str, &str); 16] = [
    ("AUTH_REQUIRED", "auth_required"),
    ("PERMISSION_DENIED", "permission_denied"),
    ("NOT_FOUND", "not_found"),
    ("UNKNOWN_BRANCH", "unknown_branch"),
    ("REPO_MOVED", "repo_moved"),
    ("NOT_A_FOLDER", "not_a_folder"),
    ("INVALID_FOLDER", "invalid_folder"),
    ("AMBIGUOUS_FOLDER", "ambiguous_folder"),
    ("WHOLE_DRIVE", "whole_drive"),
    ("RATE_LIMITED", "rate_limited"),
    ("INVALID_NAME", "invalid_name"),
    ("NAME_TAKEN", "name_taken"),
    ("PICK_ONE_REPO", "pick_one_repo"),
    ("READ_ONLY", "read_only"),
    ("ALREADY_COVERED", "already_covered"),
    ("SKIPPED_LOCAL_PRIMARY", "skipped_local_primary"),
];

#[test]
fn all_is_exactly_the_sixteen_words_in_order() {
    let got: Vec<&str> = reasons::ALL.to_vec();
    let want: Vec<&str> = EXPECTED.iter().map(|(_, word)| *word).collect();
    assert_eq!(got, want);
}

#[test]
fn each_constant_is_the_word_it_is_named_for() {
    let named = [
        reasons::AUTH_REQUIRED,
        reasons::PERMISSION_DENIED,
        reasons::NOT_FOUND,
        reasons::UNKNOWN_BRANCH,
        reasons::REPO_MOVED,
        reasons::NOT_A_FOLDER,
        reasons::INVALID_FOLDER,
        reasons::AMBIGUOUS_FOLDER,
        reasons::WHOLE_DRIVE,
        reasons::RATE_LIMITED,
        reasons::INVALID_NAME,
        reasons::NAME_TAKEN,
        reasons::PICK_ONE_REPO,
        reasons::READ_ONLY,
        reasons::ALREADY_COVERED,
        reasons::SKIPPED_LOCAL_PRIMARY,
    ];
    for ((name, word), constant) in EXPECTED.iter().zip(named) {
        assert_eq!(constant, *word, "{name}");
        assert_eq!(name.to_lowercase(), *word, "the constant name is the word");
    }
    assert_eq!(reasons::READ_ONLY, "read_only");
    assert_eq!(reasons::ALREADY_COVERED, "already_covered");
}

#[test]
fn the_words_are_unique_lowercase_snake_case_and_never_already_registered() {
    let unique: BTreeSet<&str> = reasons::ALL.iter().copied().collect();
    assert_eq!(unique.len(), reasons::ALL.len(), "no duplicate");
    for word in reasons::ALL {
        assert!(!word.is_empty());
        assert!(
            word.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{word}"
        );
    }
    assert!(reasons::ALL.contains(&"read_only"));
    assert!(reasons::ALL.contains(&"already_covered"));
    // Built at run time so this file is not itself a mention.
    let dropped = ["already", "registered"].join("_");
    assert!(!reasons::ALL.contains(&dropped.as_str()));
}

// ---- part two: the words the real code paths answer -------------------------

/// A refusal of `source.add_github` that needs no special rig.
fn github_refusals() -> Vec<(&'static str, String)> {
    let fake = Fake::start();
    fake.atlas();
    fake.gh.add_repo("someone/else", "main");
    let d = Daemon::start(&fake);
    let mut seen = Vec::new();

    seen.push((
        reasons::PICK_ONE_REPO,
        reason_of(&d.add_github("g", "danrfletcher")),
    ));
    seen.push((reasons::INVALID_NAME, reason_of(&d.add_github("a/b", REPO))));
    seen.push((
        reasons::NOT_FOUND,
        reason_of(&d.add_github("g", "danrfletcher/nope")),
    ));
    seen.push((
        reasons::UNKNOWN_BRANCH,
        reason_of(&d.rpc(
            "source.add_github",
            json!({"name": "g", "repo": REPO, "branch": "no-such-branch"}),
        )),
    ));
    // A name that is taken, with another case, by a source that was added.
    d.ok("source.add_github", json!({"name": "taken", "repo": REPO}));
    seen.push((
        reasons::NAME_TAKEN,
        reason_of(&d.add_github("TAKEN", "someone/else")),
    ));
    d.wait_active("taken");
    d.close();
    seen
}

fn github_moved() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    fake.gh
        .move_repo(REPO, "https://api.github.com/repositories/1234");
    let d = Daemon::start(&fake);
    let reason = reason_of(&d.add_github("g", REPO));
    d.close();
    (reasons::REPO_MOVED, reason)
}

fn github_signed_out() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    let d = Daemon::start_signed_out(&fake);
    let reason = reason_of(&d.add_github("g", REPO));
    d.close();
    (reasons::AUTH_REQUIRED, reason)
}

fn github_rate_limited() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    fake.gh
        .rate_limit_for(Duration::from_secs(300), GithubLimit::RetryAfter403);
    let d = Daemon::start(&fake);
    let reason = reason_of(&d.add_github("g", REPO));
    d.close();
    (reasons::RATE_LIMITED, reason)
}

fn github_already_covered() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", serde_json::json!({"name": "all"}));
    let reply = d.rpc("source.add_github", serde_json::json!({"name": "again"}));
    let reason = reason_of(&reply);
    d.close();
    (reasons::ALREADY_COVERED, reason)
}

/// A repo a whole-account source covers, with a clone in a local source.
fn github_skipped() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", serde_json::json!({"name": "all"}));
    d.wait_active("all");
    let home = tempfile::tempdir().expect("home");
    let git = home.path().join("tool/.git");
    std::fs::create_dir_all(&git).unwrap();
    std::fs::write(
        git.join("config"),
        format!("[remote \"origin\"]\n\turl = https://github.com/{REPO}.git\n"),
    )
    .unwrap();
    std::fs::write(home.path().join("tool/local.md"), "# local\n").unwrap();
    d.registry
        .register_and_wait("dev", home.path())
        .expect("register dev");
    let reason = reason_of(&d.add_github("g", REPO));
    d.close();
    (reasons::SKIPPED_LOCAL_PRIMARY, reason)
}

fn github_forbidden() -> (&'static str, String) {
    let fake = Fake::start();
    fake.atlas();
    fake.gh.fail_next(8, 403);
    let d = Daemon::start(&fake);
    let reason = reason_of(&d.add_github("g", REPO));
    d.close();
    (reasons::PERMISSION_DENIED, reason)
}

fn notes(drive: &tephra_remote::testing::FakeDrive) {
    drive.add_folder("f-notes", "Notes", None);
    drive.add_file(
        "m1",
        "Plan.md",
        "text/markdown",
        Some("f-notes"),
        b"# Plan\n",
    );
    drive.add_folder("f-dup1", "Twice", None);
    drive.add_folder("f-dup2", "Twice", None);
}

fn drive_refusals() -> Vec<(&'static str, String)> {
    let rig = DriveDaemon::start(notes);
    let seen = vec![
        (reasons::WHOLE_DRIVE, reason_of(&rig.add_raw("d", "/"))),
        (
            reasons::INVALID_FOLDER,
            reason_of(&rig.add_raw("d", "a//b")),
        ),
        (reasons::NOT_FOUND, reason_of(&rig.add_raw("d", "Nope"))),
        (reasons::NOT_A_FOLDER, reason_of(&rig.add_raw("d", "m1"))),
        (
            reasons::AMBIGUOUS_FOLDER,
            reason_of(&rig.add_raw("d", "Twice")),
        ),
        (
            reasons::INVALID_NAME,
            reason_of(&rig.add_raw("a/b", "Notes")),
        ),
    ];
    seen
}

fn drive_signed_out() -> (&'static str, String) {
    let rig = DriveDaemon::start_with(remote_support::MemStore::signed_out(), notes);
    (
        reasons::AUTH_REQUIRED,
        reason_of(&rig.add_raw("d", "Notes")),
    )
}

fn drive_name_taken() -> (&'static str, String) {
    let rig = DriveDaemon::start(notes);
    rig.add("d", "Notes");
    (reasons::NAME_TAKEN, reason_of(&rig.add_raw("D", "Notes")))
}

fn drive_rate_limited() -> (&'static str, String) {
    let rig = DriveDaemon::start(notes);
    rig.drive.rate_limit_for(
        Duration::from_secs(300),
        DriveLimit::Status429 { retry_after: true },
    );
    (reasons::RATE_LIMITED, reason_of(&rig.add_raw("d", "Notes")))
}

fn drive_forbidden() -> (&'static str, String) {
    let rig = DriveDaemon::start(notes);
    rig.drive.fail_next(8, 403);
    (
        reasons::PERMISSION_DENIED,
        reason_of(&rig.add_raw("d", "Notes")),
    )
}

#[test]
fn every_existing_reason_is_the_word_its_real_code_path_answers() {
    let mut seen: Vec<(&str, String)> = Vec::new();
    seen.extend(github_refusals());
    seen.push(github_moved());
    seen.push(github_signed_out());
    seen.push(github_rate_limited());
    seen.push(github_forbidden());
    seen.push(github_already_covered());
    seen.push(github_skipped());
    seen.extend(drive_refusals());
    seen.push(drive_signed_out());
    seen.push(drive_name_taken());
    seen.push(drive_rate_limited());
    seen.push(drive_forbidden());

    for (constant, on_the_wire) in &seen {
        assert_eq!(
            constant,
            &on_the_wire.as_str(),
            "the code path answers `{on_the_wire}`, the constant is `{constant}`"
        );
    }
    // Every reason that has a code path today was reached.
    let reached: BTreeSet<&str> = seen.iter().map(|(constant, _)| *constant).collect();
    for word in reasons::ALL {
        if word == reasons::READ_ONLY {
            assert!(!reached.contains(word), "{word} has no code path yet");
        } else {
            assert!(
                reached.contains(word),
                "no real refusal of `{word}` was run"
            );
        }
    }
}
