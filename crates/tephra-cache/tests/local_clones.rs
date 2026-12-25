//! The `local_clones` table and its lookups. Real SQLite with the real
//! schema in a tempdir; no folder a row names is ever read.

mod common;

use tephra_cache::{
    AccountRepoRow, Cache, CacheError, FaultInjector, LocalCloneRow, NewFixLog, NewSourceRename,
    SourceRenamed, SourceStatus, CURRENT_SCHEMA_VERSION, REMOTE_SOURCE_TABLES,
};

fn row(source: &str, rel_path: &str, owner: &str, repo: &str, is_worktree: bool) -> LocalCloneRow {
    LocalCloneRow {
        source: source.to_string(),
        rel_path: rel_path.to_string(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        is_worktree,
    }
}

fn register(cache: &Cache, name: &str, path: &str) {
    cache
        .register_source(name, path, SourceStatus::Active)
        .unwrap();
}

fn primary(cache: &Cache) -> Option<(String, String)> {
    cache
        .primary_of("o", "r")
        .unwrap()
        .map(|c| (c.source, c.rel_path))
}

fn at(source: &str, rel_path: &str) -> Option<(String, String)> {
    Some((source.to_string(), rel_path.to_string()))
}

#[test]
fn the_table_has_its_columns_a_compound_primary_key_and_no_foreign_key() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let columns: Vec<(String, i64)> = cache
        .connection()
        .prepare("SELECT name, pk FROM pragma_table_info('local_clones') ORDER BY cid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let expected = [
        ("source", 1),
        ("rel_path", 2),
        ("owner", 0),
        ("repo", 0),
        ("is_worktree", 0),
    ]
    .map(|(n, pk)| (n.to_string(), pk));
    assert_eq!(columns, expected);
    let foreign: i64 = cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pragma_foreign_key_list('local_clones')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(foreign, 0);
    assert!(REMOTE_SOURCE_TABLES
        .iter()
        .all(|(t, _)| *t != "local_clones"));
}

/// Every table but `local_clones`: its SQL and its rows.
fn everything_else(conn: &rusqlite::Connection) -> Vec<(String, String, String)> {
    let tables: Vec<(String, String)> = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name <> 'local_clones' ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    tables
        .into_iter()
        .map(|(name, sql)| {
            let rows = format!("{:?}", common::dump_table(conn, &name));
            (name, sql, rows)
        })
        .collect()
}

#[test]
fn a_version_3_cache_without_the_table_gains_it_and_nothing_else_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let before = {
        {
            let cache = Cache::open(&path).unwrap();
            common::seed_durable_rows(cache.connection());
            common::seed_source_with_units(&cache, "notes", "/vault/notes", SourceStatus::Active);
        }
        // An open of its own settles the seeded source (a `scan_state` row
        // is added to it), so the snapshot is of a cache at rest.
        let cache = Cache::open(&path).unwrap();
        cache
            .connection()
            .execute("DROP TABLE local_clones", [])
            .unwrap();
        everything_else(cache.connection())
    };

    let cache = Cache::open(&path).unwrap();
    assert_eq!(CURRENT_SCHEMA_VERSION, 3);
    assert_eq!(cache.schema_version().unwrap(), Some(3));
    assert_eq!(cache.rebuilt_from_version(), None);
    assert_eq!(cache.local_clones().unwrap(), []);
    // The same SQL for every other table: nothing was altered.
    assert_eq!(everything_else(cache.connection()), before);
}

#[test]
fn rows_survive_a_reopen_a_rebuild_and_a_version_mismatch_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let rows = [row("notes", "", "o", "r", false)];
    {
        let cache = Cache::open(&path).unwrap();
        register(&cache, "notes", "/vault/notes");
        assert!(cache.insert_local_clone(&rows[0]).unwrap());
    }
    {
        let mut cache = Cache::open(&path).unwrap();
        assert_eq!(cache.local_clones().unwrap(), rows);
        cache.rebuild(&FaultInjector::none()).unwrap();
        assert_eq!(cache.local_clones().unwrap(), rows);
        cache
            .connection()
            .execute("UPDATE schema_version SET version = 2", [])
            .unwrap();
    }
    let cache = Cache::open(&path).unwrap();
    assert_eq!(cache.rebuilt_from_version(), Some(2));
    assert_eq!(cache.local_clones().unwrap(), rows);
    assert!(cache.is_skipped("o", "r").unwrap());
}

#[test]
fn insert_update_and_delete_say_what_they_did_and_store_lower_case() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);

    assert!(!cache
        .update_local_clone(&row("notes", "a", "o", "r", false))
        .unwrap());
    assert_eq!(cache.local_clones().unwrap(), [], "update adds nothing");

    assert!(cache
        .insert_local_clone(&row("notes", "a", "DanR", "Tool.JS", false))
        .unwrap());
    let stored = row("notes", "a", "danr", "tool.js", false);
    assert_eq!(cache.local_clones().unwrap(), std::slice::from_ref(&stored));

    assert!(!cache
        .insert_local_clone(&row("notes", "a", "other", "repo", true))
        .unwrap());
    assert_eq!(cache.local_clones().unwrap(), [stored]);

    // The same folder name in another source, and another folder.
    assert!(cache
        .insert_local_clone(&row("dev", "a", "o", "r", false))
        .unwrap());
    assert!(cache
        .insert_local_clone(&row("notes", "b", "o", "r", false))
        .unwrap());

    assert!(cache
        .update_local_clone(&row("notes", "a", "New", "Name", true))
        .unwrap());
    assert_eq!(
        cache.local_clones().unwrap(),
        [
            row("dev", "a", "o", "r", false),
            row("notes", "a", "new", "name", true),
            row("notes", "b", "o", "r", false),
        ]
    );

    assert!(cache.delete_local_clone("notes", "a").unwrap());
    assert!(!cache.delete_local_clone("notes", "a").unwrap());
    assert_eq!(cache.local_clones().unwrap().len(), 2);
}

#[test]
fn the_primary_is_chosen_by_git_folder_then_depth_then_path_bytes() {
    /// (source, its root, rel_path, is_worktree)
    type Clone = (&'static str, &'static str, &'static str, bool);
    let cases: [(&str, Clone, Clone); 7] = [
        (
            "a .git folder beats a shallower, earlier .git file",
            ("dev", "/z/dev", "deep/er/tool", false),
            ("abc", "/a", "t", true),
        ),
        (
            "fewer parts beats earlier bytes",
            ("zed", "/z", "tool", false),
            ("abc", "/a", "b/tool", false),
        ),
        (
            "at equal depth, byte order: upper case first",
            ("one", "/Users/d/Zoo", "tool", false),
            ("two", "/Users/d/apple", "tool", false),
        ),
        (
            "byte order is of the whole string, not part by part",
            ("one", "/a-b", "tool", false),
            ("two", "/a", "tool", false),
        ),
        (
            "a clone at a source root counts its root's parts only",
            ("root", "/z/y", "", false),
            ("abc", "/a", "b/c", false),
        ),
        (
            "both .git files: depth decides",
            ("zed", "/z", "tool", true),
            ("abc", "/a", "b/tool", true),
        ),
        (
            "two clones in one source",
            ("dev", "/dev", "tool", false),
            ("dev", "/dev", "tool-2", false),
        ),
    ];
    for (why, first, second) in cases {
        for swapped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cache = common::open_temp_cache(&dir);
            let order = if swapped {
                [second, first]
            } else {
                [first, second]
            };
            for (source, root, rel_path, is_worktree) in order {
                if cache.get_source(source).unwrap().is_none() {
                    register(&cache, source, root);
                }
                cache
                    .insert_local_clone(&row(source, rel_path, "o", "r", is_worktree))
                    .unwrap();
            }
            assert_eq!(primary(&cache), at(first.0, first.2), "{why} ({swapped})");
        }
    }
}

#[test]
fn deleting_the_primary_promotes_the_next_and_the_last_ends_the_skip() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    register(&cache, "dev", "/dev");
    register(&cache, "notes", "/vault");
    for (source, rel_path) in [("dev", "x/tool"), ("notes", "")] {
        cache
            .insert_local_clone(&row(source, rel_path, "o", "r", false))
            .unwrap();
    }
    assert_eq!(primary(&cache), at("notes", ""));

    cache
        .transition_source_status("notes", SourceStatus::Offline)
        .unwrap();
    assert_eq!(primary(&cache), at("notes", ""), "offline changes nothing");
    assert!(cache.is_skipped("o", "r").unwrap());

    cache.delete_local_clone("notes", "").unwrap();
    assert_eq!(primary(&cache), at("dev", "x/tool"));
    cache.delete_local_clone("dev", "x/tool").unwrap();
    assert_eq!(primary(&cache), None);
    assert!(!cache.is_skipped("o", "r").unwrap());
}

#[test]
fn lookups_take_any_case_and_ignore_a_row_of_no_registered_source() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    cache
        .insert_local_clone(&row("dev", "tool", "Me", "Tool", false))
        .unwrap();
    assert!(!cache.is_skipped("me", "tool").unwrap(), "never registered");

    register(&cache, "dev", "/dev");
    assert!(cache.is_skipped("ME", "tOOl").unwrap());
    assert_eq!(cache.primary_of("Me", "TOOL").unwrap().unwrap().owner, "me");
    assert!(!cache.is_skipped("them", "tool").unwrap());
    assert!(!cache.is_skipped("me", "tool2").unwrap());

    cache.tombstone_source("dev").unwrap().unwrap();
    assert!(!cache.is_skipped("me", "tool").unwrap(), "removed");
    assert_eq!(cache.local_clones().unwrap(), []);
}

#[test]
fn lookups_see_the_callers_open_transaction_and_a_rollback_restores_them() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    register(&cache, "dev", "/dev");
    let clone = row("dev", "tool", "o", "r", false);

    let tx = cache.connection().unchecked_transaction().unwrap();
    assert!(cache.insert_local_clone(&clone).unwrap());
    assert!(cache.is_skipped("o", "r").unwrap());
    assert_eq!(primary(&cache), at("dev", "tool"));
    tx.rollback().unwrap();
    assert!(!cache.is_skipped("o", "r").unwrap());
    assert_eq!(primary(&cache), None);

    cache.insert_local_clone(&clone).unwrap();
    let tx = cache.connection().unchecked_transaction().unwrap();
    assert!(cache.delete_local_clone("dev", "tool").unwrap());
    assert!(!cache.is_skipped("o", "r").unwrap());
    assert_eq!(primary(&cache), None);
    tx.rollback().unwrap();
    assert!(cache.is_skipped("o", "r").unwrap());
    assert_eq!(primary(&cache), at("dev", "tool"));
}

/// `dev` and `notes`, registered, each with one clone at `tool`.
fn two_cloned_sources(cache: &Cache) -> [LocalCloneRow; 2] {
    register(cache, "dev", "/dev");
    register(cache, "notes", "/vault");
    let rows = [
        row("dev", "tool", "o", "r", false),
        row("notes", "tool", "o", "r", false),
    ];
    for clone in &rows {
        cache.insert_local_clone(clone).unwrap();
    }
    rows
}

#[test]
fn tombstone_source_and_delete_source_drop_the_sources_rows_only() {
    type Remove = fn(&Cache);
    let removals: [Remove; 2] = [
        |c| {
            c.tombstone_source("dev").unwrap().unwrap();
        },
        |c| c.delete_source("dev").unwrap(),
    ];
    for remove in removals {
        let dir = tempfile::tempdir().unwrap();
        let cache = common::open_temp_cache(&dir);
        let [_, notes] = two_cloned_sources(&cache);
        remove(&cache);
        assert_eq!(cache.local_clones().unwrap(), [notes]);
    }
}

fn rename(cache: &Cache, old: &str, new: &str) -> Result<SourceRenamed, CacheError> {
    let log = NewFixLog {
        created_at: 10,
        kind: "source_rename".into(),
        status: "partial".into(),
        old_source: Some(old.into()),
        old_path: None,
        new_source: Some(new.into()),
        new_path: None,
        files_changed: 0,
        detail_json: None,
    };
    cache.begin_source_rename(&NewSourceRename {
        old_name: old,
        new_name: new,
        created_at: 10,
        log: &log,
        pending: &[],
    })
}

#[test]
fn begin_source_rename_renames_the_rows_and_a_refusal_changes_none() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let rows = two_cloned_sources(&cache);

    assert!(matches!(
        rename(&cache, "dev", "NOTES"),
        Err(CacheError::DuplicateSource(_))
    ));
    assert!(rename(&cache, "gone", "other").is_err());
    assert_eq!(cache.local_clones().unwrap(), rows);

    // A row left under the new name by a source that is gone gives way.
    cache
        .insert_local_clone(&row("code", "tool", "old", "one", false))
        .unwrap();
    rename(&cache, "dev", "code").unwrap();
    assert_eq!(
        cache.local_clones().unwrap(),
        [row("code", "tool", "o", "r", false), rows[1].clone()]
    );
    // A change of letter case only keeps the row too.
    rename(&cache, "code", "Code").unwrap();
    assert_eq!(cache.local_clones().unwrap()[0].source, "Code");
}

/// A rename or a removal whose transaction does not commit: a trigger
/// refuses its last write, after the clone rows were changed.
#[test]
fn a_rename_or_tombstone_that_is_rolled_back_leaves_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let rows = two_cloned_sources(&cache);

    let tx = cache.connection().unchecked_transaction().unwrap();
    cache.tombstone_source("dev").unwrap().unwrap();
    assert_eq!(cache.local_clones().unwrap().len(), 1);
    tx.rollback().unwrap();
    assert_eq!(cache.local_clones().unwrap(), rows);

    cache
        .connection()
        .execute_batch(
            "CREATE TRIGGER no_log BEFORE INSERT ON fix_log \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    assert!(rename(&cache, "dev", "code").is_err());
    assert_eq!(cache.local_clones().unwrap(), rows);
}

#[test]
fn write_for_local_source_checks_the_source_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    register(&cache, "dev", "/dev");
    let id = cache.get_source("dev").unwrap().unwrap().id;
    let clone = row("dev", "tool", "o", "r", false);
    let insert = |c: &Cache| c.insert_local_clone(&clone);

    for wrong in [Some(id + 1), None] {
        assert!(!cache.write_for_local_source("dev", wrong, insert).unwrap());
    }
    assert!(!cache
        .write_for_local_source("gone", Some(id), insert)
        .unwrap());
    assert_eq!(cache.local_clones().unwrap(), []);
    assert!(cache
        .write_for_local_source("dev", Some(id), insert)
        .unwrap());
    assert_eq!(cache.local_clones().unwrap(), [clone]);
}

#[test]
fn both_account_repo_counts_leave_skipped_repos_out() {
    /// (owner, repo as GitHub spells it, has a commit, the source of its
    /// clone, counted, listed as an empty folder)
    type Case = (
        &'static str,
        &'static str,
        bool,
        Option<&'static str>,
        bool,
        bool,
    );
    let cases: [Case; 7] = [
        ("o", "indexed", true, None, true, false),
        ("o", "empty", false, None, true, true),
        ("o", "skipped", false, Some("dev"), false, false),
        // A clone found and not yet cleared: the row still has its commit.
        ("o", "uncleared", true, Some("dev"), false, false),
        ("Org-X", "MiXed", false, Some("dev"), false, false),
        ("o", "orphan", false, Some("gone"), true, true),
        ("o", "orphan-indexed", true, Some("gone"), true, false),
    ];
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    register(&cache, "dev", "/dev");
    for (i, (owner, repo, commit, clone, ..)) in cases.iter().enumerate() {
        cache
            .upsert_account_repo(
                "gh",
                &AccountRepoRow {
                    owner: owner.to_string(),
                    repo: repo.to_string(),
                    default_branch: Some("main".to_string()),
                    head_sha: commit.then(|| "abc".to_string()),
                    pushed_at: None,
                    can_push: true,
                    archived: false,
                    fork: false,
                },
            )
            .unwrap();
        if let Some(source) = clone {
            let rel = format!("c{i}");
            cache
                .insert_local_clone(&row(source, &rel, owner, repo, false))
                .unwrap();
        }
    }

    let counted = cases.iter().filter(|c| c.4).count() as u64;
    assert_eq!(cache.remote_account_repo_count("gh").unwrap(), counted);
    let mut folders: Vec<String> = cases
        .iter()
        .filter(|c| c.5)
        .map(|c| format!("{}/{}", c.0, c.1))
        .collect();
    folders.sort();
    assert_eq!(cache.remote_empty_repo_folders("gh").unwrap(), folders);

    // Once the clones are gone every repo is back.
    for clone in cache.local_clones().unwrap() {
        cache
            .delete_local_clone(&clone.source, &clone.rel_path)
            .unwrap();
    }
    assert_eq!(
        cache.remote_account_repo_count("gh").unwrap(),
        cases.len() as u64
    );
    assert_eq!(
        cache.remote_empty_repo_folders("gh").unwrap().len(),
        cases.iter().filter(|c| !c.2).count()
    );
}
