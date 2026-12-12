//! Adoption (ticket tephra-3, PR-12): a single-repo or single-folder source
//! that falls inside a whole-account source becomes a promoted child of it
//! the moment the whole source is added.
//!
//! Adoption is a `remote_promoted_roots` row and nothing else. The child
//! keeps its own `sources`, `remote_sources`, `remote_items`, `units`,
//! pins, cursor and clone rows exactly as they were, which is what lets a
//! file stay in one source only: the parent is stored without the root's
//! rows ([`crate::AdoptedRoot`]) and every later listing and poll leaves the
//! root out, as for any promoted root (PR-9).
//!
//! The rows are written by the same transaction as the whole source's
//! listing ([`Cache::add_whole_github_source_adopting`],
//! [`Cache::fill_whole_drive_source`]): the source is stored with every
//! adoption or not at all. A whole-Drive source is registered before its
//! listing (the start token has to be kept first); if the daemon dies in
//! between, the next start lists it again and writes the adoption with that
//! listing, in one transaction ([`Cache::insert_adopted_roots`]). No new
//! table, no `ALTER TABLE`.

use rusqlite::{params, OptionalExtension};

use crate::{Cache, CacheError};

/// A single source the whole source adopts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedRoot {
    /// The adopted child: its name does not change.
    pub source: String,
    /// The root's path in the parent, no trailing slash: `owner/repo` (or
    /// `owner/repo/folder`) on GitHub, a Drive path such as
    /// `My Drive/Notes/2026`.
    pub prefix: String,
    /// The Drive folder's id; `None` on GitHub.
    pub drive_folder_id: Option<String>,
}

impl Cache {
    /// Writes the `remote_promoted_roots` rows of `roots` for `parent`,
    /// inside the transaction the caller has open (it opens none). A child
    /// that already is a promoted root is left as it is, so the write can be
    /// made again after a start-up that found it cut off. The one caller
    /// outside this crate is the re-listing of a whole-Drive source whose
    /// add was cut off, which writes the adoption in the transaction that
    /// stores the listing.
    pub fn insert_adopted_roots(
        &self,
        parent: &str,
        roots: &[AdoptedRoot],
    ) -> Result<(), CacheError> {
        let mut stmt = self.connection().prepare_cached(
            "INSERT OR IGNORE INTO remote_promoted_roots \
             (source, parent_source, prefix, drive_folder_id) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for r in roots {
            stmt.execute(params![r.source, parent, r.prefix, r.drive_folder_id])?;
        }
        Ok(())
    }

    /// Whether a `remote_sources` row named `name` exists. Read-only.
    pub fn remote_source_exists(&self, name: &str) -> Result<bool, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT 1 FROM remote_sources WHERE name = ?1",
                [name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Every remote item of any source whose Drive file id is `file_id`:
    /// `(source, path)`, oldest source first. Read-only.
    pub fn remote_items_with_file_id(
        &self,
        file_id: &str,
    ) -> Result<Vec<(String, String)>, CacheError> {
        let mut stmt = self.connection().prepare_cached(
            "SELECT i.source, i.path FROM remote_items i \
             LEFT JOIN remote_sources s ON s.name = i.source \
             WHERE i.file_id = ?1 ORDER BY s.created_at, i.source",
        )?;
        let rows = stmt
            .query_map([file_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Whether `source` holds an item under the folder `prefix` (no trailing
    /// slash). Read-only; one indexed range read.
    pub fn remote_prefix_in_use(&self, source: &str, prefix: &str) -> Result<bool, CacheError> {
        let low = format!("{prefix}/");
        let high = format!("{prefix}0");
        Ok(self
            .connection()
            .query_row(
                "SELECT 1 FROM remote_items WHERE source = ?1 AND path >= ?2 AND path < ?3 LIMIT 1",
                params![source, low, high],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The path of the item of `source` whose Drive file id is `file_id`.
    /// Read-only.
    pub fn remote_item_path_by_file_id(
        &self,
        source: &str,
        file_id: &str,
    ) -> Result<Option<String>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT path FROM remote_items WHERE source = ?1 AND file_id = ?2 LIMIT 1",
                params![source, file_id],
                |r| r.get(0),
            )
            .optional()?)
    }
}
