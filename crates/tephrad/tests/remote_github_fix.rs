//! PR-14 (G16, GP10, E15, E25, E26): when a file is renamed on GitHub, the
//! `[[@github-atlas:...]]` links in the source's other files are fixed by ONE
//! commit through the API, with the exact message
//! `Tephra: update links after rename <old> -> <new>` (the arrow is the one
//! the spec writes), and the clone gets it by its own fast-forward.
//!
//! The REST side is the in-process fake GitHub (PR-3). The clone is a real
//! git repository whose `origin` is a local bare repository standing in for
//! GitHub's git side: the test pushes Dan's rename to it, and mirrors the
//! fake's commit into it (the same message, the same files), because the two
//! sides of the real GitHub are one and the fake's are two.
#![allow(dead_code)]

mod fixtures;
mod github_fix_rig;
mod remote_support;

use github_fix_rig::*;
use remote_support::{Fake, Tuning, TOKEN};
use serde_json::json;
use tephra_remote::credentials::{CredentialStore, Provider, Secret};
use tephra_remote::testing::{GithubLimit, Protection};
use tephra_remote::Clock;

// ---------------------------------------------------------------------------
// GP10
// ---------------------------------------------------------------------------

#[test]
fn a_rename_on_github_is_fixed_by_one_commit_and_a_clean_clone_fast_forwards() {
    let rig = Rig::start();
    let before = rig.commits().len();
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    let entry = rig.wait_fix("applied");

    // One commit, the exact message, on top of Dan's rename.
    let commits = rig.commits();
    assert_eq!(commits.len(), before + 2, "Dan's rename and one fix commit");
    let fix = commits.last().unwrap();
    assert_eq!(
        fix.message,
        "Tephra: update links after rename docs/setup.md \u{2192} docs/install.md"
    );
    // F2: only the linking files are in the commit.
    let mut changed = fix.changed.clone();
    changed.sort();
    assert_eq!(changed, vec!["README.md", "notes/other.md"]);
    assert_eq!(entry["old"], json!(OLD));
    assert_eq!(entry["new"], json!(NEW));
    assert_eq!(entry["files_changed"], json!(2));
    assert_eq!(rig.fixes().len(), 1);
    // The log keeps the exact message of the commit, and `tephractl fixes`
    // prints it under the entry (C33).
    assert_eq!(entry["commit_message"], json!(fix.message));
    let printed = tephractl::render::render_fixes(&json!(rig.fixes()));
    assert!(
        printed.contains(&format!("\n    commit message: {}\n", fix.message)),
        "{printed}"
    );
    // Link text only: CRLF kept, the quote (its link is left as it is) and the
    // missing final newline too.
    assert_eq!(
        rig.file("README.md"),
        "# Atlas\r\n\r\nInstall: [[@github-atlas:docs/install.md]]\r\n"
    );
    assert_eq!(
        rig.file("notes/other.md"),
        "# Other\n\n> quoted [[@github-atlas:docs/setup.md]]\n\nSee [[@github-atlas:docs/install.md|the setup]]."
    );
    assert_eq!(rig.file(NEW), "setup\n");

    // The clone gets it by its own fast-forward.
    rig.mirror_tephra_commit();
    rig.sync();
    rig.d.wait_for("the clone has the fix", || {
        (rig.dan(&["log", "-1", "--format=%s"]) == fix.message).then_some(())
    });
    assert_eq!(
        std::fs::read_to_string(rig.clone_dir().join("README.md")).unwrap(),
        "# Atlas\r\n\r\nInstall: [[@github-atlas:docs/install.md]]\r\n"
    );
    assert_eq!(rig.row()["behind"].as_u64().unwrap_or(0), 0);
    assert!(!rig
        .d
        .ok("source.list", json!({}))
        .to_string()
        .contains(TOKEN));
}

#[test]
fn a_rename_that_only_readme_links_to_is_one_commit_of_one_file_and_the_log_says_one_file_written()
{
    // GP10 as the spec words it: fixing `README.md`; `fix.list` shows one
    // entry, status applied, one file written. The second linker of the
    // other fixtures is made a note without links.
    let rig = Rig::start_with(|fake| {
        fake.gh.put_files(
            REPO,
            "main",
            [(
                "notes/other.md".to_string(),
                b"# Other\n\nNo links.\n" as &[u8],
            )],
        );
    });
    let before = rig.commits().len();
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    let entry = rig.wait_fix("applied");

    let commits = rig.commits();
    assert_eq!(commits.len(), before + 2, "Dan's rename and one fix commit");
    let fix = commits.last().unwrap();
    assert_eq!(fix.changed, vec!["README.md"]);
    assert_eq!(rig.fixes().len(), 1);
    assert_eq!(entry["status"], json!("applied"));
    assert_eq!(entry["files_changed"], json!(1));
    let files = rig.fix_files(entry["id"].as_i64().unwrap());
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        (files[0].path.as_str(), files[0].status.as_str()),
        ("README.md", "written")
    );
    // What `tephractl fixes` says of it.
    let printed = tephractl::render::render_fixes(&json!(rig.fixes()));
    assert!(
        printed
            .lines()
            .next()
            .unwrap()
            .ends_with("rename docs/setup.md -> docs/install.md (1 file) applied"),
        "{printed}"
    );
    assert!(
        printed.contains(&format!("    commit message: {}", fix.message)),
        "{printed}"
    );
}

#[test]
fn a_clone_with_an_unpushed_commit_is_only_fetched_and_shows_behind_with_the_tephra_fix_counted() {
    let rig = Rig::start();
    // Dan commits a change of his own, unpushed, to a file that is not linking.
    write(&rig.clone_dir(), "mine.md", b"mine\n");
    rig.dan(&["add", "mine.md"]);
    rig.dan(&["commit", "-m", "mine"]);
    rig.sync();
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_fix("applied");

    rig.mirror_tephra_commit();
    let head = rig.dan(&["rev-parse", "HEAD"]);
    let tree = rig.dan(&["status", "--porcelain=v1", "-uall"]);
    rig.sync();
    let row = rig.d.wait_for("behind by the fix", || {
        Some(rig.row()).filter(|r| r["fix_behind"].as_u64() == Some(1))
    });
    assert_eq!(row["behind"], json!(2), "Dan's rename and the fix");
    // The list says why Dan's push is refused: one of the two is Tephra's.
    assert!(
        source_list_text(&rig).contains("github-atlas: behind by 2 (1 Tephra fix)\n"),
        "{}",
        source_list_text(&rig)
    );
    // HEAD and the working tree are untouched.
    assert_eq!(rig.dan(&["rev-parse", "HEAD"]), head);
    assert_eq!(rig.dan(&["status", "--porcelain=v1", "-uall"]), tree);
    // Dan's push is refused until `git pull --rebase`.
    let push = git_raw(&rig.clone_dir(), &["push", "origin", "main"]);
    assert!(!push.status.success(), "the push must be rejected");
}

/// `tephractl source list` as the user reads it, from what the daemon answers.
fn source_list_text(rig: &Rig) -> String {
    let rows = rig.d.ok("source.list", json!({}));
    tephractl::render::render_source_table_with(rows.as_array().unwrap(), &|_| "t".to_string())
}

#[test]
fn a_clone_that_has_the_rename_and_an_unpushed_commit_shows_behind_by_one_tephra_fix() {
    // GP10: the clone already holds Dan's rename, then a commit of his own
    // that is not pushed; the only thing it is behind by is the fix.
    let rig = Rig::start();
    rig.dan_renames(&[(OLD, NEW)]);
    rig.dan(&["pull", "--ff-only", "origin", "main"]);
    write(&rig.clone_dir(), "mine.md", b"mine\n");
    rig.dan(&["add", "mine.md"]);
    rig.dan(&["commit", "-m", "mine"]);
    rig.sync();
    rig.wait_fix("applied");
    rig.mirror_tephra_commit();
    let head = rig.dan(&["rev-parse", "HEAD"]);
    rig.sync();
    rig.d.wait_for("behind by the fix", || {
        Some(rig.row()).filter(|r| r["behind"].as_u64() == Some(1))
    });
    assert!(
        source_list_text(&rig).contains("github-atlas: behind by 1 (Tephra fix)\n"),
        "{}",
        source_list_text(&rig)
    );
    assert_eq!(rig.dan(&["rev-parse", "HEAD"]), head);
    assert!(!git_raw(&rig.clone_dir(), &["push", "origin", "main"])
        .status
        .success());
}

// ---------------------------------------------------------------------------
// G16: a refusal leaves the fix pending, nothing partial, no loop in a sync.
// ---------------------------------------------------------------------------

struct Refusal {
    name: &'static str,
    /// Makes GitHub refuse the commit.
    set_up: fn(&Rig),
    /// Lets it through again.
    lift: fn(&Rig),
    /// What the waiting row says.
    reason: &'static str,
    /// The source's status while it waits.
    status: &'static str,
    /// When the next try is, in seconds after `set_up` ran on the fake clock
    /// (the one sync in between moves it 61 s): the row's reason names that
    /// time as `HH:MM UTC`. `None` when the cause has no time.
    retry_in: Option<u64>,
}

/// `HH:MM UTC` of the fake clock `secs` after `from`.
fn hhmm_after(from: std::time::SystemTime, secs: u64) -> String {
    let at = from + s(secs);
    let day = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() % 86_400;
    format!("{:02}:{:02} UTC", day / 3600, (day % 3600) / 60)
}

#[test]
fn a_refused_fix_stays_pending_with_its_cause_and_is_made_at_the_next_sync() {
    let table = [
        Refusal {
            name: "branch protected (422)",
            set_up: |r| {
                r.fake
                    .gh
                    .protect_branch(REPO, "main", Some(Protection::Unprocessable422))
            },
            lift: |r| r.fake.gh.protect_branch(REPO, "main", None),
            reason: "branch protected",
            status: "active",
            retry_in: None,
        },
        Refusal {
            name: "branch protected (403)",
            set_up: |r| {
                r.fake
                    .gh
                    .protect_branch(REPO, "main", Some(Protection::Forbidden403))
            },
            lift: |r| r.fake.gh.protect_branch(REPO, "main", None),
            reason: "branch protected",
            status: "active",
            retry_in: None,
        },
        Refusal {
            name: "the tip moved while the fix was made",
            set_up: |r| {
                r.fake
                    .gh
                    .push_before_next_ref_update(REPO, "main", "elsewhere.md", b"x\n")
            },
            lift: |_| {},
            reason: "changed on GitHub",
            status: "active",
            retry_in: None,
        },
        Refusal {
            name: "rate limited (429, Retry-After)",
            set_up: |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(s(200), GithubLimit::RetryAfter429)
            },
            lift: |r| r.fake.gh.clear_rate_limit(),
            reason: "rate limit",
            status: "syncing",
            retry_in: Some(200),
        },
        Refusal {
            name: "rate limited (403, Retry-After)",
            set_up: |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(s(200), GithubLimit::RetryAfter403)
            },
            lift: |r| r.fake.gh.clear_rate_limit(),
            reason: "rate limit",
            status: "syncing",
            retry_in: Some(200),
        },
        Refusal {
            name: "rate limited (403, x-ratelimit-reset)",
            set_up: |r| {
                r.fake
                    .gh
                    .rate_limit_writes_for(s(200), GithubLimit::Reset403)
            },
            lift: |r| r.fake.gh.clear_rate_limit(),
            reason: "rate limit",
            status: "syncing",
            retry_in: Some(200),
        },
        Refusal {
            name: "GitHub fails (503)",
            set_up: |r| r.fake.gh.fail_next_writes(1, 503),
            lift: |_| {},
            reason: "503",
            status: "syncing",
            // The next poll: one interval after the sync that failed.
            retry_in: Some(61 + 60),
        },
        Refusal {
            name: "token revoked",
            set_up: |r| r.fake.gh.fail_next_writes(1, 401),
            lift: |r| {
                // The user signs in again; the source polls from then on.
                r.store
                    .set(
                        Provider::Github,
                        &Secret::new("ghp_SECOND_sentinel_token".to_string()),
                    )
                    .unwrap();
            },
            reason: "tephractl auth github",
            status: "auth_required",
            retry_in: None,
        },
        Refusal {
            name: "Keychain denied in the middle of the commit",
            set_up: |r| {
                // The first write goes through; the store refuses from the
                // request after it.
                let store = r.store.clone();
                r.fake.gh.on_next_write(move || store.deny_reads(true));
            },
            lift: |r| r.store.deny_reads(false),
            reason: "tephractl auth github",
            status: "auth_required",
            retry_in: None,
        },
    ];
    for case in table {
        let rig = Rig::start();
        let before = rig.commits().len();
        let set_up_at = rig.clock.now();
        (case.set_up)(&rig);
        rig.dan_renames(&[(OLD, NEW)]);
        let before = before + 1; // Dan's rename
        rig.sync();
        let rows = rig.wait_pending();

        // The row waits with its cause; one entry, pending; nothing partial.
        assert!(
            rows.iter()
                .all(|r| r.state == "pending" && r.reason.as_deref().unwrap().contains(case.reason)),
            "{}: {rows:?}",
            case.name
        );
        // The reason says when the next try is, where there is a time to say.
        if let Some(secs) = case.retry_in {
            let at = hhmm_after(set_up_at, secs);
            assert!(
                rows.iter()
                    .all(|r| r.reason.as_deref().unwrap().contains(&at)),
                "{}: want {at} in {rows:?}",
                case.name
            );
        }
        let entries = rig.fixes();
        assert_eq!(entries.len(), 1, "{}", case.name);
        // G16: the fix log shows each file as pending, with the reason.
        let files = rig.fix_files(entries[0]["id"].as_i64().unwrap());
        assert_eq!(files.len(), 2, "{}: {files:?}", case.name);
        assert!(
            files.iter().all(|f| f.status == "pending"
                && f.reason.as_deref().is_some_and(|w| w.contains(case.reason))),
            "{}: {files:?}",
            case.name
        );
        // The entry's status is the engine's own word for files still waiting
        // and none written.
        assert_eq!(entries[0]["status"], json!("partial"), "{}", case.name);
        assert_eq!(entries[0]["files_changed"], json!(0), "{}", case.name);
        assert!(
            rig.commits()
                .iter()
                .all(|c| !c.message.starts_with("Tephra:")),
            "{}: nothing is committed",
            case.name
        );
        // (The only commit that may be new is the other push of the case.)
        assert!(rig.commits().len() <= before + 1, "{}", case.name);
        // The source says what is wrong, and a rejected token is not shown.
        assert_eq!(rig.status(), case.status, "{}", case.name);
        rig.assert_no_token();
        // No retry loop inside a sync: one ref update at most.
        assert!(rig.writes("/git/refs") <= 1, "{}", case.name);

        // The next sync, with the cause gone, makes the commit and updates
        // the SAME entry.
        (case.lift)(&rig);
        if case.status == "syncing" {
            rig.clock.advance(s(400));
        }
        rig.sync();
        let entry = rig.wait_fix("applied");
        assert_eq!(rig.fixes().len(), 1, "{}", case.name);
        assert_eq!(entry["id"], entries[0]["id"], "{}", case.name);
        assert_eq!(
            rig.commits().last().unwrap().message,
            message(OLD, NEW),
            "{}",
            case.name
        );
        assert!(rig.pending().is_empty(), "{}", case.name);
        rig.d.close();
    }
}

// ---------------------------------------------------------------------------
// E25: a linking file Dan has not pushed holds the whole commit back.
// ---------------------------------------------------------------------------

#[test]
fn a_linking_file_with_unpushed_work_makes_the_whole_commit_wait_then_it_goes() {
    // Three working-tree states, each of README.md (a linking file); the
    // other linking file is clean and waits with it (no partial commit).
    type Dirty = fn(&Rig);
    let cases: [(&str, Dirty); 2] = [
        ("an edit not committed", |r| {
            let p = r.clone_dir().join("README.md");
            let mut text = std::fs::read(&p).unwrap();
            text.extend_from_slice(b"Dan's line\r\n");
            std::fs::write(p, text).unwrap();
        }),
        ("a commit not pushed", |r| {
            let p = r.clone_dir().join("README.md");
            let mut text = std::fs::read(&p).unwrap();
            text.extend_from_slice(b"Dan's line\r\n");
            std::fs::write(p, text).unwrap();
            r.dan(&["add", "README.md"]);
            r.dan(&["commit", "-m", "mine"]);
        }),
    ];
    for (name, dirty) in cases {
        let rig = Rig::start();
        dirty(&rig);
        // Dan's own work is seen by a sync before the rename is.
        rig.sync();
        let dans = std::fs::read(rig.clone_dir().join("README.md")).unwrap();
        let before = rig.commits().len();
        rig.dan_renames(&[(OLD, NEW)]);
        rig.sync();
        let rows = rig.wait_pending();
        assert_eq!(rows.len(), 2, "{name}: both linking files wait");
        assert!(
            rows.iter()
                .all(|r| r.reason.as_deref().unwrap().contains("README.md")
                    && r.reason.as_deref().unwrap().starts_with("waiting")),
            "{name}: {rows:?}"
        );
        assert_eq!(
            rig.commits().len(),
            before + 1,
            "{name}: nothing is committed"
        );
        assert_eq!(rig.writes("/git/"), 0, "{name}: nothing is sent");
        assert_eq!(
            std::fs::read(rig.clone_dir().join("README.md")).unwrap(),
            dans,
            "{name}: Dan's file is as he left it"
        );

        // Dan makes it clean (he pushes and pulls, or drops the edit); the next
        // sync makes the commit.
        rig.dan(&["reset", "--hard", "origin/main"]);
        rig.sync();
        rig.wait_fix("applied");
        assert_eq!(
            rig.commits().last().unwrap().message,
            message(OLD, NEW),
            "{name}"
        );
        assert_eq!(rig.fixes().len(), 1, "{name}");
        // His edit is never in the commit.
        assert!(!rig.file("README.md").contains("Dan's line"), "{name}");
        rig.d.close();
    }
}

#[test]
fn a_rename_whose_linking_files_are_clean_is_not_held_by_another_renames_dirty_file() {
    let rig = Rig::start_with(|fake| {
        fake.gh.put_files(
            REPO,
            "main",
            [
                ("docs/a.md".to_string(), b"a\n".as_slice()),
                ("docs/b.md".to_string(), b"b\n".as_slice()),
                (
                    "a-links.md".to_string(),
                    b"[[@github-atlas:docs/a.md]]\n".as_slice(),
                ),
                (
                    "b-links.md".to_string(),
                    b"[[@github-atlas:docs/b.md]]\n".as_slice(),
                ),
            ],
        );
    });
    // The other renames' linking files are in the mirror too.
    rig.mirror("links");
    rig.sync();
    rig.d.ok_when(
        "graph.get_backlinks",
        json!({ "id": "@github-atlas:docs/a.md" }),
        |r| r.as_array().is_some_and(|a| !a.is_empty()),
    );
    rig.d.ok_when(
        "graph.get_backlinks",
        json!({ "id": "@github-atlas:docs/b.md" }),
        |r| r.as_array().is_some_and(|a| !a.is_empty()),
    );
    // Dan has an edit in a-links.md.
    let p = rig.clone_dir().join("a-links.md");
    let mut text = std::fs::read(&p).unwrap();
    text.extend_from_slice(b"edit\n");
    std::fs::write(&p, text).unwrap();
    rig.sync();

    rig.fake.gh.rename_files(
        REPO,
        "main",
        &[("docs/a.md", "guides/a.md"), ("docs/b.md", "guides/b.md")],
    );
    rig.sync();
    // The rename of b is fixed; the rename of a waits for a-links.md.
    // (Two files that left a folder that is gone are a folder rename: it is
    // the case below. Here the folder `docs` still has setup.md.)
    rig.d.wait_for("b is fixed", || {
        rig.commits()
            .iter()
            .find(|c| c.message == message("docs/b.md", "guides/b.md"))
            .cloned()
    });
    assert!(rig
        .commits()
        .iter()
        .all(|c| c.message != message("docs/a.md", "guides/a.md")));
    let rows = rig.wait_pending();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].file_path, "a-links.md");
    assert_eq!(rig.file("b-links.md"), "[[@github-atlas:guides/b.md]]\n");
    assert_eq!(rig.file("a-links.md"), "[[@github-atlas:docs/a.md]]\n");
}

// ---------------------------------------------------------------------------
// Several renames, folders, files gone, other sources.
// ---------------------------------------------------------------------------

fn two_rename_fixture(fake: &Fake) {
    fake.gh.put_files(
        REPO,
        "main",
        [
            ("docs/a.md".to_string(), b"a\n".as_slice()),
            ("docs/b.md".to_string(), b"b\n".as_slice()),
            (
                "README.md".to_string(),
                b"[[@github-atlas:docs/a.md]] and [[@github-atlas:docs/b.md]]\n".as_slice(),
            ),
        ],
    );
}

fn links_seen(rig: &Rig) {
    for id in ["docs/a.md", "docs/b.md"] {
        rig.d.ok_when(
            "graph.get_backlinks",
            json!({ "id": format!("@github-atlas:{id}") }),
            |r| r.as_array().is_some_and(|a| !a.is_empty()),
        );
    }
}

#[test]
fn two_renames_in_one_sync_make_two_commits_in_rename_order_the_second_on_the_first() {
    let rig = Rig::start_with(two_rename_fixture);
    // The index has them after one more sync (the fixture came before the add).
    links_seen(&rig);
    rig.mirror("fixture");
    rig.sync();
    let before = rig.commits().len();
    // One push renames the two files to places that keep no folder in common.
    rig.dan_renames(&[("docs/b.md", "guides/y.md"), ("docs/a.md", "guides/x.md")]);
    rig.sync();
    rig.d.wait_for("both fixes", || {
        (rig.commits().len() == before + 3).then_some(())
    });
    let commits = rig.commits();
    let first = &commits[before + 1];
    let second = &commits[before + 2];
    // In rename order (by the old name), and the second built on the first.
    assert_eq!(first.message, message("docs/a.md", "guides/x.md"));
    assert_eq!(second.message, message("docs/b.md", "guides/y.md"));
    assert_eq!(second.parent.as_deref(), Some(first.sha.as_str()));
    assert_eq!(first.changed, vec!["README.md"]);
    assert_eq!(second.changed, vec!["README.md"]);
    assert_eq!(
        rig.file("README.md"),
        "[[@github-atlas:guides/x.md]] and [[@github-atlas:guides/y.md]]\n"
    );
    assert_eq!(rig.fixes().len(), 2);
    assert!(rig.fixes().iter().all(|e| e["status"] == json!("applied")));
}

#[test]
fn a_folder_rename_is_one_fix_and_one_commit_with_every_link_under_it() {
    let rig = Rig::start_with(|fake| {
        two_rename_fixture(fake);
        // Nothing else is left in `docs`.
        fake.gh.remove_file(REPO, "main", OLD);
        fake.gh.put_file(
            REPO,
            "main",
            "notes/other.md",
            b"see [[@github-atlas:docs/b.md]]\n",
        );
    });
    links_seen(&rig);
    rig.mirror("fixture");
    rig.sync();
    let before = rig.commits().len();
    rig.dan_renames(&[("docs/a.md", "guides/a.md"), ("docs/b.md", "guides/b.md")]);
    rig.sync();
    let entry = rig.wait_fix("applied");
    assert_eq!(rig.fixes().len(), 1, "one fix for the folder");
    // A folder rename is a `rename` entry of the folder's own names.
    assert_eq!(entry["kind"], json!("rename"));
    assert_eq!(entry["old"], json!("docs"));
    assert_eq!(entry["new"], json!("guides"));
    let commits = rig.commits();
    assert_eq!(commits.len(), before + 2, "Dan's rename and ONE fix commit");
    assert_eq!(
        commits.last().unwrap().message,
        "Tephra: update links after rename docs \u{2192} guides"
    );
    assert_eq!(
        rig.file("README.md"),
        "[[@github-atlas:guides/a.md]] and [[@github-atlas:guides/b.md]]\n"
    );
    assert_eq!(
        rig.file("notes/other.md"),
        "see [[@github-atlas:guides/b.md]]\n"
    );
}

#[test]
fn a_linking_file_deleted_on_github_before_the_fix_is_dropped_as_nothing_to_fix() {
    let rig = Rig::start();
    let before = rig.commits().len();
    rig.fake.gh.rename_files(REPO, "main", &[(OLD, NEW)]);
    rig.fake.gh.remove_file(REPO, "main", "README.md");
    rig.fake.gh.remove_file(REPO, "main", "notes/other.md");
    rig.mirror("rename and delete");
    rig.sync();
    rig.d.wait_for("the entry is closed", || {
        let e = rig.fixes();
        (e.len() == 1 && e[0]["status"] != json!("partial")).then_some(())
    });
    let entry = rig.fixes().remove(0);
    assert_eq!(entry["files_changed"], json!(0));
    assert!(rig.pending().is_empty());
    assert!(rig.commits().len() <= before + 3, "no fix commit");
    assert!(rig
        .commits()
        .iter()
        .all(|c| !c.message.starts_with("Tephra:")));
    // Not an error: the source is as it was.
    assert_eq!(rig.status(), "active");
}

#[test]
fn links_in_a_vault_note_are_fixed_by_the_local_writer_in_the_same_entry() {
    let rig = Rig::start_tuned(|_| {}, true, Tuning::default());
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    let entry = rig.wait_fix("applied");
    assert_eq!(rig.fixes().len(), 1, "one entry for both");
    assert_eq!(entry["files_changed"], json!(3), "two on GitHub and a note");
    assert!(entry["sources"]
        .as_array()
        .unwrap()
        .contains(&json!("github-atlas")));
    let note = std::fs::read_to_string(rig.vault.as_ref().unwrap().root().join("note.md")).unwrap();
    assert_eq!(
        note,
        "# Note\n\nThe setup: [[@github-atlas:docs/install.md]]\n"
    );
    // GitHub got ONE commit, for the two files of the repo only.
    let fix = rig.commits().pop().unwrap();
    assert_eq!(fix.message, message(OLD, NEW));
    let mut changed = fix.changed.clone();
    changed.sort();
    assert_eq!(changed, vec!["README.md", "notes/other.md"]);
}

#[test]
fn a_vanished_file_with_no_certain_pair_is_logged_and_never_fixed() {
    let rig = Rig::start_with(|fake| {
        // Two files with the same bytes: a blob in two places.
        fake.gh.put_file(REPO, "main", "docs/copy.md", SETUP);
    });
    rig.mirror("fixture");
    rig.sync();
    let before = rig.commits().len();
    // Both are renamed to one place: whose links are which is not told.
    rig.fake.gh.remove_file(REPO, "main", "docs/copy.md");
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.d
        .wait_for("the entry", || (!rig.fixes().is_empty()).then_some(()));
    let entries = rig.fixes();
    assert!(
        entries.iter().all(|e| e["kind"] == json!("uncertain")),
        "{entries:?}"
    );
    assert!(rig.pending().is_empty());
    assert_eq!(rig.commits().len(), before + 2, "no fix commit");
    assert!(rig
        .commits()
        .iter()
        .all(|c| !c.message.starts_with("Tephra:")));
}

#[test]
fn a_stop_between_the_commit_and_its_record_finds_the_commit_and_makes_no_second() {
    let rig = Rig::start_tuned(
        |_| {},
        false,
        Tuning {
            stop_after_remote_commit: true,
            ..Tuning::default()
        },
    );
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    // The commit was made; the record of it was not.
    rig.d.wait_for("the commit", || {
        rig.commits()
            .iter()
            .any(|c| c.message == message(OLD, NEW))
            .then_some(())
    });
    std::thread::sleep(s(1));
    let rows = rig.pending();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|r| tephrad::fixes::remote::is_in_flight(r.reason.as_deref())));
    // The rows say which tip the commit was built on: its parent.
    let fix = rig
        .commits()
        .into_iter()
        .find(|c| c.message == message(OLD, NEW))
        .unwrap();
    let parent = fix.parent.clone().unwrap();
    assert!(rows.iter().all(|r| {
        tephrad::fixes::remote::pinned_tip(r.reason.as_deref()) == Some(parent.as_str())
    }));
    let made = rig.commits().len();
    let entry_id = rig.fixes()[0]["id"].clone();

    // On the next start the branch is looked at: the commit is found by its
    // message and parent, and not made again.
    let rig = rig.restart(Tuning::default());
    rig.sync();
    let entry = rig.wait_fix("applied");
    assert_eq!(entry["id"], entry_id, "the same entry is closed");
    assert_eq!(entry["files_changed"], json!(2));
    // The commit found again is the entry's commit message too.
    assert_eq!(entry["commit_message"], json!(message(OLD, NEW)));
    assert_eq!(rig.commits().len(), made, "no second commit");
    assert_eq!(
        rig.commits()
            .iter()
            .filter(|c| c.message.starts_with("Tephra:"))
            .count(),
        1
    );
    assert!(rig.pending().is_empty());
}

#[test]
fn an_older_commit_with_the_same_message_is_not_taken_for_the_one_a_stop_left() {
    let rig = Rig::start();
    let tephra_commits =
        |rig: &Rig, msg: &str| rig.commits().iter().filter(|c| c.message == msg).count();
    // The same rename, made, undone and made again: A to B, B to A, A to B.
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.d.wait_for("the first fix", || {
        (tephra_commits(&rig, &message(OLD, NEW)) == 1).then_some(())
    });
    rig.mirror_tephra_commit();
    rig.dan_renames(&[(NEW, OLD)]);
    rig.sync();
    rig.d.wait_for("the fix back", || {
        (tephra_commits(&rig, &message(NEW, OLD)) == 1).then_some(())
    });
    rig.mirror_tephra_commit();
    assert!(rig.file("README.md").contains("docs/setup.md"));

    // The third rename: GitHub refuses the commit, so its rows wait.
    rig.fake
        .gh
        .protect_branch(REPO, "main", Some(Protection::Unprocessable422));
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    let rows = rig.wait_pending();
    let tip = rig.fake.gh.head_sha(REPO, "main");
    // The state a stop leaves between the rows being marked with the tip and
    // the commit being sent: every row says it was committing on this tip,
    // and nothing was committed.
    {
        let cache = tephra_cache::Cache::open(&rig.d.cache_path).unwrap();
        for row in &rows {
            cache
                .apply_fix_step(
                    row.id,
                    &tephra_cache::PendingOp::Update {
                        state: row.state.clone(),
                        reason: Some(tephrad::fixes::remote::in_flight_on(&tip)),
                        attempts: row.attempts,
                    },
                    1_800_000_500,
                    None,
                    |_| None,
                )
                .unwrap();
        }
    }
    rig.fake.gh.protect_branch(REPO, "main", None);
    let made = rig.commits().len();

    // On the next start the old commit of the same message is on the branch,
    // but its parent is not the pinned tip: it is no proof, and the fix is
    // made.
    let rig = rig.restart(Tuning::default());
    rig.sync();
    rig.d.wait_for("the commit is made", || {
        (tephra_commits(&rig, &message(OLD, NEW)) == 2).then_some(())
    });
    assert_eq!(rig.commits().len(), made + 1);
    assert!(
        rig.file("README.md").contains("docs/install.md"),
        "the links were fixed, not only logged: {}",
        rig.file("README.md")
    );
    rig.d.wait_for("the rows are closed", || {
        rig.pending().is_empty().then_some(())
    });
    let newest = rig.fixes().into_iter().next().unwrap();
    assert_eq!(newest["status"], json!("applied"));
    assert_eq!(newest["files_changed"], json!(2));
}

// ---------------------------------------------------------------------------
// Bytes: only the link text changes.
// ---------------------------------------------------------------------------

#[test]
fn only_the_link_text_changes_with_unicode_a_255_byte_name_fences_and_no_final_newline() {
    let long_old = format!("docs/\u{fc}n\u{ef}/{}.md", "x".repeat(252));
    let long_new = format!("docs/\u{fc}n\u{ef}/{}.md", "y".repeat(252));
    assert_eq!(long_old.rsplit('/').next().unwrap().len(), 255);
    let readme = format!(
        "\u{feff}# \u{dc}n\u{ef}code \u{65e5}\u{672c}\u{8a9e}\r\n\r\n\
         ```md\r\n[[@github-atlas:{long_old}]]\r\n```\r\n\r\n\
         `[[@github-atlas:{long_old}]]` and [[@github-atlas:{long_old}|t\u{e9}xt]] \
         [[@github-atlas:{long_old}#Head]]\r\n\
         \t> [[@github-atlas:{long_old}]] in a quote\r\n\
         last: [[@github-atlas:{long_old}]]"
    );
    let old_for_fixture = long_old.clone();
    let readme_for_fixture = readme.clone();
    let rig = Rig::start_with(move |fake| {
        fake.gh.put_file(REPO, "main", &old_for_fixture, b"long\n");
        fake.gh
            .put_file(REPO, "main", "README.md", readme_for_fixture.as_bytes());
    });
    rig.d.ok_when(
        "graph.get_backlinks",
        json!({ "id": format!("@{SRC}:{long_old}") }),
        |r| r.as_array().is_some_and(|a| !a.is_empty()),
    );
    rig.dan_renames(&[(long_old.as_str(), long_new.as_str())]);
    rig.sync();
    rig.wait_fix("applied");

    let fix = rig.commits().pop().unwrap();
    assert_eq!(fix.message, message(&long_old, &long_new));
    assert_eq!(fix.changed, vec!["README.md"]);
    // Every byte outside a changed link is as it was: the new text is the
    // old with the live links' target replaced, and nothing else.
    let got = rig.file("README.md");
    let live = format!("[[@github-atlas:{long_old}");
    let want_link = format!("[[@github-atlas:{long_new}");
    let mut want = String::new();
    let mut in_fence = false;
    for (i, line) in readme.split_inclusive("\r\n").enumerate() {
        let _ = i;
        if line.starts_with("```") {
            in_fence = !in_fence;
            want.push_str(line);
            continue;
        }
        if in_fence {
            want.push_str(line);
            continue;
        }
        // a quote stays as it was
        if line.trim_start_matches([' ', '\t']).starts_with('>') {
            want.push_str(line);
            continue;
        }
        // inline code stays as it was
        let mut done = 0;
        while let Some(at) = line[done..].find(&live) {
            let at = done + at;
            // Inside backticks (an odd count before it on the line) it is code.
            let in_code = line[..at].matches('`').count() % 2 == 1;
            want.push_str(&line[done..at]);
            want.push_str(if in_code { &live } else { &want_link });
            done = at + live.len();
        }
        let rest = &line[done..];
        want.push_str(rest);
    }
    assert_eq!(got, want);
    // Spelled out: the link in the quote names the OLD file still, and the
    // fenced and inline-code ones too; every other live link is the new one.
    assert!(
        got.contains(&format!("\t> [[@github-atlas:{long_old}]] in a quote\r\n")),
        "{got:?}"
    );
    assert!(got.contains(&format!("```md\r\n[[@github-atlas:{long_old}]]\r\n```")));
    assert!(got.contains(&format!("`[[@github-atlas:{long_old}]]`")));
    assert!(got.contains(&format!("[[@github-atlas:{long_new}|t\u{e9}xt]]")));
    assert!(got.starts_with('\u{feff}'), "the byte order mark is kept");
    assert!(
        got.ends_with(&format!("last: {want_link}]]")),
        "no final newline added"
    );
}

#[test]
fn a_file_whose_only_link_is_in_a_quote_is_left_as_it_is_and_the_rest_is_fixed() {
    let rig = Rig::start_with(|fake| {
        fake.gh.put_file(
            REPO,
            "main",
            "quotes.md",
            b"> [[@github-atlas:docs/setup.md]]\n> more\n",
        );
    });
    rig.mirror("fixture");
    rig.d.ok_when(
        "graph.get_backlinks",
        json!({ "id": format!("@{SRC}:{OLD}") }),
        |r| {
            r.as_array()
                .is_some_and(|a| a.iter().any(|e| e.to_string().contains("quotes.md")))
        },
    );
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    let entry = rig.wait_fix("applied");
    let fix = rig.commits().pop().unwrap();
    assert_eq!(fix.message, message(OLD, NEW));
    let mut changed = fix.changed.clone();
    changed.sort();
    assert_eq!(
        changed,
        vec!["README.md", "notes/other.md"],
        "not quotes.md"
    );
    assert_eq!(
        rig.file("quotes.md"),
        "> [[@github-atlas:docs/setup.md]]\n> more\n"
    );
    assert_eq!(entry["files_changed"], json!(2));
    assert!(rig.pending().is_empty());
}

// ---------------------------------------------------------------------------
// E15: a refused fix is re-checked before it is tried again (`pending::recheck`).
// ---------------------------------------------------------------------------

/// A rig whose first fix is refused by branch protection, so its two rows wait.
/// Returns the rig and the id of the entry.
fn rig_with_a_refused_fix() -> (Rig, i64) {
    let rig = Rig::start();
    rig.fake
        .gh
        .protect_branch(REPO, "main", Some(Protection::Unprocessable422));
    rig.dan_renames(&[(OLD, NEW)]);
    rig.sync();
    rig.wait_pending();
    let id = rig.fixes()[0]["id"].as_i64().unwrap();
    // Nothing stops the commit now but the re-check: a retry that did not make
    // it would commit.
    rig.fake.gh.protect_branch(REPO, "main", None);
    (rig, id)
}

/// Waits until no row waits, then returns the entry's files.
fn files_after_the_retry(rig: &Rig, id: i64) -> Vec<tephrad::fixes::log::FileEntry> {
    rig.d.wait_for("the rows are closed", || {
        rig.pending().is_empty().then_some(())
    });
    rig.fix_files(id)
}

#[test]
fn a_retry_finds_the_old_name_in_use_again_and_commits_nothing() {
    let (rig, id) = rig_with_a_refused_fix();
    // Someone makes a NEW file at the old name (other bytes: no rename).
    rig.fake
        .gh
        .put_file(REPO, "main", OLD, b"a different setup page\n");
    rig.mirror("the old name is used again");
    rig.sync();
    let files = files_after_the_retry(&rig, id);

    assert_eq!(files.len(), 2, "{files:?}");
    assert!(
        files.iter().all(|f| f.status == "nothing_to_fix"
            && f.reason.as_deref().is_some_and(|w| w.contains("old name"))),
        "{files:?}"
    );
    assert!(rig
        .commits()
        .iter()
        .all(|c| !c.message.starts_with("Tephra:")));
    assert!(rig.file("README.md").contains("docs/setup.md"));
    assert_eq!(rig.fixes().len(), 1, "no new entry");
}

#[test]
fn a_retry_follows_the_target_through_a_later_rename_and_commits_once() {
    let (rig, id) = rig_with_a_refused_fix();
    // The chain A to B to C: Dan moves the target on before the retry.
    rig.dan_renames(&[(NEW, "guides/install.md")]);
    rig.sync();
    let files = files_after_the_retry(&rig, id);

    // The links go straight to C, in ONE commit, and the original entry is
    // the one that records it.
    assert_eq!(
        rig.file("README.md"),
        "# Atlas\r\n\r\nInstall: [[@github-atlas:guides/install.md]]\r\n"
    );
    assert!(rig
        .file("notes/other.md")
        .contains("[[@github-atlas:guides/install.md|the setup]]"));
    let tephra: Vec<_> = rig
        .commits()
        .into_iter()
        .filter(|c| c.message.starts_with("Tephra:"))
        .collect();
    assert_eq!(tephra.len(), 1, "{tephra:?}");
    assert!(
        files
            .iter()
            .all(|f| f.status == "written" && f.chain == [OLD, NEW, "guides/install.md"]),
        "{files:?}"
    );
    let entry = rig
        .fixes()
        .into_iter()
        .find(|e| e["id"].as_i64() == Some(id))
        .unwrap();
    assert_eq!(entry["status"], json!("applied"));
    assert_eq!(entry["files_changed"], json!(2));
}

#[test]
fn a_retry_finds_the_target_gone_and_commits_nothing() {
    let (rig, id) = rig_with_a_refused_fix();
    // The renamed file is deleted on GitHub before the retry.
    rig.fake.gh.remove_file(REPO, "main", NEW);
    rig.mirror("the target is deleted");
    rig.sync();
    let files = files_after_the_retry(&rig, id);

    assert!(
        files.iter().all(|f| f.status == "nothing_to_fix"
            && f.reason
                .as_deref()
                .is_some_and(|w| w.contains("renamed or deleted"))),
        "{files:?}"
    );
    assert!(rig
        .commits()
        .iter()
        .all(|c| !c.message.starts_with("Tephra:")));
    assert!(rig.file("README.md").contains("docs/setup.md"));
}
