//! The three whole-account tables (`remote_source_options`,
//! `remote_account_repos`, `remote_promoted_roots`): durable like the
//! other remote tables, additive (an existing cache gets them on open with
//! no version bump), free of foreign keys, constrained to 0/1 switches,
//! and removed with their source by `delete_remote_source`. Real SQLite in
//! a tempdir; nothing here touches the network.

mod common;

use rusqlite::Connection;
use tephra_cache::{
    Cache, FaultInjector, SourceStatus, CURRENT_SCHEMA_VERSION, REMOTE_SOURCE_KINDS,
    REMOTE_SOURCE_TABLES, REMOTE_TABLES,
};

const NEW_TABLES: [&str; 3] = [
    "remote_source_options",
    "remote_account_repos",
    "remote_promoted_roots",
];

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get(0),
    )
    .unwrap()
}

/// Rows in `table` (`Cache::table_row_count` only knows an allow-list that
/// does not hold the whole-account tables).
fn rows(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .unwrap()
        .query_map([table], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Two sources' rows in each new table, `acct` and `other`.
fn seed(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO remote_source_options (source, account, include_orgs, include_forks, subpath)
            VALUES ('acct', 'danrfletcher', 0, 1, 'docs'), ('other', NULL, 1, 1, NULL);
         INSERT INTO remote_account_repos (source, owner, repo, default_branch, head_sha, pushed_at, can_push, archived, fork)
            VALUES ('acct', 'danrfletcher', 'atlas', 'main', 'abc', '2026-12-01T00:00:00Z', 1, 0, 0),
                   ('acct', 'danrfletcher', 'tephra', 'dev', 'def', NULL, 0, 1, 1),
                   ('other', 'someone', 'else', NULL, NULL, NULL, 0, 0, 0);
         INSERT INTO remote_promoted_roots (source, parent_source, prefix, drive_folder_id)
            VALUES ('acct-atlas', 'acct', 'danrfletcher/atlas', NULL),
                   ('other-notes', 'other', 'Notes', 'folder-1');",
    )
    .unwrap();
}

fn dump(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    NEW_TABLES
        .iter()
        .map(|t| common::dump_table(conn, t))
        .collect()
}

#[test]
fn a_new_cache_has_the_three_tables_empty_with_the_named_columns() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    for table in NEW_TABLES {
        assert!(table_exists(conn, table), "{table}");
        assert_eq!(rows(cache.connection(), table), 0);
    }
    assert_eq!(
        columns(conn, "remote_source_options"),
        [
            "source",
            "account",
            "include_orgs",
            "include_forks",
            "include_shared_drives",
            "include_shared_with_me",
            "subpath"
        ]
    );
    assert_eq!(
        columns(conn, "remote_account_repos"),
        [
            "source",
            "owner",
            "repo",
            "default_branch",
            "head_sha",
            "pushed_at",
            "can_push",
            "archived",
            "fork"
        ]
    );
    assert_eq!(
        columns(conn, "remote_promoted_roots"),
        ["source", "parent_source", "prefix", "drive_folder_id"]
    );
}

/// Every ordinary table of the file, by name, with its rows.
fn dump_everything(conn: &Connection) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names
        .into_iter()
        .map(|n| {
            let rows = common::dump_table(conn, &n);
            (n, rows)
        })
        .collect()
}

/// A cache as the current build leaves it before this change: rows in
/// every old table and none of the three new tables.
fn cache_without_the_new_tables(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("cache.db");
    {
        let cache = Cache::open(&path).unwrap();
        common::seed_durable_rows(cache.connection());
        common::seed_source_with_units(&cache, "notes", "/vault/notes", SourceStatus::Active);
    }
    let conn = Connection::open(&path).unwrap();
    for table in NEW_TABLES {
        conn.execute(&format!("DROP TABLE {table}"), []).unwrap();
    }
    path
}

#[test]
fn a_cache_written_before_the_tables_gets_them_on_open_with_no_rebuild_and_no_old_row_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = cache_without_the_new_tables(&dir);
    let before = dump_everything(&Connection::open(&path).unwrap());
    assert!(
        before.iter().filter(|(_, rows)| !rows.is_empty()).count() > 8,
        "rows in the old tables"
    );

    let cache = Cache::open(&path).unwrap();
    assert_eq!(cache.rebuilt_from_version(), None, "not a rebuild");
    assert_eq!(
        cache.schema_version().unwrap(),
        Some(CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(CURRENT_SCHEMA_VERSION, 3, "no schema-version bump (F8)");
    for table in NEW_TABLES {
        assert!(table_exists(cache.connection(), table), "{table}");
        assert_eq!(rows(cache.connection(), table), 0);
    }
    drop(cache);

    let after = dump_everything(&Connection::open(&path).unwrap());
    let old_after: Vec<_> = after
        .into_iter()
        .filter(|(name, _)| !NEW_TABLES.contains(&name.as_str()))
        .collect();
    for ((name, b), (_, a)) in before.iter().zip(&old_after) {
        if name == "scan_state" {
            // The seeded units carry no `^^` index rows, so any open
            // flags their source for a rescan; that is the old open's
            // own behaviour, not the new tables'.
            continue;
        }
        assert_eq!(a, b, "{name}: every old row is unchanged");
    }
    assert_eq!(old_after.len(), before.len());
}

#[test]
fn a_second_open_writes_no_row_and_no_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    {
        let cache = Cache::open(&path).unwrap();
        common::seed_durable_rows(cache.connection());
        seed(cache.connection());
    }
    let before = dump_everything(&Connection::open(&path).unwrap());
    let cache = Cache::open(&path).unwrap();
    assert_eq!(cache.rebuilt_from_version(), None);
    drop(cache);
    assert_eq!(
        dump_everything(&Connection::open(&path).unwrap()),
        before,
        "no table gained, lost or changed a row"
    );
}

#[test]
fn rows_survive_the_v1_and_v2_fixture_upgrades() {
    for old_version in [1_i64, 2] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.db");
        if old_version == 1 {
            common::write_v1_cache(&path);
        } else {
            common::write_v2_cache(&path);
        }
        {
            let conn = Connection::open(&path).unwrap();
            assert!(
                !table_exists(&conn, "remote_source_options"),
                "v{old_version} has none"
            );
        }
        // The first open upgrades (and creates the tables); fill them.
        {
            let cache = Cache::open(&path).unwrap();
            assert_eq!(cache.rebuilt_from_version(), Some(old_version));
            for table in NEW_TABLES {
                assert!(table_exists(cache.connection(), table), "{table}");
            }
            seed(cache.connection());
        }
        let before = dump(&Connection::open(&path).unwrap());
        assert!(before.iter().all(|t| !t.is_empty()));
        // Back to the old version: the next open is a rebuild with rows in them.
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE schema_version SET version = ?1", [old_version])
            .unwrap();
        let cache = Cache::open(&path).unwrap();
        assert_eq!(cache.rebuilt_from_version(), Some(old_version));
        assert_eq!(dump(cache.connection()), before, "v{old_version}");
    }
}

#[test]
fn a_read_only_open_lists_a_cache_with_the_tables_empty_or_holding_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let cache = Cache::open(&path).unwrap();
    cache
        .register_source("notes", "/vault/notes", SourceStatus::Active)
        .unwrap();
    {
        let reader = Cache::open_read_only(&path).expect("read-only open, tables empty");
        assert_eq!(reader.list_sources().unwrap().len(), 1);
        for table in NEW_TABLES {
            assert_eq!(rows(reader.connection(), table), 0, "{table}");
        }
    }
    seed(cache.connection());
    let reader = Cache::open_read_only(&path).expect("read-only open, tables with rows");
    assert_eq!(reader.list_sources().unwrap().len(), 1);
    assert_eq!(rows(reader.connection(), "remote_source_options"), 2);
    assert_eq!(rows(reader.connection(), "remote_account_repos"), 3);
    assert_eq!(rows(reader.connection(), "remote_promoted_roots"), 2);
    assert!(reader
        .connection()
        .execute("DELETE FROM remote_account_repos", [])
        .is_err());
}

#[test]
fn account_is_plain_text_may_be_null_and_no_column_is_named_like_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    seed(conn);
    let accounts: Vec<(String, Option<String>)> = conn
        .prepare("SELECT source, account FROM remote_source_options ORDER BY source")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        accounts,
        [
            ("acct".to_string(), Some("danrfletcher".to_string())),
            ("other".to_string(), None)
        ]
    );
    let type_of: String = conn
        .query_row(
            "SELECT typeof(account) FROM remote_source_options WHERE source = 'acct'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(type_of, "text");
    // A Google user id is text too, whatever its digits.
    conn.execute(
        "INSERT INTO remote_source_options (source, account) VALUES ('g', '118273645501928374650')",
        [],
    )
    .unwrap();
    let type_of: String = conn
        .query_row(
            "SELECT typeof(account) FROM remote_source_options WHERE source = 'g'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(type_of, "text");

    for table in NEW_TABLES {
        for column in columns(conn, table) {
            let lower = column.to_lowercase();
            for word in [
                "token",
                "secret",
                "credential",
                "cookie",
                "auth",
                "password",
            ] {
                assert!(
                    !lower.contains(word),
                    "{table}.{column} is named like `{word}`"
                );
            }
        }
    }
}

#[test]
fn remote_sources_still_refuses_an_unknown_kind_and_takes_any_target_text() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    assert_eq!(REMOTE_TABLES.len(), 5, "REMOTE_TABLES stays at five");
    assert_eq!(REMOTE_SOURCE_KINDS, ["github", "drive"]);
    for (i, target) in ["@account", "@drive", "o/r", "", "any text at all \u{1F600}"]
        .iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO remote_sources (name, kind, target, created_at) VALUES (?1, 'github', ?2, 1)",
            rusqlite::params![format!("s{i}"), target],
        )
        .unwrap_or_else(|e| panic!("target {target:?}: {e}"));
    }
    assert!(conn
        .execute(
            "INSERT INTO remote_sources (name, kind, target, created_at) VALUES ('bad', 'gitlab', '@account', 1)",
            [],
        )
        .is_err());
}

#[test]
fn the_tables_are_made_by_the_bootstrap_not_the_drop_and_recreate_core_path() {
    // Version unchanged and ALTER TABLE nowhere in a source file but comments.
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for krate in std::fs::read_dir(src.join("crates")).unwrap().flatten() {
        let dir = krate.path().join("src");
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for line in text.lines() {
                        let code = line.trim_start();
                        let is_comment = code.starts_with("//");
                        assert!(
                            is_comment || !line.to_ascii_uppercase().contains("ALTER TABLE"),
                            "{} has ALTER TABLE outside a comment: {line}",
                            p.display()
                        );
                    }
                }
            }
        }
    }
    // A rebuild of the core tables leaves the new tables' rows alone, and a
    // cache with the new tables missing gets them from a plain open.
    let dir = tempfile::tempdir().unwrap();
    let path = cache_without_the_new_tables(&dir);
    let cache = Cache::open(&path).unwrap();
    assert!(NEW_TABLES
        .iter()
        .all(|t| table_exists(cache.connection(), t)));
}

#[test]
fn switches_default_to_one_and_other_values_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    conn.execute(
        "INSERT INTO remote_source_options (source) VALUES ('s')",
        [],
    )
    .unwrap();
    let row: (i64, i64, i64, i64, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT include_orgs, include_forks, include_shared_drives, include_shared_with_me, account, subpath
             FROM remote_source_options WHERE source = 's'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!(row, (1, 1, 1, 1, None, None));

    for column in [
        "include_orgs",
        "include_forks",
        "include_shared_drives",
        "include_shared_with_me",
    ] {
        let sql = format!("INSERT INTO remote_source_options (source, {column}) VALUES ('bad', 2)");
        assert!(conn.execute(&sql, []).is_err(), "{column} = 2 is refused");
    }
    for column in ["can_push", "archived", "fork"] {
        let sql = format!(
            "INSERT INTO remote_account_repos (source, owner, repo, {column}) VALUES ('s', 'o', 'r', 2)"
        );
        assert!(conn.execute(&sql, []).is_err(), "{column} = 2 is refused");
    }
    // Defaults of a repo row: not pushable, not archived, not a fork.
    conn.execute(
        "INSERT INTO remote_account_repos (source, owner, repo) VALUES ('s', 'o', 'r')",
        [],
    )
    .unwrap();
    let flags: (i64, i64, i64) = conn
        .query_row(
            "SELECT can_push, archived, fork FROM remote_account_repos",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(flags, (0, 0, 0));
}

#[test]
fn a_repo_is_unique_per_source_owner_and_repo_and_a_source_has_one_options_row() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    seed(conn);
    assert!(conn
        .execute(
            "INSERT INTO remote_account_repos (source, owner, repo) VALUES ('acct', 'danrfletcher', 'atlas')",
            []
        )
        .is_err());
    assert!(conn
        .execute(
            "INSERT INTO remote_source_options (source) VALUES ('acct')",
            []
        )
        .is_err());
    assert!(conn
        .execute(
            "INSERT INTO remote_promoted_roots (source, parent_source, prefix) VALUES ('acct-atlas', 'acct', 'x')",
            []
        )
        .is_err());
    // The same repo of another source is its own row.
    conn.execute(
        "INSERT INTO remote_account_repos (source, owner, repo) VALUES ('other', 'danrfletcher', 'atlas')",
        [],
    )
    .unwrap();
}

#[test]
fn rows_survive_a_rebuild_and_a_version_mismatch_open_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let mut cache = Cache::open(&path).unwrap();
    seed(cache.connection());
    let before = dump(cache.connection());
    assert!(before.iter().all(|t| !t.is_empty()));

    cache.rebuild(&FaultInjector::none()).expect("rebuild");
    assert_eq!(dump(cache.connection()), before);
    drop(cache);

    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE schema_version SET version = ?1",
            [CURRENT_SCHEMA_VERSION - 1],
        )
        .unwrap();
    let cache = Cache::open(&path).unwrap();
    assert_eq!(
        cache.rebuilt_from_version(),
        Some(CURRENT_SCHEMA_VERSION - 1)
    );
    assert_eq!(dump(cache.connection()), before);
}

#[test]
fn no_foreign_key_leaves_or_enters_a_new_table() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let conn = cache.connection();
    for table in NEW_TABLES {
        let out: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_foreign_key_list(?1)",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(out, 0, "{table}");
    }
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for table in tables {
        let targets: Vec<String> = conn
            .prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")
            .unwrap()
            .query_map([&table], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for target in targets {
            assert!(
                !NEW_TABLES.contains(&target.as_str()),
                "{table} points into {target}"
            );
        }
    }
}

#[test]
fn the_three_tables_are_listed_in_remote_source_tables_by_their_source_column() {
    assert_eq!(REMOTE_SOURCE_TABLES.len(), 12);
    for table in NEW_TABLES {
        assert!(REMOTE_SOURCE_TABLES.contains(&(table, "source")), "{table}");
    }
}

#[test]
fn delete_remote_source_removes_a_sources_rows_from_all_three_and_only_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    seed(cache.connection());

    cache.delete_remote_source("acct").unwrap();

    let conn = cache.connection();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM remote_source_options WHERE source = 'acct'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM remote_account_repos WHERE source = 'acct'"),
        0
    );
    // The children promoted out of the parent are top-level sources from now
    // on: their rows name a parent that is gone, so they go with it (a source
    // added under the parent's name later is not taken for it). The rest of
    // a child's rows stay: the daemon removes a child itself.
    assert_eq!(
        count("SELECT count(*) FROM remote_promoted_roots WHERE source = 'acct-atlas'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM remote_promoted_roots WHERE parent_source = 'acct'"),
        0
    );
    cache.delete_remote_source("acct-atlas").unwrap();
    assert_eq!(
        count("SELECT count(*) FROM remote_promoted_roots WHERE source = 'acct-atlas'"),
        0
    );

    assert_eq!(count("SELECT count(*) FROM remote_source_options"), 1);
    assert_eq!(count("SELECT count(*) FROM remote_account_repos"), 1);
    assert_eq!(count("SELECT count(*) FROM remote_promoted_roots"), 1);
    // Idempotent.
    cache.delete_remote_source("acct").unwrap();
    assert_eq!(count("SELECT count(*) FROM remote_source_options"), 1);
}
