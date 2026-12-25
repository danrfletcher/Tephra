//! Remote promote (ticket tephra-3, PR-9): a repo of a whole-account GitHub
//! source, or a folder of a whole-Drive source, becomes a source of its own.
//!
//! [`Cache::begin_remote_promote`] is the ONE transaction. It writes the
//! child's `sources` and `remote_sources` rows, moves everything the parent
//! holds under the promoted prefix to the child (`units`, `remote_items`,
//! `remote_pins`, `remote_copy_stamps`, `remote_copy_revisions`), gives the
//! child its clone state, creates the child's `remote_cursors` row, writes
//! the `remote_promoted_roots` row (with the folder id on Drive), and logs
//! the fix-log entry of kind `promote` with the list of links to rewrite.
//! A failure at any step rolls the whole thing back: every table is as it
//! was.
//!
//! The rows keep their ids where they have one: a unit changes its
//! `source_id` and `rel_path` in place, so no link, tag or block row has to
//! move and no unit id changes. Paths lose the prefix: the child's paths
//! are relative to the repo root (GitHub) or to the folder (Drive).
//!
//! The moves are never destructive: no row is deleted but the parent's
//! `remote_account_repos` row of a promoted repo (the child holds the repo's
//! head now), and nothing is written outside the cache database. The files
//! of the content cache are moved by the daemon afterwards, never by this
//! crate (`tephrad::remote::promote`).
//!
//! The same function, with a savepoint it always rolls back
//! ([`Cache::simulate_remote_promote`]), shows the cache as it will be once
//! the promote is done: the fix engine reads the graph from it to work out
//! which links change.
//!
//! The tables here are the ones earlier PRs made: no `ALTER TABLE`, no new
//! table, no schema-version change.

use std::fmt;

use rusqlite::{params, OptionalExtension};

use crate::fix_log::{self, NewFixLog};
use crate::pending_fixes::{self, NewPendingFix};
use crate::remote_ops::{remote_root, STATUS_ACTIVE};
use crate::sources::SourceStatus;
use crate::{Cache, CacheError};

/// One `remote_promoted_roots` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePromotedRoot {
    /// The promoted child.
    pub source: String,
    /// The whole-account source the root was promoted out of.
    pub parent_source: String,
    /// The root's path in the parent when it was promoted, no trailing
    /// slash: `owner/repo` on GitHub, a Drive path such as
    /// `My Drive/Notes/2026`. On Drive it can be stale (the folder was
    /// renamed or moved since): the folder id is what excludes it.
    pub prefix: String,
    /// The Drive folder's id; `None` on GitHub.
    pub drive_folder_id: Option<String>,
}

/// Where [`NewRemotePromote::fail_after`] stops the transaction: a test-only
/// seam, like [`crate::FaultInjector`]. Production code always passes
/// `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemotePromoteStep {
    /// After the `remote_items` rows moved.
    Items,
    /// After the `units` rows moved.
    Units,
    /// After the pins, copy stamps and copy revisions moved.
    Bookkeeping,
    /// After the child's cursor row was written.
    Cursor,
}

/// What [`Cache::begin_remote_promote`] writes.
#[derive(Debug, Clone)]
pub struct NewRemotePromote<'a> {
    /// The whole-account source the root is in.
    pub parent: &'a str,
    /// The new source's name.
    pub name: &'a str,
    /// The root's path in the parent, no trailing slash, in the spelling the
    /// parent's rows have: `owner/repo` or `My Drive/Notes/2026`.
    pub prefix: &'a str,
    /// The child's `remote_sources.target`: `owner/repo`, or the folder id.
    pub target: &'a str,
    /// The Drive folder's id (also kept in `remote_promoted_roots`); `None`
    /// on GitHub.
    pub drive_folder_id: Option<&'a str>,
    /// The id of the Shared Drive the folder is in (the child's `branch`);
    /// `None` for a folder of My Drive, one shared from somebody's My
    /// Drive, and every GitHub repo (which takes the repo's default branch
    /// from the parent's `remote_account_repos` row).
    pub shared_drive: Option<&'a str>,
    /// When the promote was made (Unix seconds).
    pub created_at: i64,
    /// The fix-log entry of kind `promote`.
    pub log: &'a NewFixLog,
    /// The links to rewrite, which the fix engine works through.
    pub pending: &'a [NewPendingFix],
    /// Test-only: fail with [`CacheError::FaultInjected`] after this step.
    pub fail_after: Option<RemotePromoteStep>,
}

/// What [`Cache::begin_remote_promote`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePromoted {
    /// The child's `sources.id`.
    pub source_id: i64,
    /// The fix-log entry's id; `None` for a call that found the promote
    /// already made (`already`).
    pub fix_id: Option<i64>,
    /// `true` when the child already was this promote: nothing was
    /// written.
    pub already: bool,
    pub items_moved: usize,
    pub units_moved: usize,
    pub pins_moved: usize,
    pub stamps_moved: usize,
    pub revisions_moved: usize,
    /// The commit (GitHub) or feed token (Drive) the child resumes from.
    pub cursor: Option<String>,
}

/// Why [`Cache::begin_remote_promote`] did not promote. Each is a refusal
/// that wrote nothing, except [`RemotePromoteError::Cache`].
#[derive(Debug)]
pub enum RemotePromoteError {
    /// The cache failed (the transaction was rolled back).
    Cache(CacheError),
    /// The parent is not a remote source.
    NoParent(String),
    /// A source of the new name exists already.
    NameTaken(String),
    /// Another child already holds this repo or folder.
    AlreadyPromoted { child: String },
    /// The prefix is above an existing child's root (E4).
    CoversChild { child: String },
    /// The prefix holds queued uploads: they would be left behind.
    QueuedUploads { count: usize },
    /// The parent has no repo `owner/repo` (GitHub).
    NoSuchRepo(String),
    /// The parent has no item in the folder of a repo (GitHub, PR-10).
    NoSuchFolder(String),
    /// The repo `owner/repo` has a local clone, which is the primary copy
    /// ([`Cache::is_skipped`]).
    SkippedLocalPrimary(String),
}

impl fmt::Display for RemotePromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemotePromoteError::Cache(e) => write!(f, "{e}"),
            RemotePromoteError::NoParent(p) => write!(f, "no remote source named \"{p}\""),
            RemotePromoteError::NameTaken(n) => {
                write!(f, "a source named \"{n}\" is already registered")
            }
            RemotePromoteError::AlreadyPromoted { child } => {
                write!(f, "that is already the source \"{child}\"")
            }
            RemotePromoteError::CoversChild { child } => {
                write!(f, "it holds the promoted source \"{child}\"")
            }
            RemotePromoteError::QueuedUploads { count } => {
                write!(f, "{count} edit(s) in it are queued for upload")
            }
            RemotePromoteError::NoSuchRepo(r) => write!(f, "the account has no repo \"{r}\""),
            RemotePromoteError::NoSuchFolder(p) => write!(f, "there is no folder \"{p}\""),
            RemotePromoteError::SkippedLocalPrimary(r) => write!(f, "{r} has a local clone"),
        }
    }
}

impl std::error::Error for RemotePromoteError {}

impl From<CacheError> for RemotePromoteError {
    fn from(e: CacheError) -> Self {
        RemotePromoteError::Cache(e)
    }
}

impl From<rusqlite::Error> for RemotePromoteError {
    fn from(e: rusqlite::Error) -> Self {
        RemotePromoteError::Cache(CacheError::from(e))
    }
}

/// The paths under `prefix`: `path >= "prefix/" AND path < "prefix0"`
/// (`0` is the character after `/`), and the 1-based character at which
/// the path below the prefix starts.
fn range_of(prefix: &str) -> (String, String, i64) {
    let lower = format!("{prefix}/");
    let upper = format!("{prefix}0");
    let keep_from = lower.chars().count() as i64 + 1;
    (lower, upper, keep_from)
}

/// A GitHub root's path split into `(owner, repo, folder in the repo)`:
/// `owner/repo` is a whole repo, `owner/repo/docs/api` the folder `docs/api`
/// of it. `None` for a path with no repo in it.
pub fn split_github_prefix(prefix: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut parts = prefix.splitn(3, '/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner, repo, parts.next().filter(|s| !s.is_empty())))
}

fn root_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemotePromotedRoot> {
    Ok(RemotePromotedRoot {
        source: r.get(0)?,
        parent_source: r.get(1)?,
        prefix: r.get(2)?,
        drive_folder_id: r.get(3)?,
    })
}

impl Cache {
    /// Every promoted root of the whole-account sources, oldest first.
    pub fn remote_promoted_roots(&self) -> Result<Vec<RemotePromotedRoot>, CacheError> {
        let mut stmt = self.connection().prepare_cached(
            "SELECT source, parent_source, prefix, drive_folder_id \
             FROM remote_promoted_roots ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map([], root_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The roots `parent` no longer lists: its children's rows, oldest
    /// first. A row whose child is gone (the child was removed) is not
    /// here: the root belongs to the parent again.
    pub fn remote_promoted_roots_of(
        &self,
        parent: &str,
    ) -> Result<Vec<RemotePromotedRoot>, CacheError> {
        let mut stmt = self.connection().prepare_cached(
            "SELECT r.source, r.parent_source, r.prefix, r.drive_folder_id \
             FROM remote_promoted_roots r \
             JOIN remote_sources c ON c.name = r.source \
             WHERE r.parent_source = ?1 ORDER BY r.rowid",
        )?;
        let rows = stmt
            .query_map([parent], root_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// `true` when `owner/repo` of the whole-account source `parent` is a
    /// promoted root: its rows are the child's, and the parent's listings
    /// and polls leave it out. Compared without regard to case, like every
    /// GitHub name.
    pub fn remote_repo_promoted(
        &self,
        parent: &str,
        owner: &str,
        repo: &str,
    ) -> Result<bool, CacheError> {
        let wanted = format!("{owner}/{repo}").to_lowercase();
        Ok(self
            .remote_promoted_roots_of(parent)?
            .iter()
            .any(|r| r.drive_folder_id.is_none() && r.prefix.to_lowercase() == wanted))
    }

    /// The folders of the repo `owner/repo` of the whole-account source
    /// `parent` that were promoted (PR-10), as paths from the source's root
    /// (`owner/repo/docs/api`). The repo's listing and poll leave what is
    /// under them out. The repo is compared without regard to case.
    pub fn remote_promoted_folders(
        &self,
        parent: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<String>, CacheError> {
        let wanted = format!("{owner}/{repo}").to_lowercase();
        Ok(self
            .remote_promoted_roots_of(parent)?
            .into_iter()
            .filter(|r| r.drive_folder_id.is_none())
            .filter(|r| {
                split_github_prefix(&r.prefix).is_some_and(|(o, n, folder)| {
                    folder.is_some() && format!("{o}/{n}").to_lowercase() == wanted
                })
            })
            .map(|r| r.prefix)
            .collect())
    }

    /// The promoted Drive folder ids of the whole-Drive source `parent`:
    /// the folders its listings and polls leave out, whatever they are
    /// called or wherever they have been moved to since.
    pub fn remote_promoted_folder_ids(&self, parent: &str) -> Result<Vec<String>, CacheError> {
        Ok(self
            .remote_promoted_roots_of(parent)?
            .into_iter()
            .filter_map(|r| r.drive_folder_id)
            .collect())
    }

    /// The promoted root `child` is, if it is one.
    pub fn remote_promoted_root(
        &self,
        child: &str,
    ) -> Result<Option<RemotePromotedRoot>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT source, parent_source, prefix, drive_folder_id \
                 FROM remote_promoted_roots WHERE source = ?1",
                [child],
                root_from_row,
            )
            .optional()?)
    }

    /// How many uploads of `source` are queued under `prefix` (a path, no
    /// trailing slash).
    pub fn queued_uploads_under(&self, source: &str, prefix: &str) -> Result<usize, CacheError> {
        let (lower, upper, _) = range_of(prefix);
        let n: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM upload_queue WHERE source = ?1 AND path >= ?2 AND path < ?3",
            params![source, lower, upper],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// How many items of `source` are under `prefix` (a folder, no trailing
    /// slash), whole path segments only: `docs` is not `docs-old`.
    pub fn remote_items_under(&self, source: &str, prefix: &str) -> Result<usize, CacheError> {
        let (lower, upper, _) = range_of(prefix);
        let n: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM remote_items WHERE source = ?1 AND path >= ?2 AND path < ?3",
            params![source, lower, upper],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Whether `source` holds an item (a file) at exactly `path`.
    pub fn remote_item_exists(&self, source: &str, path: &str) -> Result<bool, CacheError> {
        let n: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM remote_items WHERE source = ?1 AND path = ?2",
            params![source, path],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Up to `limit` files under `prefix` (no trailing slash) that have a
    /// remote id, the ones nearest the folder first: `(path, file id)`.
    /// What a promote of a Drive folder finds the folder's id from: the
    /// parent of any file in it is the folder, and Drive says so.
    pub fn remote_files_under(
        &self,
        source: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, CacheError> {
        let (lower, upper, _) = range_of(prefix);
        let mut stmt = self.connection().prepare(
            "SELECT path, file_id FROM remote_items \
             WHERE source = ?1 AND path >= ?2 AND path < ?3 AND file_id IS NOT NULL \
             ORDER BY LENGTH(path) - LENGTH(REPLACE(path, '/', '')), path LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![source, lower, upper, limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// The promote of a repo or folder of a whole-account source, in ONE
    /// transaction (see the module doc). Refusals write nothing. A second
    /// call for the same child, parent and prefix finds the promote made
    /// and writes nothing (`already`).
    pub fn begin_remote_promote(
        &self,
        new: &NewRemotePromote<'_>,
    ) -> Result<RemotePromoted, RemotePromoteError> {
        let tx = self.connection().unchecked_transaction()?;
        let done = self.apply_remote_promote(new)?;
        if done.already {
            return Ok(done);
        }
        let fix_id = fix_log::insert(&tx, new.log)?;
        for p in new.pending {
            pending_fixes::insert(&tx, fix_id, p, new.created_at)?;
        }
        tx.commit()?;
        Ok(RemotePromoted {
            fix_id: Some(fix_id),
            ..done
        })
    }

    /// Runs `read` against this cache as it will be once the promote is done
    /// (rows moved, child registered), then puts everything back: nothing is
    /// left behind, whatever `read` returns. The log entry and the pending
    /// list are not written.
    pub fn simulate_remote_promote<T>(
        &self,
        new: &NewRemotePromote<'_>,
        read: impl FnOnce(&Cache) -> T,
    ) -> Result<T, RemotePromoteError> {
        let conn = self.connection();
        conn.execute_batch("SAVEPOINT simulate_remote_promote")?;
        let result = (|| {
            self.apply_remote_promote(new)?;
            Ok(read(self))
        })();
        conn.execute_batch(
            "ROLLBACK TO SAVEPOINT simulate_remote_promote; \
             RELEASE SAVEPOINT simulate_remote_promote",
        )?;
        result
    }

    /// The row writes of a promote, inside the transaction (or savepoint)
    /// the caller has open.
    fn apply_remote_promote(
        &self,
        new: &NewRemotePromote<'_>,
    ) -> Result<RemotePromoted, RemotePromoteError> {
        let conn = self.connection();
        let github = new.drive_folder_id.is_none();

        // The child may be this very promote, made before.
        if let Some(root) = self.remote_promoted_root(new.name)? {
            let child = self.get_source(new.name)?;
            if let (true, Some(child)) = (
                root.parent_source == new.parent && root.prefix == new.prefix,
                child,
            ) {
                return Ok(RemotePromoted {
                    source_id: child.id,
                    fix_id: None,
                    already: true,
                    items_moved: 0,
                    units_moved: 0,
                    pins_moved: 0,
                    stamps_moved: 0,
                    revisions_moved: 0,
                    cursor: self.remote_cursor(new.name)?.and_then(|c| c.cursor),
                });
            }
        }

        let Some(parent_row) = self.remote_source(new.parent)? else {
            return Err(RemotePromoteError::NoParent(new.parent.to_string()));
        };
        let Some(parent_src) = self.get_source(new.parent)? else {
            return Err(RemotePromoteError::NoParent(new.parent.to_string()));
        };
        if self.get_source(new.name)?.is_some() {
            return Err(RemotePromoteError::NameTaken(new.name.to_string()));
        }

        // A root some other child holds, or one of this prefix's children
        // (E4).
        for root in self.remote_promoted_roots_of(new.parent)? {
            let same = root.prefix == new.prefix
                || new.prefix.starts_with(&format!("{}/", root.prefix))
                || matches!((&root.drive_folder_id, new.drive_folder_id),
                    (Some(a), Some(b)) if a == b);
            if same {
                return Err(RemotePromoteError::AlreadyPromoted { child: root.source });
            }
            if root.prefix.starts_with(&format!("{}/", new.prefix)) {
                return Err(RemotePromoteError::CoversChild { child: root.source });
            }
        }
        let queued = self.queued_uploads_under(new.parent, new.prefix)?;
        if queued > 0 {
            return Err(RemotePromoteError::QueuedUploads { count: queued });
        }

        // What the child starts from: a GitHub repo's head and default
        // branch (the parent's row), a Drive folder's feed position (the
        // parent's: the rows are as of it). A whole repo leaves the parent's
        // list with the promote; a folder of a repo (PR-10) does not: the
        // repo stays the parent's, minus the folder.
        let mut subpath: Option<String> = None;
        let (branch, cursor): (Option<String>, Option<String>) = if github {
            let (owner, repo, sub) = split_github_prefix(new.prefix)
                .ok_or_else(|| RemotePromoteError::NoSuchRepo(new.prefix.to_string()))?;
            let row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT default_branch, head_sha FROM remote_account_repos \
                     WHERE source = ?1 AND owner = ?2 AND repo = ?3",
                    params![new.parent, owner, repo],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((branch, head)) = row else {
                return Err(RemotePromoteError::NoSuchRepo(new.prefix.to_string()));
            };
            // Looked at here too: a clone can be stored after the caller's
            // own check.
            if self.is_skipped(owner, repo)? {
                return Err(RemotePromoteError::SkippedLocalPrimary(format!(
                    "{owner}/{repo}"
                )));
            }
            match sub {
                None => {
                    conn.execute(
                        "DELETE FROM remote_account_repos \
                         WHERE source = ?1 AND owner = ?2 AND repo = ?3",
                        params![new.parent, owner, repo],
                    )?;
                }
                Some(sub) => {
                    // Nothing to promote: no item of the parent is in the
                    // folder.
                    if self.remote_items_under(new.parent, new.prefix)? == 0 {
                        return Err(RemotePromoteError::NoSuchFolder(new.prefix.to_string()));
                    }
                    subpath = Some(sub.to_string());
                }
            }
            (branch, head)
        } else {
            (
                new.shared_drive.map(str::to_string),
                self.remote_cursor(new.parent)?.and_then(|c| c.cursor),
            )
        };

        // The child's rows.
        let source_id = match self.register_source(
            new.name,
            &remote_root(&parent_row.kind, new.name),
            SourceStatus::Active,
        ) {
            Ok(id) => id,
            Err(CacheError::DuplicateSource(n)) => return Err(RemotePromoteError::NameTaken(n)),
            Err(e) => return Err(e.into()),
        };
        conn.execute(
            "INSERT INTO remote_sources \
             (name, kind, target, branch, cache, status, status_reason, created_at, last_sync_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?7)",
            params![
                new.name,
                parent_row.kind,
                new.target,
                branch,
                parent_row.cache,
                STATUS_ACTIVE,
                new.created_at
            ],
        )?;

        if let Some(sub) = &subpath {
            // The folder the child is limited to. No account: the row is
            // not a whole-account source's.
            conn.execute(
                "INSERT INTO remote_source_options \
                 (source, account, include_orgs, include_forks, include_shared_drives, \
                  include_shared_with_me, subpath) VALUES (?1, NULL, 1, 1, 1, 1, ?2)",
                params![new.name, sub],
            )?;
        }

        let (lower, upper, keep_from) = range_of(new.prefix);
        let items_moved = conn.execute(
            "UPDATE remote_items SET source = ?1, path = substr(path, ?2) \
             WHERE source = ?3 AND path >= ?4 AND path < ?5",
            params![new.name, keep_from, new.parent, lower, upper],
        )?;
        if new.fail_after == Some(RemotePromoteStep::Items) {
            return Err(CacheError::FaultInjected.into());
        }
        let units_moved = conn.execute(
            "UPDATE units SET source_id = ?1, rel_path = substr(rel_path, ?2) \
             WHERE source_id = ?3 AND rel_path >= ?4 AND rel_path < ?5",
            params![source_id, keep_from, parent_src.id, lower, upper],
        )?;
        if new.fail_after == Some(RemotePromoteStep::Units) {
            return Err(CacheError::FaultInjected.into());
        }

        // Pins: the ones inside move; a folder pin on the root itself is the
        // child's root pin; a folder pin above the root is kept by the
        // parent, and the child gets a root pin so what it kept stays kept.
        let above: Option<i64> = self
            .remote_pins(new.parent)?
            .into_iter()
            .filter(|p| p.is_folder && p.path != new.prefix)
            .filter(|p| crate::pin_covers(&p.path, true, &format!("{}/", new.prefix)))
            .map(|p| p.created_at)
            .min();
        let mut pins_moved = conn.execute(
            "UPDATE remote_pins SET source = ?1, path = substr(path, ?2) \
             WHERE source = ?3 AND path >= ?4 AND path < ?5",
            params![new.name, keep_from, new.parent, lower, upper],
        )?;
        pins_moved += conn.execute(
            "UPDATE remote_pins SET source = ?1, path = '' \
             WHERE source = ?2 AND path = ?3 AND is_folder = 1",
            params![new.name, new.parent, new.prefix],
        )?;
        if let Some(created) = above {
            pins_moved += conn.execute(
                "INSERT OR IGNORE INTO remote_pins (source, path, is_folder, created_at) \
                 VALUES (?1, '', 1, ?2)",
                params![new.name, created],
            )?;
        }
        let stamps_moved = conn.execute(
            "UPDATE remote_copy_stamps SET source = ?1, path = substr(path, ?2) \
             WHERE source = ?3 AND path >= ?4 AND path < ?5",
            params![new.name, keep_from, new.parent, lower, upper],
        )?;
        let revisions_moved = conn.execute(
            "UPDATE remote_copy_revisions SET source = ?1, path = substr(path, ?2) \
             WHERE source = ?3 AND path >= ?4 AND path < ?5",
            params![new.name, keep_from, new.parent, lower, upper],
        )?;
        // The parent's clone state is the account's, not the repo's, and
        // stays with it; the child of a whole repo starts with the same
        // counts and notes. A folder of a repo has no clone slot (E8): no
        // counts, no notes.
        if subpath.is_none() {
            conn.execute(
                "INSERT OR IGNORE INTO remote_clone_state (source, tip, behind, not_pushed) \
                 SELECT ?1, tip, behind, not_pushed FROM remote_clone_state WHERE source = ?2",
                params![new.name, new.parent],
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO remote_clone_fixes (source, behind_fix) \
                 SELECT ?1, behind_fix FROM remote_clone_fixes WHERE source = ?2",
                params![new.name, new.parent],
            )?;
        }
        if new.fail_after == Some(RemotePromoteStep::Bookkeeping) {
            return Err(CacheError::FaultInjected.into());
        }

        conn.execute(
            "INSERT INTO remote_cursors (source, cursor, index_complete, updated_at) \
             VALUES (?1, ?2, 1, ?3)",
            params![new.name, cursor, new.created_at],
        )?;
        if new.fail_after == Some(RemotePromoteStep::Cursor) {
            return Err(CacheError::FaultInjected.into());
        }
        conn.execute(
            "INSERT INTO remote_promoted_roots (source, parent_source, prefix, drive_folder_id) \
             VALUES (?1, ?2, ?3, ?4)",
            params![new.name, new.parent, new.prefix, new.drive_folder_id],
        )?;

        Ok(RemotePromoted {
            source_id,
            fix_id: None,
            already: false,
            items_moved,
            units_moved,
            pins_moved,
            stamps_moved,
            revisions_moved,
            cursor,
        })
    }
}
