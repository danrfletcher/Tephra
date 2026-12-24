//! What keeping a remote source current needs from the cache (PR-6): the
//! sync cursor and the ETag it is polled with, the statuses a poll leaves,
//! and the row-level steps of applying one poll's changes.
//!
//! None of the row-level steps opens a transaction of its own: the poller
//! in `tephrad` opens ONE transaction per poll and runs them inside it,
//! together with the writes of the files it re-read, so a poll is applied
//! whole or not at all. [`Cache::reset_remote_index`] is the exception: it
//! is a whole operation of its own.

use rusqlite::params;

use crate::remote_ops::{insert_unit_for_item, remote_root, RemoteItemRow, STATUS_INDEXING};
use crate::sources::SourceStatus;
use crate::{Cache, CacheError, NewRemoteItem};

/// `remote_sources.status` of a source whose last poll could not reach the
/// remote (a connection failure, a DNS failure, a timeout, a 5xx). Its
/// index is kept and still answers.
pub const STATUS_OFFLINE: &str = "offline";
/// A source waiting out a rate limit, or whose last poll failed for a
/// reason that may pass; the reason says when it tries again.
pub const STATUS_SYNCING: &str = "syncing";
/// The token is missing or was rejected. Not `offline`.
pub const STATUS_AUTH_REQUIRED: &str = "auth_required";
/// The remote is not where it was (moved, gone, or no longer readable): a
/// person has to look. Nothing is removed and nothing is followed.
pub const STATUS_NEEDS_ATTENTION: &str = "needs_attention";

/// `remote_items.state` of a file that needs a person.
pub const ITEM_STATE_NEEDS_ATTENTION: &str = "needs_attention";

/// `remote_items.reason` of a file the remote deleted while its cached copy
/// had edits. The copy is kept; the file is no longer in the index (it has
/// no `units` row) and is not read again.
pub const REASON_DELETED_ON_REMOTE: &str = "deleted on GitHub";
/// `remote_items.reason` of a file that was deleted on the remote with an
/// edited local copy, and has since been added there again.
pub const REASON_READDED_AFTER_DELETE: &str =
    "deleted on GitHub and added again there; the local copy has edits";
/// `remote_items.reason` of a file of a repo that is skipped (it has a local
/// clone) while its cached copy had edits. The copy is kept; the file has no
/// `units` row and is not read.
pub const REASON_SKIPPED_KEPT: &str =
    "not indexed from GitHub any more; this cached copy has edits";
/// `remote_items.reason` of a file marked [`REASON_SKIPPED_KEPT`] that the
/// remote lists again: it is indexed, and the edited copy is left alone.
pub const REASON_RELISTED_KEPT: &str = "indexed from GitHub again; the cached copy has edits";

/// Whether the reason marks an edited copy kept for a file that is out of
/// the index: the remote deleted it, or its repo is skipped.
pub fn is_kept_reason(reason: Option<&str>) -> bool {
    matches!(reason, Some(REASON_DELETED_ON_REMOTE | REASON_SKIPPED_KEPT))
}

/// Whether the item is out of the index with its edited copy kept (see
/// [`is_kept_reason`]): it has a row here and no `units` row.
pub fn is_kept_deleted(item: &RemoteItemRow) -> bool {
    is_kept_reason(item.reason.as_deref())
}

impl Cache {
    /// Whether `source` has an item under `folder` (no trailing slash) that
    /// is not a kept edited copy ([`is_kept_reason`]).
    pub fn has_unkept_items_under(&self, source: &str, folder: &str) -> Result<bool, CacheError> {
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM remote_items \
             WHERE source = ?1 AND path >= ?2 AND path < ?3 \
             AND (reason IS NULL OR reason NOT IN (?4, ?5)))",
            params![
                source,
                format!("{folder}/"),
                format!("{folder}0"),
                REASON_DELETED_ON_REMOTE,
                REASON_SKIPPED_KEPT
            ],
            |r| r.get(0),
        )?)
    }
}

/// The cursor text stored in `remote_cursors.cursor`: the commit the index
/// is at and, when there is one, the ETag the remote gave for that commit.
/// `<commit>` alone is what a cursor was before the ETag was kept.
///
/// Stored as `<commit>` or `<commit>\n<etag>`: a header value cannot hold a
/// newline, so the first one is the separator.
pub fn encode_cursor(commit: &str, etag: Option<&str>) -> String {
    match etag.filter(|e| usable_etag(e)) {
        Some(etag) => format!("{commit}\n{etag}"),
        None => commit.to_string(),
    }
}

/// The commit and ETag of a stored cursor; each is `None` when absent.
pub fn decode_cursor(text: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(text) = text else {
        return (None, None);
    };
    let (commit, etag) = match text.split_once('\n') {
        Some((c, e)) => (c, Some(e)),
        None => (text, None),
    };
    (
        Some(commit.to_string()).filter(|c| !c.is_empty()),
        etag.filter(|e| usable_etag(e)).map(str::to_string),
    )
}

/// An ETag is sent back as a header value: visible ASCII and space only.
fn usable_etag(etag: &str) -> bool {
    !etag.is_empty() && etag.len() <= 256 && etag.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Where a poll resumes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollState {
    /// The commit the index is at; `None` when none is known.
    pub commit: Option<String>,
    /// The ETag to poll with; `None` makes the next poll unconditional.
    pub etag: Option<String>,
    pub index_complete: bool,
}

impl Cache {
    /// The poll state of `name`; `None` when it has no cursor row.
    pub fn remote_poll_state(&self, name: &str) -> Result<Option<PollState>, CacheError> {
        Ok(self.remote_cursor(name)?.map(|c| {
            let (commit, etag) = decode_cursor(c.cursor.as_deref());
            PollState {
                commit,
                etag,
                index_complete: c.index_complete,
            }
        }))
    }

    /// Moves the cursor of `name` to `commit` and its `etag`, at `now`. The
    /// cursor row must exist.
    pub fn set_remote_poll_state(
        &self,
        name: &str,
        commit: &str,
        etag: Option<&str>,
        now: i64,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_cursors SET cursor = ?2, updated_at = ?3 WHERE source = ?1",
            params![name, encode_cursor(commit, etag), now],
        )?;
        Ok(())
    }

    /// Advances `last_sync_at` and nothing else: what a poll the remote
    /// answered "not modified" to writes.
    pub fn set_remote_last_sync(&self, name: &str, now: i64) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_sources SET last_sync_at = ?2 WHERE name = ?1",
            params![name, now],
        )?;
        Ok(())
    }

    /// Whether an edit of `path` is waiting in the upload queue.
    pub fn has_queued_upload(&self, source: &str, path: &str) -> Result<bool, CacheError> {
        let n: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM upload_queue WHERE source = ?1 AND path = ?2",
            params![source, path],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// A GitHub file Tephra just committed (PR-15, `block.ensure_id`): the
    /// item's blob sha and size become those of the new text, so the next
    /// call finds the file as it is now and the next poll, which sees the
    /// same blob, has nothing to re-read. Nothing else on the row moves
    /// (state, kind, reason). `false` when there is no such row.
    pub fn set_remote_item_blob(
        &self,
        source: &str,
        path: &str,
        sha: &str,
        size: i64,
    ) -> Result<bool, CacheError> {
        let n = self.connection().execute(
            "UPDATE remote_items SET sha = ?3, size = ?4 WHERE source = ?1 AND path = ?2",
            params![source, path, sha, size],
        )?;
        Ok(n > 0)
    }

    /// The `reason` of the item `path` of `source`; `None` when there is no
    /// such item.
    pub fn remote_item_reason(
        &self,
        source: &str,
        path: &str,
    ) -> Result<Option<Option<String>>, CacheError> {
        let mut stmt = self
            .connection()
            .prepare_cached("SELECT reason FROM remote_items WHERE source = ?1 AND path = ?2")?;
        let mut rows = stmt.query_map(params![source, path], |r| r.get(0))?;
        Ok(rows.next().transpose()?)
    }

    /// Adds the item, or brings the row of that path to this listing (kind,
    /// sha, size). A reason from an earlier read (an LFS pointer, a blob
    /// that was gone) is cleared: the file is read again. An item whose
    /// edited copy was kept when the remote deleted the file stays
    /// `needs_attention`, with [`REASON_READDED_AFTER_DELETE`]: an edited
    /// copy is never overwritten or hidden. The same goes for a copy kept
    /// when its repo was skipped, with [`REASON_RELISTED_KEPT`], which later
    /// listings keep. A held upload (PR-11:
    /// `changed on Drive`, or Drive's own refusal) keeps its reason: only
    /// `resolve` or a new save clears it.
    pub fn upsert_remote_item(
        &self,
        source: &str,
        item: &NewRemoteItem<'_>,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "INSERT INTO remote_items (source, path, kind, sha, size, file_id, revision, state) \
             VALUES (?1, ?2, ?3, NULLIF(?4, ''), ?5, ?6, ?7, 'remote') \
             ON CONFLICT(source, path) DO UPDATE SET \
                kind = excluded.kind, sha = excluded.sha, size = excluded.size, \
                file_id = excluded.file_id, revision = excluded.revision, \
                state = CASE WHEN remote_items.reason IN (?8, ?13) THEN ?9 \
                             ELSE remote_items.state END, \
                reason = CASE WHEN remote_items.reason = ?8 THEN ?10 \
                              WHEN remote_items.reason = ?13 THEN ?14 \
                              WHEN remote_items.state = ?9 \
                                   AND (remote_items.reason IN (?11, ?14) \
                                        OR remote_items.reason LIKE ?12) \
                                THEN remote_items.reason \
                              ELSE NULL END",
            params![
                source,
                item.path,
                item.kind,
                item.sha,
                item.size,
                item.file_id,
                item.revision,
                REASON_DELETED_ON_REMOTE,
                ITEM_STATE_NEEDS_ATTENTION,
                REASON_READDED_AFTER_DELETE,
                crate::REASON_CHANGED_ON_DRIVE,
                format!("{}%", crate::UPLOAD_REFUSED_PREFIX),
                REASON_SKIPPED_KEPT,
                REASON_RELISTED_KEPT,
            ],
        )?;
        Ok(())
    }

    /// Gives items of `source` (id `source_id`) new paths, keeping their rows
    /// (and so what the index parsed out of them): the `remote_items` row,
    /// the `units` row and with it every link, heading and block that hangs
    /// on it. `moves` is `(old path, new path)`; it may swap two names, so it
    /// goes through a name nobody has first. A path that is not there is
    /// skipped. Call it inside the caller's transaction.
    pub fn rename_remote_items(
        &self,
        source: &str,
        source_id: i64,
        moves: &[(String, String)],
    ) -> Result<(), CacheError> {
        let conn = self.connection();
        for (n, (old, _)) in moves.iter().enumerate() {
            let temp = format!("\u{0}moving:{n}");
            conn.execute(
                "UPDATE remote_items SET path = ?3 WHERE source = ?1 AND path = ?2",
                params![source, old, temp],
            )?;
            conn.execute(
                "UPDATE units SET rel_path = ?3 WHERE source_id = ?1 AND rel_path = ?2",
                params![source_id, old, temp],
            )?;
            conn.execute(
                "UPDATE remote_copy_revisions SET path = ?3 WHERE source = ?1 AND path = ?2",
                params![source, old, temp],
            )?;
        }
        for (n, (_, new)) in moves.iter().enumerate() {
            let temp = format!("\u{0}moving:{n}");
            conn.execute(
                "UPDATE remote_items SET path = ?3 WHERE source = ?1 AND path = ?2",
                params![source, temp, new],
            )?;
            conn.execute(
                "UPDATE units SET rel_path = ?3 WHERE source_id = ?1 AND rel_path = ?2",
                params![source_id, temp, new],
            )?;
            conn.execute(
                "UPDATE remote_copy_revisions SET path = ?3 WHERE source = ?1 AND path = ?2",
                params![source, temp, new],
            )?;
        }
        Ok(())
    }

    /// Removes the item `path` of `source` and the pin on that file. A
    /// folder pin stays (it covers files that come later), and the upload
    /// queue is not touched.
    pub fn delete_remote_item(&self, source: &str, path: &str) -> Result<(), CacheError> {
        self.connection().execute(
            "DELETE FROM remote_items WHERE source = ?1 AND path = ?2",
            params![source, path],
        )?;
        self.connection().execute(
            "DELETE FROM remote_pins WHERE source = ?1 AND path = ?2 AND is_folder = 0",
            params![source, path],
        )?;
        self.connection().execute(
            "DELETE FROM remote_copy_revisions WHERE source = ?1 AND path = ?2",
            params![source, path],
        )?;
        Ok(())
    }

    /// The file leaves the index but its cached copy has edits and stays:
    /// the item stays too, `needs_attention` with `reason`
    /// ([`REASON_DELETED_ON_REMOTE`] or [`REASON_SKIPPED_KEPT`]).
    /// Its `units` row is the caller's to delete (the file is out of the
    /// index). The file's pin goes with it.
    pub fn keep_deleted_remote_item(
        &self,
        source: &str,
        path: &str,
        reason: &str,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_items SET state = ?3, reason = ?4 WHERE source = ?1 AND path = ?2",
            params![source, path, ITEM_STATE_NEEDS_ATTENTION, reason],
        )?;
        self.connection().execute(
            "DELETE FROM remote_pins WHERE source = ?1 AND path = ?2 AND is_folder = 0",
            params![source, path],
        )?;
        Ok(())
    }

    /// Makes the `units` row of this item what the listing alone says: the
    /// row for the path (with its links, tags, blocks, headings and index
    /// rows) is deleted and a bare one, with no content hash, is inserted.
    /// For a file that is not read now; a file that is read is written by
    /// the caller's own writer instead.
    pub fn replace_remote_unit_listing(
        &self,
        source_id: i64,
        item: &NewRemoteItem<'_>,
        max_indexed_bytes: u64,
    ) -> Result<(), CacheError> {
        if let Some(existing) = self.get_unit_by_rel_path(source_id, item.path)? {
            self.delete_unit(existing.id)?;
        }
        insert_unit_for_item(self, source_id, item, max_indexed_bytes)
    }

    /// A source whose cursor row is lost: nothing it has read is trusted to
    /// be current, so it is read again from scratch. Every `units` row of
    /// the source is deleted and made again from `remote_items` with no
    /// content, the reasons of the files that were read are cleared (not the
    /// marks of a file whose edited copy was kept), a fresh cursor row (no
    /// commit, no ETag, index not complete) is written and the source is
    /// `indexing`. One transaction; no remote call. `false` for a name that
    /// is not a remote source.
    pub fn reset_remote_index(
        &self,
        name: &str,
        now: i64,
        max_indexed_bytes: u64,
    ) -> Result<bool, CacheError> {
        let Some(remote) = self.remote_source(name)? else {
            return Ok(false);
        };
        let tx = self.connection().unchecked_transaction()?;
        let source_id = match self.get_source(name)? {
            Some(row) => row.id,
            None => {
                self.register_source(name, &remote_root(&remote.kind, name), SourceStatus::Active)?
            }
        };
        self.delete_units_for_source(source_id)?;
        for item in self
            .remote_items(name)?
            .iter()
            .filter(|i| !is_kept_deleted(i))
        {
            insert_unit_for_item(
                self,
                source_id,
                &NewRemoteItem {
                    path: &item.path,
                    kind: item.kind.as_deref().unwrap_or("text-other"),
                    sha: item.sha.as_deref().unwrap_or(""),
                    size: item.size,
                    file_id: item.file_id.as_deref(),
                    revision: item.revision.as_deref(),
                },
                max_indexed_bytes,
            )?;
        }
        self.connection().execute(
            "UPDATE remote_items SET reason = NULL WHERE source = ?1 \
             AND (reason IS NULL OR reason NOT IN (?2, ?3, ?4, ?5))",
            params![
                name,
                REASON_DELETED_ON_REMOTE,
                REASON_READDED_AFTER_DELETE,
                REASON_SKIPPED_KEPT,
                REASON_RELISTED_KEPT
            ],
        )?;
        self.connection().execute(
            "INSERT INTO remote_cursors (source, cursor, index_complete, updated_at) \
             VALUES (?1, NULL, 0, ?2) \
             ON CONFLICT(source) DO UPDATE SET cursor = NULL, index_complete = 0, updated_at = ?2",
            params![name, now],
        )?;
        self.set_remote_status(name, STATUS_INDEXING, None, None)?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_is_the_commit_alone_or_the_commit_and_the_etag() {
        assert_eq!(encode_cursor("abc", None), "abc");
        assert_eq!(encode_cursor("abc", Some("\"e1\"")), "abc\n\"e1\"");
        assert_eq!(decode_cursor(Some("abc")), (Some("abc".into()), None));
        assert_eq!(
            decode_cursor(Some("abc\nW/\"e1\"")),
            (Some("abc".into()), Some("W/\"e1\"".into()))
        );
        assert_eq!(decode_cursor(Some("")), (None, None));
        assert_eq!(decode_cursor(None), (None, None));
    }

    #[test]
    fn an_etag_that_could_not_be_a_header_value_is_not_stored_or_sent() {
        assert_eq!(encode_cursor("abc", Some("bad\r\nx: y")), "abc");
        assert_eq!(encode_cursor("abc", Some("")), "abc");
        assert_eq!(
            decode_cursor(Some("abc\nbad\ttab")),
            (Some("abc".into()), None)
        );
    }
}
