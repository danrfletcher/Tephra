//! `Cache`: the connection wrapper that opens `cache.db`, applies WAL
//! pragmas, runs the schema-version check/rebuild, and exposes typed
//! read/write helpers over `sources`/`units`/`links`/`tags`/`blocks`
//! (and the v2 `headings`/`symbols`/`block_fts`/`scan_state` tables).

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::schema::{self, KindInferrer};
use crate::sources::{self, SourceRow, SourceStatus};
use crate::units::{
    self, effective_batch_size, BlockOccurrence, BlockRow, HeadingRow, IdBlockText, LinkRow,
    NewBlock, NewHeading, NewLink, NewSymbol, NewTag, NewUnit, SymbolRow, TagRow, UnitRow,
    UnitWithSourceStatus,
};
use crate::{CacheError, CURRENT_SCHEMA_VERSION};

/// A connection to `cache.db`, plus the path it was opened against.
pub struct Cache {
    conn: Connection,
    path: PathBuf,
    /// Used only by [`Cache::rebuild`]'s offline-row carry-over; see
    /// [`Cache::open_with_kind_inferrer`].
    infer_kind: KindInferrer,
    /// `Some(old_version)` when this open found a stored `schema_version`
    /// different from [`CURRENT_SCHEMA_VERSION`] and rebuilt the core
    /// tables; `None` for a fresh file or an up-to-date one. See
    /// [`Cache::rebuilt_from_version`].
    rebuilt_from: Option<i64>,
}

/// Test-only seam for forcing [`Cache::rebuild`] to fail partway
/// through, after the old core tables are dropped but before they are
/// recreated — used by `tests/rebuild.rs` to verify F2's atomicity
/// guarantee (a crash mid-rebuild leaves the previous schema intact).
/// `FaultInjector::none()` (the default used by every production call
/// site) never injects a failure.
#[derive(Debug, Clone, Copy, Default)]
pub struct FaultInjector {
    pub fail_after_drop: bool,
}

impl FaultInjector {
    pub fn none() -> Self {
        Self::default()
    }
}

impl Cache {
    /// Opens (creating if absent) the SQLite database at `path`,
    /// creating its parent directory if missing (G5), applies the WAL
    /// pragmas, and runs the schema-version check: a fresh/matching
    /// database is left as-is (beyond ensuring the bootstrap tables
    /// exist); a mismatched one is rebuilt via the single drop/recreate
    /// path in [`schema`] (F2).
    ///
    /// `path` is caller-supplied rather than hardcoded: in production
    /// the daemon passes `<data_dir>/cache.db`, where `data_dir` is the
    /// same directory PR-1's `paths::data_dir()` resolves (honoring
    /// `XDG_DATA_HOME`, falling back to `~/.local/share/tephra`); tests
    /// in this crate pass a temp directory instead.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CacheError> {
        Self::open_with_kind_inferrer(path, schema::default_kind_inferrer)
    }

    /// [`Cache::open`], with the function a schema rebuild uses to
    /// give each carried-over offline `units` row a `kind` (E10). An
    /// offline source's files can't be read, so the kind can only be
    /// inferred from the path; this crate knows no extensions, so the
    /// plain [`Cache::open`] marks every such row `text-other`, and
    /// `tephrad` passes its real extension table here. The inferrer
    /// must return one of the five `units.kind` values. It only
    /// matters on a version-mismatch open or an explicit
    /// [`Cache::rebuild`]; every restored row has `needs_rescan = 1`
    /// either way.
    pub fn open_with_kind_inferrer(
        path: impl AsRef<Path>,
        infer_kind: KindInferrer,
    ) -> Result<Self, CacheError> {
        Self::open_inner(path, infer_kind, &FaultInjector::none())
    }

    /// Test-only seam, like [`FaultInjector`] itself: [`Cache::open`]
    /// with `injector` applied to the version-mismatch rebuild that
    /// open may trigger, so a test can prove that a failed v1 -> v2
    /// rebuild-on-open leaves the old file exactly as it was. The
    /// failed rebuild's error is returned as `Err`.
    pub fn open_with_fault_injector(
        path: impl AsRef<Path>,
        injector: &FaultInjector,
    ) -> Result<Self, CacheError> {
        Self::open_inner(path, schema::default_kind_inferrer, injector)
    }

    fn open_inner(
        path: impl AsRef<Path>,
        infer_kind: KindInferrer,
        injector: &FaultInjector,
    ) -> Result<Self, CacheError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let conn = Connection::open(&path)?;
        apply_pragmas(&conn)?;
        let rebuilt_from = ensure_schema(&conn, infer_kind, injector)?;

        Ok(Cache {
            conn,
            path,
            infer_kind,
            rebuilt_from,
        })
    }

    /// Opens an existing `cache.db` read-only, for a caller that only
    /// queries (`unit.list`): the connection cannot write, whatever SQL
    /// runs on it, and under WAL it never blocks the scan's writer. It
    /// runs no schema check or rebuild, so the file must already have
    /// been opened by [`Cache::open`] at [`CURRENT_SCHEMA_VERSION`]
    /// (the daemon does that at start); a file that doesn't exist is an
    /// error rather than being created.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, CacheError> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Cache {
            conn,
            path,
            infer_kind: schema::default_kind_inferrer,
            rebuilt_from: None,
        })
    }

    /// The `schema_version` this file held before [`Cache::open`] rebuilt
    /// it to [`CURRENT_SCHEMA_VERSION`], or `None` if the open did not
    /// rebuild (a new file, or one already at the current version). The
    /// caller owns logging: this crate has no logger, so `tephrad`
    /// reads this at startup and logs the old and new version. An
    /// explicit [`Cache::rebuild`] does not change it.
    pub fn rebuilt_from_version(&self) -> Option<i64> {
        self.rebuilt_from
    }

    /// The path this cache was opened against.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `read` against one snapshot of the database: every read it
    /// makes sees the cache as it was when the first one ran, whatever
    /// another connection commits meanwhile (the file is in WAL mode, so
    /// a read transaction is never blocked by a writer and never sees
    /// half of its work).
    ///
    /// For a reader that takes several queries to build one picture (the
    /// graph reads the unit list and then each unit's links). Without it
    /// a unit another connection has just re-indexed can be read as a
    /// row with none of its links. If this connection is already inside
    /// a transaction, that transaction is the snapshot and `read` simply
    /// runs. `read` must only read: nothing it does is written.
    pub fn read_snapshot<T, E: From<CacheError>>(
        &self,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if !self.conn.is_autocommit() {
            return read();
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(CacheError::from)?;
        let out = read();
        // A read-only transaction: nothing to keep, so ending it never
        // fails in a way that matters. Drop rolls it back.
        drop(tx);
        out
    }

    /// Current `PRAGMA journal_mode` value (expected `"wal"`).
    pub fn journal_mode(&self) -> Result<String, CacheError> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// Current `PRAGMA synchronous` value (SQLite's integer encoding:
    /// `0` = OFF, `1` = NORMAL, `2` = FULL; NORMAL is expected here).
    pub fn synchronous_mode(&self) -> Result<i64, CacheError> {
        let mode: i64 = self
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// Whether `PRAGMA foreign_keys` is on for this connection.
    pub fn foreign_keys_enabled(&self) -> Result<bool, CacheError> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        Ok(v != 0)
    }

    /// The current value of the single `schema_version` row, or `None`
    /// if the table is present but empty (should not happen once
    /// [`Cache::open`] has run at least once).
    pub fn schema_version(&self) -> Result<Option<i64>, CacheError> {
        schema::read_schema_version(&self.conn)
    }

    /// F2's single drop-and-recreate rebuild path: drops and recreates
    /// every core table inside one transaction, then
    /// rewrites `schema_version` to [`CURRENT_SCHEMA_VERSION`]. Never
    /// touches `sources` — row count and contents are preserved across
    /// a rebuild, including a source's `offline`/`stale`/`active`
    /// status (E2). Any core-table row belonging to a currently
    /// `offline` source is carried across the drop/recreate rather
    /// than wiped (E2) — see [`schema::snapshot_offline_rows`].
    ///
    /// If `injector` forces a failure (test-only), or any step returns
    /// an error, the transaction is dropped without being committed,
    /// so SQLite rolls it back: the previous schema and all its rows
    /// are left exactly as they were, as if the rebuild never started.
    /// This is the one and only rebuild code path in the crate; both
    /// [`Cache::open`]'s automatic version-mismatch handling and direct
    /// test calls go through this same function.
    pub fn rebuild(&mut self, injector: &FaultInjector) -> Result<(), CacheError> {
        let mut tx = self.conn.transaction()?;
        perform_rebuild(&mut tx, injector, self.infer_kind)?;
        tx.commit()?;
        Ok(())
    }

    // ---- sources ----------------------------------------------------

    /// Registers a new source. Fails with [`CacheError::DuplicateSource`]
    /// if a source with this `name` already exists.
    pub fn register_source(
        &self,
        name: &str,
        path: &str,
        status: SourceStatus,
    ) -> Result<i64, CacheError> {
        let result = self.conn.execute(
            "INSERT INTO sources (name, path, status, last_scanned_at) VALUES (?1, ?2, ?3, NULL)",
            rusqlite::params![name, path, status.as_str()],
        );
        match result {
            Ok(_) => Ok(self.conn.last_insert_rowid()),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(CacheError::DuplicateSource(name.to_string()))
            }
            Err(e) => Err(CacheError::from(e)),
        }
    }

    /// The source named `name`; `None` if there is none, or if it was
    /// removed with [`Cache::tombstone_source`] (its name is free again).
    pub fn get_source(&self, name: &str) -> Result<Option<SourceRow>, CacheError> {
        sources::get_by_name(&self.conn, name)
    }

    /// Every registered source, in registration order. A source removed
    /// with [`Cache::tombstone_source`] is gone from this list at once,
    /// whether or not its rows have been deleted yet.
    pub fn list_sources(&self) -> Result<Vec<SourceRow>, CacheError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.name, s.path, s.status, s.last_scanned_at FROM sources s \
                 WHERE NOT EXISTS (SELECT 1 FROM deleting_sources d WHERE d.source_id = s.id) \
                 ORDER BY s.id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let status_raw: String = row.get(3)?;
            out.push(sources::row_from_query(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                status_raw,
                row.get(4)?,
            )?);
        }
        Ok(out)
    }

    /// Transitions the named source's status, validating the edge
    /// against [`sources::validate_transition`] first (G5: "documented
    /// transition function, no silent state-skipping"). Only the
    /// `status` column is touched — the source's `units`/`links`/
    /// `tags`/`blocks` rows are never read or written here (E2).
    pub fn transition_source_status(&self, name: &str, to: SourceStatus) -> Result<(), CacheError> {
        let current = self
            .get_source(name)?
            .ok_or_else(|| CacheError::SourceNotFound(name.to_string()))?;

        sources::validate_transition(current.status, to)
            .map_err(|e| CacheError::InvalidTransition(e.from, e.to))?;

        self.conn.execute(
            "UPDATE sources SET status = ?1 WHERE name = ?2",
            rusqlite::params![to.as_str(), name],
        )?;
        Ok(())
    }

    /// Records a completed scan's timestamp without otherwise changing
    /// status (callers typically pair this with
    /// `transition_source_status(name, Active)`).
    pub fn set_last_scanned(&self, name: &str, unix_timestamp: i64) -> Result<(), CacheError> {
        let updated = self.conn.execute(
            "UPDATE sources SET last_scanned_at = ?1 WHERE name = ?2",
            rusqlite::params![unix_timestamp, name],
        )?;
        if updated == 0 {
            return Err(CacheError::SourceNotFound(name.to_string()));
        }
        Ok(())
    }

    /// Records that a scan of `source_id` has started and not yet
    /// finished (E11). Replaces any earlier record, so a source is
    /// "interrupted" exactly when its most recent started scan has no
    /// matching [`Cache::mark_scan_finished`].
    pub fn mark_scan_started(&self, source_id: i64) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT INTO scan_state (source_id, started_at, finished_at) \
             VALUES (?1, CAST(strftime('%s','now') AS INTEGER), NULL) \
             ON CONFLICT(source_id) DO UPDATE SET \
                 started_at = excluded.started_at, finished_at = NULL",
            [source_id],
        )?;
        Ok(())
    }

    /// Records that the scan [`Cache::mark_scan_started`] opened for
    /// `source_id` ran to completion. A no-op if none was started.
    pub fn mark_scan_finished(&self, source_id: i64) -> Result<(), CacheError> {
        self.conn.execute(
            "UPDATE scan_state SET finished_at = CAST(strftime('%s','now') AS INTEGER) \
             WHERE source_id = ?1",
            [source_id],
        )?;
        Ok(())
    }

    /// Whether a scan of `source_id` ran to completion at some point
    /// and none has been started since without finishing: the cached
    /// rows are then a baseline a later start can compare the disk
    /// with. `false` for a source with an unfinished scan and for one
    /// with no scan record at all.
    pub fn scan_finished(&self, source_id: i64) -> Result<bool, CacheError> {
        let finished: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT finished_at FROM scan_state WHERE source_id = ?1",
                [source_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(matches!(finished, Some(Some(_))))
    }

    /// Every source with a scan that started and never finished (E11),
    /// in registration order: a daemon killed mid-scan, or a source
    /// whose rows a schema rebuild emptied. `tephrad` rescans each of
    /// these from the top on start; there is no resume logic.
    pub fn sources_with_unfinished_scan(&self) -> Result<Vec<SourceRow>, CacheError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.name, s.path, s.status, s.last_scanned_at \
             FROM sources s JOIN scan_state c ON c.source_id = s.id \
             WHERE c.finished_at IS NULL \
               AND NOT EXISTS (SELECT 1 FROM deleting_sources d WHERE d.source_id = s.id) \
             ORDER BY s.id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let status_raw: String = row.get(3)?;
            out.push(sources::row_from_query(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                status_raw,
                row.get(4)?,
            )?);
        }
        Ok(out)
    }

    pub fn source_row_count(&self) -> Result<i64, CacheError> {
        units::count_rows(&self.conn, "sources")
    }

    /// Row count for one of the fixed internal table names (`sources`,
    /// `units`, `links`, `tags`, `blocks`, `schema_version`,
    /// `headings`, `symbols`, `block_fts`, `scan_state`, and the durable
    /// `fix_log`, `pending_fixes`, `promoted_roots`, and the remote
    /// `remote_sources`, `remote_items`, `upload_queue`, `remote_pins`,
    /// `remote_cursors`). `table`
    /// is checked against that closed allow-list and rejected with
    /// [`CacheError::InvalidTableName`] for anything else — this
    /// method is `pub` (tests and a future RPC layer call it), so the
    /// check is a real, always-enforced guard rather than a
    /// debug-only assertion.
    pub fn table_row_count(&self, table: &str) -> Result<i64, CacheError> {
        units::count_rows(&self.conn, table)
    }

    // ---- units/links/tags/blocks -------------------------------------

    pub fn insert_unit(&self, new: &NewUnit) -> Result<i64, CacheError> {
        units::insert_unit(&self.conn, new)
    }

    pub fn insert_link(&self, new: &NewLink) -> Result<i64, CacheError> {
        units::insert_link(&self.conn, new)
    }

    pub fn insert_tag(&self, new: &NewTag) -> Result<i64, CacheError> {
        units::insert_tag(&self.conn, new)
    }

    pub fn insert_block(&self, new: &NewBlock) -> Result<i64, CacheError> {
        units::insert_block(&self.conn, new)
    }

    pub fn insert_heading(&self, new: &NewHeading) -> Result<i64, CacheError> {
        units::insert_heading(&self.conn, new)
    }

    /// Inserts one code symbol and returns its row id, which a
    /// `blocks` row can then name as its `symbol_id`.
    pub fn insert_symbol(&self, new: &NewSymbol) -> Result<i64, CacheError> {
        units::insert_symbol(&self.conn, new)
    }

    /// Writes `rows` as the `^^` search index rows of `unit_id` (G10),
    /// all in the caller's transaction, and returns how many were
    /// written. Call it once per unit, right after inserting the unit:
    /// [`Cache::delete_unit`] and the other delete helpers remove the
    /// rows again.
    pub fn insert_fts_rows(
        &self,
        unit_id: i64,
        rows: &[crate::NewFtsRow<'_>],
    ) -> Result<usize, CacheError> {
        crate::fts::insert_fts_rows(&self.conn, unit_id, rows)
    }

    /// `unit.search` with `scope: "all_blocks"` (`^^`, G10): the best
    /// `limit` indexed paragraphs, comment blocks, symbols, headings and
    /// document paragraphs of every source for `query`, ranked; see
    /// [`crate::BlockHit`] and the `fts` module for the matching and
    /// ranking rules. A blank `query` runs no SQL and returns nothing.
    /// Offline sources are included (flagged). Read-only.
    pub fn search_all_blocks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::BlockHit>, CacheError> {
        crate::fts::search_all_blocks(&self.conn, query, limit)
    }

    pub fn get_unit(&self, id: i64) -> Result<Option<UnitRow>, CacheError> {
        units::get_unit(&self.conn, id)
    }

    /// The one `units` row at `(source_id, rel_path)`, if any.
    pub fn get_unit_by_rel_path(
        &self,
        source_id: i64,
        rel_path: &str,
    ) -> Result<Option<UnitRow>, CacheError> {
        units::get_unit_by_rel_path(&self.conn, source_id, rel_path)
    }

    /// Every row, in every source, whose content hash is `hash` (lower-case
    /// hex SHA-256 of the file's bytes), ordered by source then path. Rows
    /// of every source come back, not just one; two files with the same
    /// bytes (an empty pair included) both do. Files over the size cap
    /// have no hash and are never found here.
    pub fn units_by_hash(&self, hash: &str) -> Result<Vec<UnitRow>, CacheError> {
        units::units_by_hash(&self.conn, hash)
    }

    /// Every row of `source_id` nested under the folder `rel_prefix`,
    /// ordered by path (the folder itself is never a row). What a folder
    /// that vanished from disk held, to be read before
    /// [`Cache::delete_units_under_prefix`] removes it.
    pub fn units_under_prefix(
        &self,
        source_id: i64,
        rel_prefix: &str,
    ) -> Result<Vec<UnitRow>, CacheError> {
        units::units_under_prefix(&self.conn, source_id, rel_prefix)
    }

    /// Every `units` row of one source, ordered by path.
    pub fn units_of_source(&self, source_id: i64) -> Result<Vec<UnitRow>, CacheError> {
        units::units_of_source(&self.conn, source_id)
    }

    /// Every row whose stored file identity is `(device, inode)`, found
    /// by identity alone: the path and the source play no part. A rename
    /// keeps its identity, so this is how a vanished row's file is
    /// recognised at its new path. More than one row only for hard links.
    pub fn units_by_identity(&self, device: u64, inode: u64) -> Result<Vec<UnitRow>, CacheError> {
        units::units_by_identity(&self.conn, device, inode)
    }

    /// Deletes one `units` row and its cascading `links`/`tags`/
    /// `blocks` rows. A no-op if `unit_id` doesn't exist.
    pub fn delete_unit(&self, unit_id: i64) -> Result<(), CacheError> {
        units::delete_unit(&self.conn, unit_id)
    }

    /// Deletes every `units`/`links`/`tags`/`blocks` row belonging to
    /// `source_id`, scoped to that one source — every other source's
    /// rows, and the `sources` row itself, are untouched. Used by
    /// `source.rescan` to clear a source's rows before re-walking it.
    pub fn delete_units_for_source(&self, source_id: i64) -> Result<(), CacheError> {
        units::delete_units_for_source(&self.conn, source_id)
    }

    /// Deletes every `units` row (and cascading `links`/`tags`/
    /// `blocks` rows) whose `rel_path` is nested under `rel_prefix`,
    /// scoped to `source_id`. See
    /// [`units::delete_units_under_prefix`] for the exact semantics
    /// (used by PR-4's watcher batch-apply path when a directory is
    /// moved/removed out from under a source). Returns the number of
    /// `units` rows removed.
    pub fn delete_units_under_prefix(
        &self,
        source_id: i64,
        rel_prefix: &str,
    ) -> Result<usize, CacheError> {
        units::delete_units_under_prefix(&self.conn, source_id, rel_prefix)
    }

    /// Deletes the named source's row, its scan record, its
    /// `promoted_roots` rows (as the promoted child or as the parent),
    /// and every core-table row that belonged to it. Idempotent: a no-op
    /// (not an error) if no source with this name exists, so
    /// `source.unregister` can be called twice on an already-removed
    /// source without erroring.
    ///
    /// The remote tables are not touched: a local source's removal leaves
    /// them alone. [`Cache::delete_remote_source`] removes a remote source.
    pub fn delete_source(&self, name: &str) -> Result<(), CacheError> {
        if let Some(row) = self.get_source(name)? {
            units::delete_units_for_source(&self.conn, row.id)?;
            self.conn
                .execute("DELETE FROM scan_state WHERE source_id = ?1", [row.id])?;
            // The promoted-root rows that name it, as the promoted child
            // or as the parent: they are keyed by source NAME, so one left
            // behind would be taken for a promote of whatever source is
            // registered under that name later, and its `(parent,
            // rel_path)` would block promoting that folder again. A
            // promoted child of the deleted source is a top-level source
            // from now on.
            self.conn.execute(
                "DELETE FROM promoted_roots WHERE source = ?1 OR parent = ?1",
                [name],
            )?;
            self.conn
                .execute("DELETE FROM local_clones WHERE source = ?1", [name])?;
            self.conn
                .execute("DELETE FROM sources WHERE id = ?1", [row.id])?;
        }
        Ok(())
    }

    // ---- logical removal and bounded batches ---------------------------

    /// Runs `f` as one write transaction (`BEGIN IMMEDIATE`, so the write
    /// lock is taken up front rather than failing on an upgrade) and
    /// commits it; an error rolls everything `f` wrote back. If this
    /// connection is already inside a transaction, `f` simply joins it and
    /// the caller's transaction decides.
    pub(crate) fn in_write_tx<T>(
        &self,
        f: impl FnOnce() -> Result<T, CacheError>,
    ) -> Result<T, CacheError> {
        if !self.conn.is_autocommit() {
            return f();
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let out = f()?;
        tx.commit()?;
        Ok(out)
    }

    /// Removes the named source logically, at once, in one short
    /// transaction, and returns its id; `None` if there is no such source
    /// (or it is already removed). Its `units` and their `links`, `tags`,
    /// `blocks`, `headings`, `symbols` and index rows are NOT deleted here:
    /// that is [`Cache::delete_source_batch`] and
    /// [`Cache::finalize_tombstoned_source`], which the caller runs in
    /// bounded batches afterwards (and resumes from
    /// [`Cache::list_tombstoned_sources`] after a restart).
    ///
    /// The transaction:
    /// - records the id in `deleting_sources` (a source is a tombstone
    ///   exactly when its id is there; `sources.status` is untouched, so
    ///   its CHECK and every existing cache file stay valid);
    /// - renames the row to the sentinel `__tephra_tombstone__<id>`, which
    ///   frees `UNIQUE(name)`: a new source of the old name can be
    ///   registered the next instant;
    /// - deletes its `scan_state` row, its `local_clones` rows and its
    ///   `promoted_roots` rows (as parent or as promoted child, as
    ///   [`Cache::delete_source`] does).
    ///
    /// From then on every reader skips the source: [`Cache::list_sources`],
    /// [`Cache::get_source`], [`Cache::sources_with_unfinished_scan`],
    /// [`Cache::list_folder`], [`Cache::units_with_status_for_source`],
    /// [`Cache::units_by_hash`], [`Cache::units_by_identity`],
    /// [`Cache::search_names`], [`Cache::search_all_blocks`] and the graph
    /// built from them. The remote tables are not touched.
    pub fn tombstone_source(&self, name: &str) -> Result<Option<i64>, CacheError> {
        self.in_write_tx(|| {
            let Some(row) = self.get_source(name)? else {
                return Ok(None);
            };
            self.conn.execute(
                "INSERT INTO deleting_sources (source_id, deleted_at) \
                 VALUES (?1, CAST(strftime('%s','now') AS INTEGER))",
                [row.id],
            )?;
            self.conn.execute(
                "UPDATE sources SET name = ?1 || id WHERE id = ?2",
                rusqlite::params![sources::TOMBSTONE_NAME_PREFIX, row.id],
            )?;
            self.conn
                .execute("DELETE FROM scan_state WHERE source_id = ?1", [row.id])?;
            self.conn.execute(
                "DELETE FROM promoted_roots WHERE source = ?1 OR parent = ?1",
                [name],
            )?;
            self.conn
                .execute("DELETE FROM local_clones WHERE source = ?1", [name])?;
            Ok(Some(row.id))
        })
    }

    /// Deletes up to `limit` of a tombstoned source's `units` rows, with
    /// everything that hangs off them (`links` it authored, `tags`,
    /// `blocks`, `headings`, `symbols`, `block_fts` and `block_names`), in
    /// ONE transaction, and returns how many units it deleted. A link of
    /// another source that pointed at one of them keeps its row and has its
    /// `to_unit_id` set to NULL first, so the foreign keys hold. Call it
    /// until it returns `0`, then [`Cache::finalize_tombstoned_source`].
    ///
    /// `Ok(0)`, and nothing written, for `limit == 0`, for a source with no
    /// units left, for an id already finalized or never present, and for a
    /// source that is NOT a tombstone: this never deletes the rows of a
    /// live source, whatever id it is given. [`crate::DEFAULT_BATCH_SIZE`]
    /// is the limit to use when there is no reason to choose another.
    pub fn delete_source_batch(&self, source_id: i64, limit: usize) -> Result<usize, CacheError> {
        if limit == 0 {
            return Ok(0);
        }
        self.in_write_tx(|| units::delete_source_batch(&self.conn, source_id, limit))
    }

    /// Ends the removal of a tombstoned source once its units are gone:
    /// deletes its `deleting_sources` and `sources` rows (and any
    /// `scan_state` row a late scan wrote) in one transaction and returns
    /// `true`. Returns `false`, writing nothing, when units remain (keep
    /// calling [`Cache::delete_source_batch`]), when the source is not a
    /// tombstone, or when it is already finalized.
    pub fn finalize_tombstoned_source(&self, source_id: i64) -> Result<bool, CacheError> {
        self.in_write_tx(|| {
            if !units::is_tombstoned(&self.conn, source_id)? {
                return Ok(false);
            }
            let has_units: bool = self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM units WHERE source_id = ?1)",
                [source_id],
                |r| r.get(0),
            )?;
            if has_units {
                return Ok(false);
            }
            self.conn
                .execute("DELETE FROM scan_state WHERE source_id = ?1", [source_id])?;
            self.conn.execute(
                "DELETE FROM deleting_sources WHERE source_id = ?1",
                [source_id],
            )?;
            self.conn
                .execute("DELETE FROM sources WHERE id = ?1", [source_id])?;
            Ok(true)
        })
    }

    /// The ids of the tombstoned sources still waiting to be deleted, oldest
    /// tombstone first (ties by id): what a start resumes the batched
    /// deletion of after a restart interrupted it. Works on a
    /// [`Cache::open_read_only`] connection.
    pub fn list_tombstoned_sources(&self) -> Result<Vec<i64>, CacheError> {
        let mut stmt = self
            .conn
            .prepare("SELECT source_id FROM deleting_sources ORDER BY deleted_at, source_id")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// Calls `write` for every item of `items`, committing after every
    /// `chunk_size` items (`0` means [`crate::DEFAULT_BATCH_SIZE`]; more than
    /// [`crate::MAX_BATCH_SIZE`] is cut to it) rather than holding one write
    /// transaction across the lot, so a scan of a very large source never
    /// keeps the writer for its whole length. Returns how many items were
    /// written.
    ///
    /// `write` runs inside the chunk's transaction and may use any
    /// [`Cache`] writer (the unit and its `links`, `tags`, `blocks`, ...
    /// of one file belong in the same call). If it fails, the failing
    /// chunk is rolled back and the error returned; chunks committed
    /// before it stay. Inside a transaction the caller opened, the chunks
    /// join that transaction and nothing is committed here.
    pub fn write_in_chunks<T>(
        &self,
        items: impl IntoIterator<Item = T>,
        chunk_size: usize,
        mut write: impl FnMut(&Cache, T) -> Result<(), CacheError>,
    ) -> Result<usize, CacheError> {
        let size = effective_batch_size(chunk_size);
        let mut items = items.into_iter();
        let mut written = 0;
        loop {
            let chunk: Vec<T> = items.by_ref().take(size).collect();
            if chunk.is_empty() {
                return Ok(written);
            }
            let n = chunk.len();
            self.in_write_tx(|| {
                for item in chunk {
                    write(self, item)?;
                }
                Ok(())
            })?;
            written += n;
        }
    }

    /// Writes `new` as `units` rows in chunks of `chunk_size` (see
    /// [`Cache::write_in_chunks`]) and returns each row's id, in order. A
    /// file that already has a row at `(source_id, rel_path)` is
    /// overwritten, not inserted next to it: the old row is deleted with
    /// everything that hangs off it (as a rescan does) and the new one
    /// inserted, so no stale `links` or index rows survive and a rescan
    /// racing a live edit cannot trip `UNIQUE(source_id, rel_path)`. The
    /// caller writes the rows' children afterwards, or uses
    /// [`Cache::write_in_chunks`] to write a unit and its children in one
    /// chunk. A unit of a tombstoned source is refused with
    /// [`CacheError::SourceNotFound`] (and its chunk rolled back): the
    /// source is being deleted, a scan of it must stop.
    pub fn upsert_units_chunked(
        &self,
        new: &[NewUnit<'_>],
        chunk_size: usize,
    ) -> Result<Vec<i64>, CacheError> {
        let mut ids = Vec::with_capacity(new.len());
        self.write_in_chunks(new, chunk_size, |cache, unit| {
            ids.push(units::upsert_unit(&cache.conn, unit)?);
            Ok(())
        })?;
        Ok(ids)
    }

    /// Deletes a remote source: [`Cache::delete_source`], and every row of
    /// the remote tables ([`crate::REMOTE_SOURCE_TABLES`]: the listing, the
    /// upload buffer, the pins, the cursor and the rest) kept for `name`,
    /// all in one transaction (inside a caller's open one, the statements
    /// join it). All or nothing: a failure leaves every row in place.
    /// Idempotent. The rows of a name with no `sources` row go too, so
    /// what a crash left behind is removed by the next call. Only the
    /// named source's rows are deleted, and the `remote_promoted_roots` rows
    /// of the children promoted out of it (`parent_source = name`), which
    /// leaves each child a top-level source; the link fixes (`fix_log`,
    /// `pending_fixes`, `promoted_roots`) are the vault's history and stay.
    pub fn delete_remote_source(&self, name: &str) -> Result<(), CacheError> {
        let own_tx = if self.conn.is_autocommit() {
            Some(self.conn.unchecked_transaction()?)
        } else {
            None
        };
        self.delete_source(name)?;
        for (table, column) in crate::REMOTE_SOURCE_TABLES {
            self.conn
                .execute(&format!("DELETE FROM {table} WHERE {column} = ?1"), [name])?;
        }
        // The roots promoted OUT of this source: each child is a top-level
        // source from now on. A row left behind would be taken for a child of
        // whatever source is added under this name later (that source would
        // leave the repo out of its listing, and an unpromote would fold the
        // child into it).
        self.conn.execute(
            "DELETE FROM remote_promoted_roots WHERE parent_source = ?1",
            [name],
        )?;
        if let Some(tx) = own_tx {
            tx.commit()?;
        }
        Ok(())
    }

    /// Every `units` row belonging to the named source, each paired
    /// with that source's current status. Returns the last-cached rows
    /// for an offline source (E2), never an empty result just because
    /// the source is offline.
    pub fn units_with_status_for_source(
        &self,
        source_name: &str,
    ) -> Result<Vec<UnitWithSourceStatus>, CacheError> {
        units::units_with_status_for_source(&self.conn, source_name)
    }

    /// One folder of the named source, from the cached rows alone
    /// (`unit.list`, G1): see [`crate::FolderListing`]. `folder` is a
    /// source-relative path with no leading or trailing slash; `""` is
    /// the source root. With `recursive`, every level below it is
    /// included depth-first, each folder entry directly before its
    /// contents. Folders are derived from the units' `rel_path`
    /// prefixes. Returns [`CacheError::SourceNotFound`] for an unknown
    /// source. Read-only.
    pub fn list_folder(
        &self,
        source_name: &str,
        folder: &str,
        recursive: bool,
    ) -> Result<crate::FolderListing, CacheError> {
        crate::listing::list_folder(&self.conn, source_name, folder, recursive, &[])
    }

    /// [`Cache::list_folder`] with folders the caller knows are there and
    /// no unit sits under (`empty_folders`, paths relative to the source
    /// root, no leading or trailing slash): they are listed as folders with
    /// nothing in them. A whole-account GitHub source's empty repos are
    /// such folders ([`Cache::remote_empty_repo_folders`]).
    pub fn list_folder_with_empty(
        &self,
        source_name: &str,
        folder: &str,
        recursive: bool,
        empty_folders: &[String],
    ) -> Result<crate::FolderListing, CacheError> {
        crate::listing::list_folder(&self.conn, source_name, folder, recursive, empty_folders)
    }

    /// `unit.search` with `scope: "names"` (G8): offers every unit of
    /// every source to `score` (one pass over `units`, in no particular
    /// order) and returns the `limit` best of those it scored `Some`, in
    /// rank order ([`crate::compare_hits`]: score, then shorter path, then
    /// name). Memory is bounded by `limit`. Offline sources are included
    /// (flagged), as is every kind, `too_large` files too. Read-only.
    pub fn search_names<F>(&self, limit: usize, score: F) -> Result<Vec<crate::NameHit>, CacheError>
    where
        F: FnMut(&crate::NameCandidate<'_>) -> Option<f64>,
    {
        crate::search::search_names(&self.conn, limit, score)
    }

    /// What `unit` offers to an in-file search (`unit.search` with
    /// `scope: "headings"` or `"blocks"`, G9), in file order: see
    /// [`crate::InFileCandidate`] for the rule per file kind. Paragraph
    /// text is not cached, so a paragraph comes back as a position.
    /// Read-only.
    pub fn in_file_candidates(
        &self,
        unit: &UnitRow,
        scope: crate::InFileScope,
    ) -> Result<Vec<crate::InFileCandidate>, CacheError> {
        crate::in_file::in_file_candidates(&self.conn, unit, scope)
    }

    /// Every `tags` row belonging to `unit_id`. Read counterpart to
    /// [`Cache::insert_tag`] — the typed read path a caller (e.g.
    /// `tephra-graph`'s graph-construction code, PR-5) uses instead of
    /// [`Cache::connection`]'s raw-SQL escape hatch.
    pub fn tags_for_unit(&self, unit_id: i64) -> Result<Vec<TagRow>, CacheError> {
        units::tags_for_unit(&self.conn, unit_id)
    }

    /// Every `blocks` row belonging to `unit_id`. Read counterpart to
    /// [`Cache::insert_block`]; see [`Cache::tags_for_unit`]'s doc
    /// comment.
    pub fn blocks_for_unit(&self, unit_id: i64) -> Result<Vec<BlockRow>, CacheError> {
        units::blocks_for_unit(&self.conn, unit_id)
    }

    /// Every `headings` row belonging to `unit_id`, in file order.
    pub fn headings_for_unit(&self, unit_id: i64) -> Result<Vec<HeadingRow>, CacheError> {
        units::headings_for_unit(&self.conn, unit_id)
    }

    /// Every `symbols` row belonging to `unit_id`, in file order.
    pub fn symbols_for_unit(&self, unit_id: i64) -> Result<Vec<SymbolRow>, CacheError> {
        units::symbols_for_unit(&self.conn, unit_id)
    }

    /// Every occurrence of the block ID `block_id` in the files of
    /// `source_id`, sorted by path then line, each with its unit and
    /// line (E8). The same ID in two files gives two entries, and an ID
    /// of another source is never returned. This is what the ambiguity
    /// error for a moved ID (G13) is built from.
    pub fn blocks_with_id(
        &self,
        source_id: i64,
        block_id: &str,
    ) -> Result<Vec<BlockOccurrence>, CacheError> {
        units::blocks_with_id(&self.conn, source_id, block_id)
    }

    /// Every block ID occurrence of `source_id`'s units (only the unit at
    /// `rel_path`, when given) with the index text stored for it, handed
    /// to `f` one at a time, in path then line order. What the duplicate
    /// ID rename (G19) reads to know what a file's cache held before an
    /// edit.
    pub fn for_each_id_block(
        &self,
        source_id: i64,
        rel_path: Option<&str>,
        f: impl FnMut(IdBlockText),
    ) -> Result<(), CacheError> {
        units::for_each_id_block(&self.conn, source_id, rel_path, f)
    }

    /// Every `links` row authored by `from_unit_id`. Read counterpart
    /// to [`Cache::insert_link`]; see [`Cache::tags_for_unit`]'s doc
    /// comment. `to_unit_id` on the returned rows is not trustworthy
    /// as a resolved target — resolving a link against the registry
    /// is `tephra-graph`'s job (PR-5), done fresh from `to_raw`.
    pub fn links_from_unit(&self, from_unit_id: i64) -> Result<Vec<LinkRow>, CacheError> {
        units::links_from_unit(&self.conn, from_unit_id)
    }

    /// Direct access to the underlying connection, for tests and
    /// callers (e.g. a future RPC layer) that need SQL this typed API
    /// doesn't yet expose. Production code paths within this crate
    /// never need this: they go through the typed helpers above.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Applies the pragmas required on every new connection (G5): WAL mode
/// and `synchronous = NORMAL` for the cache's durability/perf trade-off,
/// `foreign_keys = ON` so the `units`/`links`/`tags`/`blocks` schema's
/// foreign keys back to `sources` (and to each other) are enforced
/// rather than merely documented, and a short busy timeout so one
/// connection's writer doesn't immediately fail a concurrent reader
/// under WAL with `SQLITE_BUSY`.
fn apply_pragmas(conn: &Connection) -> Result<(), CacheError> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

/// Drops and recreates the core tables, preserving any row that
/// belongs to a currently-`offline` source across the drop/recreate
/// (E2) — as provisional rows with `needs_rescan = 1`, see
/// [`schema::restore_offline_rows`] — flags every online source's
/// scan as unfinished, then rewrites `schema_version`. Shared by [`Cache::rebuild`]
/// and [`ensure_schema`]'s automatic version-mismatch branch so there
/// is exactly one rebuild code path in the crate (F2). `injector` is
/// the test-only fault-injection seam; every production call site
/// passes [`FaultInjector::none()`].
///
/// Offline-row carry-over is attempted only when
/// [`schema::offline_rows_are_carryable`] confirms the *old* (pre-drop)
/// tables already have every column the current schema's snapshot
/// query expects (R1 review finding). An older cache file opened by a
/// newer build — e.g. a `units` table from before `frontmatter_json`
/// existed — fails that check, so the snapshot is skipped rather than
/// attempted: the rebuild still unconditionally completes (drop,
/// recreate, rewrite `schema_version`), it just degrades to "a
/// currently-offline source's `sources` row and status survive, but
/// its cached `units`/`links`/`tags`/`blocks` rows don't" instead of
/// erroring `Cache::open` out entirely (which, before this fix, left
/// `schema_version` untouched and so failed identically on every
/// subsequent start).
///
/// A column-compatible old schema can still hold *data* the current
/// schema's stricter constraints reject (R4 review finding): a NULL
/// in a column that is now `NOT NULL` (snapshot fails reading the
/// row), or two old rows that collide under a `UNIQUE` the new schema
/// added (restore fails inserting the row). Both are handled the same
/// way the column-shape mismatch above is, so the rebuild still
/// always completes:
/// - If [`schema::snapshot_offline_rows`] itself returns `Err`, that
///   is treated exactly like "not carryable" — the carry-over is
///   skipped (`preserved = None`) rather than propagated.
/// - [`schema::restore_offline_rows`] runs inside its own SAVEPOINT.
///   If it errors, the SAVEPOINT is rolled back (discarding only the
///   partial restore) and the rebuild continues with empty core
///   tables for the degraded source; the outer transaction is
///   unaffected and `schema_version` is still rewritten below.
fn perform_rebuild(
    tx: &mut rusqlite::Transaction,
    injector: &FaultInjector,
    infer_kind: KindInferrer,
) -> Result<(), CacheError> {
    let preserved = if schema::offline_rows_are_carryable(tx)? {
        // `.ok()`, not `?`: a column-compatible old table can still
        // hold data the current schema rejects while reading it back
        // (e.g. a NULL in a now-`NOT NULL` column) — that must not
        // brick the rebuild either, see the doc comment above.
        schema::snapshot_offline_rows(tx).ok()
    } else {
        None
    };
    schema::drop_core_tables(tx)?;
    if injector.fail_after_drop {
        return Err(CacheError::FaultInjected);
    }
    schema::create_core_tables(tx)?;
    if let Some(preserved) = preserved {
        let mut savepoint = tx.savepoint()?;
        match schema::restore_offline_rows(&savepoint, &preserved, infer_kind) {
            Ok(()) => savepoint.commit()?,
            Err(_) => savepoint.rollback()?,
        }
    }
    // E11/E10: every online source's rows were just wiped, so mark each
    // one's scan as unfinished; the daemon rescans them on start.
    schema::flag_online_sources_for_rescan(tx)?;
    schema::write_schema_version(tx, CURRENT_SCHEMA_VERSION)?;
    Ok(())
}

/// Runs once per [`Cache::open`] call: ensures the bootstrap tables
/// exist, then either leaves an up-to-date schema untouched, bootstraps
/// a brand-new database, or rebuilds core tables on a version mismatch
/// (F2) — via [`perform_rebuild`], the same function [`Cache::rebuild`]
/// uses, so there is exactly one rebuild code path in the crate.
///
/// Returns `Some(old_version)` when it rebuilt, else `None`, so the
/// caller can report the rebuild (see [`Cache::rebuilt_from_version`]).
fn ensure_schema(
    conn: &Connection,
    infer_kind: KindInferrer,
    injector: &FaultInjector,
) -> Result<Option<i64>, CacheError> {
    schema::assert_fts5_available(conn)?;
    schema::create_bootstrap_tables(conn)?;

    match schema::read_schema_version(conn)? {
        None => {
            // First run against this database file: no schema_version
            // row yet. Create the core tables (idempotent) and write
            // the current version — not a "rebuild" since there is
            // nothing to drop.
            schema::create_core_tables_if_not_exists(conn)?;
            schema::write_schema_version(conn, CURRENT_SCHEMA_VERSION)?;
        }
        Some(v) if v == CURRENT_SCHEMA_VERSION && !schema::core_shape_is_stale(conn)? => {
            // Version matches (and this is not a file from an earlier
            // build of v2 whose core tables had another shape, see
            // `schema::core_shape_is_stale`: that one falls through to
            // the rebuild arm below, same as a version mismatch).
            // Proceed without
            // touching existing tables' data. `IF NOT EXISTS` here is purely defensive
            // against a prior partial failure; against a healthy
            // database it is a guaranteed no-op.
            schema::create_core_tables_if_not_exists(conn)?;
            // G17: files are cached but the `^^` index is empty (written
            // by a build that did not fill it): rescan every online
            // source on this start, so the index is filled.
            if schema::fts_needs_backfill(conn)? {
                schema::flag_online_sources_for_rescan(conn)?;
            }
        }
        Some(old) => {
            let mut tx = conn.unchecked_transaction()?;
            perform_rebuild(&mut tx, injector, infer_kind)?;
            tx.commit()?;
            return Ok(Some(old));
        }
    }

    Ok(None)
}
