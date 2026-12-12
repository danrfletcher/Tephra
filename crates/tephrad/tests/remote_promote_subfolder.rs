//! tephra-3 PR-10 (G7, GP4, E8): `source.promote {name, source, folder}` of a
//! FOLDER of a repo of a whole-account GitHub source. Real registry, RPC
//! server and fix engine against the fake GitHub, on a `FakeClock`.
//!
//! The folder becomes a GitHub source of the whole repo that is limited to
//! the folder (`subpath`): its rows lose the folder from their paths, its
//! files are cached without a clone slot, and the parent keeps the rest of
//! the repo. Nothing is downloaded and no git program runs.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use serde_json::{json, Value};
use tephra_cache::Cache;

const CHILD: &str = "alpha-docs";
const FOLDER: &str = "danrfletcher/alpha/docs";
const X: &str = "api/x.md";
const X_BYTES: &[u8] = b"# X\n\nThe api.\n";

/// The account of the rig plus `docs/api/x.md` and a folder whose name only
/// starts like `docs`.
fn start() -> Acct {
    Acct::start_with(|gh| {
        gh.put_file(ALPHA, "main", "docs/api/x.md", X_BYTES);
        gh.put_file(ALPHA, "main", "docs-old/y.md", b"# Y\n");
    })
}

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

fn cache(a: &Acct) -> Cache {
    Cache::open_read_only(&a.d.cache_path).unwrap()
}

fn paths(a: &Acct, source: &str) -> Vec<String> {
    let mut v: Vec<String> = cache(a)
        .remote_items(source)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    v.sort();
    v
}

#[test]
fn a_folder_becomes_a_source_of_its_own_with_the_folder_off_its_paths() {
    let a = start();
    let before_parent = paths(&a, SRC);
    let before_bytes = std::fs::read(a.fetched_path(&format!("{ALPHA}/docs/{X}"))).unwrap();
    assert_eq!(before_bytes, X_BYTES);

    let reply = promote(&a, CHILD, FOLDER);
    let r = ok(&reply);
    assert_eq!(r["name"], CHILD, "{reply}");
    assert_eq!(r["kind"], "github", "{reply}");
    assert_eq!(r["target"], ALPHA, "{reply}");
    assert_eq!(r["parent"], SRC, "{reply}");

    // The child: the whole repo as its target, the default branch, the folder.
    let c = cache(&a);
    let row = c.remote_source(CHILD).unwrap().expect("the child");
    assert_eq!(row.kind, "github");
    assert_eq!(row.target, ALPHA);
    assert_eq!(row.branch.as_deref(), Some("main"));
    assert_eq!(row.subpath.as_deref(), Some("docs"));
    assert_eq!(row.status, "active");
    let roots = c.remote_promoted_roots_of(SRC).unwrap();
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert_eq!(roots[0].prefix, FOLDER);
    assert_eq!(roots[0].drive_folder_id, None);
    assert!(c.remote_cursor(CHILD).unwrap().is_some(), "its own cursor");

    // The rows under docs/ moved, with the folder off; the rest stayed.
    let child = paths(&a, CHILD);
    assert_eq!(
        child,
        ["api/x.md", "guide.md", "links.md", "setup.md"],
        "{child:?}"
    );
    let parent = paths(&a, SRC);
    assert!(
        parent
            .iter()
            .all(|p| !p.starts_with(&format!("{ALPHA}/docs/"))),
        "{parent:?}"
    );
    for kept in ["README.md", "docs-old/y.md", "src/lib.rs"] {
        assert!(parent.contains(&format!("{ALPHA}/{kept}")), "{kept}");
    }
    assert_eq!(
        parent.len(),
        before_parent.len() - child.len(),
        "nothing else left the parent"
    );

    // A file fetched before opens from the child's cache with the same bytes,
    // and there is no clone slot.
    let fetched =
        a.d.rpc("unit.fetch", json!({"unit": format!("@{CHILD}:{X}")}));
    let path = std::path::PathBuf::from(ok(&fetched)["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
    let child_dir = a.d.data_dir.join("remote").join(CHILD);
    assert!(path.starts_with(&child_dir), "{path:?}");
    assert!(!child_dir.join("clone").exists());
    // The file left the parent's cache; the rest of the repo is still there.
    let parent_repo =
        a.d.data_dir
            .join("remote")
            .join(SRC)
            .join("clone")
            .join(ALPHA);
    assert!(!parent_repo.join("docs").exists(), "no second copy");

    // G7: no clone slot means no clone counts: the child's `source.list` row
    // has no `git_bytes`, while the parent's row (a whole account) keeps it.
    let list = a.d.rpc("source.list", json!({}));
    let rows = ok(&list).as_array().expect("the rows");
    let child_row = rows
        .iter()
        .find(|r| r["name"] == CHILD)
        .expect("the child's row");
    assert_eq!(child_row["kind"], "github", "{child_row}");
    assert!(child_row.get("git_bytes").is_none(), "{child_row}");
    let parent_row = rows.iter().find(|r| r["name"] == SRC).expect("the parent");
    assert!(parent_row.get("git_bytes").is_some(), "{parent_row}");
    a.d.close();
}

#[test]
fn the_links_follow_and_the_parent_no_longer_resolves_the_folder() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));

    // @gh:…/docs/… no longer resolves in gh; the child lists the stripped tree.
    let resolve = |link: String| a.d.rpc("unit.resolve_link", json!({ "link": link }));
    let old = resolve(format!("[[@{SRC}:{ALPHA}/docs/{X}]]"));
    let new = resolve(format!("[[@{CHILD}:{X}]]"));
    assert_eq!(old["error"]["data"]["error"], "unresolved", "{old}");
    assert_eq!(
        new["result"]["unit"]["id"],
        format!("@{CHILD}:{X}"),
        "{new}"
    );
    let parent =
        a.d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(!parent.to_string().contains("alpha/docs/"), "{parent}");
    assert!(parent.to_string().contains("alpha/README.md"), "{parent}");
    let child =
        a.d.ok("unit.list", json!({"source": CHILD, "recursive": true}));
    assert!(child.to_string().contains("api/x.md"), "{child}");
    assert!(!child.to_string().contains("docs/"), "{child}");

    // The link inside the folder that named it with the parent's prefix.
    let inner = a.file(ALPHA, "docs/links.md");
    assert!(!inner.contains("@gh:"), "{inner}");
    // The link in beta now names the child, and it is ONE entry of kind promote.
    let beta = a.file(BETA, "notes/setup-ref.md");
    assert!(beta.contains(&format!("[[@{CHILD}:setup.md]]")), "{beta}");
    let promoted: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(promoted.len(), 1, "{:?}", a.fixes());
    assert!(a.pending().is_empty(), "{:?}", a.pending());

    // `source list`: the child on its own, the parent still every repo.
    let listed = a.d.ok("source.list", json!({}));
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&CHILD) && names.contains(&SRC), "{names:?}");
    // The repo stays the parent's: the repo count did not change.
    let repos = cache(&a).remote_account_repos(SRC).unwrap();
    assert!(
        repos
            .iter()
            .any(|r| format!("{}/{}", r.owner, r.repo) == ALPHA),
        "{repos:?}"
    );
    a.assert_no_token();
    a.d.close();
}

#[test]
fn a_poll_of_the_parent_neither_re_adds_nor_re_deletes_the_folder() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let child = paths(&a, CHILD);
    let parent = paths(&a, SRC);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.sync();
    assert_eq!(paths(&a, CHILD), child, "the child's rows are untouched");
    assert_eq!(paths(&a, SRC), parent, "the parent did not take them back");

    // A push into the folder reaches the child, not the parent; one outside
    // it reaches the parent, not the child.
    a.fake.gh.put_file(ALPHA, "main", "docs/new.md", b"# New\n");
    a.fake.gh.put_file(ALPHA, "main", "outside.md", b"# Out\n");
    a.fake.gh.put_file(ALPHA, "main", "docs-old/z.md", b"# Z\n");
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.wait_for("the child reads new.md", || {
        paths(&a, CHILD)
            .contains(&"new.md".to_string())
            .then_some(())
    });
    a.sync();
    let child = paths(&a, CHILD);
    assert!(
        !child
            .iter()
            .any(|p| p.contains("outside") || p.contains("z.md")),
        "{child:?}"
    );
    let parent = paths(&a, SRC);
    assert!(
        parent.contains(&format!("{ALPHA}/outside.md")),
        "{parent:?}"
    );
    assert!(
        parent.contains(&format!("{ALPHA}/docs-old/z.md")),
        "{parent:?}"
    );
    assert!(
        !parent.iter().any(|p| p.ends_with("docs/new.md")),
        "{parent:?}"
    );
    a.d.close();
}

#[test]
fn a_restart_keeps_the_folder_with_the_child() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    d.wait_active(CHILD);
    let parent = d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(!parent.to_string().contains("alpha/docs/"), "{parent}");
    let child = d.ok("unit.list", json!({"source": CHILD, "recursive": true}));
    assert!(child.to_string().contains("api/x.md"), "{child}");
    d.close();
}

#[test]
fn a_promote_downloads_no_content_and_moves_nothing_on_github() {
    let a = start();
    let tarballs = a.fake.gh.tarball_requests().len();
    let blobs = a.fake.gh.paths(ALPHA, "main");
    ok(&promote(&a, CHILD, FOLDER));
    assert_eq!(a.fake.gh.tarball_requests().len(), tarballs, "no download");
    // Only the link fix is sent: commits of blobs, trees and refs; no
    // delete, move or rename of a file (F3, F6), and the files are all there.
    assert!(
        a.writes()
            .iter()
            .all(|w| w.starts_with("POST ") || w.starts_with("PATCH ")),
        "{:?}",
        a.writes()
    );
    assert_eq!(a.fake.gh.paths(ALPHA, "main"), blobs);
    a.d.close();
}

#[test]
fn what_is_not_a_folder_of_the_listing_is_refused_and_changes_nothing() {
    let a = start();
    let state = |a: &Acct| {
        (
            remote_support::index_snapshot(&a.d.cache_path),
            a.fixes().len(),
            a.writes(),
            a.d.ok("source.list", json!({})).as_array().unwrap().len(),
        )
    };
    for (folder, want) in [
        ("danrfletcher/alpha/README.md", "not_a_folder"),
        ("danrfletcher/alpha/docs/guide.md", "not_a_folder"),
        ("danrfletcher", "bare_owner"),
        ("danrfletcher/alpha/nope", "not_found"),
        ("danrfletcher/alpha/doc", "not_found"),
        ("danrfletcher/alpha/docs/api/none", "not_found"),
    ] {
        let before = state(&a);
        let requests = a.fake.requests();
        let reply = promote(&a, "x", folder);
        assert_eq!(reply["error"]["data"]["reason"], want, "{folder}: {reply}");
        assert_eq!(state(&a), before, "{folder}: nothing changed");
        assert_eq!(a.fake.requests(), requests, "{folder}: no request");
    }
    // A parent that is indexing or offline.
    let set = |status: &str| {
        Cache::open(&a.d.cache_path)
            .unwrap()
            .set_remote_status(SRC, status, None, None)
            .unwrap();
    };
    for (status, want) in [
        ("offline", "source_offline"),
        ("indexing", "parent_indexing"),
    ] {
        set(status);
        let before = state(&a);
        let reply = promote(&a, "x", FOLDER);
        assert_eq!(reply["error"]["data"]["reason"], want, "{reply}");
        assert_eq!(state(&a), before, "{status}");
    }
    set("active");
    a.d.close();
}

#[test]
fn the_same_folder_twice_and_a_folder_of_a_promoted_folder_are_refused() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let again = promote(&a, "alpha-docs-2", FOLDER);
    assert_eq!(
        again["error"]["data"]["reason"], "already_promoted",
        "{again}"
    );
    // Inside the child the parent no longer has the folder (E4).
    let inside = promote(&a, "alpha-api", &format!("{FOLDER}/api"));
    assert_eq!(inside["error"]["data"]["reason"], "not_found", "{inside}");
    assert!(a.d.source_row("alpha-api").is_none());
    a.d.close();
}

fn child_cursor(a: &Acct) -> Option<String> {
    cache(a)
        .remote_poll_state(CHILD)
        .unwrap()
        .and_then(|c| c.commit)
}

fn item_shas(a: &Acct) -> Vec<(String, Option<String>)> {
    let mut v: Vec<(String, Option<String>)> = cache(a)
        .remote_items(CHILD)
        .unwrap()
        .into_iter()
        .map(|r| (r.path, r.sha))
        .collect();
    v.sort();
    v
}

/// E8: the child reads the repo's tree at the new head and keeps what is under
/// the folder. A push that touches only `README.md` moves its cursor and no
/// item; one that edits `docs/api/x.md` updates that item once.
#[test]
fn a_push_outside_the_folder_moves_the_cursor_and_no_item_and_one_inside_updates_one() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let head0 = a.fake.gh.head_sha(ALPHA, "main");
    a.sync();
    a.d.wait_for("the child's cursor", || {
        (child_cursor(&a).as_deref() == Some(head0.as_str())).then_some(())
    });
    let before = item_shas(&a);

    a.fake
        .gh
        .put_file(ALPHA, "main", "README.md", b"# Changed\n");
    a.fake.gh.bump_pushed_at(ALPHA);
    let head1 = a.fake.gh.head_sha(ALPHA, "main");
    a.sync();
    a.d.wait_for("the cursor moves", || {
        (child_cursor(&a).as_deref() == Some(head1.as_str())).then_some(())
    });
    assert_eq!(item_shas(&a), before, "no item changed");

    let new = b"# X\n\nThe api, edited.\n";
    a.fake.gh.put_file(ALPHA, "main", "docs/api/x.md", new);
    a.fake.gh.bump_pushed_at(ALPHA);
    let head2 = a.fake.gh.head_sha(ALPHA, "main");
    a.sync();
    a.d.wait_for("the cursor moves again", || {
        (child_cursor(&a).as_deref() == Some(head2.as_str())).then_some(())
    });
    let after = item_shas(&a);
    let changed: Vec<_> = before.iter().zip(&after).filter(|(b, a)| b != a).collect();
    assert_eq!(changed.len(), 1, "{before:?} {after:?}");
    assert_eq!(changed[0].1 .0, X);
    assert_eq!(
        changed[0].1 .1.as_deref(),
        Some(tephra_remote::testing::FakeGithub::blob_sha(new).as_str())
    );
    a.sync();
    assert_eq!(item_shas(&a), after, "once");
    a.d.close();
}

/// E7: the folder is gone from the repo, or the repo is gone from the token.
/// The child needs attention and keeps its rows; `gh` is untouched.
#[test]
fn a_child_whose_folder_is_deleted_or_whose_repo_loses_access_needs_attention() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let parent_row = a.d.source_row(SRC).unwrap();
    let child_rows = item_shas(&a);
    for path in a.fake.gh.paths(ALPHA, "main") {
        if path.starts_with("docs/") {
            a.fake.gh.remove_file(ALPHA, "main", &path);
        }
    }
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    let row = a.d.wait_for("the child needs attention", || {
        a.d.source_row(CHILD)
            .filter(|r| r["status"] == "needs_attention")
    });
    let reason = row["status_reason"].as_str().unwrap();
    assert!(
        reason.contains("docs") && reason.contains("nothing was removed"),
        "{row}"
    );
    assert!(!reason.contains(remote_support::TOKEN), "{row}");
    assert_eq!(item_shas(&a), child_rows, "it keeps what it had");
    assert_eq!(a.d.source_row(SRC).unwrap()["status"], parent_row["status"]);

    // The folder comes back: the child is active again, with no re-index.
    a.fake.gh.put_file(ALPHA, "main", "docs/api/x.md", X_BYTES);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    a.d.wait_for("the child is active again", || {
        a.d.source_row(CHILD).filter(|r| r["status"] == "active")
    });

    // The repo is hidden from the token.
    a.fake.gh.set_hidden(ALPHA, true);
    a.fake.gh.bump_pushed_at(ALPHA);
    a.sync();
    let row = a.d.wait_for("the child needs attention", || {
        a.d.source_row(CHILD)
            .filter(|r| r["status"] == "needs_attention")
    });
    assert!(
        row["status_reason"].as_str().unwrap().contains(ALPHA),
        "{row}"
    );
    assert_eq!(a.d.source_row(SRC).unwrap()["status"], "active");
    a.d.close();
}

/// E4: the whole repo while the folder is a child is refused naming the
/// child; a folder inside the child is no longer in `gh`.
#[test]
fn a_repo_around_a_child_and_a_folder_inside_it_are_refused() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let state = remote_support::index_snapshot(&a.d.cache_path);
    let around = promote(&a, "whole", ALPHA);
    assert_eq!(
        around["error"]["data"]["reason"], "covers_promoted",
        "{around}"
    );
    assert!(
        around["error"]["message"].as_str().unwrap().contains(CHILD),
        "{around}"
    );
    let inside = promote(&a, "api", &format!("{FOLDER}/api"));
    assert_eq!(inside["error"]["data"]["reason"], "not_found", "{inside}");
    let message = inside["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("no longer in") && message.contains(CHILD),
        "{inside}"
    );
    assert_eq!(remote_support::index_snapshot(&a.d.cache_path), state);
    assert!(a.d.source_row("whole").is_none() && a.d.source_row("api").is_none());
    a.d.close();
}

/// A second folder under a name that is taken is refused and changes nothing.
#[test]
fn a_taken_name_is_refused_and_changes_nothing() {
    let a = start();
    ok(&promote(&a, CHILD, FOLDER));
    let state = remote_support::index_snapshot(&a.d.cache_path);
    let fixes = a.fixes().len();
    for name in [CHILD, "ALPHA-DOCS", SRC] {
        let reply = promote(&a, name, "danrfletcher/alpha/docs-old");
        assert_eq!(
            reply["error"]["data"]["reason"], "name_taken",
            "{name}: {reply}"
        );
    }
    assert_eq!(remote_support::index_snapshot(&a.d.cache_path), state);
    assert_eq!(a.fixes().len(), fixes);
    a.d.close();
}

/// F4: a git clone under the parent (Dan's working tree) is not moved,
/// reset or touched by a promote of a folder of its repo.
#[test]
fn a_promote_leaves_a_git_clone_of_the_parent_where_it_is() {
    let a = start();
    let repo =
        a.d.data_dir
            .join("remote")
            .join(SRC)
            .join("clone")
            .join(ALPHA);
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("docs/api")).unwrap();
    std::fs::write(repo.join("docs/api/x.md"), b"Dan's own edit\n").unwrap();
    ok(&promote(&a, CHILD, FOLDER));
    assert_eq!(
        std::fs::read(repo.join("docs/api/x.md")).unwrap(),
        b"Dan's own edit\n"
    );
    assert!(repo.join(".git").is_dir());
    assert!(!a
        .d
        .data_dir
        .join("remote")
        .join(CHILD)
        .join("clone")
        .exists());
    a.d.close();
}

/// A subpath with spaces and non-ASCII characters round-trips through
/// promote, fetch and write.
#[test]
fn a_folder_with_spaces_and_accents_round_trips_through_fetch_and_write() {
    let folder = "Mes notes é";
    let a = Acct::start_with(|gh| {
        gh.put_file(
            ALPHA,
            "main",
            &format!("{folder}/une page.md"),
            b"# Page\n\nTexte.\n",
        );
        gh.put_file(
            ALPHA,
            "main",
            &format!("{folder}-vieux/autre.md"),
            b"# Autre\n",
        );
    });
    let reply = promote(&a, "notes-fr", &format!("{ALPHA}/{folder}"));
    assert_eq!(ok(&reply)["name"], "notes-fr", "{reply}");
    let row = cache(&a).remote_source("notes-fr").unwrap().unwrap();
    assert_eq!(row.subpath.as_deref(), Some(folder));
    let items: Vec<String> = cache(&a)
        .remote_items("notes-fr")
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(items, ["une page.md"]);

    let fetched =
        a.d.rpc("unit.fetch", json!({"unit": "@notes-fr:une page.md"}));
    let path = std::path::PathBuf::from(ok(&fetched)["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"# Page\n\nTexte.\n");
    let ensured = a.d.rpc(
        "block.ensure_id",
        json!({"unit": "@notes-fr:une page.md", "line": 3}),
    );
    assert!(ensured.get("error").is_none(), "{ensured}");
    let last = a.commits(ALPHA).pop().unwrap();
    assert_eq!(last.changed, vec![format!("{folder}/une page.md")]);
    a.d.close();
}

/// F2: no token and no signed URL in the reply, the logs of the fix engine,
/// the cache or the data dir after a promote and a write.
#[test]
fn nothing_secret_is_in_the_reply_the_cache_or_the_data_dir() {
    let a = start();
    let reply = promote(&a, CHILD, FOLDER);
    let shown = format!(
        "{reply}{}{:?}",
        a.d.rpc("source.list", json!({})),
        a.fixes()
    );
    assert!(!shown.contains(remote_support::TOKEN), "{shown}");
    assert!(
        !shown.contains("Bearer") && !shown.contains("X-Amz-Signature"),
        "{shown}"
    );
    let mut stack = vec![a.d.data_dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                let text = String::from_utf8_lossy(&bytes);
                assert!(!text.contains(remote_support::TOKEN), "token in {p:?}");
            }
        }
    }
    a.d.close();
}
