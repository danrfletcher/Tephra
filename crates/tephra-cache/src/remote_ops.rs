//! The typed helpers of the remote tables the first index of a GitHub
//! source uses: `remote_sources`, `remote_items` and `remote_cursors`
//! (the upload buffer and the pins come in later PRs). The vocabulary the
//! tables' `CHECK` constraints enforce is in [`crate::remote`].
//!
//! A remote source is also a row of `sources`, whose `path` is not a
//! folder but the marker [`remote_root`] (`remote:github:<name>`): the
//! `units`, `links` and graph code all hang off a `sources` row, so a
//! remote source's files are ordinary `units` rows and need no second path
//! through them. [`SourceRow::is_remote`] tells the two apart; every
//! caller that treats `path` as a folder on disk must skip a remote row.
//! The per-file remote facts (state, size, the git blob sha) live in
//! `remote_items`, which survives a rebuild; a rebuild drops the `units`
//! rows, and [`Cache::restore_remote_units`] makes them again from
//! `remote_items` with no remote call.

use rusqlite::{params, OptionalExtension};

use crate::remote_sync::{encode_cursor, STATUS_SYNCING};
use crate::sources::SourceStatus;
use crate::units::NewUnit;
use crate::{Cache, CacheError, SourceRow};

/// What a remote source's `sources.path` starts with: a marker, never a
/// folder.
pub const REMOTE_ROOT_PREFIX: &str = "remote:";

/// The `sources.path` of the remote source `name` of `kind`.
pub fn remote_root(kind: &str, name: &str) -> String {
    format!("{REMOTE_ROOT_PREFIX}{kind}:{name}")
}

/// The `remote_sources.status` of a source whose text is still being read.
pub const STATUS_INDEXING: &str = "indexing";
/// The `remote_sources.status` of a source whose first index ran to the end.
pub const STATUS_ACTIVE: &str = "active";

/// The `status_reason` a source shows while it is registered with its feed
/// position but its listing is not stored yet ([`Cache::begin_remote_source`]).
/// Its status is `syncing`. (A later failure may replace it, so it is not
/// what marks the source: see [`LISTING_MARK`].)
pub const REASON_LISTING: &str = "listing the folder";
/// What marks a source whose listing is not stored yet: the ETag part of
/// its cursor (a Drive source keeps none otherwise). Written by
/// [`Cache::begin_remote_source`], cleared by [`Cache::fill_remote_source`].
/// A source that still has it after a restart was cut off while it was
/// listed.
pub const LISTING_MARK: &str = "listing";

/// `remote_items.kind` of a symlink (never followed). A `binary` unit,
/// listed by name only.
pub const ITEM_KIND_SYMLINK: &str = "symlink";
/// `remote_items.kind` of a submodule (never fetched). A `binary` unit,
/// listed by name only.
pub const ITEM_KIND_SUBMODULE: &str = "submodule";

/// `remote_items.reason` of a file the index found to be a Git LFS
/// pointer: kept by name only, its object never fetched.
pub const REASON_LFS_POINTER: &str = "lfs_pointer";

impl SourceRow {
    /// Whether this is a remote source (its `path` is [`remote_root`], not
    /// a folder).
    pub fn is_remote(&self) -> bool {
        self.path.starts_with(REMOTE_ROOT_PREFIX)
    }
}

/// A `remote_sources` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSourceRow {
    pub name: String,
    pub kind: String,
    /// `owner/repo` for GitHub.
    pub target: String,
    /// The tracked branch of a GitHub source. For a Drive source, the id of
    /// the Shared Drive its folder is in (`None` for a folder of My Drive,
    /// one shared from somebody's My Drive, and a whole-Drive source).
    pub branch: Option<String>,
    pub cache: bool,
    pub status: String,
    pub status_reason: Option<String>,
    pub created_at: i64,
    pub last_sync_at: Option<i64>,
    /// The folder of the repo a GitHub source is limited to (ticket tephra-3,
    /// PR-10): its `remote_source_options.subpath`. `None` for every source
    /// that is the whole of its repo, or not a GitHub source.
    pub subpath: Option<String>,
}

/// A `remote_source_options` row: what a whole-account source was added
/// with. The four switches are on unless the person turned them off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSourceOptions {
    /// The signed-in GitHub login or Google user id (never a credential).
    pub account: Option<String>,
    pub include_orgs: bool,
    pub include_forks: bool,
    pub include_shared_drives: bool,
    pub include_shared_with_me: bool,
    /// The folder inside a repo a subfolder-scoped source is limited to.
    pub subpath: Option<String>,
}

/// A `remote_account_repos` row: one repo the last listing of a
/// whole-account GitHub source saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRepoRow {
    pub owner: String,
    pub repo: String,
    pub default_branch: Option<String>,
    /// The commit the repo was listed at; `None` for a repo with no commit
    /// (it is listed as an empty folder).
    pub head_sha: Option<String>,
    /// GitHub's own timestamp text.
    pub pushed_at: Option<String>,
    pub can_push: bool,
    pub archived: bool,
    pub fork: bool,
}

/// A `remote_sources` row to add.
#[derive(Debug, Clone, Copy)]
pub struct NewRemoteSource<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub target: &'a str,
    /// As [`RemoteSourceRow::branch`]: a GitHub source's branch, or the
    /// Shared Drive a Drive folder is in.
    pub branch: Option<&'a str>,
    /// The commit sha the listing was taken at: the source's first cursor.
    pub cursor: &'a str,
    pub now: i64,
}

/// `remote_items.kind` of a native Google Doc: read through the Markdown
/// export, never downloaded as a file.
pub const ITEM_KIND_GDOC: &str = "gdoc";
/// `remote_items.kind` of a Google Sheet, Slides deck, Form, Drawing and
/// shortcut: listed by name only, never read (F5).
pub const ITEM_KIND_GSHEET: &str = "gsheet";
pub const ITEM_KIND_GSLIDES: &str = "gslides";
pub const ITEM_KIND_GFORM: &str = "gform";
pub const ITEM_KIND_GDRAWING: &str = "gdrawing";
pub const ITEM_KIND_GSHORTCUT: &str = "gshortcut";

/// Whether `kind` is one of the kinds only a Drive listing has. `units.kind`
/// keeps its five values (a Doc is `prose` once read, the rest are
/// `binary`); these are what the listing says (`unit.list`, `ls`).
pub fn is_drive_item_kind(kind: &str) -> bool {
    matches!(
        kind,
        ITEM_KIND_GDOC
            | ITEM_KIND_GSHEET
            | ITEM_KIND_GSLIDES
            | ITEM_KIND_GFORM
            | ITEM_KIND_GDRAWING
            | ITEM_KIND_GSHORTCUT
    )
}

/// One file of a remote listing.
#[derive(Debug, Clone, Copy)]
pub struct NewRemoteItem<'a> {
    pub path: &'a str,
    /// `prose`, `code`, `document`, `text-other`, `binary`, or one of
    /// [`ITEM_KIND_SYMLINK`] / [`ITEM_KIND_SUBMODULE`]: what the listing
    /// knew of it from its name. Fixed at listing, even if reading the
    /// file later finds it is binary (the unit row then says so).
    pub kind: &'a str,
    /// The git blob sha (the commit sha for a submodule). Empty for a Drive
    /// file (a listing has no git sha; it is stored as NULL).
    pub sha: &'a str,
    pub size: Option<i64>,
    /// A Drive file id: what recognises a file after a rename or a move.
    pub file_id: Option<&'a str>,
    /// A Drive file's revision (head revision id, checksum or version):
    /// what changes when its content does.
    pub revision: Option<&'a str>,
}

/// A `remote_items` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItemRow {
    pub path: String,
    pub kind: Option<String>,
    pub sha: Option<String>,
    pub size: Option<i64>,
    pub file_id: Option<String>,
    pub revision: Option<String>,
    pub state: String,
    pub reason: Option<String>,
}

/// A `remote_cursors` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCursor {
    pub cursor: Option<String>,
    pub index_complete: bool,
}

/// How far the first index of a source has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexProgress {
    pub done: usize,
    pub total: usize,
}

/// Whether the index reads a file of this listing kind: a text kind, not
/// a symlink, a submodule or a known binary.
pub fn is_text_item_kind(kind: &str) -> bool {
    matches!(
        kind,
        "prose" | "code" | "document" | "text-other" | ITEM_KIND_GDOC
    )
}

/// The `units.kind` a listing kind is stored as.
fn unit_kind_of_item(kind: &str) -> &str {
    match kind {
        ITEM_KIND_SYMLINK | ITEM_KIND_SUBMODULE => "binary",
        // A Doc is Markdown once read; the other Google kinds are never read.
        ITEM_KIND_GDOC => "prose",
        ITEM_KIND_GSHEET | ITEM_KIND_GSLIDES | ITEM_KIND_GFORM | ITEM_KIND_GDRAWING
        | ITEM_KIND_GSHORTCUT => "binary",
        other => other,
    }
}

fn source_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteSourceRow> {
    Ok(RemoteSourceRow {
        name: r.get(0)?,
        kind: r.get(1)?,
        target: r.get(2)?,
        branch: r.get(3)?,
        cache: r.get::<_, i64>(4)? != 0,
        status: r.get(5)?,
        status_reason: r.get(6)?,
        created_at: r.get(7)?,
        last_sync_at: r.get(8)?,
        subpath: r.get(9)?,
    })
}

const SOURCE_COLUMNS: &str = "name, kind, target, branch, cache, status, status_reason, \
     created_at, last_sync_at, \
     (SELECT o.subpath FROM remote_source_options o WHERE o.source = remote_sources.name)";

pub(crate) fn insert_unit_for_item(
    cache: &Cache,
    source_id: i64,
    item: &NewRemoteItem<'_>,
    max_indexed_bytes: u64,
) -> Result<(), CacheError> {
    let too_large = item.size.is_some_and(|s| s as u64 > max_indexed_bytes);
    cache.insert_unit(&NewUnit {
        source_id,
        rel_path: item.path,
        mtime: None,
        frontmatter_json: None,
        kind: unit_kind_of_item(item.kind),
        size: item.size,
        too_large,
        hash: None,
        inode: None,
        device: None,
    })?;
    Ok(())
}

impl Cache {
    /// Adds a remote source with its whole listing in one transaction: the
    /// `sources` row (`active`, path [`remote_root`]), one `units` row and
    /// one `remote_items` row (state `remote`) per file, the
    /// `remote_sources` row (status `indexing`) and its cursor (index not
    /// complete). Nothing is left behind if any step fails. A name already
    /// in `sources` is [`CacheError::DuplicateSource`].
    pub fn add_remote_source(
        &self,
        new: &NewRemoteSource<'_>,
        items: &[NewRemoteItem<'_>],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        self.add_remote_source_for(new, items, max_indexed_bytes, None)
    }

    /// [`Cache::add_remote_source`] that also records `account`, the
    /// signed-in GitHub login the single source was added under, in a
    /// `remote_source_options` row (the switches all on, no subpath), in the
    /// same transaction. A whole-account source added later adopts only the
    /// single sources of its own account (ticket tephra-3, PR-12, F9).
    /// `None` records nothing: the account is unknown.
    pub fn add_remote_source_for(
        &self,
        new: &NewRemoteSource<'_>,
        items: &[NewRemoteItem<'_>],
        max_indexed_bytes: u64,
        account: Option<&str>,
    ) -> Result<i64, CacheError> {
        let tx = self.connection().unchecked_transaction()?;
        let source_id = self.write_remote_source(new, items, max_indexed_bytes)?;
        self.insert_single_account(new.name, account)?;
        tx.commit()?;
        Ok(source_id)
    }

    /// The `remote_source_options` row of a single source: only its
    /// `account`. Nothing when `account` is `None`.
    fn insert_single_account(&self, name: &str, account: Option<&str>) -> Result<(), CacheError> {
        if let Some(account) = account {
            self.connection().execute(
                "INSERT INTO remote_source_options \
                 (source, account, include_orgs, include_forks, include_shared_drives, \
                  include_shared_with_me, subpath) VALUES (?1, ?2, 1, 1, 1, 1, NULL)",
                params![name, account],
            )?;
        }
        Ok(())
    }

    /// The writes of [`Cache::add_remote_source`], inside the transaction
    /// the caller has open.
    fn write_remote_source(
        &self,
        new: &NewRemoteSource<'_>,
        items: &[NewRemoteItem<'_>],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        let source_id = self.register_source(
            new.name,
            &remote_root(new.kind, new.name),
            SourceStatus::Active,
        )?;
        self.connection().execute(
            "INSERT INTO remote_sources \
             (name, kind, target, branch, cache, status, status_reason, created_at, last_sync_at) \
             VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, ?6, ?6)",
            params![
                new.name,
                new.kind,
                new.target,
                new.branch,
                STATUS_INDEXING,
                new.now
            ],
        )?;
        self.connection().execute(
            "INSERT INTO remote_cursors (source, cursor, index_complete, updated_at) \
             VALUES (?1, ?2, 0, ?3)",
            params![new.name, new.cursor, new.now],
        )?;
        self.insert_remote_items(new.name, source_id, items, max_indexed_bytes)?;
        Ok(source_id)
    }

    /// Adds a whole-account GitHub source with everything its first listing
    /// found, in one transaction: what [`Cache::add_remote_source`] writes
    /// (`items` are the files, paths `owner/repo/path`), the
    /// `remote_source_options` row `options` and one `remote_account_repos`
    /// row per entry of `repos`. Nothing is left behind if any step fails.
    /// A name already in `sources` is [`CacheError::DuplicateSource`].
    pub fn add_whole_github_source(
        &self,
        new: &NewRemoteSource<'_>,
        options: &RemoteSourceOptions,
        items: &[NewRemoteItem<'_>],
        repos: &[AccountRepoRow],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        self.add_whole_github_source_adopting(new, options, items, repos, &[], max_indexed_bytes)
    }

    /// [`Cache::add_whole_github_source`] that also records `adopted`: the
    /// single-repo sources that now are promoted children of the new source
    /// (ticket tephra-3, PR-12). Their `remote_promoted_roots` rows are
    /// written in the same transaction, so the source is stored with every
    /// adoption or not at all. `items` and `repos` must already leave out
    /// what the children hold (see [`crate::AdoptedRoot`]); nothing of a
    /// child's own rows is touched.
    pub fn add_whole_github_source_adopting(
        &self,
        new: &NewRemoteSource<'_>,
        options: &RemoteSourceOptions,
        items: &[NewRemoteItem<'_>],
        repos: &[AccountRepoRow],
        adopted: &[crate::AdoptedRoot],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        let tx = self.connection().unchecked_transaction()?;
        let source_id = self.write_remote_source(new, items, max_indexed_bytes)?;
        self.connection().execute(
            "INSERT INTO remote_source_options \
             (source, account, include_orgs, include_forks, include_shared_drives, \
              include_shared_with_me, subpath) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                new.name,
                options.account,
                options.include_orgs,
                options.include_forks,
                options.include_shared_drives,
                options.include_shared_with_me,
                options.subpath
            ],
        )?;
        let mut stmt = self.connection().prepare(
            "INSERT INTO remote_account_repos \
             (source, owner, repo, default_branch, head_sha, pushed_at, can_push, archived, fork) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for r in repos {
            stmt.execute(params![
                new.name,
                r.owner,
                r.repo,
                r.default_branch,
                r.head_sha,
                r.pushed_at,
                r.can_push,
                r.archived,
                r.fork
            ])?;
        }
        drop(stmt);
        self.insert_adopted_roots(new.name, adopted)?;
        tx.commit()?;
        Ok(source_id)
    }

    /// The name of the whole-account source (`kind`, `target`) already
    /// stored for `account`, compared without regard to case: the source an
    /// add for the same account would double (E5). `None` when none is.
    /// Read-only.
    pub fn whole_account_source_for(
        &self,
        kind: &str,
        target: &str,
        account: &str,
    ) -> Result<Option<String>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT s.name FROM remote_sources s \
                 JOIN remote_source_options o ON o.source = s.name \
                 WHERE s.kind = ?1 AND s.target = ?2 AND lower(o.account) = lower(?3) \
                 ORDER BY s.created_at, s.name LIMIT 1",
                params![kind, target, account],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The repos the last listing of the whole-account source `name` saw,
    /// by owner then repo. Read-only.
    pub fn remote_account_repos(&self, name: &str) -> Result<Vec<AccountRepoRow>, CacheError> {
        let mut stmt = self.connection().prepare(
            "SELECT owner, repo, default_branch, head_sha, pushed_at, can_push, archived, fork \
             FROM remote_account_repos WHERE source = ?1 ORDER BY owner, repo",
        )?;
        let rows = stmt
            .query_map([name], |r| {
                Ok(AccountRepoRow {
                    owner: r.get(0)?,
                    repo: r.get(1)?,
                    default_branch: r.get(2)?,
                    head_sha: r.get(3)?,
                    pushed_at: r.get(4)?,
                    can_push: r.get::<_, i64>(5)? != 0,
                    archived: r.get::<_, i64>(6)? != 0,
                    fork: r.get::<_, i64>(7)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Writes the `remote_account_repos` row of one repo of the whole-account
    /// source `name`: a new row, or the new values of the row `owner`/`repo`
    /// has. The caller's transaction decides when it becomes visible: a
    /// repo's head sha moves in the transaction that applies its files.
    pub fn upsert_account_repo(&self, name: &str, r: &AccountRepoRow) -> Result<(), CacheError> {
        self.connection().execute(
            "INSERT INTO remote_account_repos \
             (source, owner, repo, default_branch, head_sha, pushed_at, can_push, archived, fork) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(source, owner, repo) DO UPDATE SET \
                default_branch = excluded.default_branch, head_sha = excluded.head_sha, \
                pushed_at = excluded.pushed_at, can_push = excluded.can_push, \
                archived = excluded.archived, fork = excluded.fork",
            params![
                name,
                r.owner,
                r.repo,
                r.default_branch,
                r.head_sha,
                r.pushed_at,
                r.can_push,
                r.archived,
                r.fork
            ],
        )?;
        Ok(())
    }

    /// Deletes the `remote_account_repos` row `owner`/`repo` of the source
    /// `name`. Its items and units are the caller's to remove.
    pub fn delete_account_repo(
        &self,
        name: &str,
        owner: &str,
        repo: &str,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "DELETE FROM remote_account_repos WHERE source = ?1 AND owner = ?2 AND repo = ?3",
            params![name, owner, repo],
        )?;
        Ok(())
    }

    /// `owner/repo` of every repo of the whole-account source `name` that
    /// has no commit: listed as an empty folder. A skipped repo
    /// ([`Cache::is_skipped`]) keeps its row with no commit and is not one
    /// of them. Read-only.
    pub fn remote_empty_repo_folders(&self, name: &str) -> Result<Vec<String>, CacheError> {
        let mut stmt = self.connection().prepare(
            "SELECT owner, repo FROM remote_account_repos \
             WHERE source = ?1 AND head_sha IS NULL ORDER BY owner, repo",
        )?;
        let rows = stmt
            .query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        let mut folders = Vec::new();
        for (owner, repo) in rows {
            if !self.is_skipped(&owner, &repo)? {
                folders.push(format!("{owner}/{repo}"));
            }
        }
        Ok(folders)
    }

    /// The first half of adding a source whose feed position must be kept
    /// BEFORE its listing is taken (a Drive source, E8): the `sources` row,
    /// the `remote_sources` row (status `syncing`, reason
    /// [`REASON_LISTING`]) and the cursor (`new.cursor`, marked
    /// [`LISTING_MARK`], index not complete), in one transaction, with no
    /// item. The listing follows in
    /// [`Cache::fill_remote_source`]; a listing that fails is undone by
    /// [`Cache::abandon_remote_source`]. A name already in `sources` is
    /// [`CacheError::DuplicateSource`].
    pub fn begin_remote_source(&self, new: &NewRemoteSource<'_>) -> Result<i64, CacheError> {
        self.begin_remote_source_for(new, None)
    }

    /// [`Cache::begin_remote_source`] that also records `account`, the
    /// signed-in Google user the single folder was added under, as
    /// [`Cache::add_remote_source_for`] does (F9).
    pub fn begin_remote_source_for(
        &self,
        new: &NewRemoteSource<'_>,
        account: Option<&str>,
    ) -> Result<i64, CacheError> {
        let tx = self.connection().unchecked_transaction()?;
        let source_id = self.begin_remote_source_rows(new)?;
        self.insert_single_account(new.name, account)?;
        tx.commit()?;
        Ok(source_id)
    }

    /// The rows of [`Cache::begin_remote_source`], inside the caller's
    /// transaction.
    fn begin_remote_source_rows(&self, new: &NewRemoteSource<'_>) -> Result<i64, CacheError> {
        let source_id = self.register_source(
            new.name,
            &remote_root(new.kind, new.name),
            SourceStatus::Active,
        )?;
        self.connection().execute(
            "INSERT INTO remote_sources \
             (name, kind, target, branch, cache, status, status_reason, created_at, last_sync_at) \
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?7)",
            params![
                new.name,
                new.kind,
                new.target,
                new.branch,
                STATUS_SYNCING,
                REASON_LISTING,
                new.now
            ],
        )?;
        self.connection().execute(
            "INSERT INTO remote_cursors (source, cursor, index_complete, updated_at) \
             VALUES (?1, ?2, 0, ?3)",
            params![
                new.name,
                encode_cursor(new.cursor, Some(LISTING_MARK)),
                new.now
            ],
        )?;
        Ok(source_id)
    }

    /// [`Cache::begin_remote_source`] for a whole-Drive source: the same
    /// rows and the `remote_source_options` row `options`, in the one
    /// transaction. [`Cache::abandon_remote_source`] takes the options row
    /// away with the rest.
    pub fn begin_whole_drive_source(
        &self,
        new: &NewRemoteSource<'_>,
        options: &RemoteSourceOptions,
    ) -> Result<i64, CacheError> {
        let tx = self.connection().unchecked_transaction()?;
        let source_id = self.begin_remote_source_rows(new)?;
        self.connection().execute(
            "INSERT INTO remote_source_options \
             (source, account, include_orgs, include_forks, include_shared_drives, \
              include_shared_with_me, subpath) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                new.name,
                options.account,
                options.include_orgs,
                options.include_forks,
                options.include_shared_drives,
                options.include_shared_with_me,
                options.subpath
            ],
        )?;
        tx.commit()?;
        Ok(source_id)
    }

    /// Whether `name` was registered by [`Cache::begin_remote_source`] and
    /// its listing is not stored yet (a start-up that finds this one was cut
    /// off while the folder was listed).
    pub fn remote_listing_pending(&self, name: &str) -> Result<bool, CacheError> {
        Ok(self
            .remote_poll_state(name)?
            .is_some_and(|s| !s.index_complete && s.etag.as_deref() == Some(LISTING_MARK)))
    }

    /// The second half of [`Cache::begin_remote_source`]: the whole listing
    /// as one `units` row and one `remote_items` row (state `remote`) per
    /// file, and the source `indexing` with no reason, in one transaction.
    /// The cursor keeps its commit and loses [`LISTING_MARK`].
    /// [`CacheError::SourceNotFound`] when the source is not registered (or
    /// already filled): nothing is written.
    pub fn fill_remote_source(
        &self,
        name: &str,
        items: &[NewRemoteItem<'_>],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        self.fill_whole_drive_source(name, items, &[], max_indexed_bytes)
    }

    /// [`Cache::fill_remote_source`] that also records `adopted`: the
    /// single-folder sources that now are promoted children of this
    /// whole-Drive source (PR-12), in the same transaction as the listing.
    /// `items` must already leave out what the children hold.
    pub fn fill_whole_drive_source(
        &self,
        name: &str,
        items: &[NewRemoteItem<'_>],
        adopted: &[crate::AdoptedRoot],
        max_indexed_bytes: u64,
    ) -> Result<i64, CacheError> {
        let state = self.remote_poll_state(name)?;
        let source = self.get_source(name)?;
        let (Some(state), Some(source)) = (state, source) else {
            return Err(CacheError::SourceNotFound(name.to_string()));
        };
        if state.etag.as_deref() != Some(LISTING_MARK) || state.index_complete {
            return Err(CacheError::SourceNotFound(name.to_string()));
        }
        let tx = self.connection().unchecked_transaction()?;
        self.insert_adopted_roots(name, adopted)?;
        self.insert_remote_items(name, source.id, items, max_indexed_bytes)?;
        if let Some(commit) = &state.commit {
            self.connection().execute(
                "UPDATE remote_cursors SET cursor = ?2 WHERE source = ?1",
                params![name, encode_cursor(commit, None)],
            )?;
        }
        self.set_remote_status(name, STATUS_INDEXING, None, None)?;
        tx.commit()?;
        Ok(source.id)
    }

    /// Undoes [`Cache::begin_remote_source`] for a listing that failed:
    /// the `sources`, `remote_sources`, `remote_cursors`, `remote_items` and
    /// `remote_source_options` rows of `name` are deleted, in one
    /// transaction. Idempotent.
    pub fn abandon_remote_source(&self, name: &str) -> Result<(), CacheError> {
        let tx = self.connection().unchecked_transaction()?;
        self.connection()
            .execute("DELETE FROM remote_items WHERE source = ?1", [name])?;
        self.connection()
            .execute("DELETE FROM remote_cursors WHERE source = ?1", [name])?;
        self.connection().execute(
            "DELETE FROM remote_source_options WHERE source = ?1",
            [name],
        )?;
        self.connection()
            .execute("DELETE FROM remote_sources WHERE name = ?1", [name])?;
        // A half-added whole source holds no adoption (they are written with
        // its listing), but a root row naming it as parent never outlives it.
        self.connection().execute(
            "DELETE FROM remote_promoted_roots WHERE parent_source = ?1",
            [name],
        )?;
        self.delete_source(name)?;
        tx.commit()?;
        Ok(())
    }

    fn insert_remote_items(
        &self,
        name: &str,
        source_id: i64,
        items: &[NewRemoteItem<'_>],
        max_indexed_bytes: u64,
    ) -> Result<(), CacheError> {
        let mut stmt = self.connection().prepare(
            "INSERT INTO remote_items (source, path, kind, sha, size, file_id, revision, state) \
             VALUES (?1, ?2, ?3, NULLIF(?4, ''), ?5, ?6, ?7, 'remote')",
        )?;
        for item in items {
            stmt.execute(params![
                name,
                item.path,
                item.kind,
                item.sha,
                item.size,
                item.file_id,
                item.revision
            ])?;
            insert_unit_for_item(self, source_id, item, max_indexed_bytes)?;
        }
        Ok(())
    }

    /// The remote source `name`, if it is one.
    pub fn remote_source(&self, name: &str) -> Result<Option<RemoteSourceRow>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                &format!("SELECT {SOURCE_COLUMNS} FROM remote_sources WHERE name = ?1"),
                [name],
                source_from_row,
            )
            .optional()?)
    }

    /// The `remote_source_options` row of `name`, if it has one: what a
    /// whole-account GitHub source or a whole-Drive source was added with.
    /// Read-only; [`Cache::add_whole_github_source`] writes the row.
    pub fn remote_source_options(
        &self,
        name: &str,
    ) -> Result<Option<RemoteSourceOptions>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT account, include_orgs, include_forks, include_shared_drives, \
                 include_shared_with_me, subpath FROM remote_source_options WHERE source = ?1",
                [name],
                |r| {
                    Ok(RemoteSourceOptions {
                        account: r.get(0)?,
                        include_orgs: r.get::<_, i64>(1)? != 0,
                        include_forks: r.get::<_, i64>(2)? != 0,
                        include_shared_drives: r.get::<_, i64>(3)? != 0,
                        include_shared_with_me: r.get::<_, i64>(4)? != 0,
                        subpath: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// How many repos the last listing of the whole-account source `name`
    /// saw (its `remote_account_repos` rows), skipped repos
    /// ([`Cache::is_skipped`]) left out. Read-only.
    pub fn remote_account_repo_count(&self, name: &str) -> Result<u64, CacheError> {
        let mut stmt = self
            .connection()
            .prepare("SELECT owner, repo FROM remote_account_repos WHERE source = ?1")?;
        let mut rows = stmt.query([name])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let (owner, repo): (String, String) = (row.get(0)?, row.get(1)?);
            count += u64::from(!self.is_skipped(&owner, &repo)?);
        }
        Ok(count)
    }

    /// How many folders the items of the remote source `name` sit in,
    /// counting every folder on the way down (`a/b/c.md` is two: `a` and
    /// `a/b`). The listing keeps no folder rows of its own, so this is read
    /// off the item paths. Read-only.
    pub fn remote_folder_count(&self, name: &str) -> Result<u64, CacheError> {
        let mut stmt = self
            .connection()
            .prepare("SELECT path FROM remote_items WHERE source = ?1")?;
        let mut rows = stmt.query([name])?;
        let mut folders = std::collections::HashSet::new();
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            // Deepest folder first: once one is known, so are its parents.
            for (at, _) in path.rmatch_indices('/') {
                if !folders.insert(path[..at].to_string()) {
                    break;
                }
            }
        }
        Ok(folders.len() as u64)
    }

    /// Every remote source, oldest first.
    pub fn remote_sources(&self) -> Result<Vec<RemoteSourceRow>, CacheError> {
        let mut stmt = self.connection().prepare(&format!(
            "SELECT {SOURCE_COLUMNS} FROM remote_sources ORDER BY created_at, name"
        ))?;
        let rows = stmt
            .query_map([], source_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every item of the remote source `name`, in path order. Read-only.
    pub fn remote_items(&self, name: &str) -> Result<Vec<RemoteItemRow>, CacheError> {
        let mut stmt = self.connection().prepare(
            "SELECT path, kind, sha, size, state, reason, file_id, revision FROM remote_items \
             WHERE source = ?1 ORDER BY path",
        )?;
        let rows = stmt
            .query_map([name], |r| {
                Ok(RemoteItemRow {
                    path: r.get(0)?,
                    kind: r.get(1)?,
                    sha: r.get(2)?,
                    size: r.get(3)?,
                    state: r.get(4)?,
                    reason: r.get(5)?,
                    file_id: r.get(6)?,
                    revision: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The paths of `name`'s units that have a content hash: the files the
    /// index has read.
    fn hashed_paths(&self, name: &str) -> Result<std::collections::HashSet<String>, CacheError> {
        let mut stmt = self.connection().prepare(
            "SELECT u.rel_path FROM units u JOIN sources s ON s.id = u.source_id \
             WHERE s.name = ?1 AND u.hash IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([name], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The items of `name` the index still has to read: a text item (see
    /// [`is_text_item_kind`]) within the size cap, not known to be an LFS
    /// pointer, whose unit has no content hash yet. In path order.
    pub fn remote_pending_items(
        &self,
        name: &str,
        max_indexed_bytes: u64,
    ) -> Result<Vec<RemoteItemRow>, CacheError> {
        let hashed = self.hashed_paths(name)?;
        Ok(self
            .remote_items(name)?
            .into_iter()
            .filter(|i| i.kind.as_deref().is_some_and(is_text_item_kind))
            .filter(|i| !i.size.is_some_and(|s| s as u64 > max_indexed_bytes))
            .filter(|i| i.reason.is_none() && !hashed.contains(&i.path))
            .collect())
    }

    /// `done` of `total` text items of `name` read so far. An LFS pointer
    /// counts as read.
    pub fn remote_index_progress(
        &self,
        name: &str,
        max_indexed_bytes: u64,
    ) -> Result<IndexProgress, CacheError> {
        let hashed = self.hashed_paths(name)?;
        let items = self.remote_items(name)?;
        let candidates = items
            .iter()
            .filter(|i| i.kind.as_deref().is_some_and(is_text_item_kind))
            .filter(|i| !i.size.is_some_and(|s| s as u64 > max_indexed_bytes));
        let (mut done, mut total) = (0, 0);
        for i in candidates {
            total += 1;
            if i.reason.is_some() || hashed.contains(&i.path) {
                done += 1;
            }
        }
        Ok(IndexProgress { done, total })
    }

    /// Sets (or clears) the reason of the item `path` of `source`.
    pub fn set_remote_item_reason(
        &self,
        source: &str,
        path: &str,
        reason: Option<&str>,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_items SET reason = ?3 WHERE source = ?1 AND path = ?2",
            params![source, path, reason],
        )?;
        Ok(())
    }

    /// Sets a remote source's `status` and `status_reason`, and, when
    /// given, `last_sync_at`.
    pub fn set_remote_status(
        &self,
        name: &str,
        status: &str,
        reason: Option<&str>,
        last_sync_at: Option<i64>,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_sources SET status = ?2, status_reason = ?3, \
             last_sync_at = COALESCE(?4, last_sync_at) WHERE name = ?1",
            params![name, status, reason, last_sync_at],
        )?;
        Ok(())
    }

    /// The cursor row of `name`.
    pub fn remote_cursor(&self, name: &str) -> Result<Option<RemoteCursor>, CacheError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT cursor, index_complete FROM remote_cursors WHERE source = ?1",
                [name],
                |r| {
                    Ok(RemoteCursor {
                        cursor: r.get(0)?,
                        index_complete: r.get::<_, i64>(1)? != 0,
                    })
                },
            )
            .optional()?)
    }

    /// Marks the first index of `name` finished (or not).
    pub fn set_remote_index_complete(
        &self,
        name: &str,
        complete: bool,
        now: i64,
    ) -> Result<(), CacheError> {
        self.connection().execute(
            "UPDATE remote_cursors SET index_complete = ?2, updated_at = ?3 WHERE source = ?1",
            params![name, complete as i64, now],
        )?;
        Ok(())
    }

    /// Makes the `units` rows of the remote source `name` again from its
    /// `remote_items` when it has none (a rebuild drops them), with no
    /// remote call, and marks its first index unfinished so the files are
    /// read again. Returns whether it did anything. A `sources` row that is
    /// missing is made too.
    pub fn restore_remote_units(
        &self,
        name: &str,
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
        let have: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM units WHERE source_id = ?1",
            [source_id],
            |r| r.get(0),
        )?;
        let items = self.remote_items(name)?;
        // Kept copies alone get no unit, so there is nothing to make again.
        if have > 0 || items.iter().all(crate::remote_sync::is_kept_deleted) {
            return Ok(false);
        }
        // A file whose edited copy was kept when it left the index (deleted
        // on the remote, or its repo skipped) is not in the index: it gets no unit back, and keeps its reason.
        for item in items
            .iter()
            .filter(|i| !crate::remote_sync::is_kept_deleted(i))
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
        // A reason that says why an item is held is kept with its state: a
        // Drive upload that was refused (`changed on Drive`, or Drive's own
        // refusal) still has its edit and its queue row, and `resolve` needs
        // the reason to find the conflict. Every other reason is about work
        // the next index redoes.
        self.connection().execute(
            "UPDATE remote_items SET reason = NULL WHERE source = ?1 \
             AND (reason IS NULL \
                  OR (reason NOT IN (?2, ?3, ?4, ?6, ?7) AND reason NOT LIKE ?5))",
            params![
                name,
                crate::remote_sync::REASON_DELETED_ON_REMOTE,
                crate::remote_sync::REASON_READDED_AFTER_DELETE,
                crate::REASON_CHANGED_ON_DRIVE,
                format!("{}%", crate::UPLOAD_REFUSED_PREFIX),
                crate::remote_sync::REASON_SKIPPED_KEPT,
                crate::remote_sync::REASON_RELISTED_KEPT,
            ],
        )?;
        self.set_remote_index_complete(name, false, 0)?;
        self.set_remote_status(name, STATUS_INDEXING, None, None)?;
        tx.commit()?;
        Ok(true)
    }
}
