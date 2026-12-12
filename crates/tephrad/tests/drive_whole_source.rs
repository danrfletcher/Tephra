//! tephra-3 PR-7 (G5, E7, E13, GP3 listing half): `source.add_drive` with no
//! `folder` adds the WHOLE Drive as one source: `My Drive/`, every Shared
//! Drive under `Shared Drives/<drive>/` and everything shared with the
//! account under `Shared with me/`. Real registry and RPC server against the
//! fake Drive; the request log and the cache are read to prove what was
//! asked and what was stored.
#![allow(dead_code)]

mod remote_support;

use remote_support::{DriveDaemon, MemStore, QUIET};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::{DriveLimit, FakeDrive, MY_DRIVE_ROOT_ID};

const SOURCE_ERROR: i64 = -32011;
const INVALID_PARAMS: i64 = -32602;

/// A Drive with every kind of thing the whole-Drive listing must place:
/// My Drive (a folder, a shortcut, a trashed file, an empty folder, a file
/// that is also shared with the account), three Shared Drives (two called
/// "Team"), and what other people shared (a folder, two loose files with one
/// name, a file of a Shared Drive shared directly).
fn world(d: &FakeDrive) {
    // My Drive.
    d.add_folder("f-notes", "Notes", None);
    d.add_file(
        "m1",
        "Plan.md",
        "text/markdown",
        Some("f-notes"),
        b"# Plan\n",
    );
    d.add_native(
        "sc1",
        "Link to Team",
        "application/vnd.google-apps.shortcut",
        None,
    );
    d.add_file(
        "tr1",
        "Old.md",
        "text/markdown",
        Some("f-notes"),
        b"# Old\n",
    );
    d.trash_file("tr1");
    d.add_folder("f-empty", "Empty", None);
    d.add_file("both1", "Both.md", "text/markdown", None, b"# Both\n");
    // Shared Drives: two named "Team" (the earlier one is plain), one other.
    d.add_shared_drive("sd1", "Team");
    d.add_shared_drive("sd2", "Team");
    d.add_shared_drive("sd3", "Ops");
    d.set_shared_drive_created("sd1", "2024-01-01T00:00:00.000Z");
    d.set_shared_drive_created("sd2", "2024-02-01T00:00:00.000Z");
    d.set_shared_drive_created("sd3", "2024-03-01T00:00:00.000Z");
    d.add_folder("sd1-specs", "Specs", Some("sd1"));
    d.add_file(
        "sp1",
        "Spec.md",
        "text/markdown",
        Some("sd1-specs"),
        b"# Spec\n",
    );
    d.add_file("t2", "Two.md", "text/markdown", Some("sd2"), b"# Two\n");
    d.add_file("o1", "Run.md", "text/markdown", Some("sd3"), b"# Run\n");
    // Shared with the account: a folder, two loose files with one name.
    d.add_folder("sw-proj", "Proj", Some("elsewhere"));
    d.add_file("sw-a", "a.md", "text/markdown", Some("sw-proj"), b"# A\n");
    d.share_with_me("sw-proj");
    // Drive tells a person only the parents they can see: a folder another
    // user shared from their own My Drive comes back with none.
    d.hide_parents("sw-proj");
    d.add_folder("ext", "Owner's stuff", Some("elsewhere"));
    d.add_file(
        "sw-r1",
        "Report.md",
        "text/markdown",
        Some("ext"),
        b"# R1\n",
    );
    d.add_file(
        "sw-r2",
        "Report.md",
        "text/markdown",
        Some("ext"),
        b"# R2\n",
    );
    d.share_with_me("sw-r1");
    d.share_with_me("sw-r2");
    // Reachable by several paths: listed once, My Drive first, then a Shared
    // Drive, then Shared with me.
    d.share_with_me("both1");
    d.share_with_me("sp1");
}

fn code(reply: &Value) -> i64 {
    reply["error"]["code"].as_i64().unwrap_or(0)
}

fn reason(reply: &Value) -> Option<&str> {
    reply["error"]["data"]["reason"].as_str()
}

fn targets(rig: &DriveDaemon) -> Vec<String> {
    rig.drive
        .request_log()
        .all()
        .iter()
        .map(|r| format!("{} {}", r.method, r.target()))
        .collect()
}

/// Nothing of the source is stored.
fn nothing_stored(rig: &DriveDaemon, name: &str) {
    assert!(rig.d.source_row(name).is_none(), "a source row");
    let cache = Cache::open(&rig.d.cache_path).unwrap();
    assert!(cache.remote_source(name).unwrap().is_none());
    assert!(cache.remote_source_options(name).unwrap().is_none());
    assert!(cache.remote_items(name).unwrap().is_empty());
}

fn add_all(rig: &DriveDaemon, name: &str) -> Value {
    rig.d.ok("source.add_drive", json!({ "name": name }))
}

#[test]
fn every_switch_combination_lists_exactly_its_roots_and_stores_the_switches() {
    // (shared drives, shared with me, the roots that appear)
    let table: [(bool, bool, &[&str]); 4] = [
        (
            true,
            true,
            &["My Drive/", "Shared Drives/", "Shared with me/"],
        ),
        (true, false, &["My Drive/", "Shared Drives/"]),
        (false, true, &["My Drive/", "Shared with me/"]),
        (false, false, &["My Drive/"]),
    ];
    for (drives, with_me, roots) in table {
        let rig = DriveDaemon::start(world);
        let reply = rig.d.ok(
            "source.add_drive",
            json!({
                "name": "gdrive",
                "include_shared_drives": drives,
                "include_shared_with_me": with_me,
            }),
        );
        assert_eq!(reply["kind"], json!("drive"), "{reply}");
        assert_eq!(reply["folder"], json!("@drive"), "{reply}");

        // Every item is under exactly one of the three prefixes, and only
        // under the roots whose switch is on.
        let paths = rig.paths("gdrive");
        for path in &paths {
            let under: Vec<&&str> = roots.iter().filter(|r| path.starts_with(**r)).collect();
            assert_eq!(under.len(), 1, "{path} under {roots:?}");
        }
        for root in roots {
            assert!(
                paths.iter().any(|p| p.starts_with(root)),
                "nothing under {root}: {paths:?}"
            );
        }

        // The request log: no `/drives` call and no `sharedWithMe` query
        // when their switch is off.
        let log = targets(&rig);
        let asked_drives = log.iter().any(|t| t.contains("/drives"));
        let asked_shared = log.iter().any(|t| t.contains("sharedWithMe"));
        assert_eq!(asked_drives, drives, "{log:?}");
        assert_eq!(asked_shared, with_me, "{log:?}");

        // The options row holds the switches and the Google user id.
        let cache = Cache::open(&rig.d.cache_path).unwrap();
        let options = cache.remote_source_options("gdrive").unwrap().unwrap();
        assert_eq!(options.include_shared_drives, drives);
        assert_eq!(options.include_shared_with_me, with_me);
        assert_eq!(options.account.as_deref(), Some("perm-1"));
        assert_eq!(
            cache.remote_source("gdrive").unwrap().unwrap().target,
            "@drive"
        );
        rig.d.close();
    }
}

#[test]
fn the_switches_default_to_on() {
    let rig = DriveDaemon::start(world);
    add_all(&rig, "gdrive");
    let cache = Cache::open(&rig.d.cache_path).unwrap();
    let options = cache.remote_source_options("gdrive").unwrap().unwrap();
    assert!(options.include_shared_drives && options.include_shared_with_me);
}

#[test]
fn paths_precedence_dedupe_and_the_two_rules_of_names() {
    let rig = DriveDaemon::start(world);
    let reply = add_all(&rig, "gdrive");
    let paths = rig.paths("gdrive");
    assert_eq!(reply["files"], json!(paths.len()), "{reply}");
    assert_eq!(
        paths,
        vec![
            // My Drive: the shortcut by name only, the trashed file left out,
            // the empty folder adds nothing.
            "My Drive/Both.md",
            "My Drive/Link to Team",
            "My Drive/Notes/Plan.md",
            // Shared Drives: the later "Team" is "Team (2)"; a file shared
            // directly AND in a Shared Drive stays in the drive (E13).
            "Shared Drives/Ops/Run.md",
            "Shared Drives/Team (2)/Two.md",
            "Shared Drives/Team/Specs/Spec.md",
            // Shared with me: the folder, then two files of one name (E7).
            "Shared with me/Proj/a.md",
            "Shared with me/Report (2).md",
            "Shared with me/Report.md",
        ]
    );
    // A file reachable by several paths is listed once, by file id.
    let items = Cache::open(&rig.d.cache_path)
        .unwrap()
        .remote_items("gdrive")
        .unwrap();
    let mut ids: Vec<String> = items
        .iter()
        .map(|i| i.file_id.clone().unwrap_or_default())
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), items.len(), "an id listed twice");
}

#[test]
fn the_later_report_is_the_second_by_created_time_then_id() {
    let rig = DriveDaemon::start(world);
    rig.drive
        .set_created_time("sw-r1", "2025-05-01T00:00:00.000Z");
    rig.drive
        .set_created_time("sw-r2", "2025-04-01T00:00:00.000Z");
    add_all(&rig, "gdrive");
    let listing = rig.listing("gdrive");
    let paths: Vec<&str> = listing.iter().map(|(p, _)| p.as_str()).collect();
    assert!(paths.contains(&"Shared with me/Report.md"));
    assert!(paths.contains(&"Shared with me/Report (2).md"));
    let items = Cache::open(&rig.d.cache_path)
        .unwrap()
        .remote_items("gdrive")
        .unwrap();
    let id_at = |path: &str| {
        items
            .iter()
            .find(|i| i.path == path)
            .and_then(|i| i.file_id.clone())
            .unwrap()
    };
    assert_eq!(id_at("Shared with me/Report.md"), "sw-r2");
    assert_eq!(id_at("Shared with me/Report (2).md"), "sw-r1");
}

#[test]
fn the_start_token_is_asked_for_first_and_for_every_drive() {
    let rig = DriveDaemon::start(world);
    add_all(&rig, "gdrive");
    let log = targets(&rig);
    let token = log
        .iter()
        .position(|t| t.contains("startPageToken"))
        .expect("a start token request");
    assert!(
        log[token].contains("supportsAllDrives=true"),
        "{}",
        log[token]
    );
    let first_listing = log
        .iter()
        .position(|t| t.contains("/files") && !t.contains("alt=media"))
        .expect("a listing request");
    assert!(token < first_listing, "{log:?}");
    // The one token request, and the account is asked who it is before.
    assert_eq!(
        log.iter().filter(|t| t.contains("startPageToken")).count(),
        1
    );
    assert!(log[0].contains("/about"), "{log:?}");
}

#[test]
fn a_whole_listing_reads_no_content_writes_nothing_and_is_read_only() {
    let rig = DriveDaemon::start(world);
    // The listing is judged on its own: the background index (PR-8) is held
    // before its first read, so nothing but the listing has been asked.
    rig.drive.hold_content_after(0);
    add_all(&rig, "gdrive");
    let log = targets(&rig);
    assert!(log.iter().all(|t| t.starts_with("GET ")), "{log:?}");
    // The index's first read (held at the fake, but logged as it arrives) is
    // the only content request: the listing itself reads none.
    let content = log
        .iter()
        .filter(|t| t.contains("alt=media") || t.contains("/export"))
        .count();
    assert!(content <= 1, "{log:?}");
    let log: Vec<String> = log
        .into_iter()
        .filter(|t| !t.contains("alt=media") && !t.contains("/export"))
        .collect();
    // Nothing treats `@drive` as a folder id.
    assert!(log.iter().all(|t| !t.contains("@drive")), "{log:?}");
    // 0 bytes cached: nothing under the source's cache directory, and no
    // item holds content.
    let remote_dir = rig.d.data_dir.join("remote").join("gdrive");
    assert!(
        !remote_dir.exists() || remote_support::files_under(&remote_dir).is_empty(),
        "files under {remote_dir:?}"
    );
    let cache = Cache::open(&rig.d.cache_path).unwrap();
    assert_eq!(cache.remote_cache_bytes("gdrive").unwrap(), 0);
    // No token anywhere in the log.
    assert!(log.iter().all(|t| !t.to_lowercase().contains("bearer")));
}

#[test]
fn the_index_and_the_poller_start_for_a_whole_source_and_a_restart_resumes_it() {
    let rig = DriveDaemon::start(world);
    add_all(&rig, "gdrive");
    rig.d.wait_active("gdrive");
    // Nothing treats `@drive` as a folder id, and the source only reads.
    let log = targets(&rig);
    assert!(log.iter().all(|t| t.starts_with("GET ")), "{log:?}");
    assert!(log.iter().all(|t| !t.contains("@drive")), "{log:?}");
    // The poller's interval passes: it asks the one feed, and no folder.
    rig.drive.request_log().clear();
    rig.clock.advance(std::time::Duration::from_secs(3600));
    std::thread::sleep(QUIET);
    let after = targets(&rig);
    assert!(after.iter().any(|t| t.contains("/changes")), "{after:?}");
    assert!(after.iter().all(|t| !t.contains("@drive")), "{after:?}");
    // A restart on the same data resumes it, and the listing survives.
    let paths = rig.paths("gdrive");
    let rig = rig.restart();
    std::thread::sleep(QUIET);
    assert_eq!(rig.paths("gdrive"), paths);
    assert!(rig
        .drive
        .request_log()
        .all()
        .iter()
        .all(|r| !r.target().contains("@drive")));
    assert!(rig.d.source_row("gdrive").is_some());
}

#[test]
fn a_single_folder_of_a_shared_drive_or_shared_with_me_is_added_with_relative_paths() {
    let rig = DriveDaemon::start(world);
    let reply = rig.add("team", "sd1-specs");
    assert_eq!(reply["folder"], json!("sd1-specs"), "{reply}");
    assert_eq!(rig.paths("team"), vec!["Spec.md"]);
    let reply = rig.add("proj", "sw-proj");
    assert_eq!(reply["files"], json!(1), "{reply}");
    assert_eq!(rig.paths("proj"), vec!["a.md"]);
    // The root of a Shared Drive is a folder that can be added.
    rig.add("ops", "sd3");
    assert_eq!(rig.paths("ops"), vec!["Run.md"]);
    // Their text is read: after the index, nothing is marked not found.
    for name in ["team", "proj", "ops"] {
        rig.d.wait_active(name);
        let items = Cache::open_read_only(&rig.d.cache_path)
            .unwrap()
            .remote_items(name)
            .unwrap();
        assert!(
            items.iter().all(|r| r.reason.is_none()),
            "{name}: {items:?}"
        );
    }
}

#[test]
fn a_single_my_drive_folder_sends_no_wide_request() {
    // F5: the same requests as before: no supportsAllDrives, corpora or /drives.
    let rig = DriveDaemon::start(world);
    rig.add("notes", "Notes");
    assert_eq!(rig.paths("notes"), vec!["Plan.md"]);
    for target in targets(&rig) {
        for banned in [
            "supportsAllDrives",
            "corpora",
            "/drives",
            "driveId",
            "sharedWithMe",
        ] {
            assert!(!target.contains(banned), "{banned} in {target}");
        }
    }
}

#[test]
fn unsafe_shared_drive_names_get_a_safe_segment_inside_shared_drives() {
    let rig = DriveDaemon::start(|d| {
        d.add_shared_drive("u1", "a/b");
        d.add_shared_drive("u2", "..");
        d.add_shared_drive("u3", "ctl\u{7}name");
        d.add_shared_drive("u4", &"x".repeat(300));
        for (i, id) in ["u1", "u2", "u3", "u4"].into_iter().enumerate() {
            d.add_file(
                &format!("uf{i}"),
                "in.md",
                "text/markdown",
                Some(id),
                b"# x\n",
            );
        }
    });
    add_all(&rig, "gdrive");
    let paths = rig.paths("gdrive");
    assert_eq!(paths.len(), 4, "{paths:?}");
    for path in &paths {
        let rest = path.strip_prefix("Shared Drives/").expect(path);
        let segments: Vec<&str> = rest.split('/').collect();
        assert_eq!(segments.len(), 2, "{path}");
        assert_eq!(segments[1], "in.md");
        assert!(!segments[0].is_empty() && segments[0] != "..", "{path}");
        assert!(!path.chars().any(|c| c.is_control()), "{path:?}");
        assert!(segments[0].len() <= 255, "{path}");
    }
}

#[test]
fn more_than_a_hundred_shared_drives_and_more_than_one_page_of_shared_with_me_are_all_listed() {
    let rig = DriveDaemon::start(|d| {
        for i in 0..130 {
            let id = format!("sd{i:03}");
            d.add_shared_drive(&id, &format!("Drive {i:03}"));
            d.add_file(
                &format!("f{i:03}"),
                "x.md",
                "text/markdown",
                Some(&id),
                b"# x\n",
            );
        }
        d.add_folder("ext", "ext", Some("elsewhere"));
        for i in 0..25 {
            let id = format!("sw{i:02}");
            d.add_file(
                &id,
                &format!("shared-{i:02}.md"),
                "text/markdown",
                Some("ext"),
                b"# s\n",
            );
            d.share_with_me(&id);
        }
        d.set_page_size(7);
    });
    let reply = add_all(&rig, "gdrive");
    assert_eq!(reply["files"], json!(155), "{reply}");
    let paths = rig.paths("gdrive");
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.starts_with("Shared Drives/"))
            .count(),
        130
    );
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.starts_with("Shared with me/"))
            .count(),
        25
    );
}

#[test]
fn a_folder_cycle_ends_and_an_empty_drive_adds_cleanly() {
    let rig = DriveDaemon::start(|d| {
        d.add_folder("a", "A", None);
        d.add_folder("b", "B", Some("a"));
        d.add_parent("a", "b");
        d.add_file("c1", "c.md", "text/markdown", Some("b"), b"# c\n");
        d.add_shared_drive("empty", "Empty");
    });
    let reply = add_all(&rig, "gdrive");
    assert_eq!(reply["files"], json!(1), "{reply}");
    assert_eq!(rig.paths("gdrive"), vec!["My Drive/A/B/c.md"]);
    let empty = DriveDaemon::start(|_| {});
    let reply = add_all(&empty, "gdrive");
    assert_eq!(reply["files"], json!(0), "{reply}");
    assert!(empty.d.source_row("gdrive").is_some());
}

#[test]
fn an_explicit_whole_root_folder_is_refused_with_a_message_to_omit_it() {
    let rig = DriveDaemon::start(world);
    for folder in ["root", "/", "  /  "] {
        let reply = rig.add_raw("gdrive", folder);
        assert_eq!(code(&reply), SOURCE_ERROR, "{folder:?}: {reply}");
        assert_eq!(reason(&reply), Some("whole_drive"), "{folder:?}: {reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("omit"), "{message}");
    }
    nothing_stored(&rig, "gdrive");
}

#[test]
fn the_my_drive_root_is_refused_by_its_id_and_a_shared_folder_with_no_parents_is_not() {
    let rig = DriveDaemon::start(world);
    // The root of My Drive by the id `files/root` resolves to.
    let reply = rig.add_raw("gdrive", MY_DRIVE_ROOT_ID);
    assert_eq!(code(&reply), SOURCE_ERROR, "{reply}");
    assert_eq!(reason(&reply), Some("whole_drive"), "{reply}");
    nothing_stored(&rig, "gdrive");

    // `sw-proj` has no parents and no driveId (see `world`) and is not the
    // root: somebody shared it from their own My Drive. It is added, with
    // its paths relative to it. The whole listing holds the same folder, and
    // the whole add takes the single source in as a child (PR-12), so the
    // folder is in `proj` only and its rows are as they were.
    let reply = rig.add_active("proj", "sw-proj");
    assert_eq!(reply["status"], json!("active"), "{reply}");
    assert_eq!(rig.paths("proj"), vec!["a.md"]);
    add_all(&rig, "gdrive");
    assert_eq!(rig.paths("proj"), vec!["a.md"]);
    assert!(!rig
        .paths("gdrive")
        .contains(&"Shared with me/Proj/a.md".to_string()));
    let cache = tephra_cache::Cache::open_read_only(&rig.d.cache_path).unwrap();
    let roots = cache.remote_promoted_roots().unwrap();
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert_eq!(roots[0].source, "proj");
    assert_eq!(roots[0].drive_folder_id.as_deref(), Some("sw-proj"));
}

#[test]
fn switches_turned_off_with_a_folder_are_invalid_params() {
    let rig = DriveDaemon::start(world);
    for key in ["include_shared_drives", "include_shared_with_me"] {
        let reply = rig.d.rpc(
            "source.add_drive",
            json!({"name": "gdrive", "folder": "Notes", key: false}),
        );
        assert_eq!(code(&reply), INVALID_PARAMS, "{key}: {reply}");
    }
    nothing_stored(&rig, "gdrive");
    assert_eq!(rig.drive.request_log().count(), 0);
}

#[test]
fn no_sign_in_is_auth_required_and_a_taken_name_is_name_taken_before_any_listing() {
    // Signed out: no request at all.
    let out = DriveDaemon::start_with(MemStore::signed_out(), world);
    let reply = out.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert_eq!(code(&reply), SOURCE_ERROR, "{reply}");
    assert_eq!(reason(&reply), Some("auth_required"), "{reply}");
    assert_eq!(out.drive.request_log().count(), 0);
    nothing_stored(&out, "gdrive");

    // A taken name (in any case): no listing request after the refusal.
    let rig = DriveDaemon::start(world);
    // Active first: the index job of the first source reads its files in the
    // background, and those reads must not land after the count is taken.
    rig.add_active("gdrive", "Notes");
    let before = rig.drive.request_log().count();
    for name in ["gdrive", "GDrive"] {
        let reply = rig.d.rpc("source.add_drive", json!({ "name": name }));
        assert_eq!(reason(&reply), Some("name_taken"), "{reply}");
    }
    assert_eq!(rig.drive.request_log().count(), before);
    assert_eq!(rig.paths("gdrive"), vec!["Plan.md"]);
}

/// How many requests a clean whole-Drive add makes on the `world`.
fn clean_request_count() -> usize {
    let rig = DriveDaemon::start(world);
    // Only the listing: the background index reads after the add returns.
    rig.drive.hold_content_after(0);
    add_all(&rig, "gdrive");
    // The first held read is logged as it arrives: it is not the listing.
    targets(&rig)
        .iter()
        .filter(|t| !t.contains("alt=media") && !t.contains("/export"))
        .count()
}

#[test]
fn a_rate_limit_or_a_rejected_token_at_any_step_leaves_no_trace() {
    let steps = clean_request_count();
    assert!(steps > 8, "{steps}");
    for step in 0..steps {
        for limited in [true, false] {
            let rig = DriveDaemon::start(world);
            rig.drive.hold_content_after(0);
            let mut watcher = rig.d.connect();
            if limited {
                rig.drive
                    .rate_limit_after(step, DriveLimit::Status429 { retry_after: true });
            } else {
                rig.drive.fail_after(step, 401);
            }
            let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
            // The window of the limit passes on the fake clock.
            rig.clock.advance(std::time::Duration::from_secs(3600));
            let want = if limited {
                "rate_limited"
            } else {
                "auth_required"
            };
            assert_eq!(code(&reply), SOURCE_ERROR, "step {step}: {reply}");
            assert_eq!(reason(&reply), Some(want), "step {step}: {reply}");
            nothing_stored(&rig, "gdrive");
            assert!(
                watcher
                    .next_sources_changed(std::time::Duration::from_millis(50))
                    .is_none(),
                "an event at step {step}"
            );
            // The same call works once the fault is past (the name is free).
            rig.sign_in_again("another-token");
            let again = rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
            assert_eq!(again["kind"], json!("drive"), "step {step}");
            rig.d.close();
        }
    }
}

#[test]
fn a_network_failure_refuses_the_add_and_leaves_no_trace() {
    let rig = DriveDaemon::start_gated(world);
    rig.network_down();
    let mut watcher = rig.d.connect();
    let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
    assert_eq!(code(&reply), SOURCE_ERROR, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("could not reach"), "{message}");
    nothing_stored(&rig, "gdrive");
    assert!(watcher.next_sources_changed(QUIET).is_none(), "no event");
    // A server error in the middle of a listing is a refusal as well.
    rig.network_up();
    for step in [2usize, 4, 6] {
        rig.drive.fail_after(step, 503);
        let reply = rig.d.rpc("source.add_drive", json!({"name": "gdrive"}));
        assert!(reply.get("error").is_some(), "step {step}: {reply}");
        nothing_stored(&rig, "gdrive");
    }
}

#[test]
fn a_whole_drive_add_announces_the_source_once() {
    let rig = DriveDaemon::start(world);
    let mut watcher = rig.d.connect();
    add_all(&rig, "gdrive");
    let event = watcher
        .next_sources_changed(remote_support::WAIT)
        .expect("an event");
    assert!(event.to_string().contains("gdrive"), "{event}");
    assert!(watcher.next_sources_changed(QUIET).is_none(), "one event");
}

#[test]
fn no_token_appears_in_a_reply_or_the_request_log() {
    let rig = DriveDaemon::start(world);
    let reply = add_all(&rig, "gdrive");
    let bad = rig
        .d
        .rpc("source.add_drive", json!({"name": "x", "folder": "root"}));
    for text in [reply.to_string(), bad.to_string(), targets(&rig).join("\n")] {
        assert!(!text.contains(remote_support::TOKEN), "token in {text}");
    }
}
