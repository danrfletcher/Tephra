//! The poll of a whole-account GitHub source (ticket tephra-3, G3): the
//! source whose target is `@account` is kept current from the account's
//! repo list, not from one repo's ref.
//!
//! # What one poll does
//!
//! - Every [`POLL_INTERVAL`](super::POLL_INTERVAL) it sends ONE request: page
//!   1 of `GET /user/repos?sort=pushed&per_page=100`, with the stored ETag in
//!   `If-None-Match`. A 304 is a poll that found nothing: `last_sync_at`
//!   moves and nothing else is written, no event is sent.
//! - A 200 is compared with `remote_account_repos` ([`compare`]). A repo
//!   whose `pushed_at` or default branch differs is read again (below), a
//!   repo the table does not have is new, and a repo whose `can_push`,
//!   `archived` or `fork` differ has its row written with no read. The other
//!   repos on the page cause no request.
//! - Every [`FULL_LIST_EVERY`] by the hub's clock, on the first poll after
//!   the daemon starts (the time is held in [`Memory`], no column), and on
//!   the poll after any 403 or 404 from a repo read, the poll lists EVERY
//!   page instead. The full list is the only thing that may drop a repo: a
//!   repo the table has and a COMPLETE list lacks is removed. A list that
//!   stopped half way (a rate limit, a network failure) removes nothing.
//! - The repos the switches (`include_orgs`, `include_forks`, read from
//!   `remote_source_options`) leave out never take part, so the poll never
//!   adds one.
//!
//! # A repo read again
//!
//! The head of the default branch is read (`poll_ref`), then the tree at
//! that sha (`complete_tree`: a tree GitHub cuts short is finished level by
//! level). The difference against the repo's own items (`<owner>/<repo>/`)
//! is [`super::build_plan`]'s, and it is written by [`super::apply_plan`] in
//! ONE transaction together with the repo's `remote_account_repos` row: the
//! head sha there moves only in that transaction. A daemon killed anywhere
//! before it leaves the repo as it was, so the next poll reads it again from
//! the stored head sha.
//!
//! A repo released after a skip (its row has no head sha and no push time,
//! so it compares as changed) with nothing stored under it is read like a
//! new one, by tarball. With a kept copy it is read file by file: the
//! tarball reader leaves an item with a reason alone.
//!
//! A repo the table does not have is listed the same way (its items and
//! their empty unit rows, in one transaction), and then read by the first
//! index's tarball reader ([`crate::remote_github::IndexJob`], run silent:
//! the poll announces). A repo with no commit (GitHub's 409) is an empty
//! folder. A rename or a transfer of a REPO is a removal of the old name and
//! the addition of the new one: no link is fixed and no fix is logged (F9).
//! A file renamed INSIDE a repo that is read again is told from the removal
//! and the addition of one blob in that repo's own diff, and its links are
//! fixed as for a single-repo source (G16, PR-6): the links to it in this
//! repo and in the others of the account are fixed by one commit per repo.
//! A poll that gets through (a 304 included) tries the fixes that wait for
//! a sync once each (a repo that was read-only and is writable now).
//!
//! # When a repo cannot be read
//!
//! - 403 or 404 on a repo the table has: its items, units and row are
//!   removed (a copy with an edit waiting is kept, marked, as
//!   [`super::Removal`] says), and the next poll is a full list. A 403 or
//!   404 met during a full list does not ask for another.
//! - Any other failure of one repo (a tree too large to finish, a 451):
//!   that repo's items show `needs_attention` with the reason. Nothing else
//!   is touched, and the repo is read again when it changes.
//! - A rate limit stops the poll. The source is `syncing` with the time the
//!   limit lifts, repos already read stay committed, the ones still waiting
//!   keep their old head sha, and the next poll is due at that time. Any
//!   stop makes the next poll look for repos with files still unread (a new
//!   repo is committed as a list before its tarball is read).
//! - A token GitHub rejects (`auth_required`) and a network that fails
//!   (`offline`) remove nothing. The next good poll puts `active` back.
//!
//! A poll sends only GETs (F3), writes no file under `remote/<source>/`
//! (F1), and no reason or log line here holds a token or a redirect's
//! `Location` (F2). At most one `SourceChanged` follows a poll.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::params;
use tephra_cache::{
    is_clone_reason, AccountRepoRow, Cache, CacheError, PollState, RemoteSourceRow, STATUS_ACTIVE,
    STATUS_AUTH_REQUIRED, STATUS_OFFLINE, STATUS_SYNCING,
};
use tephra_cache::{is_kept_deleted, ITEM_STATE_NEEDS_ATTENTION, ITEM_STATE_REMOTE};
use tephra_cache::{REASON_DELETED_ON_REMOTE, REASON_READDED_AFTER_DELETE, REASON_RELISTED_KEPT};
use tephra_remote::github::{complete_tree, AccountRepo, RepoRef};
use tephra_remote::{Conditional, RemoteError};

use super::{
    apply_plan, build_plan, offline_reason, Committed, Plan, PollJob, Step, Unread, REASON_TOKEN,
};
use crate::clones::unread_row;
use crate::file_kind::MAX_INDEXED_BYTES;
use crate::remote::github_account::per_repo_failure;
use crate::remote_github::{hhmm_utc, now_secs, tree_items, IndexJob, RunEnd, TreeItem};

/// How long after the last full list the next one is due.
pub(super) const FULL_LIST_EVERY: Duration = Duration::from_secs(600);

/// The most pages one full list reads (100 repos a page): a server that
/// never ends its list does not keep the poller busy for ever.
const MAX_PAGES: u32 = 500;

/// What a repo's items say when the repo could not be read again; the
/// reason of GitHub's answer follows.
pub(crate) const REASON_NOT_READ: &str = "repo not read: ";

// ---------------------------------------------------------------------------
// What the poller remembers.
// ---------------------------------------------------------------------------

/// What a whole-account source's poller keeps between polls. Nothing of it
/// is stored: a daemon that starts has no full list behind it, so its first
/// poll lists every page.
#[derive(Default)]
pub(super) struct Memory {
    notes: Mutex<Notes>,
}

#[derive(Default)]
struct Notes {
    /// When the last COMPLETE full list was taken (by the hub's clock).
    last_full: Option<SystemTime>,
    /// The next poll is a full list whatever the clock says: a repo read
    /// answered 403 or 404, or a full list could not be finished.
    full_next: bool,
    /// The repos with files still to read were looked for once this run.
    looked_for_unread: bool,
    /// A poll stopped (a rate limit, a network that failed) after a repo's
    /// items were committed and maybe before its files were read: the next
    /// poll looks for files still to read, whatever its list says.
    unread_next: bool,
}

impl Memory {
    fn full_due(&self, now: SystemTime) -> bool {
        let notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        full_due(notes.last_full, notes.full_next, now)
    }

    fn full_finished(&self, at: SystemTime) {
        let mut notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        notes.last_full = Some(at);
        notes.full_next = false;
    }

    fn want_full(&self) {
        self.notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .full_next = true;
    }

    /// A poll stopped half way: the next one looks for unread files.
    fn want_unread(&self) {
        self.notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unread_next = true;
    }

    /// `true` the first time it is asked in a run of the daemon, and the
    /// first time after a poll stopped half way ([`Memory::want_unread`]).
    fn look_for_unread(&self) -> bool {
        let mut notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        let first = !std::mem::replace(&mut notes.looked_for_unread, true);
        std::mem::take(&mut notes.unread_next) || first
    }
}

/// Whether a poll at `now` is a full list: one was asked for, none has been
/// taken yet, or [`FULL_LIST_EVERY`] has gone by since the last.
fn full_due(last: Option<SystemTime>, asked: bool, now: SystemTime) -> bool {
    asked
        || match last {
            None => true,
            Some(at) => now
                .duration_since(at)
                .is_ok_and(|since| since >= FULL_LIST_EVERY),
        }
}

// ---------------------------------------------------------------------------
// The comparison (pure).
// ---------------------------------------------------------------------------

/// What a list says against the `remote_account_repos` rows.
#[derive(Debug, Default, PartialEq, Eq)]
struct Comparison {
    /// Listed, and the table has no row: read by tarball.
    new: Vec<AccountRepo>,
    /// The table's row and the listed repo, where `pushed_at` or the
    /// default branch differs: read again as a tree.
    reread: Vec<(AccountRepoRow, AccountRepo)>,
    /// Rows to write as they are with new `can_push`, `archived` or `fork`:
    /// no read.
    flags: Vec<AccountRepoRow>,
    /// Rows a COMPLETE list does not have: removed. Always empty for a list
    /// that is not complete.
    missing: Vec<AccountRepoRow>,
}

fn key_of(owner: &str, repo: &str) -> String {
    format!("{owner}/{repo}").to_lowercase()
}

fn branch_of(repo: &AccountRepo) -> Option<String> {
    Some(repo.default_branch.clone()).filter(|b| !b.is_empty())
}

/// `can_push` as it is stored: an archived repo cannot be pushed to
/// whatever its permissions say.
fn pushable(repo: &AccountRepo) -> bool {
    repo.can_push && !repo.archived
}

/// Compares `listed` with `rows`. Only a list that is `complete` (every
/// page read) may name a repo as missing.
fn compare(rows: &[AccountRepoRow], listed: &[AccountRepo], complete: bool) -> Comparison {
    let stored: HashMap<String, &AccountRepoRow> = rows
        .iter()
        .map(|r| (key_of(&r.owner, &r.repo), r))
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Comparison::default();
    for repo in listed {
        let key = repo.full_name.to_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some(row) = stored.get(&key) else {
            out.new.push(repo.clone());
            continue;
        };
        if row.pushed_at != repo.pushed_at || row.default_branch != branch_of(repo) {
            out.reread.push(((*row).clone(), repo.clone()));
        } else if row.can_push != pushable(repo)
            || row.archived != repo.archived
            || row.fork != repo.fork
        {
            out.flags.push(AccountRepoRow {
                can_push: pushable(repo),
                archived: repo.archived,
                fork: repo.fork,
                ..(*row).clone()
            });
        }
    }
    if complete {
        out.missing = rows
            .iter()
            .filter(|r| !seen.contains(&key_of(&r.owner, &r.repo)))
            .cloned()
            .collect();
    }
    out
}

/// Takes the repos with a local clone out of what `found` reads, after the
/// comparison (so the list still accounts for them). Returns the rows to
/// write for them: a new one, and one whose flags or default branch changed.
/// A skipped repo whose row still holds something read is left alone: the
/// clone check clears it. `skipped` holds [`key_of`] names; `missing` is not
/// touched, so a repo gone from GitHub still loses its row.
fn leave_skipped(found: &mut Comparison, skipped: &HashSet<String>) -> Vec<AccountRepoRow> {
    let mut rows = Vec::new();
    found.reread.retain(|(row, listed)| {
        if !skipped.contains(&key_of(&row.owner, &row.repo)) {
            return true;
        }
        if row.head_sha.is_none() && row.pushed_at.is_none() {
            let now = unread_row(&row.owner, &row.repo, listed);
            if now != *row {
                rows.push(now);
            }
        }
        false
    });
    found.new.retain(|listed| {
        if !skipped.contains(&listed.full_name.to_lowercase()) {
            return true;
        }
        if let Some((owner, name)) = listed.full_name.split_once('/') {
            rows.push(unread_row(owner, name, listed));
        }
        false
    });
    rows
}

/// The switches a source was added with.
struct Scope {
    /// The signed-in login; `None` when the source stored none.
    login: Option<String>,
    include_orgs: bool,
    include_forks: bool,
}

impl Scope {
    fn takes(&self, repo: &AccountRepo) -> bool {
        if !self.include_orgs {
            if let Some(login) = &self.login {
                if !repo.owner.eq_ignore_ascii_case(login) {
                    return false;
                }
            }
        }
        self.include_forks || !repo.fork
    }
}

// ---------------------------------------------------------------------------
// Why a poll stops, and what one repo's failure means.
// ---------------------------------------------------------------------------

/// Why a poll stops before it is done.
enum Halt {
    /// GitHub rate limits the token until then.
    Limit(SystemTime),
    Auth,
    Offline(String),
    /// A failure with words for the status (a poll that did not finish).
    Other(String),
    /// A failure the status does not show (the cache, a source that is gone).
    Quiet(String),
}

/// What a failed read of one repo means.
enum Bad {
    Halt(Halt),
    /// 403 or 404.
    Denied,
    /// The repo has a new name: a full list settles it.
    Moved,
    Failed(String),
}

fn halt_of(e: RemoteError) -> Halt {
    match e {
        RemoteError::RateLimited { retry_at } => Halt::Limit(retry_at),
        RemoteError::AuthRejected => Halt::Auth,
        e @ (RemoteError::Unreachable(_) | RemoteError::Server { .. }) => {
            Halt::Offline(offline_reason(&e))
        }
        RemoteError::Moved { .. } => Halt::Other("GitHub moved the request".to_string()),
        other => Halt::Other(other.to_string()),
    }
}

fn classify(e: RemoteError) -> Bad {
    match e {
        RemoteError::NotFound | RemoteError::PermissionDenied => Bad::Denied,
        RemoteError::Moved { .. } => Bad::Moved,
        e @ (RemoteError::RateLimited { .. }
        | RemoteError::AuthRejected
        | RemoteError::Unreachable(_)
        | RemoteError::Server { .. }) => Bad::Halt(halt_of(e)),
        other => match per_repo_failure(other) {
            Ok(why) => Bad::Failed(why),
            Err(e) => Bad::Halt(halt_of(e)),
        },
    }
}

/// What one poll did, as far as the clients and the next poll care.
#[derive(Default)]
struct Run {
    /// Something a client shows changed: send one `SourceChanged`.
    changed: bool,
    /// A repo read answered 403 or 404 (or a move).
    denied: bool,
    /// A repo was committed: its files may still be to read.
    unread_possible: bool,
}

/// The list as read: the repos, the ETag of page 1, and whether every page
/// was read.
struct Listing {
    repos: Vec<AccountRepo>,
    etag: Option<String>,
    complete: bool,
}

/// How a poll that was not stopped ended.
enum Done {
    /// A 304: nothing to do.
    NotModified,
    /// The list was applied; this is page 1's ETag.
    Applied { etag: Option<String> },
}

// ---------------------------------------------------------------------------
// The poll.
// ---------------------------------------------------------------------------

impl PollJob {
    /// One poll of the whole-account source `source`.
    pub(super) async fn poll_account(
        &self,
        source: &RemoteSourceRow,
        state: &PollState,
        unread: &Unread,
    ) -> Step {
        let started = self.hub.clock.now();
        let scope = match self.db(|c, n| c.remote_source_options(n)).await {
            Ok(Some(o)) => Scope {
                login: o.account,
                include_orgs: o.include_orgs,
                include_forks: o.include_forks,
            },
            Ok(None) => {
                tracing::warn!(source = %self.name, "a whole-account source has no options row; it is not polled");
                return Step::Next(None);
            }
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the source's options before a poll");
                return Step::Next(None);
            }
        };
        let asked = self
            .hub
            .full_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.name);
        let full = self.account.full_due(started) || asked;
        let mut run = Run::default();
        // The newest fix log entry before this poll fixes its renames: a row
        // this poll makes is not tried again by the same poll (E15).
        let mark = self.log_mark().await;
        match self.account_poll(state, &scope, full, &mut run).await {
            Ok(Done::NotModified) => {
                let step = self.settle(source, state, None).await;
                self.retry_fixes(mark).await;
                step
            }
            Ok(Done::Applied { etag }) => {
                if full {
                    self.account.full_finished(started);
                    // Only a full list is sure to read a released repo.
                    self.read_again(unread);
                } else if run.denied {
                    self.account.want_full();
                }
                let step = self.finish_account(source, state, etag, run.changed).await;
                // The fixes that wait for a sync (a repo that was read-only
                // and may not be now, a branch that moved) are tried once
                // each, as for a single repo (PR-6, E3).
                self.retry_fixes(mark).await;
                step
            }
            Err(halt) => {
                if full {
                    self.account.want_full();
                }
                // A repo committed before the halt may still have files to
                // read. The ETag is not stored, but a later poll may find
                // the list unchanged all the same: it must look.
                self.account.want_unread();
                self.halt_account(source, halt, run.changed).await
            }
        }
    }

    async fn account_poll(
        &self,
        state: &PollState,
        scope: &Scope,
        full: bool,
        run: &mut Run,
    ) -> Result<Done, Halt> {
        let Some(listing) = self.read_list(state.etag.as_deref(), full).await? else {
            return Ok(Done::NotModified);
        };
        // A repo promoted into a source of its own is that source's: the
        // list never offers it again (PR-9). Read fresh each poll, so a
        // promote made while the list was being read is seen.
        let promoted: HashSet<String> = self
            .db(|c, n| c.remote_promoted_roots_of(n))
            .await
            .map_err(Halt::Quiet)?
            .into_iter()
            .filter(|r| r.drive_folder_id.is_none())
            .map(|r| r.prefix.to_lowercase())
            .collect();
        let listed: Vec<AccountRepo> = listing
            .repos
            .into_iter()
            .filter(|r| scope.takes(r))
            .filter(|r| !promoted.contains(&r.full_name.to_lowercase()))
            .collect();
        let rows = self
            .db(|c, n| c.remote_account_repos(n))
            .await
            .map_err(Halt::Quiet)?;
        let mut found = compare(&rows, &listed, listing.complete);
        let names: Vec<String> = found
            .reread
            .iter()
            .map(|(row, _)| key_of(&row.owner, &row.repo))
            .chain(found.new.iter().map(|r| r.full_name.to_lowercase()))
            .collect();
        let skipped = self
            .db(move |c, _| skipped_among(c, &names))
            .await
            .map_err(Halt::Quiet)?;
        let unread = leave_skipped(&mut found, &skipped);

        // Nothing is read for these, so they go first: a limit met later
        // does not hold them back.
        for row in &found.missing {
            self.remove_repo(&row.owner, &row.repo).await?;
            run.changed = true;
        }
        if !found.flags.is_empty() {
            let flags = found.flags.clone();
            self.db(move |c, n| write_rows(c, n, &flags))
                .await
                .map_err(Halt::Quiet)?;
            run.changed = true;
        }
        if !unread.is_empty() {
            let unread = unread.clone();
            self.db(move |c, n| write_rows(c, n, &unread))
                .await
                .map_err(Halt::Quiet)?;
            run.changed = true;
        }
        for (row, repo) in &found.reread {
            self.read_repo(repo, Some(row), run).await?;
        }
        for repo in &found.new {
            self.read_repo(repo, None, run).await?;
        }
        if run.unread_possible || self.account.look_for_unread() {
            self.read_unread(run).await?;
        }
        Ok(Done::Applied { etag: listing.etag })
    }

    /// The account's repos: page 1 conditional on the stored ETag, or, for a
    /// full list, every page. `None` for a 304.
    async fn read_list(&self, etag: Option<&str>, full: bool) -> Result<Option<Listing>, Halt> {
        let head = match self
            .hub
            .adapter
            .poll_account_list(if full { None } else { etag })
            .await
            .map_err(halt_of)?
        {
            Conditional::NotModified => return Ok(None),
            Conditional::Modified(head) => head,
        };
        let mut repos = head.page.repos;
        if !full {
            return Ok(Some(Listing {
                repos,
                etag: head.etag,
                complete: false,
            }));
        }
        let mut page = 1;
        let mut next = head.page.next_page;
        let mut pages = 1;
        while let Some(n) = next {
            pages += 1;
            if n <= page || pages > MAX_PAGES {
                return Err(Halt::Other(
                    "GitHub's list of repositories does not end".to_string(),
                ));
            }
            let got = self
                .hub
                .adapter
                .list_account_repos(n)
                .await
                .map_err(halt_of)?;
            repos.extend(got.repos);
            page = n;
            next = got.next_page;
        }
        Ok(Some(Listing {
            repos,
            etag: head.etag,
            complete: true,
        }))
    }

    /// Reads one repo again (`known`, its stored row) or for the first time:
    /// its head, its tree, and the difference in ONE transaction with its
    /// row. A failure of the repo alone is dealt with here.
    async fn read_repo(
        &self,
        repo: &AccountRepo,
        known: Option<&AccountRepoRow>,
        run: &mut Run,
    ) -> Result<(), Halt> {
        let Some((listed_owner, listed_name)) = repo.full_name.split_once('/') else {
            return Ok(());
        };
        // The paths of a repo already stored keep the name they were stored
        // under.
        let (owner, name) = match known {
            Some(k) => (k.owner.clone(), k.repo.clone()),
            None => (listed_owner.to_string(), listed_name.to_string()),
        };
        let Ok(target) = RepoRef::parse(&repo.full_name) else {
            tracing::warn!(source = %self.name, "a listed repo has a name this daemon cannot read; it is skipped");
            return Ok(());
        };

        let head = match self
            .hub
            .adapter
            .poll_ref(&target, &repo.default_branch, None)
            .await
        {
            Ok(Conditional::Modified(head)) => Some(head.sha),
            Ok(Conditional::NotModified) => return Ok(()),
            // No commit: an empty folder.
            Err(RemoteError::Unexpected { status: 409 }) => None,
            Err(e) => {
                return self
                    .repo_failed(&owner, &name, known.is_some(), e, run)
                    .await
            }
        };
        let mut row = AccountRepoRow {
            owner: owner.clone(),
            repo: name.clone(),
            default_branch: branch_of(repo),
            head_sha: head.clone(),
            pushed_at: repo.pushed_at.clone(),
            can_push: pushable(repo),
            archived: repo.archived,
            fork: repo.fork,
        };
        // A push to another branch moves `pushed_at` and not the default
        // branch's head: nothing to read, the row only learns the time.
        if let Some(k) = known {
            if k.head_sha == head && k.default_branch == row.default_branch {
                let rows = vec![row];
                self.db(move |c, n| write_rows(c, n, &rows))
                    .await
                    .map_err(Halt::Quiet)?;
                return Ok(());
            }
        }

        let prefix = format!("{owner}/{name}/");
        // The folders of this repo promoted into sources of their own
        // (PR-10) are those sources': the repo is read without them.
        let (o, r) = (owner.clone(), name.clone());
        let promoted_folders = self
            .db(move |c, n| c.remote_promoted_folders(n, &o, &r))
            .await
            .map_err(Halt::Quiet)?;
        let items: Vec<TreeItem> = match &head {
            None => Vec::new(),
            Some(sha) => match complete_tree(&*self.hub.adapter, &target, sha).await {
                Ok(tree) => {
                    let mut items = tree_items(&tree.entries);
                    for item in &mut items {
                        item.path = format!("{prefix}{}", item.path);
                    }
                    items.retain(|i| !under_any(&promoted_folders, &i.path));
                    items
                }
                // The branch lost its commits between the two reads.
                Err(RemoteError::Unexpected { status: 409 }) => {
                    row.head_sha = None;
                    Vec::new()
                }
                Err(e) => {
                    return self
                        .repo_failed(&owner, &name, known.is_some(), e, run)
                        .await
                }
            },
        };
        let items = Arc::new(items);

        let clone_root = self.hub.cache_dir(&self.name).join("clone");
        let (plan, stored) = {
            let (items, prefix, root) = (items.clone(), prefix.clone(), clone_root.clone());
            self.db(move |c, n| {
                let plan = build_plan(c, n, &prefix, &items, &root)?;
                Ok((plan, stored_under(c, n, &prefix)?))
            })
            .await
            .map_err(Halt::Quiet)?
        };
        // A repo with nothing read and nothing stored (new, or released after
        // a skip with no copy kept) is read by tarball afterwards. Any other
        // gets the text of what changed from its blobs.
        let by_tarball = match known {
            None => true,
            Some(k) => k.head_sha.is_none() && k.pushed_at.is_none() && !stored.any,
        };
        let staged = if by_tarball {
            Vec::new()
        } else {
            match self
                .stage_blobs(&target, &items, &plan, &stored.marked)
                .await
            {
                Ok((staged, _left_unread)) => staged,
                Err(e) => {
                    return self
                        .repo_failed(&owner, &name, known.is_some(), e, run)
                        .await
                }
            }
        };

        let plan = Arc::new(plan);
        let staged = Arc::new(staged);
        let committed = {
            let (items, plan, staged, row) =
                (items.clone(), plan.clone(), staged.clone(), row.clone());
            let known = known.cloned();
            self.db(move |c, n| commit_repo(c, n, &items, &plan, &staged, &row, known.as_ref()))
                .await
                .map_err(Halt::Quiet)?
        };
        drop(staged);
        match committed {
            Committed::Stored => {}
            // Nothing of what was read is kept, so there is nothing to
            // tidy, fix or announce.
            Committed::Discarded => return Ok(()),
            Committed::Gone => return Err(Halt::Quiet("the source is gone".to_string())),
        }
        self.drop_copies(&plan, &clone_root).await;
        // The renames inside THIS repo are logged and fixed (G16, PR-6): a
        // removed file and an added one of one blob. A file that left one
        // repo and is in another is two removals and additions, never a
        // pair, because each repo is looked at alone.
        if known.is_some() {
            self.fix_renames(&plan, &items).await;
        }
        tracing::info!(
            source = %self.name,
            repo = %repo.full_name,
            added = plan.added.len(),
            changed = plan.changed.len(),
            removed = plan.removed.len(),
            first_time = known.is_none(),
            "whole-account source: a repo was read"
        );
        run.unread_possible = true;
        if known.is_none() || !plan.is_empty() {
            run.changed = true;
        }
        Ok(())
    }

    /// What a failed read of the repo `owner/name` means for it.
    async fn repo_failed(
        &self,
        owner: &str,
        name: &str,
        stored: bool,
        error: RemoteError,
        run: &mut Run,
    ) -> Result<(), Halt> {
        match classify(error) {
            Bad::Halt(halt) => Err(halt),
            Bad::Denied => {
                run.denied = true;
                tracing::warn!(source = %self.name, repo = %format!("{owner}/{name}"), "GitHub answered 403 or 404 for a repo; it is no longer reachable");
                if stored {
                    self.remove_repo(owner, name).await?;
                    run.changed = true;
                }
                Ok(())
            }
            Bad::Moved => {
                run.denied = true;
                tracing::warn!(source = %self.name, repo = %format!("{owner}/{name}"), "GitHub says a repo has moved; the next full list settles it");
                Ok(())
            }
            Bad::Failed(why) => {
                tracing::warn!(source = %self.name, repo = %format!("{owner}/{name}"), reason = %why, "a repo could not be read");
                if stored {
                    let prefix = format!("{owner}/{name}/");
                    let marked = self
                        .db(move |c, n| mark_unreadable(c, n, &prefix, &why))
                        .await
                        .map_err(Halt::Quiet)?;
                    run.changed |= marked;
                }
                Ok(())
            }
        }
    }

    /// Removes the repo `owner/name`: its items and units (a copy with an
    /// edit waiting stays, marked) and its row, in ONE transaction.
    async fn remove_repo(&self, owner: &str, name: &str) -> Result<(), Halt> {
        let prefix = format!("{owner}/{name}/");
        let (o, r) = (owner.to_string(), name.to_string());
        let clone_root = self.hub.cache_dir(&self.name).join("clone");
        let root = clone_root.clone();
        let plan = self
            .db(move |c, n| remove_commit(c, n, &o, &r, &prefix, &root))
            .await
            .map_err(Halt::Quiet)?;
        if let Some(plan) = plan {
            self.drop_copies(&Arc::new(plan), &clone_root).await;
        }
        tracing::info!(source = %self.name, repo = %format!("{owner}/{name}"), "whole-account source: a repo left the list and was removed");
        Ok(())
    }

    /// Reads, by tarball, every repo that still has files to read: the new
    /// ones, a repo a restart cut short, and the files over a poll's byte
    /// budget. Silent: the poll announces.
    async fn read_unread(&self, run: &mut Run) -> Result<(), Halt> {
        let unread = self
            .db(|c, n| {
                c.remote_pending_items(n, MAX_INDEXED_BYTES)
                    .map(|p| !p.is_empty())
            })
            .await
            .map_err(Halt::Quiet)?;
        if !unread {
            return Ok(());
        }
        let job = IndexJob::new(
            &self.name,
            self.cache_path.clone(),
            self.gate.clone(),
            self.events_tx.clone(),
            self.hub.clone(),
        )
        .for_poll();
        let limit = job.limit_cell();
        run.changed = true;
        match job.run().await {
            RunEnd::Finished | RunEnd::Skipped => Ok(()),
            RunEnd::Stopped => {
                let until = *limit.lock().unwrap_or_else(|p| p.into_inner());
                Err(match until {
                    Some(at) => Halt::Limit(at),
                    // The job wrote why (offline, a rejected token).
                    None => Halt::Quiet("the read of the new repos stopped".to_string()),
                })
            }
        }
    }

    /// The poll got through: page 1's ETag is stored, the source is
    /// `active`, and the clients hear once if anything changed.
    async fn finish_account(
        &self,
        source: &RemoteSourceRow,
        state: &PollState,
        etag: Option<String>,
        changed: bool,
    ) -> Step {
        let now = now_secs(&*self.hub.clock);
        // A status the clone's pass wrote is not the poll's to clear.
        let was_active = (source.status == STATUS_ACTIVE && source.status_reason.is_none())
            || source.status_reason.as_deref().is_some_and(is_clone_reason);
        let commit = state.commit.clone().unwrap_or_default();
        let wrote = self
            .db(move |c, n| {
                c.set_remote_poll_state(n, &commit, etag.as_deref(), now)?;
                if was_active {
                    c.set_remote_last_sync(n, now)
                } else {
                    c.set_remote_status(n, STATUS_ACTIVE, None, Some(now))
                }
            })
            .await;
        match wrote {
            Ok(()) => {
                if !was_active {
                    tracing::info!(source = %self.name, "remote source is active again");
                }
                if changed || !was_active {
                    self.announce();
                }
            }
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not record a poll");
                if changed {
                    self.announce();
                }
            }
        }
        Step::Next(None)
    }

    /// The poll stopped: the status says why (a rate limit also says when
    /// the next poll is due), nothing is removed, and the clients hear once
    /// if the poll had changed anything before it stopped.
    async fn halt_account(&self, source: &RemoteSourceRow, halt: Halt, changed: bool) -> Step {
        let mut retry_at = None;
        let status = match halt {
            Halt::Limit(at) => {
                retry_at = Some(at);
                let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                Some((
                    STATUS_SYNCING,
                    format!(
                        "rate limited by GitHub; polling resumes at {}",
                        hhmm_utc(secs)
                    ),
                ))
            }
            Halt::Auth => Some((STATUS_AUTH_REQUIRED, REASON_TOKEN.to_string())),
            Halt::Offline(why) => Some((STATUS_OFFLINE, why)),
            Halt::Other(why) => Some((
                STATUS_SYNCING,
                format!("a poll did not finish ({why}); trying again"),
            )),
            Halt::Quiet(why) => {
                tracing::warn!(source = %self.name, error = %why, "a poll of a whole-account source stopped");
                None
            }
        };
        let flipped = match status {
            Some((status, reason)) => self.write_status(source, status, reason).await,
            None => false,
        };
        if changed || flipped {
            self.announce();
        }
        Step::Next(retry_at)
    }
}

// ---------------------------------------------------------------------------
// Blocking steps (run on the blocking pool).
// ---------------------------------------------------------------------------

/// Whether `path` is inside one of `folders` (paths from the source's root,
/// whole segments only: `a/b/docs` is not `a/b/docs-old/x`).
fn under_any(folders: &[String], path: &str) -> bool {
    folders.iter().any(|f| {
        path.strip_prefix(f.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// What a repo already has in `remote_items`.
struct Stored {
    any: bool,
    /// The paths whose edited copy was kept, now or once.
    marked: HashSet<String>,
}

fn stored_under(cache: &Cache, name: &str, prefix: &str) -> Result<Stored, CacheError> {
    let mut stored = Stored {
        any: false,
        marked: HashSet::new(),
    };
    for item in cache.remote_items(name)? {
        if !item.path.starts_with(prefix) {
            continue;
        }
        stored.any = true;
        if is_kept_deleted(&item)
            || matches!(
                item.reason.as_deref(),
                Some(REASON_READDED_AFTER_DELETE | REASON_RELISTED_KEPT)
            )
        {
            stored.marked.insert(item.path);
        }
    }
    Ok(stored)
}

/// The names among `names` (`owner/repo`, lower case) that are skipped.
fn skipped_among(cache: &Cache, names: &[String]) -> Result<HashSet<String>, CacheError> {
    let mut skipped = HashSet::new();
    for name in names {
        if let Some((owner, repo)) = name.split_once('/') {
            if cache.is_skipped(owner, repo)? {
                skipped.insert(name.clone());
            }
        }
    }
    Ok(skipped)
}

/// The stored row of `owner/repo`, if the source has one.
fn stored_row(
    cache: &Cache,
    name: &str,
    owner: &str,
    repo: &str,
) -> Result<Option<AccountRepoRow>, CacheError> {
    let key = key_of(owner, repo);
    Ok(cache
        .remote_account_repos(name)?
        .into_iter()
        .find(|r| key_of(&r.owner, &r.repo) == key))
}

/// Writes rows that read nothing (new flags, a new `pushed_at`, a skipped
/// repo), in one transaction. No row's head commit moves here: a row whose
/// stored head is no longer the one it was made from is left as it is. A
/// skipped repo takes only a row with no head commit and no push time.
fn write_rows(cache: &Cache, name: &str, rows: &[AccountRepoRow]) -> Result<(), CacheError> {
    let tx = cache.connection().unchecked_transaction()?;
    for row in rows {
        // A repo promoted since the poll compared its list is not the
        // parent's any more (PR-9): its row must not come back.
        if cache.remote_repo_promoted(name, &row.owner, &row.repo)? {
            continue;
        }
        if (row.head_sha.is_some() || row.pushed_at.is_some())
            && cache.is_skipped(&row.owner, &row.repo)?
        {
            continue;
        }
        let head = stored_row(cache, name, &row.owner, &row.repo)?.and_then(|r| r.head_sha);
        if head != row.head_sha {
            continue;
        }
        cache.upsert_account_repo(name, row)?;
    }
    tx.commit()?;
    Ok(())
}

/// One repo's diff and its row, in ONE transaction: the head sha in
/// `remote_account_repos` moves only here (and is cleared by a skip).
/// `known` is the row the poll compared with, `None` for a new repo.
/// Nothing is written for a repo that is skipped, or whose stored head is no
/// longer `known`'s.
fn commit_repo(
    cache: &Cache,
    name: &str,
    items: &[TreeItem],
    plan: &Plan,
    staged: &[(usize, Vec<u8>)],
    row: &AccountRepoRow,
    known: Option<&AccountRepoRow>,
) -> Result<Committed, CacheError> {
    let Some(source) = cache.get_source(name)? else {
        return Ok(Committed::Gone);
    };
    let tx = cache.connection().unchecked_transaction()?;
    // A repo promoted while this poll was reading it is the child's now
    // (PR-9): what was read is thrown away, and nothing of it is written.
    if cache.remote_repo_promoted(name, &row.owner, &row.repo)? {
        return Ok(Committed::Discarded);
    }
    // A repo skipped while this poll was reading it, or skipped and released
    // again (its head was cleared): what was read is not the whole repo.
    let stored = stored_row(cache, name, &row.owner, &row.repo)?;
    let moved = match known {
        Some(known) => stored.is_none_or(|s| s.head_sha != known.head_sha),
        None => stored.is_some_and(|s| s.head_sha.is_some()),
    };
    if moved || cache.is_skipped(&row.owner, &row.repo)? {
        return Ok(Committed::Discarded);
    }
    // A folder of this repo promoted while this poll was reading it is the
    // child's now (PR-10): what was read has items in it, and is thrown away
    // whole. The repo's row does not move, so the next poll reads it again.
    let folders = cache.remote_promoted_folders(name, &row.owner, &row.repo)?;
    if items.iter().any(|i| under_any(&folders, &i.path)) {
        return Ok(Committed::Discarded);
    }
    // A repo that reads again is no longer one that could not be read.
    clear_unreadable(cache, name, &format!("{}/{}/", row.owner, row.repo))?;
    apply_plan(
        cache,
        name,
        source.id,
        items,
        plan,
        staged,
        REASON_DELETED_ON_REMOTE,
    )?;
    cache.upsert_account_repo(name, row)?;
    tx.commit()?;
    Ok(Committed::Stored)
}

/// Removes the repo's items, units and row in ONE transaction. The plan is
/// returned so the cached copies of its removed files can be dropped.
/// `None` when the source is gone.
fn remove_commit(
    cache: &Cache,
    name: &str,
    owner: &str,
    repo: &str,
    prefix: &str,
    clone_root: &Path,
) -> Result<Option<Plan>, CacheError> {
    let Some(source) = cache.get_source(name)? else {
        return Ok(None);
    };
    let plan = build_plan(cache, name, prefix, &[], clone_root)?;
    let tx = cache.connection().unchecked_transaction()?;
    apply_plan(
        cache,
        name,
        source.id,
        &[],
        &plan,
        &[],
        REASON_DELETED_ON_REMOTE,
    )?;
    cache.delete_account_repo(name, owner, repo)?;
    tx.commit()?;
    Ok(Some(plan))
}

/// The files of a repo that could not be read show `needs_attention` with
/// why. Only a file with no reason and no download state is touched, so a
/// repo that fails again for the same cause writes nothing. `true` when a
/// row changed.
fn mark_unreadable(cache: &Cache, name: &str, prefix: &str, why: &str) -> Result<bool, CacheError> {
    let reason = format!("{REASON_NOT_READ}{why}");
    let changed = cache.connection().execute(
        "UPDATE remote_items SET state = ?3, reason = ?4 \
         WHERE source = ?1 AND substr(path, 1, length(?2)) = ?2 AND state = ?5 AND reason IS NULL",
        params![
            name,
            prefix,
            ITEM_STATE_NEEDS_ATTENTION,
            reason,
            ITEM_STATE_REMOTE
        ],
    )?;
    Ok(changed > 0)
}

/// Undoes [`mark_unreadable`] for the repo under `prefix`.
fn clear_unreadable(cache: &Cache, name: &str, prefix: &str) -> Result<(), CacheError> {
    cache.connection().execute(
        "UPDATE remote_items SET state = ?3, reason = NULL \
         WHERE source = ?1 AND substr(path, 1, length(?2)) = ?2 AND state = ?4 \
         AND substr(reason, 1, length(?5)) = ?5",
        params![
            name,
            prefix,
            ITEM_STATE_REMOTE,
            ITEM_STATE_NEEDS_ATTENTION,
            REASON_NOT_READ
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(owner: &str, repo: &str, pushed: Option<&str>, branch: &str) -> AccountRepoRow {
        AccountRepoRow {
            owner: owner.to_string(),
            repo: repo.to_string(),
            default_branch: Some(branch.to_string()),
            head_sha: Some("a".repeat(40)),
            pushed_at: pushed.map(str::to_string),
            can_push: true,
            archived: false,
            fork: false,
        }
    }

    fn listed(owner: &str, repo: &str, pushed: Option<&str>, branch: &str) -> AccountRepo {
        AccountRepo {
            full_name: format!("{owner}/{repo}"),
            owner: owner.to_string(),
            owner_is_org: false,
            default_branch: branch.to_string(),
            fork: false,
            archived: false,
            private: false,
            can_push: true,
            pushed_at: pushed.map(str::to_string),
        }
    }

    const T1: &str = "2026-12-01T10:00:00Z";
    const T2: &str = "2026-12-02T10:00:00Z";

    #[test]
    fn a_repo_that_is_the_same_causes_nothing() {
        let rows = [row("dan", "a", Some(T1), "main")];
        let page = [listed("dan", "a", Some(T1), "main")];
        assert_eq!(compare(&rows, &page, false), Comparison::default());
    }

    #[test]
    fn a_newer_push_is_read_again() {
        let rows = [
            row("dan", "a", Some(T1), "main"),
            row("dan", "b", Some(T1), "main"),
        ];
        let page = [
            listed("dan", "a", Some(T2), "main"),
            listed("dan", "b", Some(T1), "main"),
        ];
        let found = compare(&rows, &page, false);
        assert_eq!(found.reread.len(), 1);
        assert_eq!(found.reread[0].0.repo, "a");
        assert_eq!(found.reread[0].1.pushed_at.as_deref(), Some(T2));
        assert!(found.new.is_empty() && found.flags.is_empty() && found.missing.is_empty());
    }

    #[test]
    fn a_first_push_to_an_empty_repo_is_read() {
        let rows = [row("dan", "a", None, "main")];
        let page = [listed("dan", "a", Some(T1), "main")];
        assert_eq!(compare(&rows, &page, false).reread.len(), 1);
    }

    #[test]
    fn a_new_default_branch_is_read_again_though_the_push_time_is_the_same() {
        let rows = [row("dan", "a", Some(T1), "main")];
        let page = [listed("dan", "a", Some(T1), "trunk")];
        let found = compare(&rows, &page, false);
        assert_eq!(found.reread.len(), 1);
        assert_eq!(found.reread[0].1.default_branch, "trunk");
    }

    #[test]
    fn a_repo_the_table_lacks_is_new() {
        let rows = [row("dan", "a", Some(T1), "main")];
        let page = [
            listed("dan", "a", Some(T1), "main"),
            listed("dan", "fresh", Some(T2), "main"),
        ];
        let found = compare(&rows, &page, false);
        assert_eq!(found.new.len(), 1);
        assert_eq!(found.new[0].full_name, "dan/fresh");
        assert!(found.reread.is_empty());
    }

    #[test]
    fn the_same_name_under_two_owners_is_two_repos() {
        let rows = [
            row("dan", "x", Some(T1), "main"),
            row("nc", "x", Some(T1), "main"),
        ];
        let page = [
            listed("dan", "x", Some(T1), "main"),
            listed("nc", "x", Some(T2), "main"),
        ];
        let found = compare(&rows, &page, true);
        assert_eq!(found.reread.len(), 1);
        assert_eq!(found.reread[0].0.owner, "nc");
        assert!(found.missing.is_empty());
    }

    #[test]
    fn names_are_compared_without_regard_to_case() {
        let rows = [row("Dan", "Notes", Some(T1), "main")];
        let page = [listed("dan", "notes", Some(T1), "main")];
        assert_eq!(compare(&rows, &page, true), Comparison::default());
    }

    #[test]
    fn a_repo_that_became_archived_changes_its_row_and_is_not_read() {
        let rows = [row("dan", "a", Some(T1), "main")];
        let mut now = listed("dan", "a", Some(T1), "main");
        now.archived = true;
        let found = compare(&rows, &[now], false);
        assert!(found.reread.is_empty());
        assert_eq!(found.flags.len(), 1);
        assert!(found.flags[0].archived);
        assert!(
            !found.flags[0].can_push,
            "an archived repo cannot be pushed to"
        );
        assert_eq!(found.flags[0].head_sha, rows[0].head_sha);
    }

    #[test]
    fn a_lost_push_right_changes_its_row() {
        let rows = [row("dan", "a", Some(T1), "main")];
        let mut now = listed("dan", "a", Some(T1), "main");
        now.can_push = false;
        let found = compare(&rows, &[now], false);
        assert_eq!(found.flags.len(), 1);
        assert!(!found.flags[0].can_push);
    }

    #[test]
    fn only_a_complete_list_may_remove() {
        let rows = [
            row("dan", "a", Some(T1), "main"),
            row("dan", "gone", Some(T1), "main"),
        ];
        let page = [listed("dan", "a", Some(T1), "main")];
        assert!(
            compare(&rows, &page, false).missing.is_empty(),
            "page 1 and a half-read list never name a repo as missing"
        );
        let found = compare(&rows, &page, true);
        assert_eq!(found.missing.len(), 1);
        assert_eq!(found.missing[0].repo, "gone");
    }

    #[test]
    fn a_list_with_a_repo_twice_counts_it_once() {
        let rows = [];
        let page = [
            listed("dan", "a", Some(T1), "main"),
            listed("dan", "a", Some(T1), "main"),
        ];
        assert_eq!(compare(&rows, &page, true).new.len(), 1);
    }

    #[test]
    fn the_switches_leave_out_orgs_and_forks() {
        let login = Some("dan".to_string());
        let mut fork = listed("dan", "f", Some(T1), "main");
        fork.fork = true;
        let org = listed("northcoders", "o", Some(T1), "main");
        let own = listed("DAN", "own", Some(T1), "main");

        let none = Scope {
            login: login.clone(),
            include_orgs: false,
            include_forks: false,
        };
        assert!(none.takes(&own));
        assert!(!none.takes(&org));
        assert!(!none.takes(&fork));

        let all = Scope {
            login,
            include_orgs: true,
            include_forks: true,
        };
        assert!(all.takes(&org) && all.takes(&fork));
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn the_first_poll_after_a_start_is_a_full_list() {
        assert!(full_due(None, false, at(1_000)));
    }

    #[test]
    fn a_full_list_is_due_when_the_clock_is_600_seconds_past_the_last() {
        let last = Some(at(1_000));
        assert!(!full_due(last, false, at(1_000)));
        assert!(!full_due(last, false, at(1_599)));
        assert!(full_due(last, false, at(1_600)));
        assert!(full_due(last, false, at(9_000)));
    }

    #[test]
    fn a_clock_that_moves_back_is_not_a_reason_for_a_full_list() {
        assert!(!full_due(Some(at(1_000)), false, at(500)));
    }

    #[test]
    fn a_denied_repo_makes_the_next_poll_a_full_list_once() {
        let memory = Memory::default();
        memory.full_finished(at(1_000));
        assert!(!memory.full_due(at(1_060)));
        memory.want_full();
        assert!(memory.full_due(at(1_060)));
        memory.full_finished(at(1_060));
        assert!(
            !memory.full_due(at(1_120)),
            "a full list answers the request"
        );
    }

    #[test]
    fn the_unread_files_are_looked_for_once_a_run_on_its_own_and_again_after_a_stop() {
        let memory = Memory::default();
        assert!(memory.look_for_unread());
        assert!(!memory.look_for_unread());
        // A poll that stopped half way asks for one more look, only one.
        memory.want_unread();
        assert!(memory.look_for_unread());
        assert!(!memory.look_for_unread());
    }

    /// New, re-read, flags-only and missing repos, each skipped and not.
    #[test]
    fn skipped_repos_are_taken_out_after_the_comparison() {
        let unread = |mut r: AccountRepoRow| {
            r.head_sha = None;
            r.pushed_at = None;
            r
        };
        let new = || vec![listed("dan", "New", Some(T2), "main")];
        let cases = [
            // (name, stored rows, listed, skipped, read after, rows written)
            ("new", vec![], new(), false, 1, 0),
            ("new, skipped", vec![], new(), true, 0, 1),
            (
                "pushed",
                vec![row("dan", "New", Some(T1), "main")],
                new(),
                false,
                1,
                0,
            ),
            (
                "pushed, skipped and still to clear",
                vec![row("dan", "New", Some(T1), "main")],
                new(),
                true,
                0,
                0,
            ),
            (
                "skipped and cleared",
                vec![unread(row("dan", "New", None, "main"))],
                new(),
                true,
                0,
                0,
            ),
            (
                "skipped and cleared, default branch changed",
                vec![unread(row("dan", "New", None, "trunk"))],
                new(),
                true,
                0,
                1,
            ),
        ];
        for (name, rows, page, skip, read, written) in cases {
            let mut found = compare(&rows, &page, true);
            let skipped: HashSet<String> = skip.then(|| key_of("dan", "new")).into_iter().collect();
            let out = leave_skipped(&mut found, &skipped);
            assert_eq!(found.new.len() + found.reread.len(), read, "{name}");
            assert_eq!(out.len(), written, "{name}");
            for r in out {
                assert_eq!((r.head_sha, r.pushed_at), (None, None), "{name}");
                assert_eq!(r.repo, "New", "{name}: GitHub's spelling");
            }
        }
        // Flags only: nothing is read or written here, skipped or not.
        // `write_rows` is what refuses a skipped row that still holds
        // something read.
        type Change = fn(&mut AccountRepo);
        let changes: [(&str, Change); 3] = [
            ("can_push", |r| r.can_push = false),
            ("archived", |r| r.archived = true),
            ("fork", |r| r.fork = true),
        ];
        for (name, change) in changes {
            for skip in [false, true] {
                let rows = [row("dan", "New", Some(T2), "main")];
                let mut page = new();
                change(&mut page[0]);
                let mut found = compare(&rows, &page, true);
                let skipped: HashSet<String> =
                    skip.then(|| key_of("dan", "new")).into_iter().collect();
                let out = leave_skipped(&mut found, &skipped);
                assert!(found.new.is_empty() && found.reread.is_empty(), "{name}");
                assert_eq!(found.flags.len(), 1, "{name}, skipped: {skip}");
                assert!(out.is_empty(), "{name}, skipped: {skip}");
            }
        }
        // Missing from a complete list: it goes, skipped or not. From a
        // partial one it stays.
        for complete in [true, false] {
            for skip in [false, true] {
                let rows = [unread(row("dan", "New", None, "main"))];
                let mut found = compare(&rows, &[], complete);
                let skipped: HashSet<String> =
                    skip.then(|| key_of("dan", "new")).into_iter().collect();
                assert!(leave_skipped(&mut found, &skipped).is_empty());
                assert_eq!(found.missing.len(), usize::from(complete), "{skip}");
            }
        }
    }

    /// `commit_repo` and `write_rows` against a repo that moved on, or was
    /// skipped, while the poll was reading it.
    #[test]
    fn nothing_read_is_stored_for_a_repo_that_is_skipped_or_has_moved_on() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        cache
            .add_whole_github_source(
                &tephra_cache::NewRemoteSource {
                    name: "gh",
                    kind: "github",
                    target: "*",
                    branch: None,
                    cursor: "c",
                    now: 1,
                },
                &tephra_cache::RemoteSourceOptions {
                    account: Some("dan".into()),
                    include_orgs: true,
                    include_forks: true,
                    include_shared_drives: true,
                    include_shared_with_me: true,
                    subpath: None,
                },
                &[],
                &[],
                MAX_INDEXED_BYTES,
            )
            .unwrap();
        let read = row("dan", "New", Some(T1), "main");
        let cleared = AccountRepoRow {
            head_sha: None,
            pushed_at: None,
            ..read.clone()
        };
        let plan = build_plan(&cache, "gh", "dan/New/", &[], dir.path()).unwrap();
        let commit = |known: Option<&AccountRepoRow>| {
            commit_repo(&cache, "gh", &[], &plan, &[], &read, known).unwrap()
        };
        let stored = || cache.remote_account_repos("gh").unwrap();

        // Cleared since the poll compared (skipped, then released).
        cache.upsert_account_repo("gh", &cleared).unwrap();
        assert_eq!(commit(Some(&read)), Committed::Discarded);
        write_rows(&cache, "gh", std::slice::from_ref(&read)).unwrap();
        assert_eq!(stored(), std::slice::from_ref(&cleared));

        cache
            .register_source("dev", "/nowhere", tephra_cache::SourceStatus::Active)
            .unwrap();
        cache
            .insert_local_clone(&tephra_cache::LocalCloneRow {
                source: "dev".into(),
                rel_path: "new".into(),
                owner: "dan".into(),
                repo: "new".into(),
                is_worktree: false,
            })
            .unwrap();
        assert_eq!(commit(Some(&cleared)), Committed::Discarded);
        assert_eq!(commit(None), Committed::Discarded);
        let pushed = AccountRepoRow {
            pushed_at: Some(T2.into()),
            ..cleared.clone()
        };
        write_rows(&cache, "gh", &[pushed]).unwrap();
        assert_eq!(stored(), std::slice::from_ref(&cleared));
        let archived = AccountRepoRow {
            archived: true,
            ..cleared.clone()
        };
        write_rows(&cache, "gh", std::slice::from_ref(&archived)).unwrap();
        assert_eq!(stored(), [archived]);

        cache.delete_local_clone("dev", "new").unwrap();
        cache.upsert_account_repo("gh", &cleared).unwrap();
        assert_eq!(commit(Some(&cleared)), Committed::Stored);
        assert_eq!(stored(), std::slice::from_ref(&read));
    }
}
