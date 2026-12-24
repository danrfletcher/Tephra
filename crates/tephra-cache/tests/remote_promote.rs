//! `Cache::begin_remote_promote` (PR-9): the one transaction that makes a repo
//! of a whole-account GitHub source, or a folder of a whole-Drive source, a
//! source of its own.

mod common;

use tephra_cache::{
    Cache, CacheError, LocalCloneRow, NewFixLog, NewPendingFix, NewRemoteItem, NewRemotePromote,
    NewRemoteSource, NewRemoteUnpromote, RemotePromoteError, RemotePromoteStep,
    RemoteSourceOptions, RemoteUnpromoteError, SourceStatus,
};

fn log() -> NewFixLog {
    NewFixLog {
        created_at: 10,
        kind: "promote".into(),
        status: "partial".into(),
        old_source: Some("gh".into()),
        old_path: Some("acme/notes".into()),
        new_source: Some("notes".into()),
        new_path: Some("".into()),
        files_changed: 0,
        detail_json: None,
    }
}

fn pending() -> NewPendingFix {
    NewPendingFix {
        source: "gh".into(),
        file_path: "acme/other/a.md".into(),
        old_source: Some("gh".into()),
        old_path: Some("acme/notes/x.md".into()),
        new_source: Some("notes".into()),
        new_path: Some("x.md".into()),
    }
}

fn item(path: &'static str) -> NewRemoteItem<'static> {
    NewRemoteItem {
        path,
        kind: "prose",
        sha: "abc",
        size: Some(3),
        file_id: None,
        revision: None,
    }
}

/// A whole-account GitHub source `gh` with two repos, a pin, a copy stamp and
/// a copy revision under the repo that is promoted, and one file outside it.
fn seeded(cache: &Cache) -> i64 {
    let repo = |name: &str| tephra_cache::AccountRepoRow {
        owner: "acme".into(),
        repo: name.into(),
        default_branch: Some("trunk".into()),
        head_sha: Some(format!("head-{name}")),
        pushed_at: None,
        can_push: true,
        archived: false,
        fork: false,
    };
    let items = [
        item("acme/notes/x.md"),
        item("acme/notes/sub/y.md"),
        item("acme/notes-old/z.md"),
        item("acme/other/a.md"),
    ];
    let id = cache
        .add_whole_github_source(
            &NewRemoteSource {
                name: "gh",
                kind: "github",
                target: "@account",
                branch: None,
                cursor: "tok",
                now: 1,
            },
            &RemoteSourceOptions {
                account: Some("me".into()),
                include_orgs: true,
                include_forks: true,
                include_shared_drives: true,
                include_shared_with_me: true,
                subpath: None,
            },
            &items,
            &[repo("notes"), repo("other")],
            u64::MAX,
        )
        .expect("add whole github");
    cache
        .add_remote_pin("gh", "acme/notes/sub", true, 5)
        .unwrap();
    cache
        .add_remote_pin("gh", "acme/other/a.md", false, 5)
        .unwrap();
    cache
        .connection()
        .execute_batch(
            "INSERT INTO remote_copy_stamps VALUES ('gh','acme/notes/x.md','h1'); \
             INSERT INTO remote_copy_stamps VALUES ('gh','acme/other/a.md','h2'); \
             INSERT INTO remote_copy_revisions VALUES ('gh','acme/notes/x.md','r1'); \
             INSERT INTO remote_clone_state VALUES ('gh','tip1',2,1);",
        )
        .unwrap();
    id
}

fn promote_args<'a>(
    log: &'a NewFixLog,
    pending: &'a [NewPendingFix],
    fail_after: Option<RemotePromoteStep>,
) -> NewRemotePromote<'a> {
    NewRemotePromote {
        parent: "gh",
        name: "notes",
        prefix: "acme/notes",
        target: "acme/notes",
        drive_folder_id: None,
        shared_drive: None,
        created_at: 20,
        log,
        pending,
        fail_after,
    }
}

fn count(cache: &Cache, sql: &str) -> i64 {
    cache.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn github_repo_moves_everything_in_one_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let parent_id = seeded(&cache);
    let (l, p) = (log(), [pending()]);
    let done = cache
        .begin_remote_promote(&promote_args(&l, &p, None))
        .expect("promote");
    assert!(!done.already);
    assert_eq!(
        (
            done.items_moved,
            done.units_moved,
            done.pins_moved,
            done.stamps_moved,
            done.revisions_moved
        ),
        (2, 2, 1, 1, 1)
    );
    assert_eq!(done.cursor.as_deref(), Some("head-notes"));

    // Items: relative paths, the sibling prefix stays.
    let mut paths: Vec<_> = cache
        .remote_items("notes")
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    paths.sort();
    assert_eq!(paths, ["sub/y.md", "x.md"]);
    let left: Vec<_> = cache
        .remote_items("gh")
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(left.len(), 2);
    assert!(left.contains(&"acme/notes-old/z.md".to_string()));

    // Units keep their rows (and ids), re-owned and re-pathed.
    let child = cache.get_source("notes").unwrap().unwrap();
    assert_ne!(child.id, parent_id);
    assert_eq!(
        count(
            &cache,
            &format!("SELECT COUNT(*) FROM units WHERE source_id = {} AND rel_path IN ('x.md','sub/y.md')", child.id)
        ),
        2
    );
    assert_eq!(
        count(
            &cache,
            &format!("SELECT COUNT(*) FROM units WHERE source_id = {parent_id}")
        ),
        2
    );

    // Pins, copy stamps, copy revisions.
    let pins = cache.remote_pins("notes").unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!((pins[0].path.as_str(), pins[0].is_folder), ("sub", true));
    assert_eq!(cache.remote_pins("gh").unwrap().len(), 1);
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_copy_stamps WHERE source='notes' AND path='x.md'"
        ),
        1
    );
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_copy_revisions WHERE source='notes' AND path='x.md'"
        ),
        1
    );
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_copy_stamps WHERE source='gh'"
        ),
        1
    );

    // Source rows, clone state, cursor, promoted root.
    let row = cache.remote_source("notes").unwrap().unwrap();
    assert_eq!(row.target, "acme/notes");
    assert_eq!(row.branch.as_deref(), Some("trunk"));
    assert_eq!(
        count(
            &cache,
            "SELECT behind FROM remote_clone_state WHERE source='notes'"
        ),
        2
    );
    let cur = cache.remote_cursor("notes").unwrap().unwrap();
    assert_eq!(cur.cursor.as_deref(), Some("head-notes"));
    assert!(cur.index_complete);
    let root = cache.remote_promoted_root("notes").unwrap().unwrap();
    assert_eq!(
        (
            root.parent_source.as_str(),
            root.prefix.as_str(),
            root.drive_folder_id
        ),
        ("gh", "acme/notes", None)
    );
    assert_eq!(cache.remote_promoted_roots_of("gh").unwrap().len(), 1);

    // The repo left the parent's list; the log entry and its work list exist.
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_account_repos WHERE source='gh'"
        ),
        1
    );
    let entry = cache.get_fix_log(done.fix_id.unwrap()).unwrap().unwrap();
    assert_eq!(entry.kind, "promote");
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM pending_fixes"), 1);
}

#[test]
fn a_failure_at_any_step_changes_nothing() {
    for step in [
        RemotePromoteStep::Items,
        RemotePromoteStep::Units,
        RemotePromoteStep::Bookkeeping,
        RemotePromoteStep::Cursor,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cache = common::open_temp_cache(&dir);
        seeded(&cache);
        let before: Vec<i64> = [
            "SELECT COUNT(*) FROM sources",
            "SELECT COUNT(*) FROM remote_sources",
            "SELECT COUNT(*) FROM remote_items WHERE source='gh'",
            "SELECT COUNT(*) FROM units WHERE rel_path LIKE 'acme/notes/%'",
            "SELECT COUNT(*) FROM remote_pins WHERE source='gh'",
            "SELECT COUNT(*) FROM remote_account_repos",
            "SELECT COUNT(*) FROM remote_cursors",
            "SELECT COUNT(*) FROM remote_promoted_roots",
            "SELECT COUNT(*) FROM fix_log",
        ]
        .iter()
        .map(|q| count(&cache, q))
        .collect();
        let (l, p) = (log(), [pending()]);
        let err = cache
            .begin_remote_promote(&promote_args(&l, &p, Some(step)))
            .unwrap_err();
        assert!(
            matches!(err, RemotePromoteError::Cache(CacheError::FaultInjected)),
            "{step:?}: {err}"
        );
        let after: Vec<i64> = [
            "SELECT COUNT(*) FROM sources",
            "SELECT COUNT(*) FROM remote_sources",
            "SELECT COUNT(*) FROM remote_items WHERE source='gh'",
            "SELECT COUNT(*) FROM units WHERE rel_path LIKE 'acme/notes/%'",
            "SELECT COUNT(*) FROM remote_pins WHERE source='gh'",
            "SELECT COUNT(*) FROM remote_account_repos",
            "SELECT COUNT(*) FROM remote_cursors",
            "SELECT COUNT(*) FROM remote_promoted_roots",
            "SELECT COUNT(*) FROM fix_log",
        ]
        .iter()
        .map(|q| count(&cache, q))
        .collect();
        assert_eq!(before, after, "{step:?} left rows behind");
    }
}

#[test]
fn a_second_call_finds_it_made_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let (l, p) = (log(), [pending()]);
    let first = cache
        .begin_remote_promote(&promote_args(&l, &p, None))
        .unwrap();
    let again = cache
        .begin_remote_promote(&promote_args(&l, &p, None))
        .unwrap();
    assert!(again.already);
    assert_eq!(again.source_id, first.source_id);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM fix_log"), 1);
}

#[test]
fn refusals_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let (l, p) = (log(), [pending()]);

    // Name taken (a local source).
    cache
        .register_source("notes", "/somewhere", SourceStatus::Active)
        .unwrap();
    assert!(matches!(
        cache.begin_remote_promote(&promote_args(&l, &p, None)),
        Err(RemotePromoteError::NameTaken(_))
    ));
    // Not a repo of the account.
    let mut args = promote_args(&l, &p, None);
    args.name = "ghost";
    args.prefix = "acme/ghost";
    assert!(matches!(
        cache.begin_remote_promote(&args),
        Err(RemotePromoteError::NoSuchRepo(_))
    ));
    // No such parent.
    let mut args = promote_args(&l, &p, None);
    args.name = "n2";
    args.parent = "nope";
    assert!(matches!(
        cache.begin_remote_promote(&args),
        Err(RemotePromoteError::NoParent(_))
    ));
    // Queued uploads under the prefix.
    cache
        .connection()
        .execute(
            "INSERT INTO upload_queue (source, path, base_revision, created_at) \
             VALUES ('gh','acme/other/a.md',NULL,1)",
            [],
        )
        .unwrap();
    let mut args = promote_args(&l, &p, None);
    args.name = "other";
    args.prefix = "acme/other";
    args.target = "acme/other";
    assert!(matches!(
        cache.begin_remote_promote(&args),
        Err(RemotePromoteError::QueuedUploads { count: 1 })
    ));
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM remote_promoted_roots"),
        0
    );
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM remote_account_repos"),
        2
    );
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM remote_sources"), 1);
}

#[test]
fn a_root_taken_or_covering_a_child_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    // A whole-Drive-like parent made by hand: only the rows this test needs.
    cache
        .register_source("gd", "remote:drive:gd", SourceStatus::Active)
        .unwrap();
    cache
        .connection()
        .execute_batch(
            "INSERT INTO remote_sources (name, kind, target, created_at) \
             VALUES ('gd','drive','@drive',1); \
             INSERT INTO remote_cursors (source, cursor, index_complete) VALUES ('gd','feed9',1); \
             INSERT INTO remote_items (source, path, kind, file_id) \
             VALUES ('gd','My Drive/Notes/2026/x.md','prose','f1'); \
             INSERT INTO remote_items (source, path, kind, file_id) \
             VALUES ('gd','My Drive/Notes/a.md','prose','f2');",
        )
        .unwrap();
    let l = log();
    let drive = |name: &'static str, prefix: &'static str, id: &'static str| NewRemotePromote {
        parent: "gd",
        name,
        prefix,
        target: id,
        drive_folder_id: Some(id),
        shared_drive: None,
        created_at: 20,
        log: &l,
        pending: &[],
        fail_after: None,
    };
    let done = cache
        .begin_remote_promote(&drive("y2026", "My Drive/Notes/2026", "fold-2026"))
        .unwrap();
    assert_eq!(done.items_moved, 1);
    assert_eq!(done.cursor.as_deref(), Some("feed9"));
    let root = cache.remote_promoted_root("y2026").unwrap().unwrap();
    assert_eq!(root.drive_folder_id.as_deref(), Some("fold-2026"));
    assert_eq!(cache.remote_items("y2026").unwrap()[0].path, "x.md");
    assert_eq!(
        cache.remote_source("y2026").unwrap().unwrap().target,
        "fold-2026"
    );

    // The same folder under another name, found by id although renamed.
    assert!(matches!(
        cache.begin_remote_promote(&drive("again", "My Drive/Renamed", "fold-2026")),
        Err(RemotePromoteError::AlreadyPromoted { .. })
    ));
    // A folder that holds a child (E4).
    assert!(matches!(
        cache.begin_remote_promote(&drive("notes", "My Drive/Notes", "fold-notes")),
        Err(RemotePromoteError::CoversChild { .. })
    ));
}

#[test]
fn simulation_shows_the_result_and_leaves_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let (l, p) = (log(), [pending()]);
    let seen = cache
        .simulate_remote_promote(&promote_args(&l, &p, None), |c| {
            c.remote_items("notes").unwrap().len()
        })
        .unwrap();
    assert_eq!(seen, 2);
    assert!(cache.get_source("notes").unwrap().is_none());
    assert_eq!(cache.remote_items("gh").unwrap().len(), 4);
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM remote_promoted_roots"),
        0
    );
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM remote_account_repos"),
        2
    );
}

#[test]
fn a_folder_pin_above_the_root_still_keeps_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    cache.add_remote_pin("gh", "acme", true, 7).unwrap();
    let (l, p) = (log(), [pending()]);
    cache
        .begin_remote_promote(&promote_args(&l, &p, None))
        .unwrap();
    let pins = cache.remote_pins("notes").unwrap();
    assert!(pins.iter().any(|p| p.path.is_empty() && p.is_folder));
    // The parent keeps the one above.
    assert!(cache
        .remote_pins("gh")
        .unwrap()
        .iter()
        .any(|p| p.path == "acme"));
}

fn folder_args<'a>(
    log: &'a NewFixLog,
    pending: &'a [NewPendingFix],
    fail_after: Option<RemotePromoteStep>,
) -> NewRemotePromote<'a> {
    NewRemotePromote {
        prefix: "acme/notes/sub",
        ..promote_args(log, pending, fail_after)
    }
}

/// PR-10 (G7): a folder of a repo. The child is a source of the whole repo
/// (its default branch) limited to the folder; the paths lose the folder; the
/// repo stays the parent's, and so does the rest of it; there is no clone state.
#[test]
fn a_folder_of_a_repo_moves_with_the_folder_off_its_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let (l, p) = (log(), [pending()]);
    let done = cache
        .begin_remote_promote(&folder_args(&l, &p, None))
        .expect("promote a folder");
    assert_eq!(done.items_moved, 1);
    assert_eq!(done.cursor.as_deref(), Some("head-notes"));

    let row = cache.remote_source("notes").unwrap().unwrap();
    assert_eq!(
        (
            row.kind.as_str(),
            row.target.as_str(),
            row.branch.as_deref()
        ),
        ("github", "acme/notes", Some("trunk"))
    );
    assert_eq!(row.subpath.as_deref(), Some("sub"));
    assert_eq!(
        cache
            .remote_items("notes")
            .unwrap()
            .into_iter()
            .map(|i| i.path)
            .collect::<Vec<_>>(),
        ["y.md"]
    );
    // The rest of the repo, and the sibling that starts like the folder, stay.
    let mut left: Vec<_> = cache
        .remote_items("gh")
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["acme/notes-old/z.md", "acme/notes/x.md", "acme/other/a.md"]
    );
    // The repo is still in the parent's list; the folder is a root of it.
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_account_repos WHERE source='gh'"
        ),
        2
    );
    let root = cache.remote_promoted_root("notes").unwrap().unwrap();
    assert_eq!(
        (
            root.parent_source.as_str(),
            root.prefix.as_str(),
            root.drive_folder_id
        ),
        ("gh", "acme/notes/sub", None)
    );
    assert_eq!(
        cache
            .remote_promoted_folders("gh", "Acme", "Notes")
            .unwrap(),
        ["acme/notes/sub"]
    );
    assert!(cache
        .remote_promoted_folders("gh", "acme", "other")
        .unwrap()
        .is_empty());
    // No clone state for the child; the parent's is as it was.
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_clone_state WHERE source='notes'"
        ),
        0
    );
    assert_eq!(
        count(
            &cache,
            "SELECT COUNT(*) FROM remote_clone_state WHERE source='gh'"
        ),
        1
    );
    // The folder pin moved with its path made relative to the folder root.
    assert_eq!(cache.remote_pins("notes").unwrap().len(), 1);
}

#[test]
fn a_failure_at_any_step_of_a_folder_promote_changes_nothing() {
    for step in [
        RemotePromoteStep::Items,
        RemotePromoteStep::Units,
        RemotePromoteStep::Bookkeeping,
        RemotePromoteStep::Cursor,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cache = common::open_temp_cache(&dir);
        seeded(&cache);
        let queries = [
            "SELECT COUNT(*) FROM sources",
            "SELECT COUNT(*) FROM remote_sources",
            "SELECT COUNT(*) FROM remote_source_options",
            "SELECT COUNT(*) FROM remote_items WHERE source='gh'",
            "SELECT COUNT(*) FROM units WHERE rel_path LIKE 'acme/notes/%'",
            "SELECT COUNT(*) FROM remote_pins WHERE source='gh'",
            "SELECT COUNT(*) FROM remote_account_repos",
            "SELECT COUNT(*) FROM remote_cursors",
            "SELECT COUNT(*) FROM remote_promoted_roots",
            "SELECT COUNT(*) FROM remote_clone_state",
            "SELECT COUNT(*) FROM fix_log",
        ];
        let before: Vec<i64> = queries.iter().map(|q| count(&cache, q)).collect();
        let (l, p) = (log(), [pending()]);
        let err = cache
            .begin_remote_promote(&folder_args(&l, &p, Some(step)))
            .unwrap_err();
        assert!(
            matches!(err, RemotePromoteError::Cache(CacheError::FaultInjected)),
            "{step:?}: {err}"
        );
        let after: Vec<i64> = queries.iter().map(|q| count(&cache, q)).collect();
        assert_eq!(before, after, "{step:?} left rows behind");
        assert!(cache.remote_source("notes").unwrap().is_none());
    }
}

/// A folder the parent has no item in is refused, and so is a repo it does
/// not list; nothing is written.
#[test]
fn a_folder_with_no_item_or_no_repo_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let (l, p) = (log(), [pending()]);
    for prefix in ["acme/notes/su", "acme/notes/none", "acme/missing/sub"] {
        let err = cache
            .begin_remote_promote(&NewRemotePromote {
                prefix,
                ..promote_args(&l, &p, None)
            })
            .unwrap_err();
        assert!(
            matches!(
                err,
                RemotePromoteError::NoSuchFolder(_) | RemotePromoteError::NoSuchRepo(_)
            ),
            "{prefix}: {err}"
        );
    }
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM remote_promoted_roots"),
        0
    );
    assert!(cache.remote_source("notes").unwrap().is_none());
}

/// A registered local source with a clone of `acme/notes` in it.
fn clone_notes(cache: &Cache) {
    cache
        .register_source("dev", "/nowhere/dev", SourceStatus::Active)
        .unwrap();
    cache
        .insert_local_clone(&LocalCloneRow {
            source: "dev".into(),
            rel_path: "notes".into(),
            owner: "acme".into(),
            repo: "notes".into(),
            is_worktree: false,
        })
        .unwrap();
}

const WRITTEN: &str = "SELECT (SELECT COUNT(*) FROM fix_log) * 1000000 \
     + (SELECT COUNT(*) FROM pending_fixes) * 10000 \
     + (SELECT COUNT(*) FROM remote_account_repos) * 100 \
     + (SELECT COUNT(*) FROM remote_promoted_roots)";

#[test]
fn a_repo_with_a_local_clone_is_not_promoted() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    clone_notes(&cache);
    let (l, p) = (log(), [pending()]);
    let args = promote_args(&l, &p, None);
    let before = count(&cache, WRITTEN);

    let real = cache.begin_remote_promote(&args).map(|_| ());
    let simulated = cache.simulate_remote_promote(&args, |_| ());
    for refused in [real, simulated] {
        assert!(
            matches!(&refused, Err(RemotePromoteError::SkippedLocalPrimary(r)) if r == "acme/notes"),
            "{refused:?}"
        );
    }
    assert_eq!(count(&cache, WRITTEN), before);
    assert_eq!(cache.remote_account_repos("gh").unwrap().len(), 2);
    assert!(cache.get_source("notes").unwrap().is_none());
}

#[test]
fn a_promote_already_made_still_answers_already_once_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let l = log();
    let args = promote_args(&l, &[], None);
    cache.begin_remote_promote(&args).unwrap();
    clone_notes(&cache);
    assert!(cache.begin_remote_promote(&args).unwrap().already);
}

#[test]
fn a_child_of_a_repo_with_a_local_clone_is_not_folded_back() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seeded(&cache);
    let l = log();
    cache
        .begin_remote_promote(&promote_args(&l, &[], None))
        .unwrap();
    clone_notes(&cache);
    let (l, p) = (log(), [pending()]);
    let args = NewRemoteUnpromote {
        name: "notes",
        parent: "gh",
        prefix: "acme/notes",
        listing: None,
        created_at: 30,
        log: &l,
        pending: &p,
        copies_left_behind: false,
        fail_after: None,
    };
    let before = count(&cache, WRITTEN);

    let real = cache.begin_remote_unpromote(&args).map(|_| ());
    let simulated = cache.simulate_remote_unpromote(&args, |_| ());
    for refused in [real, simulated] {
        assert!(
            matches!(&refused, Err(RemoteUnpromoteError::SkippedLocalPrimary(r)) if r == "acme/notes"),
            "{refused:?}"
        );
    }
    assert_eq!(count(&cache, WRITTEN), before);
    assert!(cache.get_source("notes").unwrap().is_some());
    assert_eq!(cache.remote_items("notes").unwrap().len(), 2);
}
