//! Logical source removal and bounded batches against a real temp SQLite
//! WAL cache: `tombstone_source`, `delete_source_batch`,
//! `finalize_tombstoned_source`, `list_tombstoned_sources`,
//! `upsert_units_chunked`, every reader that must skip a tombstone
//! (including the FTS5 queries, whose `LIMIT` must not be spent on a
//! tombstone's rows), the v3 open, `Cache::rebuild` and concurrent
//! read-only WAL readers. No mocks.

mod common;

use common::open_temp_cache;
use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tephra_cache::{
    Cache, CacheError, FaultInjector, NewFtsRow, NewLink, NewTag, NewUnit, SourceStatus,
    DEFAULT_BATCH_SIZE, MAX_BATCH_SIZE,
};

fn unit<'a>(source_id: i64, rel_path: &'a str, kind: &'a str) -> NewUnit<'a> {
    NewUnit {
        source_id,
        rel_path,
        mtime: Some(1_700_000_000),
        frontmatter_json: None,
        kind,
        size: Some(10),
        too_large: false,
        hash: None,
        inode: None,
        device: None,
    }
}

/// `n` prose units `f0.md` .. in `source_id`, each with a link, a tag and
/// one `^^` index row whose text is `text`. Returns the unit ids.
fn seed(cache: &Cache, source_id: i64, n: usize, text: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    for i in 0..n {
        let path = format!("d{}/f{i}.md", i % 7);
        let id = cache.insert_unit(&unit(source_id, &path, "prose")).unwrap();
        cache
            .insert_link(&NewLink {
                from_unit_id: id,
                to_raw: "[[x]]",
                to_unit_id: None,
                kind: "wikilink",
                line: Some(1),
            })
            .unwrap();
        cache
            .insert_tag(&NewTag {
                unit_id: id,
                tag: "t",
            })
            .unwrap();
        cache
            .insert_fts_rows(
                id,
                &[NewFtsRow {
                    kind: "paragraph",
                    line: Some(1),
                    text,
                    ..Default::default()
                }],
            )
            .unwrap();
        ids.push(id);
    }
    ids
}

fn count(cache: &Cache, sql: &str) -> i64 {
    cache.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn units_left(cache: &Cache, source_id: i64) -> i64 {
    cache
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM units WHERE source_id = ?1",
            [source_id],
            |r| r.get(0),
        )
        .unwrap()
}

/// Every table a unit's rows live in is empty for `source_id`'s units.
fn assert_no_rows_of_any_kind(cache: &Cache) {
    for table in [
        "units",
        "links",
        "tags",
        "blocks",
        "headings",
        "symbols",
        "block_fts",
        "block_names",
    ] {
        assert_eq!(
            count(cache, &format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{table} still has rows"
        );
    }
}

#[test]
fn tombstone_hides_the_source_at_once_and_frees_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let old = cache
        .register_source("notes", "/v/notes", SourceStatus::Active)
        .unwrap();
    seed(&cache, old, 5, "alpha content");
    cache.mark_scan_started(old).unwrap();

    assert_eq!(cache.tombstone_source("notes").unwrap(), Some(old));

    // Hidden everywhere, units still waiting for the batches.
    assert!(cache.get_source("notes").unwrap().is_none());
    assert!(cache.list_sources().unwrap().is_empty());
    assert!(cache.sources_with_unfinished_scan().unwrap().is_empty());
    assert_eq!(units_left(&cache, old), 5);
    assert_eq!(cache.list_tombstoned_sources().unwrap(), vec![old]);
    assert_eq!(
        count(&cache, "SELECT COUNT(*) FROM scan_state"),
        0,
        "scan_state row must go with the tombstone"
    );
    // The sentinel never leaks.
    let leaked: i64 = count(
        &cache,
        "SELECT COUNT(*) FROM sources WHERE name LIKE '__tephra_tombstone__%'",
    );
    assert_eq!(leaked, 1);
    assert!(cache
        .list_sources()
        .unwrap()
        .iter()
        .all(|s| !s.name.starts_with("__tephra_tombstone__")));

    // Immediate same-name registration.
    let new = cache
        .register_source("notes", "/v/notes2", SourceStatus::Active)
        .expect("name is free at once");
    assert_ne!(new, old);
    seed(&cache, new, 3, "alpha content");

    // Draining the old source leaves the new one untouched.
    while cache.delete_source_batch(old, DEFAULT_BATCH_SIZE).unwrap() > 0 {}
    assert!(cache.finalize_tombstoned_source(old).unwrap());
    assert!(cache.list_tombstoned_sources().unwrap().is_empty());
    assert_eq!(units_left(&cache, new), 3);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM units"), 3);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM links"), 3);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM tags"), 3);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM block_fts"), 3);
    let live = cache.list_sources().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!((live[0].id, live[0].path.as_str()), (new, "/v/notes2"));
}

#[test]
fn tombstone_is_idempotent_and_none_for_unknown_names() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    assert_eq!(cache.tombstone_source("missing").unwrap(), None);
    let id = cache
        .register_source("notes", "/v/notes", SourceStatus::Active)
        .unwrap();
    assert_eq!(cache.tombstone_source("notes").unwrap(), Some(id));
    assert_eq!(cache.tombstone_source("notes").unwrap(), None);
    assert_eq!(cache.list_tombstoned_sources().unwrap(), vec![id]);
    // The sentinel is not a name anyone can tombstone again either.
    assert_eq!(
        cache
            .tombstone_source(&format!("__tephra_tombstone__{id}"))
            .unwrap(),
        None
    );
}

#[test]
fn tombstone_drops_promoted_roots_of_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    cache
        .register_source("parent", "/v/parent", SourceStatus::Active)
        .unwrap();
    cache
        .connection()
        .execute(
            "INSERT INTO promoted_roots (parent, rel_path, source, created_at) \
             VALUES ('parent', 'sub', 'child', 1), ('other', 'x', 'parent', 2), \
                    ('other', 'y', 'unrelated', 3)",
            [],
        )
        .expect("seed a promoted root");
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM promoted_roots"), 3);
    cache.tombstone_source("parent").unwrap();
    // As parent and as promoted child both go; an unrelated row stays.
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM promoted_roots"), 1);
}

#[test]
fn batches_commit_at_most_limit_units_and_drain_to_zero() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let id = cache
        .register_source("big", "/v/big", SourceStatus::Active)
        .unwrap();
    seed(&cache, id, 1_200, "needle in a haystack");
    cache.tombstone_source("big").unwrap();

    let mut remaining = Vec::new();
    for _ in 0..4 {
        assert_eq!(cache.delete_source_batch(id, 250).unwrap(), 250);
        remaining.push(units_left(&cache, id));
    }
    assert_eq!(remaining, [950, 700, 450, 200]);
    // Rows of children went with each batch, never ahead of it.
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM links"), 200);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM block_fts"), 200);

    // finalize refuses while units remain, and writes nothing.
    assert!(!cache.finalize_tombstoned_source(id).unwrap());
    assert_eq!(cache.list_tombstoned_sources().unwrap(), vec![id]);

    assert_eq!(cache.delete_source_batch(id, 250).unwrap(), 200);
    assert_eq!(cache.delete_source_batch(id, 250).unwrap(), 0);
    assert!(cache.finalize_tombstoned_source(id).unwrap());
    assert_no_rows_of_any_kind(&cache);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM sources"), 0);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM deleting_sources"), 0);
}

#[test]
fn exact_multiples_and_odd_counts_drain_cleanly() {
    for (n, limit) in [(500usize, 250usize), (501, 250), (7, 1000), (1, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let cache = open_temp_cache(&dir);
        let id = cache
            .register_source("s", "/v/s", SourceStatus::Active)
            .unwrap();
        seed(&cache, id, n, "some text");
        cache.tombstone_source("s").unwrap();
        let mut total = 0;
        let mut calls = 0;
        loop {
            let got = cache.delete_source_batch(id, limit).unwrap();
            assert!(got <= limit);
            if got == 0 {
                break;
            }
            total += got;
            calls += 1;
        }
        assert_eq!(total, n, "n={n} limit={limit}");
        assert_eq!(calls, n.div_ceil(limit), "n={n} limit={limit}");
        assert!(cache.finalize_tombstoned_source(id).unwrap());
        assert_no_rows_of_any_kind(&cache);
    }
}

#[test]
fn batch_and_finalize_edge_cases_return_zero_without_looping() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let live = cache
        .register_source("live", "/v/live", SourceStatus::Active)
        .unwrap();
    seed(&cache, live, 4, "keep me");
    let empty = cache
        .register_source("empty", "/v/empty", SourceStatus::Active)
        .unwrap();
    cache.tombstone_source("empty").unwrap();
    let full = cache
        .register_source("full", "/v/full", SourceStatus::Active)
        .unwrap();
    seed(&cache, full, 3, "gone soon");
    cache.tombstone_source("full").unwrap();

    // A tombstone with 0 units.
    assert_eq!(cache.delete_source_batch(empty, 10).unwrap(), 0);
    // limit == 0 deletes nothing.
    assert_eq!(cache.delete_source_batch(full, 0).unwrap(), 0);
    assert_eq!(units_left(&cache, full), 3);
    // A source that is not a tombstone is never touched, nor finalized.
    assert_eq!(cache.delete_source_batch(live, 100).unwrap(), 0);
    assert_eq!(units_left(&cache, live), 4);
    assert!(!cache.finalize_tombstoned_source(live).unwrap());
    // An id that never existed.
    assert_eq!(cache.delete_source_batch(9_999, 10).unwrap(), 0);
    assert!(!cache.finalize_tombstoned_source(9_999).unwrap());
    // An already-finalized id.
    assert!(cache.finalize_tombstoned_source(empty).unwrap());
    assert_eq!(cache.delete_source_batch(empty, 10).unwrap(), 0);
    assert!(!cache.finalize_tombstoned_source(empty).unwrap());

    assert_eq!(cache.list_sources().unwrap().len(), 1);
    assert_eq!(cache.list_tombstoned_sources().unwrap(), vec![full]);
}

#[test]
fn tombstones_list_oldest_first_then_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let a = cache
        .register_source("a", "/a", SourceStatus::Active)
        .unwrap();
    let b = cache
        .register_source("b", "/b", SourceStatus::Active)
        .unwrap();
    let c = cache
        .register_source("c", "/c", SourceStatus::Active)
        .unwrap();
    for (id, at) in [(c, 100), (a, 200), (b, 200)] {
        let name = cache
            .list_sources()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap()
            .name;
        cache.tombstone_source(&name).unwrap();
        cache
            .connection()
            .execute(
                "UPDATE deleting_sources SET deleted_at = ?1 WHERE source_id = ?2",
                [at, id],
            )
            .unwrap();
    }
    assert_eq!(cache.list_tombstoned_sources().unwrap(), vec![c, a, b]);
}

#[test]
fn a_live_link_into_a_tombstoned_unit_is_nulled_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let fk: i64 = count(&cache, "PRAGMA foreign_keys");
    assert_eq!(fk, 1, "the test must run with foreign keys on");

    let dead = cache
        .register_source("dead", "/v/dead", SourceStatus::Active)
        .unwrap();
    let alive = cache
        .register_source("alive", "/v/alive", SourceStatus::Active)
        .unwrap();
    let target = cache.insert_unit(&unit(dead, "t.md", "prose")).unwrap();
    let from = cache.insert_unit(&unit(alive, "a.md", "prose")).unwrap();
    let link = cache
        .insert_link(&NewLink {
            from_unit_id: from,
            to_raw: "[[@dead:t]]",
            to_unit_id: Some(target),
            kind: "wikilink",
            line: Some(3),
        })
        .unwrap();

    cache.tombstone_source("dead").unwrap();
    assert_eq!(cache.delete_source_batch(dead, 10).unwrap(), 1);
    assert!(cache.finalize_tombstoned_source(dead).unwrap());

    let (to_raw, to_unit): (String, Option<i64>) = cache
        .connection()
        .query_row(
            "SELECT to_raw, to_unit_id FROM links WHERE id = ?1",
            [link],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the live source's link row survives");
    assert_eq!((to_raw.as_str(), to_unit), ("[[@dead:t]]", None));
    let violations: i64 = count(&cache, "SELECT COUNT(*) FROM pragma_foreign_key_check");
    assert_eq!(violations, 0);
}

#[test]
fn chunked_upsert_commits_in_bounded_batches_and_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let id = cache
        .register_source("s", "/v/s", SourceStatus::Active)
        .unwrap();
    let paths: Vec<String> = (0..1_100).map(|i| format!("p/{i}.md")).collect();
    let new: Vec<NewUnit> = paths.iter().map(|p| unit(id, p, "prose")).collect();

    let ids = cache.upsert_units_chunked(&new, 300).unwrap();
    assert_eq!(ids.len(), 1_100);
    assert_eq!(units_left(&cache, id), 1_100);

    // Bounded: a failure in chunk 3 rolls back that chunk only; the first
    // two (one transaction each) stay.
    let dir2 = tempfile::tempdir().unwrap();
    let c2 = open_temp_cache(&dir2);
    let id2 = c2
        .register_source("s", "/v/s", SourceStatus::Active)
        .unwrap();
    let mut seen = 0usize;
    let err = c2
        .write_in_chunks(0..700usize, 200, |cache, i| {
            seen += 1;
            if i == 450 {
                return Err(CacheError::SourceNotFound("boom".into()));
            }
            cache.insert_unit(&unit(id2, &format!("{i}.md"), "prose"))?;
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(err, CacheError::SourceNotFound(_)));
    assert_eq!(seen, 451);
    assert_eq!(
        units_left(&c2, id2),
        400,
        "chunks 0 and 1 are committed, chunk 2 (400..600) rolled back whole"
    );

    // Commits really are bounded: a second connection sees only what a
    // finished chunk committed. 0 means the default size and a larger
    // request is cut to MAX_BATCH_SIZE.
    for (requested, effective) in [
        (0usize, DEFAULT_BATCH_SIZE),
        (100_000, MAX_BATCH_SIZE),
        (37, 37),
    ] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cache.db");
        let c = Cache::open(&p).unwrap();
        let s = c.register_source("s", "/s", SourceStatus::Active).unwrap();
        let observer = Cache::open_read_only(&p).unwrap();
        let total = MAX_BATCH_SIZE * 2 + 1;
        let written = c
            .write_in_chunks(0..total, requested, |cache, i| {
                cache.insert_unit(&unit(s, &format!("{i}.md"), "prose"))?;
                let visible: usize = observer
                    .connection()
                    .query_row("SELECT COUNT(*) FROM units", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(
                    visible,
                    i / effective * effective,
                    "requested {requested}: only finished chunks are committed (item {i})"
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(written, total);
        assert_eq!(units_left(&c, s) as usize, total);
    }

    // Overwrite, not duplicate: the same paths again replace the rows and
    // whatever hung off the old ones.
    seed_children(&cache, ids[0]);
    let again = cache.upsert_units_chunked(&new[..10], 4).unwrap();
    assert_eq!(again.len(), 10);
    assert_eq!(units_left(&cache, id), 1_100);
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM links"), 0);
    assert!(cache.get_unit(ids[0]).unwrap().is_none());
}

fn seed_children(cache: &Cache, unit_id: i64) {
    cache
        .insert_link(&NewLink {
            from_unit_id: unit_id,
            to_raw: "[[x]]",
            to_unit_id: None,
            kind: "wikilink",
            line: Some(1),
        })
        .unwrap();
}

#[test]
fn chunked_upsert_into_a_tombstoned_source_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let id = cache
        .register_source("s", "/v/s", SourceStatus::Active)
        .unwrap();
    cache.tombstone_source("s").unwrap();
    let err = cache
        .upsert_units_chunked(&[unit(id, "a.md", "prose")], 10)
        .unwrap_err();
    assert!(matches!(err, CacheError::SourceNotFound(_)), "{err:?}");
    assert_eq!(units_left(&cache, id), 0);
}

#[test]
fn a_transaction_the_caller_opened_is_joined_not_committed() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let id = cache
        .register_source("s", "/v/s", SourceStatus::Active)
        .unwrap();
    seed(&cache, id, 3, "x");
    cache.connection().execute_batch("BEGIN").unwrap();
    cache.tombstone_source("s").unwrap();
    assert_eq!(cache.delete_source_batch(id, 10).unwrap(), 3);
    cache.connection().execute_batch("ROLLBACK").unwrap();
    // Everything rolled back with the caller's transaction.
    assert_eq!(cache.list_sources().unwrap().len(), 1);
    assert_eq!(units_left(&cache, id), 3);
}

// ---- readers -----------------------------------------------------------

#[test]
fn every_reader_skips_a_tombstone_whose_units_still_await_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let dead = cache
        .register_source("dead", "/v/dead", SourceStatus::Active)
        .unwrap();
    let live = cache
        .register_source("live", "/v/live", SourceStatus::Active)
        .unwrap();
    let dead_unit = cache
        .insert_unit(&NewUnit {
            hash: Some("abc"),
            inode: Some(77),
            device: Some(5),
            ..unit(dead, "docs/d.md", "prose")
        })
        .unwrap();
    cache
        .insert_unit(&NewUnit {
            hash: Some("abc"),
            inode: Some(78),
            device: Some(5),
            ..unit(live, "docs/l.md", "prose")
        })
        .unwrap();
    cache.mark_scan_started(dead).unwrap();
    cache.mark_scan_started(live).unwrap();
    let _ = dead_unit;

    // Before: both visible.
    assert_eq!(
        cache.search_names(10, |_| Some(1.0)).unwrap().len(),
        2,
        "both sources before the tombstone"
    );
    cache.tombstone_source("dead").unwrap();

    let names = cache.search_names(10, |_| Some(1.0)).unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].source, "live");

    assert!(matches!(
        cache.list_folder("dead", "", true),
        Err(CacheError::SourceNotFound(_))
    ));
    assert!(cache.list_folder("live", "", true).is_ok());
    assert!(cache
        .units_with_status_for_source("dead")
        .unwrap()
        .is_empty());
    assert_eq!(cache.units_with_status_for_source("live").unwrap().len(), 1);
    assert!(cache.units_by_identity(5, 77).unwrap().is_empty());
    assert_eq!(cache.units_by_identity(5, 78).unwrap().len(), 1);
    let by_hash = cache.units_by_hash("abc").unwrap();
    assert_eq!(by_hash.len(), 1);
    assert_eq!(by_hash[0].source_id, live);
    let unfinished: Vec<String> = cache
        .sources_with_unfinished_scan()
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(unfinished, ["live"]);
    // The raw rows are still there: this is the logical removal.
    assert_eq!(units_left(&cache, dead), 1);
}

#[test]
fn fts_queries_filter_before_their_limit() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let dead = cache
        .register_source("dead", "/v/dead", SourceStatus::Active)
        .unwrap();
    // Thousands of tombstoned rows are inserted first, so they come
    // before the live hits in every scan order.
    let tombstoned_units = 3_000;
    for i in 0..tombstoned_units {
        let id = cache
            .insert_unit(&unit(dead, &format!("{i}.md"), "prose"))
            .unwrap();
        cache
            .insert_fts_rows(
                id,
                &[
                    NewFtsRow {
                        kind: "paragraph",
                        line: Some(1),
                        text: "zebra stripes everywhere",
                        ..Default::default()
                    },
                    NewFtsRow {
                        kind: "heading",
                        line: Some(2),
                        name: Some("Zebra"),
                        label: Some("# Zebra"),
                        text: "Zebra",
                        ..Default::default()
                    },
                    NewFtsRow {
                        kind: "paragraph",
                        line: Some(3),
                        text: "zz",
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
    }
    let live = cache
        .register_source("live", "/v/live", SourceStatus::Active)
        .unwrap();
    for i in 0..4 {
        let id = cache
            .insert_unit(&unit(live, &format!("l{i}.md"), "prose"))
            .unwrap();
        cache
            .insert_fts_rows(
                id,
                &[
                    NewFtsRow {
                        kind: "paragraph",
                        line: Some(1),
                        text: "zebra stripes everywhere",
                        ..Default::default()
                    },
                    NewFtsRow {
                        kind: "heading",
                        line: Some(2),
                        name: Some("Zebra"),
                        label: Some("# Zebra"),
                        text: "Zebra",
                        ..Default::default()
                    },
                    NewFtsRow {
                        kind: "paragraph",
                        line: Some(3),
                        text: "zz",
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
    }

    // Before the tombstone: the limit is spent on whatever matches first.
    assert_eq!(cache.search_all_blocks("zebra", 5).unwrap().len(), 5);

    cache.tombstone_source("dead").unwrap();
    assert_eq!(units_left(&cache, dead), tombstoned_units);

    // trigram MATCH (>= 3 chars), exact-name (a heading name), and the
    // short LIKE fallback (< 3 chars).
    // Live rows matching each: 4 paragraphs; 4 headings + 4 paragraphs
    // (trigram also matches the paragraph text); 4 `zz` paragraphs.
    for (query, limit, live_rows) in [
        ("zebra stripes", 5usize, 4usize),
        ("Zebra", 5, 8),
        ("zz", 5, 4),
    ] {
        let hits = cache.search_all_blocks(query, limit).unwrap();
        assert!(!hits.is_empty(), "{query:?} found nothing");
        assert!(
            hits.iter().all(|h| h.source == "live"),
            "{query:?} returned a tombstoned row: {hits:?}"
        );
        assert_eq!(
            hits.len(),
            live_rows.min(limit),
            "{query:?}: the live hits must not lose their LIMIT slots"
        );
    }
    // With the limit above the live count, exactly the live rows return.
    assert_eq!(
        cache.search_all_blocks("zebra stripes", 50).unwrap().len(),
        4
    );
}

// ---- upgrades, rebuild, concurrency -----------------------------------

fn tables(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names
}

#[test]
fn a_v3_cache_without_the_table_gains_it_without_a_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let (a_id, unit_id) = {
        let cache = Cache::open(&path).unwrap();
        let a = cache
            .register_source("offline-one", "/gone", SourceStatus::Offline)
            .unwrap();
        let u = cache.insert_unit(&unit(a, "keep.md", "prose")).unwrap();
        cache
            .insert_fts_rows(
                u,
                &[NewFtsRow {
                    kind: "paragraph",
                    line: Some(1),
                    text: "kept across the open",
                    ..Default::default()
                }],
            )
            .unwrap();
        (a, u)
    };
    // Make it a database written before the table existed.
    {
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch("DROP TABLE deleting_sources").unwrap();
    }
    assert!(!tables(&path).contains(&"deleting_sources".to_string()));

    let cache = Cache::open(&path).unwrap();
    assert!(tables(&path).contains(&"deleting_sources".to_string()));
    // No rebuild: the derived rows (and their index rows) are still the
    // very rows that were written, not a re-copy.
    assert_eq!(
        cache.get_unit(unit_id).unwrap().unwrap().rel_path,
        "keep.md"
    );
    assert_eq!(count(&cache, "SELECT COUNT(*) FROM block_fts"), 1);
    assert_eq!(cache.list_sources().unwrap().len(), 1);
    // And it tombstones straight away.
    assert_eq!(cache.tombstone_source("offline-one").unwrap(), Some(a_id));
    assert_eq!(cache.delete_source_batch(a_id, 10).unwrap(), 1);
    assert!(cache.finalize_tombstoned_source(a_id).unwrap());
}

#[test]
fn rebuild_with_tombstones_never_copies_or_flags_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let mut cache = Cache::open(&path).unwrap();

    let gone = cache
        .register_source("gone", "/nowhere", SourceStatus::Offline)
        .unwrap();
    let dead_off = cache
        .register_source("dead-off", "/nowhere2", SourceStatus::Offline)
        .unwrap();
    let dead_on = cache
        .register_source("dead-on", "/nowhere3", SourceStatus::Active)
        .unwrap();
    let live = cache
        .register_source("live", "/here", SourceStatus::Active)
        .unwrap();
    seed(&cache, gone, 2, "offline text");
    seed(&cache, dead_off, 3, "tombstoned offline text");
    seed(&cache, dead_on, 3, "tombstoned online text");
    seed(&cache, live, 2, "live text");
    cache.tombstone_source("dead-off").unwrap();
    cache.tombstone_source("dead-on").unwrap();

    cache.rebuild(&FaultInjector::none()).expect("rebuild");

    // The deleting_sources rows survive; the derived rows of the
    // tombstones are not carried across, the offline live source's are.
    let pending = cache.list_tombstoned_sources().unwrap();
    assert_eq!(pending, vec![dead_off, dead_on]);
    assert_eq!(units_left(&cache, dead_off), 0);
    assert_eq!(units_left(&cache, dead_on), 0);
    assert_eq!(units_left(&cache, gone), 2);

    // Online sources are flagged for a rescan, a tombstone is not.
    let flagged: Vec<i64> = {
        let mut stmt = cache
            .connection()
            .prepare("SELECT source_id FROM scan_state ORDER BY source_id")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(flagged, vec![live]);
    assert!(cache.sources_with_unfinished_scan().unwrap().len() == 1);

    // Both tombstones finalize cleanly after the rebuild.
    for id in pending {
        assert_eq!(cache.delete_source_batch(id, 10).unwrap(), 0);
        assert!(cache.finalize_tombstoned_source(id).unwrap());
    }
    assert!(cache.list_tombstoned_sources().unwrap().is_empty());
    assert_eq!(cache.list_sources().unwrap().len(), 2);
}

#[test]
fn sentinel_names_never_block_rename_or_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_temp_cache(&dir);
    let a = cache
        .register_source("notes", "/v/notes", SourceStatus::Active)
        .unwrap();
    cache.tombstone_source("notes").unwrap();
    // A fresh source of the same name coexists with the sentinel row and
    // can be tombstoned and re-registered again, many times over.
    for round in 0..3 {
        let id = cache
            .register_source("notes", &format!("/v/n{round}"), SourceStatus::Active)
            .unwrap();
        assert_ne!(id, a);
        assert_eq!(cache.get_source("notes").unwrap().unwrap().id, id);
        assert_eq!(cache.tombstone_source("notes").unwrap(), Some(id));
    }
    assert_eq!(cache.list_tombstoned_sources().unwrap().len(), 4);
    assert!(cache.list_sources().unwrap().is_empty());
}

#[test]
fn read_only_wal_readers_see_no_tombstoned_rows_while_batches_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let writer = Cache::open(&path).unwrap();
    let live = writer
        .register_source("live", "/v/live", SourceStatus::Active)
        .unwrap();
    seed(&writer, live, 20, "common words here");
    let dead = writer
        .register_source("dead", "/v/dead", SourceStatus::Active)
        .unwrap();
    seed(&writer, dead, 2_000, "common words here");
    writer.tombstone_source("dead").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let path = path.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let ro = Cache::open_read_only(&path).expect("open read-only");
                let mut rounds = 0u32;
                while !stop.load(Ordering::Relaxed) || rounds < 5 {
                    let sources = ro.list_sources().expect("list_sources, no SQLITE_BUSY");
                    assert_eq!(sources.len(), 1);
                    assert_eq!(sources[0].name, "live");
                    let names = ro.search_names(5_000, |_| Some(1.0)).expect("search_names");
                    assert_eq!(names.len(), 20);
                    assert!(names.iter().all(|h| h.source == "live"));
                    let hits = ro
                        .search_all_blocks("common words", 5_000)
                        .expect("search_all_blocks");
                    assert_eq!(hits.len(), 20);
                    assert!(hits.iter().all(|h| h.source == "live"));
                    rounds += 1;
                }
                rounds
            })
        })
        .collect();

    let mut batches = 0;
    while writer.delete_source_batch(dead, 100).unwrap() > 0 {
        batches += 1;
    }
    assert_eq!(batches, 20);
    assert!(writer.finalize_tombstoned_source(dead).unwrap());
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        assert!(r.join().expect("reader thread") >= 5);
    }
    assert_eq!(writer.list_sources().unwrap().len(), 1);
}
