//! tephra-3 PR-9 fence regression checks of `source.promote {name, source,
//! folder}` (F1, F2, F3, F4, F6, F8) and two promotes at once. Real
//! registry, RPC server and fix engine against the fake GitHub and the fake
//! Drive, on a `FakeClock`.
//!
//! The request log is the evidence: it is read from the fake, not from
//! Tephra, so a request Tephra made and did not report still shows.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::{DriveDaemon, MemStore, Tuning, GOOGLE_TOKEN, TOKEN};
use serde_json::{json, Value};
use std::path::Path;
use tephra_remote::testing::LoggedRequest;

const CHILD: &str = "alpha-src";
const SOURCE_ERROR: i64 = -32011;

fn promote(a: &Acct, name: &str, folder: &str) -> Value {
    a.d.rpc(
        "source.promote",
        json!({"name": name, "source": SRC, "folder": folder}),
    )
}

fn ok(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
}

/// What the fake GitHub saw after `from` requests.
fn gh_since(a: &Acct, from: usize) -> Vec<LoggedRequest> {
    a.fake
        .gh
        .request_log()
        .all()
        .into_iter()
        .skip(from)
        .collect()
}

fn writes_of(log: &[LoggedRequest]) -> Vec<String> {
    log.iter()
        .filter(|r| r.method != "GET")
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

/// Every file under `dir`, bytes only, sorted: the content a data dir
/// holds without the names the files have.
fn contents_under(dir: &Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                found.push(bytes);
            }
        }
    }
    found.sort();
    found
}

/// No file of the data dir (the cache, a log, a cached copy) holds a token.
fn assert_no_token_in(dir: &Path) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else {
                continue;
            };
            for secret in [TOKEN, GOOGLE_TOKEN] {
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "a token is in {}",
                    p.display()
                );
            }
        }
    }
}

// ---- F3, F6: no delete, move or rename; no write to what is read-only ------

#[test]
fn f3_f6_github_a_promote_writes_only_its_link_fix_commit_and_only_to_a_writable_repo() {
    // beta may not be written; alpha may.
    let a = Acct::start_with(|gh| gh.set_can_push(BETA, false));
    let from = a.fake.gh.request_log().count();

    let reply = promote(&a, CHILD, ALPHA);
    ok(&reply);
    let log = gh_since(&a, from);

    // The only writes: the four calls of one commit to alpha's branch.
    let alpha = format!("/repos/{ALPHA}");
    assert_eq!(
        writes_of(&log),
        vec![
            format!("POST {alpha}/git/blobs"),
            format!("POST {alpha}/git/trees"),
            format!("POST {alpha}/git/commits"),
            format!("PATCH {alpha}/git/refs/heads/main"),
        ],
        "{log:?}"
    );
    // Never a delete, a repo change, or a request of any kind aimed at a
    // write to the read-only repo: it is only looked at.
    assert!(log.iter().all(|r| r.method != "DELETE"), "{log:?}");
    for r in log.iter().filter(|r| r.path.contains(BETA)) {
        assert_eq!(r.method, "GET", "{r:?}");
        assert!(
            !r.path.contains("/git/"),
            "beta's tree was not touched: {r:?}"
        );
    }
    assert!(log.iter().all(|r| !r.path.contains(COURSE)), "{log:?}");
    // The skipped file is the read-only one, and it is not changed.
    let skipped = ok(&reply)["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{reply}");
    assert!(skipped[0]["reason"]
        .as_str()
        .unwrap()
        .starts_with("read_only"));
    a.d.close();
}

#[test]
fn f3_f6_drive_a_promote_writes_only_a_media_upload_to_a_file_that_may_be_written() {
    let rig = drive_rig(true);
    let from = rig.drive.request_log().count();
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    ok(&reply);
    let log: Vec<LoggedRequest> = rig
        .drive
        .request_log()
        .all()
        .into_iter()
        .skip(from)
        .collect();

    // One media upload, to the one writable linking file: no delete, no
    // trash, no move (no `addParents`/`removeParents`), no rename, no new
    // file, nothing to the view-only file.
    assert_eq!(
        writes_of(&log),
        vec!["PATCH /upload/drive/v3/files/r1".to_string()],
        "{log:?}"
    );
    for r in log.iter().filter(|r| r.method != "GET") {
        let q = r.query.clone().unwrap_or_default();
        assert!(q.contains("uploadType=media"), "{r:?}");
        for forbidden in ["addParents", "removeParents", "trashed", "name"] {
            assert!(!q.split('&').any(|p| p.starts_with(forbidden)), "{r:?}");
        }
    }
    assert!(log
        .iter()
        .all(|r| !(r.path.contains("/r2")
            && (r.method != "GET" || r.target().contains("alt=media")))));
    assert_eq!(rig.drive.upload_count("r2"), 0);
    assert_eq!(
        reply["result"]["skipped"].as_array().unwrap().len(),
        1,
        "{reply}"
    );
    rig.d.close();
}

// ---- F1, F2: no content downloaded, no token anywhere -----------------------

#[test]
fn f1_f2_github_a_promote_with_nothing_to_rewrite_reads_no_content_and_leaks_no_token() {
    // No file links across: the promote has nothing to read.
    let a = Acct::start_with(|gh| {
        gh.put_file(ALPHA, "main", "docs/links.md", b"# Links\n\nNothing.\n");
        gh.put_file(BETA, "main", "notes/setup-ref.md", b"# Ref\n\nNothing.\n");
    });
    let before_files = contents_under(&a.d.data_dir.join("remote"));
    let from = a.fake.gh.request_log().count();

    let reply = promote(&a, CHILD, ALPHA);
    ok(&reply);
    let log = gh_since(&a, from);

    assert!(
        log.iter().all(|r| !r.path.contains("/tarball/")),
        "no tarball: {log:?}"
    );
    assert!(
        log.iter()
            .all(|r| !r.path.contains("/git/blobs/") && !r.path.contains("/contents/")),
        "no content read: {log:?}"
    );
    assert!(writes_of(&log).is_empty(), "{log:?}");
    // The data dir gains no file: what was cached is moved, not downloaded.
    assert_eq!(contents_under(&a.d.data_dir.join("remote")), before_files);

    // No token in a reply, a list, a pending row or any file of the data dir.
    let shown = format!(
        "{reply}{}{}",
        a.d.rpc("source.list", json!({})),
        a.d.rpc("fix.list", json!({}))
    );
    assert!(
        !shown.contains(TOKEN) && !shown.contains("Bearer"),
        "{shown}"
    );
    a.assert_no_token();
    assert_no_token_in(&a.d.data_dir);
    a.d.close();
}

#[test]
fn f1_f2_github_a_promote_that_rewrites_reads_only_the_files_it_rewrites() {
    let a = Acct::start();
    let from = a.fake.gh.request_log().count();
    let reply = promote(&a, CHILD, ALPHA);
    let files = ok(&reply)["files_changed"].as_u64().unwrap() as usize;
    assert_eq!(files, 2, "{reply}");
    let log = gh_since(&a, from);
    assert!(log.iter().all(|r| !r.path.contains("/tarball/")), "{log:?}");
    assert!(
        log.iter().all(|r| !r.path.contains("/contents/")),
        "{log:?}"
    );
    let blobs = log
        .iter()
        .filter(|r| r.method == "GET" && r.path.contains("/git/blobs/"))
        .count();
    assert_eq!(blobs, files, "one read per file rewritten: {log:?}");
    a.assert_no_token();
    assert_no_token_in(&a.d.data_dir);
    a.d.close();
}

fn drive_rig(links: bool) -> DriveDaemon {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        |d| {
            d.add_folder("f-notes", "Notes", None);
            d.add_folder("f-2026", "2026", Some("f-notes"));
            d.add_file(
                "m1",
                "x.md",
                "text/markdown",
                Some("f-2026"),
                b"# X\n\nA note.\n",
            );
            let (r1, r2): (&[u8], &[u8]) = if links {
                (
                    b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]] for it.\n",
                    b"# Locked\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#^k3f9a2|the note]].\n",
                )
            } else {
                (b"# Ref\n\nNothing.\n", b"# Locked\n\nNothing.\n")
            };
            d.add_file("r1", "Ref.md", "text/markdown", Some("f-notes"), r1);
            d.add_file("r2", "Locked.md", "text/markdown", Some("f-notes"), r2);
            d.set_view_only("r2", true);
        },
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

#[test]
fn f1_f2_drive_a_promote_with_nothing_to_rewrite_reads_no_content_and_leaks_no_token() {
    let rig = drive_rig(false);
    let before_files = contents_under(&rig.d.data_dir.join("remote"));
    let (media, exports) = (rig.media_reads(), rig.exports());
    let from = rig.drive.request_log().count();

    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    ok(&reply);
    assert_eq!(rig.media_reads(), media, "no content was downloaded");
    assert_eq!(rig.exports(), exports, "no export was made");
    let log: Vec<LoggedRequest> = rig
        .drive
        .request_log()
        .all()
        .into_iter()
        .skip(from)
        .collect();
    assert!(writes_of(&log).is_empty(), "{log:?}");
    assert_eq!(contents_under(&rig.d.data_dir.join("remote")), before_files);

    let shown = format!(
        "{reply}{}{}",
        rig.d.rpc("source.list", json!({})),
        rig.d.rpc("fix.list", json!({}))
    );
    assert!(
        !shown.contains(GOOGLE_TOKEN) && !shown.contains("Bearer"),
        "{shown}"
    );
    assert_no_token_in(&rig.d.data_dir);
    rig.d.close();
}

#[test]
fn f1_f2_drive_a_promote_that_rewrites_reads_only_the_file_it_rewrites() {
    let rig = drive_rig(true);
    let media = rig.media_reads();
    let from = rig.drive.request_log().count();
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    ok(&reply);
    // r1 is rewritten and read once; the view-only r2 is not read at all.
    assert_eq!(rig.media_reads() - media, 1);
    let log: Vec<LoggedRequest> = rig
        .drive
        .request_log()
        .all()
        .into_iter()
        .skip(from)
        .collect();
    assert!(log
        .iter()
        .filter(|r| r.path.ends_with("/r2"))
        .all(|r| !r.target().contains("alt=media")));
    assert_no_token_in(&rig.d.data_dir);
    rig.d.close();
}

// ---- F4: nothing is written under an existing clone -------------------------

/// A person's own clone: a `.git` directory with files in it, and a note of
/// theirs next to the repo's files.
fn make_clone(dir: &Path) {
    std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
    std::fs::write(dir.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    std::fs::write(dir.join(".git/config"), b"[core]\n\tbare = false\n").unwrap();
    std::fs::write(dir.join("my-notes.md"), "# Mine \u{2713}\n\nuncommitted.\n").unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join(OLD), b"# Setup\n\nMy local edit.\n").unwrap();
}

#[test]
fn f4_a_promote_leaves_an_existing_clone_of_the_repo_byte_for_byte_as_it_was() {
    let a = Acct::start();
    let clone =
        a.d.data_dir
            .join("remote")
            .join(SRC)
            .join("clone")
            .join(ALPHA);
    make_clone(&clone);
    // Another repo's clone, which is not the promote's at all.
    let beta =
        a.d.data_dir
            .join("remote")
            .join(SRC)
            .join("clone")
            .join(BETA);
    make_clone(&beta);

    let snaps = || {
        (
            fixtures::tree_snapshot(&clone),
            fixtures::tree_snapshot(&beta),
        )
    };
    let before = snaps();
    ok(&promote(&a, CHILD, ALPHA));
    assert_eq!(snaps().0, before.0, "the clone of the promoted repo");
    assert_eq!(snaps().1, before.1, "the clone of another repo");
    assert!(clone.join(".git/HEAD").exists());
    // The child has no copy of it, and no directory made for one.
    assert!(!a
        .d
        .data_dir
        .join("remote")
        .join(CHILD)
        .join("clone")
        .join(".git")
        .exists());
    // A later pass (a sync, the retry engine) leaves them be as well.
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.engine.resume().expect("resume");
    assert_eq!(snaps(), before, "after a sync and a retry pass");
    a.d.close();
}

#[test]
fn f4_a_promote_writes_nothing_into_a_clone_directory_the_child_already_has() {
    let a = Acct::start();
    // A cached copy of one of the repo's files, which a promote would move.
    let cached = a.fetched_path(&format!("{ALPHA}/{OLD}"));
    assert!(cached.exists());
    let leftover = a.d.data_dir.join("remote").join(CHILD).join("clone");
    std::fs::create_dir_all(leftover.join("docs")).unwrap();
    std::fs::write(leftover.join("keep.txt"), b"not yours\n").unwrap();
    std::fs::write(leftover.join("docs/mine.md"), "# Mine \u{2713}\n").unwrap();

    let before = fixtures::tree_snapshot(&leftover);
    ok(&promote(&a, CHILD, ALPHA));
    assert_eq!(fixtures::tree_snapshot(&leftover), before);
    // Nothing of it was deleted for the move, and the cached copy was not
    // thrown away either.
    assert!(cached.exists(), "the cached copy stays where it was");
    a.d.engine.resume().expect("resume");
    assert_eq!(fixtures::tree_snapshot(&leftover), before);
    a.d.close();
}

// ---- F8: no ALTER TABLE, the schema version stays ---------------------------

#[test]
fn f8_a_promote_leaves_the_schema_version_alone_and_the_code_runs_no_alter_table() {
    let a = Acct::start();
    let version = |a: &Acct| {
        tephra_cache::Cache::open_read_only(&a.d.cache_path)
            .unwrap()
            .schema_version()
            .unwrap()
    };
    let before = version(&a);
    assert!(before.is_some());
    ok(&promote(&a, CHILD, ALPHA));
    assert_eq!(version(&a), before);
    a.d.close();

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for file in [
        "tephra-cache/src/remote_promote.rs",
        "tephrad/src/remote/promote.rs",
    ] {
        // The code, not the doc comments that say there is none.
        let text: String = std::fs::read_to_string(root.join(file))
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.to_ascii_uppercase().contains("ALTER TABLE"),
            "{file} runs an ALTER TABLE"
        );
    }
}

// ---- Two promotes at once: serialised, one child, no duplicate rows ---------

fn rows(a: &Acct, source: &str) -> Vec<String> {
    let mut v: Vec<String> = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .remote_items(source)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    v.sort();
    v
}

#[test]
fn two_promotes_of_one_repo_at_once_make_one_child_and_no_duplicate_rows() {
    for round in 0..4 {
        let a = Acct::start();
        let under_alpha: Vec<String> = rows(&a, SRC)
            .into_iter()
            .filter(|p| p.starts_with(&format!("{ALPHA}/")))
            .collect();
        assert!(!under_alpha.is_empty());
        let others = rows(&a, SRC).len() - under_alpha.len();

        let (one, two) = std::thread::scope(|s| {
            let x = s.spawn(|| promote(&a, "first", ALPHA));
            let y = s.spawn(|| promote(&a, "second", ALPHA));
            (x.join().unwrap(), y.join().unwrap())
        });
        let (won, lost) = match (one.get("error").is_none(), two.get("error").is_none()) {
            (true, false) => (&one, &two),
            (false, true) => (&two, &one),
            other => panic!("round {round}: exactly one wins, got {other:?}: {one} / {two}"),
        };
        assert_eq!(lost["error"]["code"], SOURCE_ERROR, "{lost}");
        assert_eq!(
            lost["error"]["data"]["reason"], "already_promoted",
            "{lost}"
        );
        let child = won["result"]["name"].as_str().unwrap().to_string();

        // One new source, and no second one under the losing name.
        let listed: Vec<String> =
            a.d.ok("source.list", json!({}))
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap().to_string())
                .collect();
        assert_eq!(
            listed
                .iter()
                .filter(|n| *n == "first" || *n == "second")
                .count(),
            1,
            "{listed:?}"
        );
        // Every row lives with the child once; the parent keeps its own.
        assert_eq!(rows(&a, &child).len(), under_alpha.len(), "round {round}");
        let mut seen = rows(&a, &child);
        seen.dedup();
        assert_eq!(seen.len(), under_alpha.len(), "no duplicate row");
        assert_eq!(
            rows(&a, SRC).len(),
            others,
            "round {round}: the parent's rows"
        );
        let entries = a
            .fixes()
            .into_iter()
            .filter(|f| f["kind"] == "promote")
            .count();
        assert_eq!(entries, 1, "one log entry: {:?}", a.fixes());
        a.d.close();
    }
}

#[test]
fn a_repo_and_a_second_name_for_a_drive_folder_promoted_at_once_make_one_child() {
    for _ in 0..3 {
        let rig = drive_rig(true);
        let p = |name: &str| {
            rig.d.rpc(
                "source.promote",
                json!({"name": name, "source": "gdrive", "folder": "My Drive/Notes/2026"}),
            )
        };
        let (one, two) = std::thread::scope(|s| {
            let x = s.spawn(|| p("first"));
            let y = s.spawn(|| p("second"));
            (x.join().unwrap(), y.join().unwrap())
        });
        let (won, lost) = match (one.get("error").is_none(), two.get("error").is_none()) {
            (true, false) => (&one, &two),
            (false, true) => (&two, &one),
            other => panic!("exactly one wins, got {other:?}: {one} / {two}"),
        };
        assert_eq!(lost["error"]["code"], SOURCE_ERROR, "{lost}");
        let child = won["result"]["name"].as_str().unwrap();
        assert_eq!(rig.paths(child), vec!["x.md".to_string()]);
        let loser = if child == "first" { "second" } else { "first" };
        assert!(rig.d.source_row(loser).is_none(), "no second child");
        // The folder is excluded from the parent once, not twice.
        assert!(rig
            .paths("gdrive")
            .iter()
            .all(|p| !p.starts_with("My Drive/Notes/2026")));
        rig.d.close();
    }
}

#[test]
fn a_folder_and_the_folder_inside_it_promoted_at_once_leave_one_child() {
    let rig = drive_rig(true);
    let (outer, inner) = std::thread::scope(|s| {
        let x = s.spawn(|| {
            rig.d.rpc(
                "source.promote",
                json!({"name": "outer", "source": "gdrive", "folder": "My Drive/Notes"}),
            )
        });
        let y = s.spawn(|| {
            rig.d.rpc(
                "source.promote",
                json!({"name": "inner", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
            )
        });
        (x.join().unwrap(), y.join().unwrap())
    });
    // Whichever is served first wins; the other is refused as overlapping,
    // never made as a second source holding the same files.
    assert_ne!(
        outer.get("error").is_none(),
        inner.get("error").is_none(),
        "{outer} / {inner}"
    );
    let lost = if outer.get("error").is_some() {
        &outer
    } else {
        &inner
    };
    assert_eq!(lost["error"]["code"], SOURCE_ERROR, "{lost}");
    assert!(lost["error"]["data"]["reason"].is_string(), "{lost}");
    let made = ["outer", "inner"]
        .iter()
        .filter(|n| rig.d.source_row(n).is_some())
        .count();
    assert_eq!(made, 1);
    rig.d.close();
}
