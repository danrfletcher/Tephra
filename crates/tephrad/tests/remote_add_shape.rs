//! tephra-3 PR-2 (G10, E10, F5): the shape of `source.add_github` and
//! `source.add_drive` with the target left out, and of a whole source's
//! `source.list` row. A real daemon over the fake GitHub and Drive servers:
//! the server-side E10 refusals change nothing and send nothing to the fakes;
//! a valid whole-Drive call is refused plainly, registers nothing and makes
//! no request (the whole-account GitHub call is built: see
//! `remote_github_account.rs`); a seeded `remote_source_options` row gives the `scope` text,
//! `branch: null`, `head_sha: null` and the count.
#![allow(dead_code)]

mod remote_support;

use remote_support::world::World;
use remote_support::{REPO, TOKEN};
use serde_json::{json, Value};
use tephra_cache::{Cache, NewRemoteItem, NewRemoteSource};

const INVALID_PARAMS: i64 = -32602;
const SOURCE_ERROR: i64 = -32011;

/// Every request either fake has seen.
fn requests(w: &World) -> usize {
    w.fake.requests() + w.drive.request_log().count()
}

fn names(w: &World) -> Vec<String> {
    w.d.ok("source.list", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

fn code(reply: &Value) -> i64 {
    reply["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("an error: {reply}"))
}

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

// ---- E10, server side ------------------------------------------------------

#[test]
fn e10_a_bad_mix_is_invalid_params_registers_nothing_and_reaches_no_fake() {
    let w = World::start();
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "source.add_github",
            json!({"name": "gh", "branch": "main"}),
            "branch",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": REPO, "include_orgs": false}),
            "include_orgs",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": REPO, "include_forks": false}),
            "include_forks",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": REPO, "include_orgs": false, "include_forks": false}),
            "include_orgs and include_forks",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "folder": "Notes", "include_shared_drives": false}),
            "include_shared_drives",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "folder": "Notes", "include_shared_with_me": false}),
            "include_shared_with_me",
        ),
        // A switch that is not a boolean, on either form.
        (
            "source.add_github",
            json!({"name": "gh", "include_orgs": "no"}),
            "include_orgs",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "include_forks": 0}),
            "include_forks",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "include_forks": null}),
            "include_forks",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": REPO, "include_orgs": "yes"}),
            "include_orgs",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "include_shared_drives": 1}),
            "include_shared_drives",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "include_shared_with_me": "false"}),
            "include_shared_with_me",
        ),
        // A target that is not a non-empty string.
        (
            "source.add_github",
            json!({"name": "gh", "repo": 7}),
            "repo",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": ""}),
            "repo",
        ),
        (
            "source.add_github",
            json!({"name": "gh", "repo": REPO, "branch": 1}),
            "branch",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "folder": 7}),
            "folder",
        ),
        (
            "source.add_drive",
            json!({"name": "gd", "folder": ""}),
            "folder",
        ),
        ("source.add_github", json!({"name": ""}), "name"),
        ("source.add_drive", json!({}), "name"),
    ];
    for (method, params, key) in cases {
        let reply = w.d.rpc(method, params.clone());
        assert_eq!(code(&reply), INVALID_PARAMS, "{method} {params}: {reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains(key), "{method} {params}: {message}");
    }
    assert_eq!(names(&w), Vec::<String>::new(), "nothing registered");
    assert_eq!(requests(&w), 0, "nothing reached a fake");
    w.close();
}

#[test]
fn a_switch_given_as_true_with_a_target_says_nothing_and_is_accepted() {
    let w = World::start();
    let reply = w.d.ok(
        "source.add_github",
        json!({"name": "gh", "repo": REPO, "include_orgs": true, "include_forks": true}),
    );
    assert_eq!(reply["repo"], json!(REPO));
    let reply = w.d.ok(
        "source.add_drive",
        json!({"name": "gd", "folder": "Notes", "include_shared_drives": true, "include_shared_with_me": true}),
    );
    assert_eq!(reply["name"], json!("gd"));
    w.close();
}

// ---- the whole-Drive form --------------------------------------------------

#[test]
fn a_valid_whole_drive_call_adds_one_source_with_its_switches_in_the_options_row() {
    let w = World::start();
    for (name, params, shared_drives, shared_with_me) in [
        ("gd1", json!({}), true, true),
        ("gd2", json!({"include_shared_with_me": false}), true, false),
        (
            "gd3",
            json!({"include_shared_drives": false, "include_shared_with_me": false}),
            false,
            false,
        ),
    ] {
        let mut params = params;
        params["name"] = json!(name);
        // One Google account, one whole-Drive source (E5): each is added as
        // another account.
        w.drive.set_permission_id(&format!("perm-{name}"));
        let reply = w.d.rpc("source.add_drive", params.clone());
        assert!(reply.get("error").is_none(), "{params}: {reply}");
        assert_eq!(reply["result"]["kind"], json!("drive"), "{reply}");
        assert_eq!(reply["result"]["folder"], json!("@drive"), "{reply}");
        let cache = Cache::open(&w.d.cache_path).unwrap();
        let options = cache.remote_source_options(name).unwrap().unwrap();
        assert_eq!(options.include_shared_drives, shared_drives, "{name}");
        assert_eq!(options.include_shared_with_me, shared_with_me, "{name}");
        let row = cache.remote_source(name).unwrap().unwrap();
        assert_eq!(row.target, "@drive");
    }
    assert_eq!(names(&w).len(), 3);
    w.close();
}

#[test]
fn a_whole_call_signed_out_is_refused_for_its_credential_before_any_request() {
    // GitHub and Drive: `auth_required`, with no request to either fake.
    let w = World::start_with(
        remote_support::MemStore::signed_out(),
        remote_support::Tuning::default(),
    );
    let before = requests(&w);
    let reply = w.d.rpc("source.add_github", json!({"name": "gh"}));
    assert_eq!(code(&reply), SOURCE_ERROR, "{reply}");
    assert_eq!(reason(&reply), Some("auth_required"), "{reply}");
    let reply = w.d.rpc("source.add_drive", json!({"name": "gd"}));
    assert_eq!(code(&reply), SOURCE_ERROR, "{reply}");
    assert_eq!(reason(&reply), Some("auth_required"), "{reply}");
    assert_eq!(requests(&w), before);
    assert_eq!(names(&w), Vec::<String>::new());
    w.close();
}

#[test]
fn a_taken_or_invalid_name_is_refused_with_its_reason_before_any_listing() {
    let w = World::start();
    w.d.ok("source.add_github", json!({"name": "atlas", "repo": REPO}));
    let local = tempfile::tempdir().unwrap();
    w.d.ok(
        "source.register",
        json!({"name": "Notes", "root": local.path()}),
    );
    let before = requests(&w);
    for (method, name, expected) in [
        ("source.add_github", "ATLAS", "name_taken"),
        ("source.add_github", "atlas", "name_taken"),
        ("source.add_github", "notes", "name_taken"),
        ("source.add_drive", "Atlas", "name_taken"),
        ("source.add_drive", "NOTES", "name_taken"),
        ("source.add_github", "my notes", "invalid_name"),
        ("source.add_github", "a/b", "invalid_name"),
        ("source.add_github", "a@b", "invalid_name"),
        ("source.add_github", "a:b", "invalid_name"),
        ("source.add_drive", "a b", "invalid_name"),
        ("source.add_drive", "..", "invalid_name"),
    ] {
        let reply = w.d.rpc(method, json!({ "name": name }));
        assert_eq!(code(&reply), SOURCE_ERROR, "{method} {name}: {reply}");
        assert_eq!(reason(&reply), Some(expected), "{method} {name}: {reply}");
    }
    assert_eq!(requests(&w), before, "refused before any request");
    assert_eq!(names(&w).len(), 2);
    w.close();
}

#[test]
fn names_and_text_are_taken_as_typed_and_a_name_of_the_longest_length_reaches_the_listing() {
    let w = World::start();
    let long = "n".repeat(64);
    for (i, name) in [long.as_str(), "日本語-ノート", "Café", "a.b"]
        .iter()
        .enumerate()
    {
        // One account, one source (E5): each name is added as another login.
        w.fake.gh.set_login(&format!("login-{i}"));
        let reply = w.d.rpc("source.add_github", json!({ "name": name }));
        assert!(reply.get("error").is_none(), "{name}: {reply}");
        assert_eq!(reply["result"]["name"], json!(name), "{name}");
    }
    // Drive's whole form lists My Drive of its own fake. Its names share the
    // namespace, so they differ from the GitHub ones above.
    let long = "m".repeat(64);
    for (i, name) in [long.as_str(), "日本語-ドライブ", "Drivé", "d.b"]
        .iter()
        .enumerate()
    {
        w.drive.set_permission_id(&format!("perm-{i}"));
        let reply = w.d.rpc("source.add_drive", json!({ "name": name }));
        assert!(reply.get("error").is_none(), "{name}: {reply}");
        assert_eq!(reply["result"]["name"], json!(name), "{name}");
    }
    w.close();
}

// ---- F5: the single forms answer as before ---------------------------------

#[test]
fn f5_a_single_repo_still_answers_with_its_old_keys_and_its_row_has_no_whole_keys() {
    let w = World::start();
    let reply =
        w.d.ok("source.add_github", json!({"name": "atlas", "repo": REPO}));
    let mut keys: Vec<&str> = reply
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "branch",
            "commit",
            "files",
            "index_done",
            "index_total",
            "kind",
            "name",
            "repo",
            "status"
        ]
    );
    w.d.wait_active("atlas");
    w.d.ok("source.add_drive", json!({"name": "gd", "folder": "Notes"}));
    w.d.wait_active("gd");
    for name in ["atlas", "gd"] {
        let row = w.row(name);
        for key in ["scope", "head_sha", "repo_count", "folder_count"] {
            assert!(row.get(key).is_none(), "{name} has {key}: {row}");
        }
    }
    w.close();
}

// ---- source.list: a whole source's row -------------------------------------

/// Stores a whole-account source the way the later PRs will: its
/// `remote_sources` row (kind and `@account` / `@drive` target), its
/// `remote_source_options` row, and what its listing saw.
fn seed_whole_source(
    w: &World,
    name: &str,
    kind: &str,
    target: &str,
    switches: [i64; 4],
    repos: &[(&str, &str)],
    items: &[&str],
) {
    let cache = Cache::open(&w.d.cache_path).unwrap();
    let items: Vec<NewRemoteItem<'_>> = items
        .iter()
        .map(|path| NewRemoteItem {
            path,
            kind: "prose",
            sha: "",
            size: Some(1),
            file_id: Some(path),
            revision: Some("1"),
        })
        .collect();
    cache
        .add_remote_source(
            &NewRemoteSource {
                name,
                kind,
                target,
                branch: None,
                cursor: "",
                now: 1_700_000_000,
            },
            &items,
            1 << 20,
        )
        .unwrap();
    let conn = cache.connection();
    conn.execute(
        "INSERT INTO remote_source_options \
         (source, account, include_orgs, include_forks, include_shared_drives, include_shared_with_me) \
         VALUES (?1, 'dan', ?2, ?3, ?4, ?5)",
        rusqlite::params![name, switches[0], switches[1], switches[2], switches[3]],
    )
    .unwrap();
    for (owner, repo) in repos {
        conn.execute(
            "INSERT INTO remote_account_repos (source, owner, repo) VALUES (?1, ?2, ?3)",
            rusqlite::params![name, owner, repo],
        )
        .unwrap();
    }
}

fn keys_of(row: &Value) -> Vec<String> {
    let mut keys: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

#[test]
fn a_seeded_whole_github_row_lists_its_scope_its_count_and_no_branch_or_head() {
    let w = World::start();
    w.d.ok("source.add_github", json!({"name": "atlas", "repo": REPO}));
    w.d.wait_active("atlas");
    let single = w.row("atlas");
    for (name, switches, scope) in [
        ("gh-all", [1, 1, 1, 1], "all repos"),
        ("gh-nofork", [1, 0, 1, 1], "all repos · forks off"),
        ("gh-noorg", [0, 1, 1, 1], "all repos · orgs off"),
        ("gh-none", [0, 0, 1, 1], "all repos · forks off · orgs off"),
    ] {
        seed_whole_source(
            &w,
            name,
            "github",
            "@account",
            switches,
            &[("dan", "a"), ("dan", "b"), ("org", "c")],
            &[],
        );
        let row = w.row(name);
        assert_eq!(row["scope"], json!(scope), "{name}: {row}");
        assert_eq!(row["repo_count"], json!(3), "{name}");
        assert_eq!(row["branch"], Value::Null, "{name}");
        assert!(row.as_object().unwrap().contains_key("branch"));
        assert_eq!(row["head_sha"], Value::Null, "{name}");
        assert!(row.as_object().unwrap().contains_key("head_sha"));
        assert!(row.get("folder_count").is_none(), "{name}");
        assert_eq!(row["kind"], json!("github"));
        // No other key of the row changes: the single repo's keys, plus
        // exactly the three.
        let mut expected = keys_of(&single);
        expected.extend(["head_sha", "repo_count", "scope"].map(String::from));
        expected.sort();
        let mut got = keys_of(&row);
        // `status_reason` is only there when there is one.
        got.retain(|k| expected.contains(k));
        assert_eq!(got, expected, "{name}");
    }
    // The single repo beside them is untouched.
    assert_eq!(w.row("atlas"), single);
    w.close();
}

#[test]
fn a_seeded_whole_drive_row_lists_its_scope_its_folder_count_and_no_head() {
    let w = World::start();
    for (name, switches, scope) in [
        ("dr-all", [1, 1, 1, 1], "all of Drive"),
        ("dr-nosd", [1, 1, 0, 1], "all of Drive · shared drives off"),
        ("dr-nosw", [1, 1, 1, 0], "all of Drive · shared with me off"),
        (
            "dr-none",
            [1, 1, 0, 0],
            "all of Drive · shared drives off · shared with me off",
        ),
    ] {
        // Folders: `a`, `a/b`, `c`: three.
        seed_whole_source(
            &w,
            name,
            "drive",
            "@drive",
            switches,
            &[],
            &["a/b/one.md", "a/two.md", "c/three.md", "root.md"],
        );
        let row = w.row(name);
        assert_eq!(row["scope"], json!(scope), "{name}: {row}");
        assert_eq!(row["folder_count"], json!(3), "{name}");
        assert_eq!(row["branch"], Value::Null);
        assert_eq!(row["head_sha"], Value::Null);
        assert!(row.get("repo_count").is_none(), "{name}");
        assert_eq!(row["kind"], json!("drive"));
    }
    w.close();
}

#[test]
fn a_whole_source_with_no_options_row_lists_every_switch_on() {
    let w = World::start();
    {
        let cache = Cache::open(&w.d.cache_path).unwrap();
        cache
            .add_remote_source(
                &NewRemoteSource {
                    name: "bare",
                    kind: "github",
                    target: "@account",
                    branch: None,
                    cursor: "",
                    now: 1_700_000_000,
                },
                &[],
                1 << 20,
            )
            .unwrap();
    }
    let row = w.row("bare");
    assert_eq!(row["scope"], json!("all repos"));
    assert_eq!(row["repo_count"], json!(0));
    w.close();
}

#[test]
fn the_token_is_in_no_new_row_or_refusal() {
    let w = World::start();
    seed_whole_source(
        &w,
        "gh-all",
        "github",
        "@account",
        [1; 4],
        &[("dan", "a")],
        &[],
    );
    let mut shown = w.d.ok("source.list", json!({})).to_string();
    for params in [json!({"name": "gh"}), json!({"name": "gh", "branch": "x"})] {
        shown.push_str(&w.d.rpc("source.add_github", params).to_string());
    }
    shown.push_str(
        &w.d.rpc("source.add_drive", json!({"name": "gd"}))
            .to_string(),
    );
    assert!(!shown.contains(TOKEN), "{shown}");
    w.close();
}
