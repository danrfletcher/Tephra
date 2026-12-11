//! F2, F3, F4, F10 and F12 as a fence on the read-side adapter surface, and
//! (PR-11) on the one write Tephra makes: new content for a Drive file that
//! exists.
//!
//! The source checks read the text of the trait modules (above their unit
//! tests), so a later change that adds a write method, a list-everything
//! method or a listener fails here and has to be argued for. The F12 check
//! goes through the real adapters and the fakes' request log.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use tephra_remote::clock::SystemClock;
use tephra_remote::credentials::Provider;
use tephra_remote::drive::{DriveAdapter, DriveClient};
use tephra_remote::github::{GithubAdapter, GithubClient, RepoRef};
use tephra_remote::testing::{FakeDrive, FakeGithub};

mod common;
use common::Creds;

fn source(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    match text.split_once("\n#[cfg(test)]\nmod ") {
        Some((production, _)) => production.to_string(),
        None => text,
    }
}

/// The text of `pub trait <name> { ... }`, up to its closing brace at
/// column 0.
fn trait_body(src: &str, name: &str) -> String {
    let start = src
        .find(&format!("pub trait {name}"))
        .unwrap_or_else(|| panic!("trait {name} exists"));
    let rest = &src[start..];
    let end = rest.find("\n}\n").expect("the trait closes");
    rest[..end].to_string()
}

/// Every `fn name` in a block of source.
fn fn_names(text: &str) -> Vec<String> {
    text.split("fn ")
        .skip(1)
        .map(|after| {
            after
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

/// Whole `_`-separated words of a method name that mean a write.
const WRITE_WORDS: &[&str] = &[
    "delete",
    "remove",
    "destroy",
    "trash",
    "move",
    "rename",
    "update",
    "create",
    "put",
    "post",
    "patch",
    "push",
    "force",
    "merge",
    "rebase",
    "write",
    "upload",
    "insert",
    "copy",
    "empty",
    "star",
    "unstar",
    "revert",
    "reset",
    "commit",
    "fork",
    "dispatch",
    "set",
    "add",
    "grant",
    "share",
    "permission",
    "permissions",
];

/// Whole words of a method name that mean "everything of the account".
const LIST_EVERYTHING_WORDS: &[&str] = &[
    "repos",
    "repositories",
    "all",
    "orgs",
    "organizations",
    "drives",
    "search",
    "shared",
    "starred",
    "installations",
];

fn assert_no_word(trait_name: &str, names: &[String], words: &[&str], why: &str) {
    for name in names {
        for part in name.to_lowercase().split('_') {
            assert!(
                !words.contains(&part),
                "{trait_name}::{name} looks like {why} (`{part}`)"
            );
        }
    }
}

#[test]
fn f2_f3_neither_trait_can_write_delete_move_rename_or_rewrite_history() {
    let gh = fn_names(&trait_body(&source("src/github.rs"), "GithubAdapter"));
    let dr = fn_names(&trait_body(&source("src/drive.rs"), "DriveAdapter"));
    assert!(
        gh.len() >= 6 && dr.len() >= 7,
        "the fence reads the real traits: {gh:?} {dr:?}"
    );

    assert_no_word("GithubAdapter", &gh, WRITE_WORDS, "a write");
    assert_no_word("DriveAdapter", &dr, WRITE_WORDS, "a write");

    // The whole surface, named: a new method has to be added here on purpose.
    let mut gh_sorted = gh.clone();
    gh_sorted.sort();
    assert_eq!(
        gh_sorted,
        [
            "check_token",
            "get_blob",
            "get_file",
            "get_repo",
            "list_account_repos",
            "list_tree",
            "list_tree_level",
            // PR-5: page 1 of the account list with the stored ETag, so the
            // poller of a whole-account source can ask "has anything moved?"
            // with one GET. It shares `account_list_request` with
            // `list_account_repos`, so it reaches the same one route.
            "poll_account_list",
            "poll_ref",
            "stream_blob",
            // PR-4: the one tarball of a repo at a commit sha the listing
            // named. A read: GET only, one redirect hop to the download host
            // without the token (`github_tarball.rs`, `transport.rs`).
            "stream_tarball",
            "whoami"
        ]
    );
    let mut dr_sorted = dr.clone();
    dr_sorted.sort();
    assert_eq!(
        dr_sorted,
        [
            "download",
            "export_markdown",
            "file_revisions",
            "get_file",
            // tephra-3 PR-7: the same reads with `supportsAllDrives`, for a
            // folder of a Shared Drive or one shared with the account.
            "get_file_anywhere",
            "list_changes",
            // tephra-3 PR-7: the changes feed with the Shared Drives in it,
            // for a source whose folder is in one.
            "list_changes_anywhere",
            "list_children",
            "list_children_anywhere",
            // tephra-3 PR-7: the two list-everything calls of a whole-Drive
            // source, each one GET of one route (`/drives`, and the
            // `sharedWithMe` query of `/files`).
            "list_shared_drives",
            "list_shared_with_me",
            "start_page_token",
            "start_page_token_anywhere",
            "stream_download",
            "whoami"
        ]
    );
}

#[test]
fn f2_f3_the_transport_only_ever_sends_get() {
    let transport = source("src/transport.rs");
    for forbidden in [
        ".post(",
        ".put(",
        ".patch(",
        ".delete(",
        ".head(",
        ".request(",
        "Method::POST",
        "Method::PUT",
        "Method::PATCH",
        "Method::DELETE",
        ".form(",
        ".multipart(",
        ".body(",
        ".json(",
    ] {
        assert!(
            !transport.contains(forbidden),
            "transport.rs must not use `{forbidden}`"
        );
    }
    // Two send paths, both GET: the API request, and (PR-4) the one hop
    // to the download host after a tarball's redirect, which carries no
    // token and is never followed on.
    assert_eq!(
        transport.matches(".get(self.url(request))").count(),
        1,
        "one API send path, and it is a GET"
    );
    assert_eq!(
        transport.matches(".get(target)").count(),
        1,
        "one download hop, and it is a GET"
    );
    for rel in ["src/github.rs", "src/drive.rs"] {
        let text = source(rel);
        for forbidden in [
            "reqwest::Client",
            ".post(",
            ".put(",
            ".patch(",
            ".delete(",
            ".send()",
        ] {
            assert!(
                !text.contains(forbidden),
                "{rel} must send only through the shared transport, not `{forbidden}`"
            );
        }
    }
}

/// PR-4: the hop to the download host is built without any credential
/// header, and the tarball path the client builds ends in a validated sha.
#[test]
fn pr4_the_download_hop_sends_no_credential_and_the_tarball_path_ends_in_a_sha() {
    let transport = source("src/transport.rs");
    let from = transport.find(".get(target)").expect("the download hop");
    let to = from + transport[from..].find(".send()").expect("its send");
    let hop = &transport[from..to];
    for forbidden in ["AUTHORIZATION", "bearer", "COOKIE", "pre.", "token"] {
        assert!(
            !hop.contains(forbidden),
            "the download hop mentions `{forbidden}`: {hop}"
        );
    }
    // The whole file: the client sits after the unit tests in github.rs.
    let github = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/github.rs"))
        .expect("read github.rs");
    assert!(
        github.contains("format!(\"{}/tarball/{sha}\", repo.path())"),
        "the path ends at the sha"
    );
    assert!(
        github.contains("is_ascii_hexdigit"),
        "a sha is checked before any request is made"
    );
}

/// PR-11: the spec has Dan's saved edits of a Drive file go to Drive as a
/// new revision, so there is one write. It is fenced as tightly as the
/// reads: its own trait with one method, its own module with one `PATCH` to
/// one route, and nothing that deletes, trashes, moves, renames or creates.
#[test]
fn pr11_the_only_write_is_new_content_for_a_drive_file_that_exists() {
    let drive = source("src/drive.rs");
    let up = fn_names(&trait_body(&drive, "DriveUploader"));
    assert_eq!(up, ["replace_media"], "one method, on its own trait");
    assert_no_word(
        "DriveUploader",
        &up,
        &[
            "delete",
            "remove",
            "trash",
            "move",
            "rename",
            "create",
            "copy",
            "share",
            "permission",
        ],
        "a write other than new content",
    );

    // The one module that builds a write request.
    let upload = source("src/upload.rs");
    assert_eq!(upload.matches(".patch(").count(), 1, "one PATCH");
    for forbidden in [
        ".post(",
        ".put(",
        ".delete(",
        ".head(",
        ".request(",
        "Method::",
        ".multipart(",
    ] {
        assert!(
            !upload.contains(forbidden),
            "upload.rs must not use `{forbidden}`"
        );
    }
    let code: String = upload
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        code.matches("/upload/drive/v3/files/{id}?uploadType=media")
            .count(),
        1,
        "one route: media for a file id"
    );
    assert!(!upload.contains("uploadType=multipart") && !upload.contains("uploadType=resumable"));

    // Nothing else sends a write: not the transport, not the read adapters,
    // not GitHub (whose writes are PR-9's and go through git).
    for rel in [
        "src/transport.rs",
        "src/github.rs",
        "src/drive.rs",
        "src/rate_limit.rs",
    ] {
        let text = source(rel);
        for forbidden in [".patch(", ".put(", ".post(", ".delete(", "Method::PATCH"] {
            assert!(
                !text.contains(forbidden),
                "{rel} must not use `{forbidden}`"
            );
        }
    }
    assert!(!source("src/github.rs").contains("Uploader"));
    // The write path is reached only through the shared transport: no
    // client of its own.
    assert!(!upload.contains("reqwest::Client"));
    assert!(upload.contains("send_built"));
}

/// PR-14: the spec has a rename on GitHub fixed by one commit that changes
/// the link text of files that exist. That is the one write to GitHub. It is
/// fenced like the Drive upload: its own trait and module, four routes of the
/// git-data API, and nothing that deletes, moves or renames a file, makes a
/// branch or a tag, forces a ref or touches a ref but the tracked branch.
#[test]
fn pr14_the_only_github_write_is_one_unforced_commit_of_new_text_on_one_branch() {
    let commit = source("src/github_commit.rs");
    let methods = fn_names(&trait_body(&commit, "GithubCommitter"));
    assert_eq!(
        methods,
        ["commit_files", "find_commit"],
        "the whole write surface, on its own trait"
    );
    assert_no_word(
        "GithubCommitter",
        &methods,
        &[
            "delete", "remove", "trash", "move", "rename", "branch", "tag", "force", "merge",
            "rebase", "reset", "revert", "fork", "ref", "refs",
        ],
        "a write other than a commit of new text",
    );

    let code: String = commit
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    // Only POST and PATCH are ever named, and only where the steps need them.
    assert_eq!(
        code.matches("Method::POST").count(),
        3,
        "blob, tree, commit"
    );
    assert_eq!(code.matches("Method::PATCH").count(), 1, "the ref update");
    for forbidden in [
        "Method::PUT",
        "Method::DELETE",
        ".post(",
        ".put(",
        ".patch(",
        ".delete(",
        "reqwest::Client",
        "\"force\": true",
        "refs/tags",
        "git/tags",
        "/merges",
        "/merge-upstream",
        "/forks",
        "/contents/",
    ] {
        assert!(
            !code.contains(forbidden),
            "github_commit.rs must not use `{forbidden}`"
        );
    }
    // The four routes, and the ref route is the branch's own and never the
    // collection (which would create a ref).
    for route in [
        "{}/git/blobs",
        "{}/git/trees",
        "{}/git/commits",
        "{}/git/refs/heads/{}",
    ] {
        assert!(code.contains(route), "route {route}");
    }
    assert!(!code.contains("/git/refs\""), "no create-a-ref route");
    // Never forced, one parent, built on the tip's tree.
    assert!(code.contains("\"force\": false"));
    assert!(code.contains("\"parents\": [parent]"));
    assert!(code.contains("\"base_tree\": base_tree"));
    // Only regular files are rewritten: symlinks, submodules and trees are
    // refused before a request is built.
    assert!(code.contains("\"100644\"") && code.contains("\"100755\""));
    assert!(!code.contains("\"120000\"") && !code.contains("\"160000\""));
    // Through the shared path, with no client of its own.
    assert!(code.contains("send_built"));

    // Nothing else sends a write to GitHub.
    for rel in [
        "src/transport.rs",
        "src/github.rs",
        "src/drive.rs",
        "src/upload.rs",
        "src/rate_limit.rs",
    ] {
        let text = source(rel);
        for forbidden in [
            "Method::POST",
            ".post(",
            ".put(",
            ".delete(",
            "/git/refs",
            "/git/blobs",
        ] {
            assert!(
                !text.contains(forbidden),
                "{rel} must not use `{forbidden}`"
            );
        }
    }
}

/// PR-16: the spec has the fix engine and `block.ensure_id` write into a
/// native Google Doc, in two ways: the link text inside one located
/// paragraph, and a marker at the end of one. That is the one write to the
/// Docs API. It is fenced like the Drive upload: its own trait and module,
/// one route to read and one to write, requests of three kinds, a
/// `requiredRevisionId` on every write, and no `replaceAllText` (global; S4
/// measured it changing two places).
#[test]
fn pr16_the_only_docs_write_is_a_range_edit_of_one_paragraph_at_a_known_revision() {
    let docs = source("src/docs.rs");
    let editor = fn_names(&trait_body(&docs, "DocsEditor"));
    assert_eq!(
        editor,
        ["get_document", "batch_update"],
        "one read, one write, on their own trait"
    );
    assert_no_word(
        "DocsEditor",
        &editor,
        &[
            "delete",
            "remove",
            "trash",
            "move",
            "rename",
            "create",
            "copy",
            "share",
            "permission",
            "export",
            "download",
            "replace_all",
        ],
        "a Docs call other than a read and a range edit",
    );
    let code: String = docs
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(code.matches("Method::POST").count(), 1, "one POST");
    for forbidden in [
        "Method::PUT",
        "Method::PATCH",
        "Method::DELETE",
        ".post(",
        ".put(",
        ".patch(",
        ".delete(",
        ".multipart(",
        "reqwest::Client",
    ] {
        assert!(
            !code.contains(forbidden),
            "docs.rs must not use `{forbidden}`"
        );
    }
    assert_eq!(
        code.matches("/documents/{id}:batchUpdate").count(),
        1,
        "one write route"
    );
    assert_eq!(
        code.matches("/documents/{id}?fields=").count(),
        1,
        "one read route"
    );
    assert!(code.contains("send_built"), "through the shared path");
    // Every body names the revision; the only request kinds there are.
    assert!(code.contains("requiredRevisionId"));
    for kind in ["insertText", "deleteContentRange", "updateTextStyle"] {
        assert!(code.contains(kind), "{kind}");
    }
    for forbidden in [
        "replaceAllText",
        "deleteNamedRange",
        "createNamedRange",
        "insertInlineImage",
        "updateDocumentStyle",
        "updateParagraphStyle",
        "createParagraphBullets",
        "insertTable",
        "mergeTableCells",
        "replaceNamedRangeContent",
        "/export",
        "alt=media",
    ] {
        assert!(
            !code.contains(forbidden),
            "docs.rs must not mention `{forbidden}`"
        );
    }
    // The text-style request clears and nothing else.
    assert!(code.contains("\"bold,italic,strikethrough,baselineOffset,weightedFontFamily,link\";"));

    // Nothing else sends a Docs request.
    for rel in [
        "src/transport.rs",
        "src/github.rs",
        "src/drive.rs",
        "src/upload.rs",
        "src/github_commit.rs",
        "src/rate_limit.rs",
    ] {
        let text = source(rel);
        for forbidden in ["documents:batchUpdate", "docs.googleapis.com", "DocsEditor"] {
            assert!(
                !text.contains(forbidden),
                "{rel} must not mention `{forbidden}`"
            );
        }
    }
}

// ---- F4 (G11): the named allow-lists ------------------------------------------
//
// The two routes that list an account (`/user/repos`, the Shared Drives)
// and the two method names that call them are the only list-everything
// surface; every other route and every other list-everything name stays
// banned. The rules are plain functions over text so the negative tests
// below can run them against strings that hold each banned thing.

/// The four adapter files whose text F4 reads.
const ADAPTER_FILES: [&str; 4] = [
    "src/github.rs",
    "src/drive.rs",
    "src/transport.rs",
    "src/upload.rs",
];

/// Routes and query words banned in all four adapter files.
const BANNED_EVERYWHERE: &[&str] = &[
    "/user/orgs",
    "/orgs/",
    "/installation/repositories",
    "/search/",
    "allDrives",
];

/// `(route or query word, the one file that may hold it)`.
const ALLOWED_ONLY_IN: &[(&str, &str)] = &[
    ("/user/repos", "src/github.rs"),
    ("/drives", "src/drive.rs"),
    ("driveId", "src/drive.rs"),
    ("supportsAllDrives", "src/drive.rs"),
    ("sharedWithMe", "src/drive.rs"),
    ("includeItemsFromAllDrives", "src/drive.rs"),
    ("corpora", "src/drive.rs"),
];

/// The list-everything methods each trait may have, by exact name: one for
/// GitHub, and the two a whole-Drive source reads (Shared Drives, and what
/// is shared with the account).
const ALLOWED_LIST_EVERYTHING: &[(&str, &str)] = &[
    ("GithubAdapter", "list_account_repos"),
    ("DriveAdapter", "list_shared_drives"),
    ("DriveAdapter", "list_shared_with_me"),
];

/// What in `text` (the production text of the adapter file `rel`) breaks
/// the route rules: a banned route anywhere, or an allowed route in a file
/// that is not its own.
fn route_violations(rel: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for route in BANNED_EVERYWHERE {
        if text.contains(route) {
            out.push(format!("{rel} must not use `{route}` (F4)"));
        }
    }
    for (route, only_in) in ALLOWED_ONLY_IN {
        if rel != *only_in && text.contains(route) {
            out.push(format!(
                "{rel} must not use `{route}`: only {only_in} may (F4)"
            ));
        }
    }
    out
}

/// The methods of `trait_name` that look like a list-everything call and
/// are not the one exact name the trait may have.
fn list_everything_violations(trait_name: &str, names: &[String]) -> Vec<String> {
    let allowed: Vec<&str> = ALLOWED_LIST_EVERYTHING
        .iter()
        .filter(|(t, _)| *t == trait_name)
        .map(|(_, name)| *name)
        .collect();
    let mut out = Vec::new();
    for name in names {
        if allowed.contains(&name.as_str()) {
            continue;
        }
        for part in name.to_lowercase().split('_') {
            if LIST_EVERYTHING_WORDS.contains(&part) {
                out.push(format!(
                    "{trait_name}::{name} looks like a list-everything call (`{part}`)"
                ));
            }
        }
    }
    out
}

#[test]
fn f4_neither_trait_can_list_every_repo_or_every_drive_of_an_account() {
    let gh_trait = trait_body(&source("src/github.rs"), "GithubAdapter");
    let dr_trait = trait_body(&source("src/drive.rs"), "DriveAdapter");
    for (trait_name, trait_text) in [("GithubAdapter", &gh_trait), ("DriveAdapter", &dr_trait)] {
        let found = list_everything_violations(trait_name, &fn_names(trait_text));
        assert!(found.is_empty(), "{found:?}");
    }

    // Every call that lists takes the one repo or the one folder it lists.
    assert!(gh_trait.contains("list_tree<'a>"));
    assert!(gh_trait.contains("repo: &'a RepoRef"));
    assert!(dr_trait.contains("list_children<'a>"));
    assert!(dr_trait.contains("folder_id") || dr_trait.contains("file_id"));

    // No other route that names the account's repos, orgs, drives or search
    // is built anywhere, and the two allowed ones only in their own file.
    for rel in ADAPTER_FILES {
        let found = route_violations(rel, &source(rel));
        assert!(found.is_empty(), "{found:?}");
    }
}

#[test]
fn f4_each_banned_route_is_found_in_each_adapter_file() {
    for rel in ADAPTER_FILES {
        for route in BANNED_EVERYWHERE {
            let text = format!("fn f() {{ let _ = format!(\"https://x{route}y\"); }}");
            assert_eq!(
                route_violations(rel, &text).len(),
                1,
                "{route} in {rel} is not found"
            );
        }
    }
}

#[test]
fn f4_each_allowed_route_is_found_outside_its_own_file_and_passes_in_it() {
    for (route, only_in) in ALLOWED_ONLY_IN {
        let text = format!("fn f() {{ let _ = format!(\"https://x{route}y\"); }}");
        for rel in ADAPTER_FILES {
            let found = route_violations(rel, &text);
            if rel == *only_in {
                assert!(found.is_empty(), "{route} is allowed in {rel}: {found:?}");
            } else {
                assert_eq!(found.len(), 1, "{route} in {rel} is not found");
            }
        }
    }
    // The three files outside `src/github.rs` and `src/drive.rs`, named
    // out, as the acceptance line has them.
    for rel in ["src/drive.rs", "src/transport.rs", "src/upload.rs"] {
        assert_eq!(route_violations(rel, "\"/user/repos\"").len(), 1, "{rel}");
    }
    for rel in ["src/github.rs", "src/transport.rs", "src/upload.rs"] {
        for route in [
            "/drives",
            "driveId",
            "supportsAllDrives",
            "sharedWithMe",
            "includeItemsFromAllDrives",
            "corpora",
        ] {
            assert_eq!(route_violations(rel, route).len(), 1, "{route} in {rel}");
        }
    }
}

#[test]
fn f4_a_route_that_only_looks_like_an_allowed_one_is_not_a_hit() {
    // Plain text with none of the routes: no violation in any file.
    for rel in ADAPTER_FILES {
        assert!(route_violations(rel, "GET /repos/o/r/git/trees/main").is_empty());
        assert!(route_violations(rel, "/files/abc?fields=id,name").is_empty());
    }
}

#[test]
fn f4_only_the_two_exact_names_may_list_everything() {
    // Allowed: exactly one name per trait.
    assert!(
        list_everything_violations("GithubAdapter", &["list_account_repos".to_string()]).is_empty()
    );
    assert!(
        list_everything_violations("DriveAdapter", &["list_shared_drives".to_string()]).is_empty()
    );
    assert!(
        list_everything_violations("DriveAdapter", &["list_shared_with_me".to_string()]).is_empty()
    );
    // The other trait's name is not allowed on this one.
    assert!(
        !list_everything_violations("GithubAdapter", &["list_shared_with_me".to_string()])
            .is_empty()
    );
    assert!(
        !list_everything_violations("DriveAdapter", &["list_account_repos".to_string()]).is_empty()
    );
    assert!(
        !list_everything_violations("GithubAdapter", &["list_shared_drives".to_string()])
            .is_empty()
    );
    // Near misses and every list-everything word: refused.
    for name in [
        "list_repos",
        "list_all_repos",
        "list_account_repos_all",
        "list_all",
        "list_orgs",
        "list_organizations",
        "list_drives",
        "list_shared_drives_all",
        "list_shared_with_me_all",
        "list_shared",
        "list_shared_with_anyone",
        "list_all_drives",
        "list_repositories",
        "list_installations",
        "search_files",
        "list_starred",
        "list_account_repos_2",
    ] {
        for trait_name in ["GithubAdapter", "DriveAdapter"] {
            assert!(
                !list_everything_violations(trait_name, &[name.to_string()]).is_empty(),
                "{trait_name}::{name} should be refused"
            );
        }
    }
    // Names with no such word pass.
    for name in ["list_tree", "list_children", "list_changes", "get_file"] {
        assert!(list_everything_violations("GithubAdapter", &[name.to_string()]).is_empty());
    }
}

#[test]
fn f10_the_real_adapters_open_no_listener() {
    let production = [
        "src/github.rs",
        "src/drive.rs",
        "src/transport.rs",
        "src/upload.rs",
        "src/rate_limit.rs",
        "src/base_url.rs",
        "src/health.rs",
        "src/clock.rs",
        "src/error.rs",
    ];
    for rel in production {
        let text = source(rel);
        for forbidden in [
            "TcpListener",
            "UdpSocket",
            "UnixListener",
            "axum",
            "hyper::server",
            ".listen(",
            "bind(",
        ] {
            assert!(
                !text.contains(forbidden),
                "{rel} must not use `{forbidden}` (F10)"
            );
        }
    }
    // The only listener code is behind the test-support feature.
    let lib = source("src/lib.rs");
    let at = lib
        .find("pub mod testing")
        .expect("the testing module is declared");
    assert!(
        lib[..at]
            .trim_end()
            .ends_with("#[cfg(feature = \"test-support\")]"),
        "`pub mod testing` must be gated on the test-support feature"
    );
    let manifest =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let deps = manifest.split("[dev-dependencies]").next().unwrap();
    assert!(
        deps.contains("axum = { version = \"0.8.9\", optional = true"),
        "axum is optional"
    );
    assert!(deps.contains("test-support = [\"dep:axum\""));
}

#[test]
fn f10_the_fakes_bind_only_to_loopback() {
    let testing = [
        "src/testing/mod.rs",
        "src/testing/github.rs",
        "src/testing/drive.rs",
    ];
    let mut binds = 0;
    for rel in testing {
        let text = source(rel);
        for forbidden in [
            "0.0.0.0",
            "UNSPECIFIED",
            "[::]",
            "\"::\"",
            "Ipv6Addr::new(0",
            "SocketAddr::from(([0, 0, 0, 0]",
            "to_socket_addrs",
        ] {
            assert!(
                !text.contains(forbidden),
                "{rel} must not use `{forbidden}`"
            );
        }
        binds += text.matches("TcpListener::bind(").count();
        if text.contains("TcpListener::bind(") {
            assert!(
                text.contains("bind((\"127.0.0.1\", 0))"),
                "{rel}: bind to 127.0.0.1 with port 0 only"
            );
        }
    }
    assert_eq!(binds, 1, "one bind site, in the shared `serve`");
}

#[tokio::test]
async fn f10_a_running_fake_answers_on_loopback_and_reports_loopback() {
    let gh = FakeGithub::start().await;
    let dr = FakeDrive::start().await;
    for url in [gh.base_url(), dr.base_url()] {
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    }
}

#[test]
fn the_crate_depends_on_neither_tephra_cache_nor_tephrad() {
    let manifest =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    for name in ["tephra-cache", "tephrad", "tephractl", "tephra_cache"] {
        // The only mention allowed is in a comment.
        for line in manifest
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
        {
            assert!(!line.contains(name), "Cargo.toml depends on {name}: {line}");
        }
    }
}

#[tokio::test]
async fn f12_listing_a_tree_or_a_folder_reaches_no_blob_media_or_export_route() {
    let creds = Creds::with_token(Provider::Github, "ghp_x");
    let gh = FakeGithub::start().await;
    gh.add_repo("octo/hello", "main");
    for i in 0..5 {
        gh.put_file("octo/hello", "main", &format!("dir/f{i}.md"), b"content");
    }
    let client = GithubClient::new(
        Some(gh.base_url()),
        creds.store.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let repo = RepoRef::parse("octo/hello").unwrap();
    let tree = client.list_tree(&repo, "main").await.unwrap();
    assert_eq!(tree.entries.len(), 6);
    client.get_repo(&repo).await.unwrap();
    client.poll_ref(&repo, "main", None).await.unwrap();
    for r in gh.request_log().all() {
        assert!(
            !r.path.contains("/git/blobs/") && !r.path.contains("/contents/"),
            "listing reached a content route: {}",
            r.target()
        );
    }
    assert!(gh.request_log().count() >= 3);

    let creds = Creds::with_token(Provider::Google, "ya29.x");
    let dr = FakeDrive::start().await;
    dr.add_folder("fld", "Notes", None);
    dr.add_file("f1", "a.md", "text/markdown", Some("fld"), b"a");
    dr.add_doc("d1", "Doc", Some("fld"), "# d");
    dr.set_page_size(1);
    let client = DriveClient::new(
        Some(dr.base_url()),
        creds.store.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let mut token = None;
    let mut listed = 0;
    loop {
        let page = client.list_children("fld", token.as_deref()).await.unwrap();
        listed += page.files.len();
        match page.next_page_token {
            Some(next) => token = Some(next),
            None => break,
        }
    }
    assert_eq!(listed, 2);
    client.get_file("f1").await.unwrap();
    client.start_page_token().await.unwrap();
    client.list_changes("1").await.unwrap();
    for r in dr.request_log().all() {
        let target = r.target();
        assert!(
            !target.contains("alt=media") && !target.contains("/export"),
            "listing reached a media or export route: {target}"
        );
    }
}

#[test]
fn pr5_the_conditional_account_read_is_one_get_of_the_one_list_route() {
    // The whole file: `source()` stops at the small unit-test module that
    // sits in the middle of `src/github.rs`, and the list calls follow it.
    let prod = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/github.rs"))
        .expect("read src/github.rs");
    // The route is spelled once, in the one request builder both list calls
    // use; the two calls reach it only through that builder.
    assert_eq!(prod.matches("\"/user/repos\"").count(), 1);
    assert_eq!(prod.matches("account_list_request(").count(), 3);
    assert!(
        prod.contains("fn poll_account_list"),
        "the fence reads the real method"
    );
    // The builder makes a GET (the transport's only verb) with a plain
    // query: no write word and no other route comes with it.
    let builder = prod
        .split("fn account_list_request")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("the builder");
    for banned in ["post", "put", "patch", "delete", "/orgs/", "/search/"] {
        assert!(
            !builder.to_lowercase().contains(banned),
            "the builder holds `{banned}`"
        );
    }
}
