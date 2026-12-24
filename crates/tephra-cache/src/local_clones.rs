//! The `local_clones` table: folders of local sources that are clones of
//! a GitHub repo, and the lookups that say which one is a repo's primary
//! local copy. See `schema` for why it is durable.
//!
//! `owner` and `repo` are stored in lower case (GitHub names are not case
//! sensitive), so the lookups take any letter case. No remote URL is ever
//! stored.
//!
//! Every call but [`Cache::write_for_local_source`] and
//! [`Cache::move_local_clone`] is a single statement and starts no
//! transaction, so it works inside one the caller has open on
//! the same [`Cache`] and sees that transaction's uncommitted rows.
//!
//! Removing a source drops its rows and renaming it renames them, each in
//! the source's own transaction.

use std::path::Path;

use rusqlite::{params, Connection};

use crate::{Cache, CacheError};

/// One local clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCloneRow {
    /// The name of the local source the clone is in.
    pub source: String,
    /// The clone's folder relative to the source's root; empty for the
    /// root itself.
    pub rel_path: String,
    pub owner: String,
    pub repo: String,
    /// Whether `.git` is a file (a worktree or a submodule) rather than a
    /// folder.
    pub is_worktree: bool,
}

impl Cache {
    /// Every stored clone, by source then folder, whether or not its
    /// source is registered.
    pub fn local_clones(&self) -> Result<Vec<LocalCloneRow>, CacheError> {
        let mut stmt = self.connection().prepare(
            "SELECT source, rel_path, owner, repo, is_worktree FROM local_clones \
             ORDER BY source, rel_path",
        )?;
        let rows = stmt.query_map([], row_from_query)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Stores `clone` unless a row already has its `(source, rel_path)`,
    /// which is then left as it is. Says whether a row was added.
    pub fn insert_local_clone(&self, clone: &LocalCloneRow) -> Result<bool, CacheError> {
        let added = self.connection().execute(
            "INSERT INTO local_clones (source, rel_path, owner, repo, is_worktree) \
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (source, rel_path) DO NOTHING",
            params![
                clone.source,
                clone.rel_path,
                clone.owner.to_ascii_lowercase(),
                clone.repo.to_ascii_lowercase(),
                clone.is_worktree
            ],
        )?;
        Ok(added > 0)
    }

    /// Rewrites the row at `clone`'s `(source, rel_path)`. Says whether
    /// there was one; none is added.
    pub fn update_local_clone(&self, clone: &LocalCloneRow) -> Result<bool, CacheError> {
        let changed = self.connection().execute(
            "UPDATE local_clones SET owner = ?3, repo = ?4, is_worktree = ?5 \
             WHERE source = ?1 AND rel_path = ?2",
            params![
                clone.source,
                clone.rel_path,
                clone.owner.to_ascii_lowercase(),
                clone.repo.to_ascii_lowercase(),
                clone.is_worktree
            ],
        )?;
        Ok(changed > 0)
    }

    /// Deletes the row at `(source, rel_path)`. Says whether there was one.
    pub fn delete_local_clone(&self, source: &str, rel_path: &str) -> Result<bool, CacheError> {
        let gone = self.connection().execute(
            "DELETE FROM local_clones WHERE source = ?1 AND rel_path = ?2",
            [source, rel_path],
        )?;
        Ok(gone > 0)
    }

    /// Moves the row at `(from_source, from_rel)` to `to`'s place, with
    /// `to`'s repo and worktree flag, in one transaction. A row already
    /// there (discovery found the folder first) is replaced. Says whether
    /// there was a row to move; with none, writes nothing.
    pub fn move_local_clone(
        &self,
        from_source: &str,
        from_rel: &str,
        to: &LocalCloneRow,
    ) -> Result<bool, CacheError> {
        self.in_write_tx(|| {
            if !self.delete_local_clone(from_source, from_rel)? {
                return Ok(false);
            }
            self.delete_local_clone(&to.source, &to.rel_path)?;
            self.insert_local_clone(to)
        })
    }

    /// Runs `write` in one write transaction if the source named `source`
    /// is still the one the caller saw: registered under `source_id`, or,
    /// for `None`, no local source of that name at all. Otherwise writes
    /// nothing and returns `false`.
    pub fn write_for_local_source(
        &self,
        source: &str,
        source_id: Option<i64>,
        write: impl FnOnce(&Cache) -> Result<bool, CacheError>,
    ) -> Result<bool, CacheError> {
        self.in_write_tx(|| {
            let now = self.get_source(source)?.filter(|s| !s.is_remote());
            if now.map(|s| s.id) != source_id {
                return Ok(false);
            }
            write(self)
        })
    }

    /// Whether the source's scan has finished, and whether it has a unit at
    /// or below the folder `rel_dir` (`""`: any unit). One statement, so a
    /// rescan cannot fall between the two answers.
    pub fn indexed_below(&self, source_id: i64, rel_dir: &str) -> Result<(bool, bool), CacheError> {
        // `0` is the character after `/`: the range is what is below.
        let (lower, upper) = if rel_dir.is_empty() {
            (String::new(), None)
        } else {
            (format!("{rel_dir}/"), Some(format!("{rel_dir}0")))
        };
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM scan_state \
                 WHERE source_id = ?1 AND finished_at IS NOT NULL), \
             EXISTS (SELECT 1 FROM units \
                 WHERE source_id = ?1 AND rel_path >= ?2 AND (?3 IS NULL OR rel_path < ?3))",
            params![source_id, lower, upper],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Whether the source's scan has finished, and its unit count and
    /// highest unit id (0 with none), in one statement.
    pub fn index_signature(&self, source_id: i64) -> Result<(bool, (i64, i64)), CacheError> {
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM scan_state \
                 WHERE source_id = ?1 AND finished_at IS NOT NULL), \
             COUNT(*), COALESCE(MAX(id), 0) FROM units WHERE source_id = ?1",
            [source_id],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
        )?)
    }

    /// The path of every unit of the source.
    pub fn unit_paths(&self, source_id: i64) -> Result<Vec<String>, CacheError> {
        let mut stmt = self
            .connection()
            .prepare("SELECT rel_path FROM units WHERE source_id = ?1")?;
        let paths = stmt.query_map([source_id], |r| r.get(0))?;
        Ok(paths.collect::<Result<Vec<_>, _>>()?)
    }

    /// The primary clone of `owner/repo`: of the clones in registered
    /// sources, a `.git` folder before a `.git` file, then the fewest
    /// parts in the absolute path, then the absolute path in byte order.
    /// Worked out on each call from the cache alone; the disk is not read,
    /// so an offline source's clone still counts.
    pub fn primary_of(&self, owner: &str, repo: &str) -> Result<Option<LocalCloneRow>, CacheError> {
        primary_of(self.connection(), owner, repo)
    }

    /// Whether GitHub's copy of `owner/repo` is to be left out of the
    /// index: exactly when [`Cache::primary_of`] finds a clone.
    pub fn is_skipped(&self, owner: &str, repo: &str) -> Result<bool, CacheError> {
        Ok(self.primary_of(owner, repo)?.is_some())
    }
}

fn row_from_query(r: &rusqlite::Row<'_>) -> rusqlite::Result<LocalCloneRow> {
    Ok(LocalCloneRow {
        source: r.get(0)?,
        rel_path: r.get(1)?,
        owner: r.get(2)?,
        repo: r.get(3)?,
        is_worktree: r.get(4)?,
    })
}

fn primary_of(
    conn: &Connection,
    owner: &str,
    repo: &str,
) -> Result<Option<LocalCloneRow>, CacheError> {
    // The join leaves out rows naming no source; the NOT EXISTS leaves out
    // a source that is removed and still waiting to be purged.
    let mut stmt = conn.prepare(
        "SELECT c.source, c.rel_path, c.owner, c.repo, c.is_worktree, s.path \
         FROM local_clones c JOIN sources s ON s.name = c.source \
         WHERE c.owner = ?1 AND c.repo = ?2 \
         AND NOT EXISTS (SELECT 1 FROM deleting_sources d WHERE d.source_id = s.id)",
    )?;
    let found = stmt.query_map(
        [owner.to_ascii_lowercase(), repo.to_ascii_lowercase()],
        |r| Ok((row_from_query(r)?, r.get::<_, String>(5)?)),
    )?;
    let found = found.collect::<Result<Vec<_>, _>>()?;
    Ok(found
        .into_iter()
        .map(|(clone, root)| {
            // Joining an empty path would add a trailing separator.
            let absolute = if clone.rel_path.is_empty() {
                root
            } else {
                Path::new(&root)
                    .join(&clone.rel_path)
                    .to_string_lossy()
                    .into_owned()
            };
            let parts = Path::new(&absolute).components().count();
            (clone, parts, absolute)
        })
        .min_by(|(a, a_parts, a_path), (b, b_parts, b_path)| {
            // Source and folder only settle two rows for one folder.
            (a.is_worktree, a_parts, a_path, &a.source, &a.rel_path).cmp(&(
                b.is_worktree,
                b_parts,
                b_path,
                &b.source,
                &b.rel_path,
            ))
        })
        .map(|(clone, _, _)| clone))
}
