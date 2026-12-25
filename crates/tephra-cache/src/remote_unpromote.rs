//! Remote unpromote (ticket tephra-3, PR-11): a promoted repo or Drive
//! folder folds back into the whole-account source it came out of.
//!
//! [`Cache::begin_remote_unpromote`] is the reverse of
//! [`Cache::begin_remote_promote`] and the ONE transaction: everything the
//! child holds (`units`, `remote_items`, `remote_pins`,
//! `remote_copy_stamps`, `remote_copy_revisions`) goes back to the parent
//! with the prefix in front of its path, a whole repo's
//! `remote_account_repos` row is made again for the parent, every row the
//! child still has goes (`remote_sources`, `remote_promoted_roots`, its
//! cursor, its clone state, its `sources` row), and the fix-log entry of
//! kind `unpromote` is written with the list of links to rewrite. A refusal
//! or a failure at any step leaves every table as it was.
//!
//! The one exception to "everything goes back as it is": when the child's
//! fetched copies stay behind in its kept git clone
//! ([`NewRemoteUnpromote::copies_left_behind`]), the items that had a copy
//! are `remote` again (pins kept) and their copy stamps and revisions go,
//! so no row points at a file the parent's cache directory does not have.
//!
//! Nothing is written outside the cache database: the clone and the cached
//! files are the daemon's (`tephrad::remote::unpromote`), and the clone is
//! never touched by this crate.
//!
//! [`Cache::simulate_remote_unpromote`] runs the same row writes inside a
//! savepoint it always rolls back: the graph as it will be once the child
//! is folded back, which the fix engine reads to work out the link
//! rewrites.

use std::fmt;

use rusqlite::params;

use crate::fix_log::{self, NewFixLog};
use crate::pending_fixes::{self, NewPendingFix};
use crate::remote_promote::split_github_prefix;
use crate::{Cache, CacheError};

/// Where [`NewRemoteUnpromote::fail_after`] stops the transaction: a
/// test-only seam, like [`crate::RemotePromoteStep`]. Production code
/// always passes `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteUnpromoteStep {
    /// After the `remote_items` rows went back.
    Items,
    /// After the `units` rows went back.
    Units,
    /// After the pins, copy stamps and copy revisions went back.
    Bookkeeping,
}

/// What the parent's list says of a repo that was promoted out of it: the
/// row that is made again for it. Only the default branch, whether the
/// account can push and whether the repo is archived are known; the poll
/// that reads the repo next fills in the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoListing {
    pub default_branch: Option<String>,
    pub can_push: bool,
    pub archived: bool,
}

/// What [`Cache::begin_remote_unpromote`] writes.
#[derive(Debug, Clone)]
pub struct NewRemoteUnpromote<'a> {
    /// The promoted child that folds back.
    pub name: &'a str,
    /// The whole-account source that takes it.
    pub parent: &'a str,
    /// Where the root goes in the parent, no trailing slash, in the
    /// spelling the parent's rows have: `owner/repo`, or the Drive
    /// folder's CURRENT path (the stored one can be stale).
    pub prefix: &'a str,
    /// The repo's row for the parent's list (a whole GitHub repo only).
    /// `None` makes a row with no branch that cannot be written to, which
    /// the next poll replaces.
    pub listing: Option<&'a RepoListing>,
    /// When the unpromote was made (Unix seconds).
    pub created_at: i64,
    /// The fix-log entry of kind `unpromote`.
    pub log: &'a NewFixLog,
    /// The links to rewrite, which the fix engine works through.
    pub pending: &'a [NewPendingFix],
    /// The child's fetched copies do not go back to the parent's cache
    /// directory (the child's git clone is kept as it is: they are in it).
    /// Every item that said it had a copy is `remote` again, its pin (if
    /// any) kept so it is downloaded again, and the copy stamps and
    /// revisions of those copies are dropped.
    pub copies_left_behind: bool,
    /// Test-only: fail with [`CacheError::FaultInjected`] after this step.
    pub fail_after: Option<RemoteUnpromoteStep>,
}

/// What [`Cache::begin_remote_unpromote`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUnpromoted {
    /// The fix-log entry's id (0 in a simulation, where none is written).
    pub fix_id: i64,
    pub items_moved: usize,
    pub units_moved: usize,
    pub pins_moved: usize,
    pub stamps_moved: usize,
    pub revisions_moved: usize,
    /// The branch the child tracked (`None` on Drive).
    pub child_branch: Option<String>,
}

/// Why [`Cache::begin_remote_unpromote`] did not fold the child back. Each
/// is a refusal that wrote nothing, except [`RemoteUnpromoteError::Cache`]
/// (which rolled back).
#[derive(Debug)]
pub enum RemoteUnpromoteError {
    Cache(CacheError),
    /// The source is no promoted remote root, or its parent is gone.
    NotPromoted(String),
    /// The child holds edits queued for upload: they would be left behind.
    QueuedUploads {
        count: usize,
    },
    /// Sources were promoted out of the child.
    HasChildren {
        children: Vec<String>,
    },
    /// A row of the parent already sits where a row of the child would go.
    Collides {
        what: &'static str,
    },
    /// The child's repo `owner/repo` has a local clone: the child is
    /// suspended and has no units, so no link naming it could be rewritten.
    SkippedLocalPrimary(String),
}

impl fmt::Display for RemoteUnpromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemoteUnpromoteError::Cache(e) => write!(f, "{e}"),
            RemoteUnpromoteError::NotPromoted(n) => {
                write!(f, "the source \"{n}\" was not promoted out of another")
            }
            RemoteUnpromoteError::QueuedUploads { count } => {
                write!(f, "{count} edit(s) in it are queued for upload")
            }
            RemoteUnpromoteError::HasChildren { children } => {
                write!(
                    f,
                    "sources were promoted out of it: {}",
                    children.join(", ")
                )
            }
            RemoteUnpromoteError::Collides { what } => {
                write!(
                    f,
                    "the parent already holds {what} where the child's would go"
                )
            }
            RemoteUnpromoteError::SkippedLocalPrimary(r) => write!(f, "{r} has a local clone"),
        }
    }
}

impl std::error::Error for RemoteUnpromoteError {}

impl From<CacheError> for RemoteUnpromoteError {
    fn from(e: CacheError) -> Self {
        RemoteUnpromoteError::Cache(e)
    }
}

impl From<rusqlite::Error> for RemoteUnpromoteError {
    fn from(e: rusqlite::Error) -> Self {
        RemoteUnpromoteError::Cache(CacheError::from(e))
    }
}

/// A move that ran into a row of the parent: a refusal, not a failure.
fn moved(e: rusqlite::Error, what: &'static str) -> RemoteUnpromoteError {
    match &e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            RemoteUnpromoteError::Collides { what }
        }
        _ => RemoteUnpromoteError::Cache(CacheError::from(e)),
    }
}

impl Cache {
    /// The queued uploads of `source`, whatever the path.
    pub fn queued_uploads(&self, source: &str) -> Result<usize, CacheError> {
        let n: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM upload_queue WHERE source = ?1",
            [source],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// The sources promoted out of `source`, of either kind of promote
    /// (a local folder's, or a repo's or a Drive folder's).
    pub fn promoted_children_of(&self, source: &str) -> Result<Vec<String>, CacheError> {
        let mut names: Vec<String> = self
            .promoted_roots_of(source)?
            .into_iter()
            .map(|r| r.source)
            .collect();
        names.extend(
            self.remote_promoted_roots_of(source)?
                .into_iter()
                .map(|r| r.source),
        );
        Ok(names)
    }

    /// Folds the promoted child back into its parent, in ONE transaction
    /// (see the module docs).
    pub fn begin_remote_unpromote(
        &self,
        new: &NewRemoteUnpromote<'_>,
    ) -> Result<RemoteUnpromoted, RemoteUnpromoteError> {
        let tx = self.connection().unchecked_transaction()?;
        let done = self.apply_remote_unpromote(new)?;
        let fix_id = fix_log::insert(&tx, new.log)?;
        for p in new.pending {
            pending_fixes::insert(&tx, fix_id, p, new.created_at)?;
        }
        tx.commit()?;
        Ok(RemoteUnpromoted { fix_id, ..done })
    }

    /// Runs `read` against this cache as it will be once the child is
    /// folded back, then puts everything back: nothing is left behind,
    /// whatever `read` returns. The log entry and the pending list are not
    /// written.
    pub fn simulate_remote_unpromote<T>(
        &self,
        new: &NewRemoteUnpromote<'_>,
        read: impl FnOnce(&Cache) -> T,
    ) -> Result<T, RemoteUnpromoteError> {
        let conn = self.connection();
        conn.execute_batch("SAVEPOINT simulate_remote_unpromote")?;
        let result = (|| {
            self.apply_remote_unpromote(new)?;
            Ok(read(self))
        })();
        conn.execute_batch(
            "ROLLBACK TO SAVEPOINT simulate_remote_unpromote; \
             RELEASE SAVEPOINT simulate_remote_unpromote",
        )?;
        result
    }

    /// The row writes of the fold-back, inside the transaction (or
    /// savepoint) the caller has open.
    fn apply_remote_unpromote(
        &self,
        new: &NewRemoteUnpromote<'_>,
    ) -> Result<RemoteUnpromoted, RemoteUnpromoteError> {
        let conn = self.connection();
        let not_promoted = || RemoteUnpromoteError::NotPromoted(new.name.to_string());

        let root = self
            .remote_promoted_root(new.name)?
            .filter(|r| r.parent_source == new.parent)
            .ok_or_else(not_promoted)?;
        let child_src = self.get_source(new.name)?.ok_or_else(not_promoted)?;
        let parent_src = self.get_source(new.parent)?.ok_or_else(not_promoted)?;
        let child = self.remote_source(new.name)?.ok_or_else(not_promoted)?;
        if self.remote_source(new.parent)?.is_none() {
            return Err(not_promoted());
        }

        let children = self.promoted_children_of(new.name)?;
        if !children.is_empty() {
            return Err(RemoteUnpromoteError::HasChildren { children });
        }
        let queued = self.queued_uploads(new.name)?;
        if queued > 0 {
            return Err(RemoteUnpromoteError::QueuedUploads { count: queued });
        }
        // Looked at here too: a clone can be stored while the caller waits
        // for GitHub.
        if root.drive_folder_id.is_none() {
            if let Some((owner, repo)) = child.target.split_once('/') {
                if self.is_skipped(owner, repo)? {
                    return Err(RemoteUnpromoteError::SkippedLocalPrimary(
                        child.target.clone(),
                    ));
                }
            }
        }

        let prefix = new.prefix;
        if new.copies_left_behind {
            // Before the move, so only the child's own rows are touched. A
            // reason a copy left (not pushed, ...) belongs to the copy.
            conn.execute(
                "UPDATE remote_items SET state = ?2, reason = NULL \
                 WHERE source = ?1 AND state IN (?3, ?4, ?5, ?6)",
                params![
                    new.name,
                    crate::ITEM_STATE_REMOTE,
                    crate::ITEM_STATE_CACHED,
                    crate::ITEM_STATE_PINNED,
                    crate::ITEM_STATE_PENDING_UPLOAD,
                    crate::ITEM_STATE_NOT_PUSHED
                ],
            )?;
            conn.execute(
                "DELETE FROM remote_copy_stamps WHERE source = ?1",
                [new.name],
            )?;
            conn.execute(
                "DELETE FROM remote_copy_revisions WHERE source = ?1",
                [new.name],
            )?;
        }
        let items_moved = conn
            .execute(
                "UPDATE remote_items SET source = ?1, path = ?2 || '/' || path WHERE source = ?3",
                params![new.parent, prefix, new.name],
            )
            .map_err(|e| moved(e, "a file"))?;
        if new.fail_after == Some(RemoteUnpromoteStep::Items) {
            return Err(CacheError::FaultInjected.into());
        }
        let units_moved = conn
            .execute(
                "UPDATE units SET source_id = ?1, rel_path = ?2 || '/' || rel_path \
                 WHERE source_id = ?3",
                params![parent_src.id, prefix, child_src.id],
            )
            .map_err(|e| moved(e, "a note"))?;
        if new.fail_after == Some(RemoteUnpromoteStep::Units) {
            return Err(CacheError::FaultInjected.into());
        }

        // Pins: the child's root pin (path '') is the folder's own pin. A
        // pin the parent already has at that path stays the parent's; the
        // child's duplicate goes with the rest of its rows below.
        let pins_moved = conn.execute(
            "UPDATE OR IGNORE remote_pins SET source = ?1, \
             path = CASE WHEN path = '' THEN ?2 ELSE ?2 || '/' || path END \
             WHERE source = ?3",
            params![new.parent, prefix, new.name],
        )?;
        let stamps_moved = conn
            .execute(
                "UPDATE remote_copy_stamps SET source = ?1, path = ?2 || '/' || path \
                 WHERE source = ?3",
                params![new.parent, prefix, new.name],
            )
            .map_err(|e| moved(e, "a copy stamp"))?;
        let revisions_moved = conn
            .execute(
                "UPDATE remote_copy_revisions SET source = ?1, path = ?2 || '/' || path \
                 WHERE source = ?3",
                params![new.parent, prefix, new.name],
            )
            .map_err(|e| moved(e, "a copy revision"))?;
        if new.fail_after == Some(RemoteUnpromoteStep::Bookkeeping) {
            return Err(CacheError::FaultInjected.into());
        }

        // A whole repo is on the parent's list again. The row has no head
        // and no push time, so the next poll reads the repo again and the
        // repo's default branch is what the parent holds from then on.
        if root.drive_folder_id.is_none() && child.subpath.is_none() {
            if let Some((owner, repo, None)) = split_github_prefix(prefix) {
                let (branch, can_push, archived) = match new.listing {
                    Some(l) => (l.default_branch.as_deref(), l.can_push, l.archived),
                    None => (None, false, false),
                };
                conn.execute(
                    "INSERT OR REPLACE INTO remote_account_repos \
                     (source, owner, repo, default_branch, head_sha, pushed_at, \
                      can_push, archived, fork) \
                     VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, 0)",
                    params![new.parent, owner, repo, branch, can_push, archived],
                )?;
            }
        }

        // What the child still has goes: its registry rows, its cursor, the
        // clone's state and the rest.
        conn.execute(
            "DELETE FROM scan_state WHERE source_id = ?1",
            [child_src.id],
        )?;
        for (table, column) in crate::REMOTE_SOURCE_TABLES {
            conn.execute(
                &format!("DELETE FROM {table} WHERE {column} = ?1"),
                [new.name],
            )?;
        }
        conn.execute("DELETE FROM sources WHERE id = ?1", [child_src.id])?;

        Ok(RemoteUnpromoted {
            fix_id: 0,
            items_moved,
            units_moved,
            pins_moved,
            stamps_moved,
            revisions_moved,
            child_branch: child.branch,
        })
    }
}
