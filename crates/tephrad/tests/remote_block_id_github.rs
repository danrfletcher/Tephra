//! PR-15 (G17, E25, E3, F2, F3, F12): `block.ensure_id` on a file of a GitHub
//! source is ONE non-forced commit of that one file on the tracked branch,
//! through the API. The clone is never written: it shows `behind by 1` until
//! its own fast-forward.
//!
//! The REST side is the in-process fake GitHub (PR-3), driven by the PR-14
//! rig (a daemon wired like `main.rs` and a real clone).
#![allow(dead_code)]

mod fixtures;
mod github_fix_rig;
mod remote_support;

use github_fix_rig::*;
use remote_support::{item_rows, seed_queued_upload, TOKEN};
use serde_json::{json, Value};
use tephra_remote::credentials::CredentialStore;

const PARA: &str =
    "# Notes\n\nFirst paragraph of the notes.\n\nSecond paragraph, with café and 日本語.\n";
const NOTES: &str = "notes/para.md";
const CODE: &str = "src/lib.rs";
const CODE_TEXT: &str = "// lib\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";

fn unit(path: &str) -> String {
    format!("@{SRC}:{path}")
}

fn fixture(fake: &remote_support::Fake) {
    fake.gh.put_files(
        REPO,
        "main",
        [
            (NOTES.to_string(), PARA.as_bytes()),
            (CODE.to_string(), CODE_TEXT.as_bytes()),
        ],
    );
}

impl Rig {
    fn ensure_line(&self, path: &str, line: u64) -> Value {
        self.d
            .rpc("block.ensure_id", json!({"unit": unit(path), "line": line}))
    }

    fn ensure_ok(&self, path: &str, line: u64) -> Value {
        let reply = self.ensure_line(path, line);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }

    fn refusal(&self, path: &str, line: u64) -> String {
        let reply = self.ensure_line(path, line);
        reply["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
            .to_string()
    }

    fn item_state(&self, path: &str) -> String {
        item_rows(&self.d.cache_path, SRC)
            .into_iter()
            .find(|r| r.path == path)
            .unwrap_or_else(|| panic!("no item {path}"))
            .state
    }
}

/// `after` is `before` with one ` ^id` added at the end of one line.
fn differs_by_one_id(before: &str, after: &str, id: &str) {
    differs_by(before, after, &format!(" ^{id}"));
}

/// `after` is `before` with `marker` added once.
fn differs_by(before: &str, after: &str, marker: &str) {
    assert_eq!(after.matches(marker).count(), 1, "{after:?}");
    assert_eq!(after.replacen(marker, "", 1), before);
}

#[test]
fn a_readme_paragraph_gets_an_id_by_one_commit_of_one_file() {
    let rig = Rig::start();
    let before = rig.commits().len();
    let original = rig.file("README.md");

    // Line 3 is the "Install:" paragraph of the CRLF README.
    let wire = rig.ensure_ok("README.md", 3);
    let id = wire["id"].as_str().expect("an id").to_string();
    assert_eq!(wire["created"], json!(true));
    assert_eq!(wire["link"], json!(format!("[[@{SRC}:README#^{id}]]")));

    // One commit of one file, on top of the branch.
    let commits = rig.commits();
    assert_eq!(commits.len(), before + 1, "one commit");
    let commit = commits.last().unwrap();
    assert_eq!(commit.changed, vec!["README.md"]);
    assert!(
        commit.message.contains(&format!("^{id}")),
        "{}",
        commit.message
    );
    // The file differs by exactly one ` ^id`; CRLF is kept.
    let after = rig.file("README.md");
    differs_by_one_id(&original, &after, &id);
    assert!(after.contains(&format!("]] ^{id}\r\n")), "{after:?}");
    rig.assert_no_token();
}

#[test]
fn a_repeat_call_finds_the_id_and_makes_no_commit() {
    let rig = Rig::start();
    let first = rig.ensure_ok("README.md", 3);
    let commits = rig.commits().len();
    let writes = rig.writes("");
    let again = rig.ensure_ok("README.md", 3);
    assert_eq!(again["id"], first["id"]);
    assert_eq!(again["created"], json!(false));
    assert_eq!(rig.commits().len(), commits, "no second commit");
    assert_eq!(rig.writes(""), writes, "nothing moved on GitHub");
}

#[test]
fn a_heading_gets_no_id_and_nothing_is_written() {
    let rig = Rig::start();
    let before = rig.commits().len();
    let writes = rig.writes("");
    let wire = rig.ensure_ok("README.md", 1);
    assert_eq!(wire["id"], Value::Null);
    assert_eq!(wire["created"], json!(false));
    assert_eq!(rig.commits().len(), before);
    assert_eq!(rig.writes(""), writes);
}

#[test]
fn multibyte_text_and_a_missing_final_newline_are_kept() {
    let rig = Rig::start_with(fixture);
    let original = rig.file(NOTES);
    let wire = rig.ensure_ok(NOTES, 5);
    let id = wire["id"].as_str().unwrap().to_string();
    differs_by_one_id(&original, &rig.file(NOTES), &id);
    assert!(rig.file(NOTES).contains(&format!("日本語. ^{id}\n")));

    // `notes/other.md` has no final newline.
    let other = rig.file("notes/other.md");
    assert!(!other.ends_with('\n'));
    let wire = rig.ensure_ok("notes/other.md", 5);
    let id = wire["id"].as_str().unwrap().to_string();
    let after = rig.file("notes/other.md");
    differs_by_one_id(&other, &after, &id);
    assert!(!after.ends_with('\n'), "{after:?}");
}

#[test]
fn a_code_file_gets_its_comment_marker() {
    let rig = Rig::start_with(fixture);
    let reply = rig.d.rpc(
        "block.ensure_id",
        json!({"unit": unit(CODE), "symbol": "add"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["result"]["id"].as_str().unwrap().to_string();
    let after = rig.file(CODE);
    differs_by(CODE_TEXT, &after, &format!(" // ^{id}"));
    assert!(
        after.contains(&format!("-> i32 {{ // ^{id}\n")),
        "{after:?}"
    );
}

#[test]
fn the_new_id_is_in_the_index_at_once() {
    let rig = Rig::start();
    let wire = rig.ensure_ok("README.md", 3);
    let id = wire["id"].as_str().unwrap();
    // A block search finds the paragraph carrying the new ID.
    let hits = rig.d.ok(
        "unit.search",
        json!({"query": "Install", "scope": "all_blocks", "limit": 10}),
    );
    let hits = hits.as_array().expect("hits");
    assert!(
        hits.iter()
            .any(|h| h["unit"] == json!(unit("README.md")) && h["block_id"] == json!(id)),
        "no hit carrying ^{id}: {hits:#?}"
    );
    let backlinks = rig.d.rpc(
        "graph.get_backlinks",
        json!({"id": format!("@{SRC}:README.md#^{id}")}),
    );
    assert!(backlinks.get("error").is_none(), "{backlinks}");
}

#[test]
fn a_file_that_is_not_cached_stays_remote_with_nothing_kept() {
    let rig = Rig::start();
    assert_eq!(rig.item_state("README.md"), "remote");
    rig.ensure_ok("README.md", 3);
    assert_eq!(rig.item_state("README.md"), "remote");
    let cached = remote_support::cache_status(&rig.d);
    assert_eq!(cached["bytes"].as_u64().unwrap_or(0), 0, "{cached}");
}

#[test]
fn the_clone_is_untouched_and_shows_behind_by_one() {
    let rig = Rig::start();
    let clone_readme = rig.clone_dir().join("README.md");
    let before = std::fs::read(&clone_readme).unwrap();
    let head = rig.dan(&["rev-parse", "HEAD"]);
    rig.ensure_ok("README.md", 3);
    // Nothing in the clone moved: not the working tree, not the branch.
    assert_eq!(std::fs::read(&clone_readme).unwrap(), before);
    assert_eq!(rig.dan(&["rev-parse", "HEAD"]), head);
    assert_eq!(rig.dan(&["status", "--porcelain"]), "");
    // GitHub's git side takes the commit; Dan's own fetch then shows the
    // clone one behind, its files as they were.
    rig.mirror_tephra_commit();
    rig.dan(&["fetch", "origin"]);
    assert!(rig.dan(&["status", "-sb"]).contains("behind 1"));
    assert_eq!(std::fs::read(&clone_readme).unwrap(), before);
}

// ---------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------

#[test]
fn a_file_changed_on_github_since_it_was_read_is_refused() {
    let rig = Rig::start();
    // Dan pushes another version; no sync has seen it.
    rig.fake.gh.put_files(
        REPO,
        "main",
        [(
            "README.md".to_string(),
            b"# Atlas\n\nA different first paragraph.\n" as &[u8],
        )],
    );
    let commits = rig.commits().len();
    assert_eq!(rig.refusal("README.md", 3), "file changed, try again");
    assert_eq!(rig.commits().len(), commits, "nothing was committed");
}

#[test]
fn a_file_with_an_edit_not_sent_yet_is_refused_not_queued() {
    let rig = Rig::start();
    seed_queued_upload(&rig.d.cache_path, SRC, "README.md");
    let commits = rig.commits().len();
    let msg = rig.refusal("README.md", 3);
    assert!(msg.contains("not sent yet"), "{msg}");
    assert_eq!(rig.commits().len(), commits);
}

#[test]
fn a_file_with_unpushed_changes_in_the_clone_is_refused() {
    let rig = Rig::start();
    std::fs::write(
        rig.clone_dir().join("README.md"),
        "# Atlas\n\nDan's edit.\n",
    )
    .unwrap();
    rig.dan(&["commit", "-am", "local"]);
    let commits = rig.commits().len();
    let msg = rig.refusal("README.md", 3);
    assert!(msg.contains("not pushed"), "{msg}");
    assert_eq!(rig.commits().len(), commits);
}

#[test]
fn a_protected_branch_is_refused_with_its_reason_and_nothing_is_written() {
    use tephra_remote::testing::Protection;
    let rig = Rig::start();
    rig.fake
        .gh
        .protect_branch(REPO, "main", Some(Protection::Unprocessable422));
    let commits = rig.commits().len();
    let msg = rig.refusal("README.md", 3);
    assert!(msg.contains("branch protected"), "{msg}");
    assert_eq!(rig.commits().len(), commits);
    assert_eq!(rig.file("README.md").as_bytes(), README);
}

#[test]
fn a_missing_unit_is_refused_before_anything_is_sent() {
    let rig = Rig::start();
    let writes = rig.writes("");
    let msg = rig.refusal("no/such.md", 1);
    assert!(msg.contains("no such unit"), "{msg}");
    assert_eq!(rig.writes(""), writes);
    assert!(!msg.contains(TOKEN));
}

// ---------------------------------------------------------------------------
// What the server and the file's kind refuse
// ---------------------------------------------------------------------------

const PICKY: &str =
    "---\ntitle: x\n---\n\nPara.\n\n```\ncode\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
const LFS: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

fn kinds(fake: &remote_support::Fake) {
    fixture(fake);
    fake.gh.put_files(
        REPO,
        "main",
        [
            ("picky.md".to_string(), PICKY.as_bytes()),
            ("model.md".to_string(), LFS.as_bytes()),
            ("latin.md".to_string(), &[b'c', b'a', b'f', 0xe9, b'\n'][..]),
            ("pic.png".to_string(), &[0x89, b'P', b'N', b'G', 0][..]),
        ],
    );
    fake.gh
        .put_symlink(REPO, "main", "link.md", "notes/para.md");
    fake.gh
        .put_submodule(REPO, "main", "vendor", &"a".repeat(40));
}

#[test]
fn files_that_are_not_text_are_refused_and_nothing_is_committed() {
    let rig = Rig::start_with(kinds);
    let commits = rig.commits().len();
    for path in ["model.md", "latin.md", "pic.png", "link.md", "vendor"] {
        let reply = rig.ensure_line(path, 1);
        assert!(
            reply["error"]["message"].is_string(),
            "{path} was not refused: {reply}"
        );
    }
    assert_eq!(rig.commits().len(), commits, "nothing was committed");
}

#[test]
fn block_level_refusals_are_the_local_ones() {
    let rig = Rig::start_with(kinds);
    let commits = rig.commits().len();
    // line 0, past the end, a blank line, the frontmatter, inside a code
    // fence and in a table's rule line.
    for line in [0u64, 99, 4, 2, 8, 12] {
        let reply = rig.ensure_line("picky.md", line);
        let wrote = reply["result"]["id"].is_string();
        assert!(!wrote, "line {line} got an id: {reply}");
    }
    assert_eq!(rig.commits().len(), commits, "nothing was committed");
    // The same line, asked of the paragraph, works.
    assert_eq!(rig.ensure_ok("picky.md", 5)["created"], json!(true));
    assert_eq!(rig.commits().len(), commits + 1);
}

#[test]
fn what_the_server_says_is_the_refusal_and_nothing_is_written() {
    use std::time::Duration;
    use tephra_remote::testing::GithubLimit;
    type Setup = fn(&Rig);
    let cases: [(&str, Setup, &str); 5] = [
        (
            "429 with Retry-After",
            |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(Duration::from_secs(200), GithubLimit::RetryAfter429)
            },
            "rate limited by GitHub until",
        ),
        (
            "403 with Retry-After",
            |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(Duration::from_secs(200), GithubLimit::RetryAfter403)
            },
            "rate limited by GitHub until",
        ),
        (
            "403 with x-ratelimit-reset",
            |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(Duration::from_secs(200), GithubLimit::Reset403)
            },
            "rate limited by GitHub until",
        ),
        (
            "token rejected",
            |r| r.fake.gh.fail_next_writes(1, 401),
            "tephractl auth",
        ),
        (
            "server error",
            |r| r.fake.gh.fail_next_writes(1, 503),
            "nothing was written",
        ),
    ];
    for (name, set_up, said) in cases {
        let rig = Rig::start();
        let commits = rig.commits().len();
        set_up(&rig);
        let msg = rig.refusal("README.md", 3);
        assert!(msg.contains(said), "{name}: {msg}");
        assert!(!msg.contains(TOKEN), "{name}: the token is in the refusal");
        assert_eq!(rig.commits().len(), commits, "{name}: a commit was made");
        assert_eq!(rig.file("README.md").as_bytes(), README, "{name}");
        // Nothing is queued: the same call, with the server well, works.
        rig.fake.gh.clear_rate_limit();
        if name == "token rejected" {
            // The user signs in again.
            rig.store
                .set(
                    tephra_remote::credentials::Provider::Github,
                    &tephra_remote::credentials::Secret::new(
                        "ghp_SECOND_sentinel_token".to_string(),
                    ),
                )
                .unwrap();
        }
        // The client waits out the window it was told, and no longer.
        rig.clock.advance(Duration::from_secs(300));
        assert_eq!(
            rig.ensure_ok("README.md", 3)["created"],
            json!(true),
            "{name}"
        );
        assert_eq!(rig.commits().len(), commits + 1, "{name}");
    }
}

#[test]
fn a_github_that_cannot_be_reached_is_refused_as_offline_and_the_clone_still_opens() {
    let rig = Rig::start_tuned(
        |_| {},
        false,
        remote_support::Tuning {
            gated: true,
            ..remote_support::Tuning::default()
        },
    );
    let clone_readme = rig.clone_dir().join("README.md");
    let commits = rig.commits().len();
    rig.fake.network_down();
    let msg = rig.refusal("README.md", 3);
    assert!(msg.starts_with("offline: "), "{msg}");
    assert!(msg.contains("nothing was written"), "{msg}");
    assert_eq!(rig.commits().len(), commits);
    assert_eq!(rig.file("README.md").as_bytes(), README);
    assert!(
        std::fs::read(&clone_readme).is_ok(),
        "cached files still open"
    );
    // It is back: the same call is made.
    rig.fake.network_up();
    assert_eq!(rig.ensure_ok("README.md", 3)["created"], json!(true));
    assert_eq!(rig.commits().len(), commits + 1);
}

#[test]
fn two_calls_at_once_on_one_github_file_both_succeed_and_lose_neither_id() {
    let rig = std::sync::Arc::new(Rig::start_with(fixture));
    let commits = rig.commits().len();
    let spawn = |line: u64| {
        let rig = rig.clone();
        std::thread::spawn(move || rig.ensure_line(NOTES, line))
    };
    let (first, second) = (spawn(3), spawn(5));
    let mut ids = Vec::new();
    for reply in [first.join().unwrap(), second.join().unwrap()] {
        // The second to take the file's lock reads the blob the first
        // left: it is not asked again.
        assert!(reply.get("error").is_none(), "{reply}");
        ids.push(reply["result"]["id"].as_str().unwrap().to_string());
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(rig.commits().len(), commits + 2);
    let now = rig.file(NOTES);
    assert_eq!(now.matches(" ^").count(), 2, "{now:?}");
    for id in &ids {
        assert_eq!(now.matches(&format!(" ^{id}")).count(), 1, "{now:?}");
    }
}

#[test]
fn a_github_that_answers_with_a_server_error_is_refused_as_offline() {
    let rig = Rig::start();
    let commits = rig.commits().len();
    rig.fake.gh.fail_next(20, 503);
    let msg = rig.refusal("README.md", 3);
    assert!(msg.starts_with("offline: "), "{msg}");
    assert_eq!(rig.commits().len(), commits);
}

#[test]
fn a_branch_that_moves_in_the_middle_of_the_commit_is_refused_and_keeps_the_other_change() {
    let rig = Rig::start();
    rig.fake
        .gh
        .push_before_next_ref_update(REPO, "main", "other.txt", b"someone else\n");
    let msg = rig.refusal("README.md", 3);
    assert_eq!(msg, "file changed, try again");
    assert_eq!(rig.file("README.md").as_bytes(), README);
    assert_eq!(rig.file("other.txt"), "someone else\n");
    // Asked again, the file as it is now takes the ID.
    rig.sync();
    assert_eq!(rig.ensure_ok("README.md", 3)["created"], json!(true));
}
