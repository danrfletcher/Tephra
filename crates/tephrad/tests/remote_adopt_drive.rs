//! tephra-3 PR-12 (G9): the whole-Drive source takes in the single-folder
//! sources inside its scope as promoted children, by folder id, and adding a
//! folder a whole-Drive source holds is `source promote` of it. Real
//! registry, RPC server and fix engine against the fake Drive.
#![allow(dead_code)]

mod fixtures;
mod remote_support;

use remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};
use tephra_cache::{Cache, NewRemoteSource, RemoteSourceOptions};

fn world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_folder("f-deep", "Deep", Some("f-2026"));
    d.add_file(
        "m1",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\nA note.\n",
    );
    d.add_file(
        "m2",
        "y.md",
        "text/markdown",
        Some("f-deep"),
        b"# Y\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
    d.add_file(
        "r1",
        "Ref.md",
        "text/markdown",
        Some("f-notes"),
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#Top|the note]].\n",
    );
    d.add_shared_drive("sd1", "Team");
    d.add_file("t1", "Two.md", "text/markdown", Some("sd1"), b"# Two\n");
    d.add_folder("sw-proj", "Proj", Some("elsewhere"));
    d.add_file(
        "sw-a",
        "a.md",
        "text/markdown",
        Some("sw-proj"),
        b"# A\n\nA shared note.\n",
    );
    d.share_with_me("sw-proj");
    d.hide_parents("sw-proj");
}

fn start() -> DriveDaemon {
    DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        world,
    )
}

fn single(rig: &DriveDaemon, name: &str, folder: &str) {
    let reply = rig
        .d
        .rpc("source.add_drive", json!({"name": name, "folder": folder}));
    assert!(reply.get("error").is_none(), "{folder}: {reply}");
    rig.d.wait_active(name);
}

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

fn roots(rig: &DriveDaemon) -> Vec<(String, String, String, Option<String>)> {
    Cache::open_read_only(&rig.d.cache_path)
        .unwrap()
        .remote_promoted_roots()
        .unwrap()
        .into_iter()
        .map(|r| (r.source, r.parent_source, r.prefix, r.drive_folder_id))
        .collect()
}

fn fixes(rig: &DriveDaemon) -> Vec<Value> {
    rig.d.ok("fix.list", json!({})).as_array().unwrap().clone()
}

#[test]
fn a_single_folder_inside_the_drive_becomes_a_promoted_child_by_folder_id() {
    let rig = start();
    single(&rig, "notes", "f-2026");
    let before = rig.paths("notes");
    assert!(before.contains(&"x.md".to_string()), "{before:?}");

    let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert!(reply.get("error").is_none(), "{reply}");
    let adopted = reply["result"]["adopted"].as_array().expect("adopted");
    assert_eq!(adopted.len(), 1, "{reply}");
    assert_eq!(adopted[0]["source"], "notes", "{reply}");
    assert_eq!(adopted[0]["folder"], "My Drive/Notes/2026", "{reply}");

    assert_eq!(
        roots(&rig),
        vec![(
            "notes".to_string(),
            "gdrive".to_string(),
            "My Drive/Notes/2026".to_string(),
            Some("f-2026".to_string())
        )]
    );
    assert_eq!(rig.paths("notes"), before, "the child keeps its rows");
    // One source per file: the parent lists the rest of the Drive only.
    let parent = rig.paths("gdrive");
    assert!(
        parent
            .iter()
            .all(|p| !p.starts_with("My Drive/Notes/2026/")),
        "{parent:?}"
    );
    assert!(
        parent.contains(&"My Drive/Notes/Ref.md".to_string()),
        "{parent:?}"
    );

    // No file written, no link rewritten, no entry.
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());
    assert!(fixes(&rig).is_empty());
    rig.d.close();
}

#[test]
fn a_folder_left_out_by_a_switch_stays_a_source_of_its_own() {
    let rig = start();
    single(&rig, "proj", "sw-proj");
    single(&rig, "notes", "f-2026");
    let proj_before = rig.paths("proj");

    let reply = rig.d.rpc(
        "source.add_drive",
        json!({"name": "gdrive", "include_shared_with_me": false}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let adopted = reply["result"]["adopted"].as_array().unwrap().clone();
    assert_eq!(adopted.len(), 1, "{reply}");
    assert_eq!(adopted[0]["source"], "notes");
    assert_eq!(roots(&rig).len(), 1);
    assert_eq!(rig.paths("proj"), proj_before);
    assert_eq!(rig.d.source_row("proj").unwrap()["status"], "active");
    rig.d.close();
}

#[test]
fn a_shared_with_me_folder_is_adopted_when_the_switch_is_on() {
    let rig = start();
    single(&rig, "proj", "sw-proj");
    let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert!(reply.get("error").is_none(), "{reply}");
    let adopted = reply["result"]["adopted"].as_array().unwrap().clone();
    assert_eq!(adopted.len(), 1, "{reply}");
    assert_eq!(adopted[0]["folder"], "Shared with me/Proj", "{reply}");
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("Shared with me/Proj/")));
    rig.d.close();
}

/// F9: a folder added while another Google account was signed in is never
/// adopted by a whole-Drive source of this one.
#[test]
fn a_single_folder_of_another_account_is_never_adopted() {
    let rig = start();
    rig.drive.set_permission_id("perm-other");
    single(&rig, "theirs", "f-2026");
    assert_eq!(
        Cache::open_read_only(&rig.d.cache_path)
            .unwrap()
            .remote_source_options("theirs")
            .unwrap()
            .and_then(|o| o.account)
            .as_deref(),
        Some("perm-other")
    );
    rig.drive.set_permission_id("perm-1");
    single(&rig, "mine", "f-deep");
    let before = rig.paths("theirs");

    let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert!(reply.get("error").is_none(), "{reply}");
    let adopted = reply["result"]["adopted"].as_array().expect("adopted");
    let names: Vec<&str> = adopted
        .iter()
        .map(|a| a["source"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["mine"], "{reply}");
    assert_eq!(rig.paths("theirs"), before);
    assert_eq!(rig.d.source_row("theirs").unwrap()["status"], "active");
    rig.d.close();
}

#[test]
fn a_second_whole_drive_is_already_covered_whatever_its_switches() {
    let rig = start();
    let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert!(reply.get("error").is_none(), "{reply}");
    rig.d.wait_active("gdrive");
    let before = rig.drive.request_log().all().len();
    for params in [
        json!({"name": "again"}),
        json!({"name": "again", "include_shared_drives": false}),
        json!({"name": "again", "include_shared_with_me": false}),
    ] {
        let reply = rig.d.rpc("source.add_drive", params);
        assert_eq!(reason(&reply), Some("already_covered"), "{reply}");
    }
    assert!(rig.d.source_row("again").is_none());
    // Decided with one request (who is signed in): no token, no listing.
    assert!(rig.drive.request_log().all().len() <= before + 3);
    rig.d.close();
}

// ---- the scope rule: folder kinds crossed with the switches -------------------

#[test]
fn the_scope_rule_crosses_each_kind_of_folder_with_the_switches() {
    // A folder of My Drive, a Shared Drive and a top item of Shared with me.
    let sources = [("mine", "f-2026"), ("team", "sd1"), ("shared", "sw-proj")];
    // (the switches of the whole add, the sources it must adopt)
    let table: [(Value, &[&str]); 4] = [
        (json!({}), &["mine", "shared", "team"]),
        (json!({"include_shared_drives": false}), &["mine", "shared"]),
        (json!({"include_shared_with_me": false}), &["mine", "team"]),
        (
            json!({"include_shared_drives": false, "include_shared_with_me": false}),
            &["mine"],
        ),
    ];
    for (switches, expected) in table {
        let rig = start();
        for (name, folder) in sources {
            single(&rig, name, folder);
        }
        let before: Vec<Vec<String>> = sources.iter().map(|(n, _)| rig.paths(n)).collect();

        let mut params = json!({"name": "gdrive"});
        for (k, v) in switches.as_object().unwrap() {
            params[k] = v.clone();
        }
        let reply = rig.d.rpc("source.add_drive", params);
        assert!(reply.get("error").is_none(), "{switches}: {reply}");
        let mut adopted: Vec<&str> = reply["result"]
            .get("adopted")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x["source"].as_str().unwrap()).collect())
            .unwrap_or_default();
        adopted.sort_unstable();
        assert_eq!(adopted, expected, "{switches}: {reply}");
        let mut rows: Vec<String> = roots(&rig).into_iter().map(|r| r.0).collect();
        rows.sort();
        assert_eq!(rows, expected, "{switches}: the rows follow the reply");

        // Every single source still works and keeps its rows, and no file
        // is in two sources.
        let held = rig.paths("gdrive");
        for ((name, _), rows) in sources.iter().zip(&before) {
            assert_eq!(rig.d.source_row(name).unwrap()["status"], "active");
            assert_eq!(&rig.paths(name), rows, "{switches}: {name} keeps its rows");
        }
        let cache = Cache::open_read_only(&rig.d.cache_path).unwrap();
        for file_id in ["m1", "t1", "sw-a"] {
            assert_eq!(
                cache.remote_items_with_file_id(file_id).unwrap().len(),
                1,
                "{switches}: {file_id} is in one source: {held:?}"
            );
        }
        rig.d.close();
    }
}

// ---- an add that fails leaves nothing -----------------------------------------

#[test]
fn a_listing_that_fails_leaves_no_child_no_source_and_no_exclusion() {
    for step in [2usize, 4, 6] {
        let rig = start();
        single(&rig, "notes", "f-2026");
        let before = rig.paths("notes");
        // The first requests (who is signed in, the start token) pass; the
        // listing is refused part-way, so the source row is already stored.
        rig.drive.fail_after(step, 401);
        let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
        assert!(reply.get("error").is_some(), "step {step}: {reply}");

        let cache = Cache::open_read_only(&rig.d.cache_path).unwrap();
        assert!(roots(&rig).is_empty(), "step {step}");
        assert!(rig.d.source_row("gdrive").is_none(), "step {step}");
        assert!(cache.remote_source("gdrive").unwrap().is_none());
        assert!(cache.remote_source_options("gdrive").unwrap().is_none());
        assert!(cache.remote_items("gdrive").unwrap().is_empty());
        assert!(cache.remote_poll_state("gdrive").unwrap().is_none());
        assert_eq!(rig.paths("notes"), before, "step {step}");
        assert_eq!(rig.d.source_row("notes").unwrap()["status"], "active");
        drop(cache);

        // The fault is past: the same call adopts as it would have.
        rig.sign_in_again("another-token");
        let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
        assert!(reply.get("error").is_none(), "step {step}: {reply}");
        assert_eq!(reply["result"]["adopted"][0]["source"], "notes", "{reply}");
        rig.d.close();
    }
}

// ---- a daemon that stops in the middle of the add ------------------------------

/// A daemon that dies after the add stored the whole source (its start token
/// and its options) and before the listing was stored has a source with no
/// listing and no adoption. The next start lists it again and writes the
/// adoption WITH that listing: the single folder's files are in `notes` only,
/// and a second restart changes nothing.
#[test]
fn an_add_cut_off_while_it_listed_ends_with_every_adoption_at_the_next_start() {
    let rig = start();
    single(&rig, "notes", "f-2026");
    single(&rig, "proj", "sw-proj");
    let notes = rig.paths("notes");
    let proj = rig.paths("proj");
    assert!(notes.contains(&"x.md".to_string()), "{notes:?}");

    // What `register_whole_drive` leaves when the daemon stops after
    // `begin_whole_drive_source` and before the listing is stored.
    let rig = rig.restart_after(|cache_path| {
        let cache = Cache::open(cache_path).unwrap();
        let options = RemoteSourceOptions {
            account: Some("perm-1".to_string()),
            include_orgs: true,
            include_forks: true,
            include_shared_drives: true,
            include_shared_with_me: true,
            subpath: None,
        };
        cache
            .begin_whole_drive_source(
                &NewRemoteSource {
                    name: "gdrive",
                    kind: "drive",
                    target: "@drive",
                    branch: None,
                    cursor: "100",
                    now: 1,
                },
                &options,
            )
            .unwrap();
        assert!(cache.remote_listing_pending("gdrive").unwrap());
        assert!(cache.remote_promoted_roots().unwrap().is_empty());
    });
    rig.d.wait_active("gdrive");
    rig.d.wait_active("notes");
    rig.d.wait_active("proj");

    let expect = || {
        vec![
            (
                "notes".to_string(),
                "gdrive".to_string(),
                "My Drive/Notes/2026".to_string(),
                Some("f-2026".to_string()),
            ),
            (
                "proj".to_string(),
                "gdrive".to_string(),
                "Shared with me/Proj".to_string(),
                Some("sw-proj".to_string()),
            ),
        ]
    };
    let sorted = |mut v: Vec<(String, String, String, Option<String>)>| {
        v.sort();
        v
    };
    assert_eq!(sorted(roots(&rig)), expect());
    let held = rig.paths("gdrive");
    assert!(
        held.iter()
            .all(|p| !p.starts_with("My Drive/Notes/2026/")
                && !p.starts_with("Shared with me/Proj/")),
        "{held:?}"
    );
    assert!(
        held.contains(&"My Drive/Notes/Ref.md".to_string()),
        "{held:?}"
    );
    assert!(
        held.contains(&"Shared Drives/Team/Two.md".to_string()),
        "{held:?}"
    );
    assert_eq!(rig.paths("notes"), notes);
    assert_eq!(rig.paths("proj"), proj);
    {
        let cache = Cache::open_read_only(&rig.d.cache_path).unwrap();
        for file_id in ["m1", "m2", "sw-a"] {
            assert_eq!(
                cache.remote_items_with_file_id(file_id).unwrap().len(),
                1,
                "{file_id} is in one source only"
            );
        }
        assert!(!cache.remote_listing_pending("gdrive").unwrap());
    }
    assert!(rig.writes().is_empty(), "{:?}", rig.writes());

    // Another start finds the state complete, and leaves it as it is.
    let rig = rig.restart();
    rig.d.wait_active("gdrive");
    assert_eq!(sorted(roots(&rig)), expect());
    assert_eq!(rig.paths("gdrive"), held);
    rig.d.close();
}

// ---- E4: a covered add that holds or lies inside a promoted child --------------

#[test]
fn a_covered_add_that_holds_or_lies_inside_a_promoted_child_is_refused_naming_it() {
    let rig = start();
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    let promoted = rig.d.rpc(
        "source.add_drive",
        json!({"name": "notes", "folder": "Notes/2026"}),
    );
    assert!(promoted.get("error").is_none(), "{promoted}");
    let held = rig.paths("gdrive");
    let notes = rig.paths("notes");
    let sources = rig.d.ok("source.list", json!({})).to_string();

    let refused = |params: Value, why: &str| {
        let reply = rig.d.rpc("source.add_drive", params.clone());
        assert_eq!(reason(&reply), Some(why), "{params}: {reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("notes"), "names the child: {message}");
        assert!(rig.d.source_row("again").is_none(), "{params}");
    };
    // The folder holds the promoted child.
    refused(
        json!({"name": "again", "folder": "Notes"}),
        "covers_promoted",
    );
    // The folder IS the promoted child, by path and by id.
    refused(
        json!({"name": "again", "folder": "Notes/2026"}),
        "already_promoted",
    );
    refused(
        json!({"name": "again", "folder": "f-2026"}),
        "already_promoted",
    );
    // The folder lies inside the promoted child.
    refused(
        json!({"name": "again", "folder": "Notes/2026/Deep"}),
        "already_promoted",
    );

    // Nothing moved: the same rows, the same sources, no new entry.
    assert_eq!(rig.paths("gdrive"), held);
    assert_eq!(rig.paths("notes"), notes);
    assert_eq!(rig.d.ok("source.list", json!({})).to_string(), sources);
    assert_eq!(
        fixes(&rig)
            .iter()
            .filter(|f| f["kind"] == "promote")
            .count(),
        1,
        "{:?}",
        fixes(&rig)
    );
    rig.d.close();
}

#[test]
fn adding_a_covered_folder_is_the_promote_of_it_under_the_given_name() {
    let rig = start();
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");

    // By path.
    let reply = rig.d.rpc(
        "source.add_drive",
        json!({"name": "notes", "folder": "Notes/2026"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let promoted = &reply["result"]["promoted"];
    assert_eq!(promoted["parent"], "gdrive", "{reply}");
    assert_eq!(promoted["target"], "f-2026", "{reply}");
    assert!(rig.paths("notes").contains(&"x.md".to_string()));
    assert!(rig
        .paths("gdrive")
        .iter()
        .all(|p| !p.starts_with("My Drive/Notes/2026/")));
    let entries: Vec<Value> = fixes(&rig)
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(entries.len(), 1, "{:?}", fixes(&rig));
    rig.d.close();
}

#[test]
fn adding_a_covered_folder_by_id_is_a_promote_too() {
    let rig = start();
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    let reply = rig.d.rpc(
        "source.add_drive",
        json!({"name": "notes", "folder": "f-2026"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["promoted"]["target"], "f-2026", "{reply}");
    assert!(rig.paths("notes").contains(&"x.md".to_string()));
    rig.d.close();
}

#[test]
fn a_folder_the_whole_drive_does_not_hold_is_a_plain_single_add() {
    let rig = start();
    rig.d.ok(
        "source.add_drive",
        json!({"name": "gdrive", "include_shared_with_me": false}),
    );
    rig.d.wait_active("gdrive");
    let reply = rig.d.rpc(
        "source.add_drive",
        json!({"name": "proj", "folder": "sw-proj"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(reply["result"].get("promoted").is_none(), "{reply}");
    assert_eq!(reply["result"]["files"], json!(1), "{reply}");
    assert!(roots(&rig).is_empty());
    rig.d.close();
}

#[test]
fn a_taken_name_is_refused_before_the_covered_add() {
    let rig = start();
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    let reply = rig.d.rpc(
        "source.add_drive",
        json!({"name": "gdrive", "folder": "Notes/2026"}),
    );
    assert_eq!(reason(&reply), Some("name_taken"), "{reply}");
    assert!(fixes(&rig).is_empty());
    rig.d.close();
}
