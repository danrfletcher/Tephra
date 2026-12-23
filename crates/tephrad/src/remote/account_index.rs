//! The first index of a whole-account GitHub source (ticket tephra-3, G2):
//! one tarball per repo instead of one blob per file.
//!
//! The job is [`IndexJob`], the one the one-repo source uses; `IndexJob::index`
//! hands a source whose target is `@account` to [`IndexJob::index_account`].
//!
//! # What a pass does
//!
//! The repos to read are the ones in `remote_account_repos` with a
//! `head_sha` and at least one file still to read. For each, one at a time,
//! in `owner/repo` order:
//!
//! 1. ONE request, [`tephra_remote::github::GithubAdapter::stream_tarball`], at that repo's stored
//!    `head_sha` (never a branch name: the bytes are the commit that was
//!    listed, whatever the branch is now). The adapter follows the one
//!    redirect to the download host without the token.
//! 2. The body is fed, piece by piece, to a [`TarballReader`]. It inflates
//!    and reads the tar in memory, one entry at a time, holds at most one
//!    file (never more than [`MAX_INDEXED_BYTES`]) and hands each finished
//!    file to the sink on the blocking pool, which parses and writes it
//!    through [`crate::scan::write_remote_unit`] (the code a local file goes
//!    through, in ONE transaction per file) and drops the bytes. Nothing
//!    touches the disk (F1).
//! 3. A file is written only if its path is a listed item and its git blob
//!    sha is the listed sha (the reader checks). One that differs, or that
//!    the tarball does not hold, stays listed by name with a reason
//!    ([`REASON_CHANGED_SINCE_LISTING`], [`REASON_NOT_IN_TARBALL`]); a Git LFS
//!    pointer stays listed by name with `lfs_pointer`, as the blob indexer
//!    leaves it.
//!
//! When every repo has been read or recorded as failed, the source is
//! `active` and its first index is complete.
//!
//! # When a repo is finished (restart rule, G2/E12)
//!
//! There is no column for it, and a content hash is not it: a pass killed
//! half way through a repo leaves some of its files hashed. A repo is
//! finished when NONE of its text files is still to read: each one has a
//! content hash or a reason. A pass sets that reason for every file it does
//! not write (a mismatch, a file the archive lacks, a repo that failed), so
//! a repo is only finished after its stream ended; a repo cut anywhere
//! before that still has files to read and is read again, whole, on the
//! next run, from a fresh tarball request. A repo that is finished gets no
//! request. A repo with no file to read at all (no commit, or only binary
//! files) has nothing to ask for.
//!
//! # When a repo fails
//!
//! - GitHub or the download host refuses (403, 404, 451, a redirect it must
//!   not follow, a damaged gzip or tar stream): that repo only. Its files
//!   that were not read are marked `needs_attention` with the reason, the
//!   others stay as written, the pass goes on and the source still becomes
//!   `active`. The repo is not asked for again until a later listing
//!   changes it.
//! - The network fails (a connection that cannot be made, a body cut short,
//!   a 5xx, an archive that ends early): the whole pass stops, the source
//!   is `offline` with the reason, and what finished is kept. The next run
//!   reads again only the repo that was cut.
//! - GitHub rejects the token: the source is `auth_required`, nothing that
//!   finished is touched.
//! - GitHub rate limits: the pass waits until the limit lifts (the same
//!   wait the one-repo indexer uses) and asks again.
//!
//! No reason, log line or error here holds the redirect's `Location` (a
//! signed URL): the adapter never returns it.

use std::collections::{HashMap, HashSet};

use tephra_cache::{
    is_text_item_kind, RemoteSourceRow, ITEM_STATE_NEEDS_ATTENTION, STATUS_ACTIVE,
    STATUS_AUTH_REQUIRED, STATUS_INDEXING, STATUS_OFFLINE,
};
use tephra_remote::github::RepoRef;
use tephra_remote::tarball::{
    Listed, PushError, SkipReason, TarEvent, TarballError, TarballReader,
};
use tephra_remote::{BodyStream, RemoteError};

use super::github_account::per_repo_failure;
use super::poll::offline_reason;
use crate::file_kind::MAX_INDEXED_BYTES;
use crate::remote_github::{now_secs, write_file, DbHandle, IndexJob, PassEnd, ReadStop};

/// A listed file that the tarball does not hold (a path `export-ignore`
/// leaves out of an archive, for one).
pub const REASON_NOT_IN_TARBALL: &str = "not_in_tarball";

/// A file whose bytes in the tarball are not the blob the listing named.
pub const REASON_CHANGED_SINCE_LISTING: &str = "changed_since_listing";

/// A listed text file that the archive holds as a link or a special file.
pub const REASON_NOT_A_FILE: &str = "not_a_regular_file";

/// A file past the per-file cap (the archive says so, though the listing
/// did not).
pub const REASON_TOO_LARGE: &str = "too_large";

/// After this many files in a repo the clients are told once more.
const ANNOUNCE_EVERY: usize = 200;

/// One repo the pass has to read.
struct RepoPlan {
    /// `owner/repo`.
    full: String,
    head_sha: String,
    /// What the reader is told of every listed path of the repo.
    listed: HashMap<String, Listed>,
    /// The repo's text files still to read, as paths inside the repo.
    candidates: Vec<String>,
}

/// How reading one repo ended.
enum RepoEnd {
    Done,
    /// The repo has a local clone: it was not asked for.
    Skipped,
    /// This repo only failed, with a reason a person can act on.
    Failed(String),
    Stop(Stop),
}

/// Why the whole pass stops.
enum Stop {
    Auth,
    Offline(String),
    Shutdown,
    /// A pass a poll runs met a rate limit: the poll shows it and waits.
    RateLimited,
}

impl IndexJob {
    /// The first index of the whole-account source `source`: see the
    /// module text.
    pub(crate) async fn index_account(&self, source: &RemoteSourceRow) -> Result<PassEnd, String> {
        // A run after a stop starts on a source that says `offline` or
        // `auth_required`: its first good read puts `indexing` back. A job
        // a poll runs leaves the status to the poll.
        if !self.is_from_poll()
            && (source.status == STATUS_OFFLINE || source.status == STATUS_AUTH_REQUIRED)
        {
            self.reason_set
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let plans = self.db(plan_repos).await?;
        tracing::info!(source = %self.name, repos = plans.len(), "reading the repos of the account from tarballs");
        for plan in plans {
            if self.source_gone().await {
                return Ok(PassEnd::Stopped);
            }
            let full = plan.full.clone();
            match self.read_repo(plan).await? {
                RepoEnd::Done => {}
                RepoEnd::Skipped => continue,
                RepoEnd::Failed(why) => {
                    tracing::warn!(source = %self.name, repo = %full, reason = %why, "repo could not be read from its tarball");
                    let prefix = format!("{full}/");
                    self.db(move |c, n| fail_repo(c, n, &prefix, &why)).await?;
                }
                RepoEnd::Stop(Stop::Shutdown | Stop::RateLimited) => return Ok(PassEnd::Stopped),
                RepoEnd::Stop(Stop::Auth) => {
                    self.stop_with(
                        source,
                        STATUS_AUTH_REQUIRED,
                        "GitHub rejected the token: run `tephractl auth github`".to_string(),
                    )
                    .await?;
                    return Ok(PassEnd::Stopped);
                }
                RepoEnd::Stop(Stop::Offline(why)) => {
                    self.stop_with(source, STATUS_OFFLINE, why).await?;
                    return Ok(PassEnd::Stopped);
                }
            }
            self.announce();
        }
        // A pass a poll runs is part of the poll: the poll sets the status.
        if self.is_from_poll() {
            return Ok(PassEnd::Done);
        }
        let now = now_secs(&*self.hub.clock);
        self.db(move |c, n| {
            c.set_remote_index_complete(n, true, now)?;
            c.set_remote_status(n, STATUS_ACTIVE, None, Some(now))
        })
        .await?;
        self.announce();
        Ok(PassEnd::Done)
    }

    /// One repo: its tarball, read to the end.
    async fn read_repo(&self, plan: RepoPlan) -> Result<RepoEnd, String> {
        let RepoPlan {
            full,
            head_sha,
            listed,
            candidates,
        } = plan;
        let Ok(target) = RepoRef::parse(&full) else {
            return Ok(RepoEnd::Failed(
                "the repository name is not one this daemon can read".to_string(),
            ));
        };
        let mut body = match self.open_tarball(&target, &head_sha).await {
            Ok(body) => body,
            Err(end) => return Ok(end),
        };
        let prefix = format!("{full}/");
        let mut reader = TarballReader::new(MAX_INDEXED_BYTES, move |path: &str| {
            listed.get(path).cloned().unwrap_or(Listed::Unlisted)
        });
        let mut seen: HashSet<String> = HashSet::new();
        let mut announced = 0usize;
        loop {
            let chunk = match body.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(e) => return Ok(RepoEnd::Stop(Stop::Offline(offline_reason(&e)))),
            };
            let handle = self.db_handle();
            let prefix = prefix.clone();
            let pushed = tokio::task::spawn_blocking(move || {
                let result = reader.push(&chunk, &mut |event| {
                    handle_event(&handle, &prefix, &mut seen, event)
                });
                (reader, seen, result)
            })
            .await
            .map_err(|e| e.to_string())?;
            let (r, s, result) = pushed;
            reader = r;
            seen = s;
            match result {
                Ok(()) => {}
                Err(PushError::Sink(e)) => return Err(e),
                Err(PushError::Tarball(e)) => return Ok(end_of(e)),
            }
            if seen.len() >= announced + ANNOUNCE_EVERY {
                announced = seen.len();
                self.announce();
            }
        }
        if let Err(e) = reader.finish() {
            return Ok(end_of(e));
        }
        // The stream ended where the archive did. A listed file it did not
        // hold is settled with its reason: the repo is finished.
        let missing: Vec<String> = candidates
            .into_iter()
            .filter(|p| !seen.contains(p))
            .map(|p| format!("{prefix}{p}"))
            .collect();
        if !missing.is_empty() {
            self.db(move |c, n| {
                let tx = c.connection().unchecked_transaction()?;
                for path in &missing {
                    set_read_reason(c, n, path, REASON_NOT_IN_TARBALL)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        }
        Ok(RepoEnd::Done)
    }

    /// The request for one repo's tarball, with the waits a rate limit asks
    /// for. `Err` says how this repo ends instead.
    async fn open_tarball(&self, target: &RepoRef, sha: &str) -> Result<BodyStream, RepoEnd> {
        loop {
            // Asked before every request: the repo may have got a clone
            // while an earlier one downloaded, or during a rate-limit wait.
            if let Some((owner, repo)) = target.full_name().split_once('/') {
                let (owner, repo) = (owner.to_string(), repo.to_string());
                match self.db(move |c, _| c.is_skipped(&owner, &repo)).await {
                    Ok(false) => {}
                    Ok(true) => return Err(RepoEnd::Skipped),
                    Err(e) => {
                        tracing::warn!(source = %self.name, error = %e, "could not look for a repo's local clone; the pass stops");
                        return Err(RepoEnd::Stop(Stop::Shutdown));
                    }
                }
            }
            match self.hub.adapter.stream_tarball(target, sha).await {
                Ok(body) => {
                    if self
                        .reason_set
                        .swap(false, std::sync::atomic::Ordering::Relaxed)
                    {
                        let _ = self
                            .db(|c, n| c.set_remote_status(n, STATUS_INDEXING, None, None))
                            .await;
                    }
                    return Ok(body);
                }
                Err(RemoteError::RateLimited { retry_at }) => {
                    if self.is_from_poll() {
                        self.note_limit(retry_at);
                        return Err(RepoEnd::Stop(Stop::RateLimited));
                    }
                    if let Err(ReadStop::Shutdown) = self.wait_out(retry_at).await {
                        return Err(RepoEnd::Stop(Stop::Shutdown));
                    }
                }
                Err(RemoteError::AuthRejected) => return Err(RepoEnd::Stop(Stop::Auth)),
                Err(e @ (RemoteError::Unreachable(_) | RemoteError::Server { .. })) => {
                    return Err(RepoEnd::Stop(Stop::Offline(offline_reason(&e))))
                }
                Err(e) => {
                    return Err(match per_repo_failure(e) {
                        Ok(why) => RepoEnd::Failed(why),
                        Err(e) => RepoEnd::Stop(Stop::Offline(offline_reason(&e))),
                    })
                }
            }
        }
    }
}

/// How a repo ends when its stream is not a good tarball. A stream that is
/// not gzip or tar fails the repo; one that ends early is a network that
/// failed (a read again later may be whole).
fn end_of(e: TarballError) -> RepoEnd {
    match e {
        TarballError::Gzip | TarballError::Tar => RepoEnd::Failed(
            "the archive GitHub sent is damaged (it is not a valid gzip and tar stream)"
                .to_string(),
        ),
        TarballError::Truncated => RepoEnd::Stop(Stop::Offline(
            "cannot reach GitHub (the download ended early)".to_string(),
        )),
    }
}

/// What one finished tarball entry does to the cache. Runs on the blocking
/// pool, inside the reader's `push`: the file's bytes are parsed, written in
/// one transaction and dropped before the reader goes on.
fn handle_event(
    handle: &DbHandle,
    prefix: &str,
    seen: &mut HashSet<String>,
    event: TarEvent,
) -> Result<(), String> {
    match event {
        TarEvent::File { path, bytes } => {
            let full = format!("{prefix}{path}");
            handle.run(|c, n| write_file(c, n, &full, &bytes))?;
            seen.insert(path);
        }
        TarEvent::Skipped { path, why } => {
            let full = format!("{prefix}{path}");
            let reason = reason_of(why);
            handle.run(|c, n| set_read_reason(c, n, &full, reason))?;
            seen.insert(path);
        }
    }
    Ok(())
}

/// Notes why a listed file was not read. A kept edited copy (its repo was
/// skipped during the download) keeps its own reason.
fn set_read_reason(
    cache: &tephra_cache::Cache,
    name: &str,
    path: &str,
    reason: &str,
) -> Result<(), tephra_cache::CacheError> {
    let kept = cache
        .remote_item_reason(name, path)?
        .is_some_and(|r| r.as_deref() == Some(tephra_cache::REASON_DELETED_ON_REMOTE));
    if kept {
        return Ok(());
    }
    cache.set_remote_item_reason(name, path, Some(reason))
}

fn reason_of(why: SkipReason) -> &'static str {
    match why {
        SkipReason::Symlink | SkipReason::HardLink | SkipReason::Special => REASON_NOT_A_FILE,
        SkipReason::OverCap => REASON_TOO_LARGE,
        SkipReason::ShaMismatch => REASON_CHANGED_SINCE_LISTING,
    }
}

/// The repos with a file still to read, in `owner/repo` order, each with
/// what the reader needs to know of its files.
fn plan_repos(
    cache: &tephra_cache::Cache,
    name: &str,
) -> Result<Vec<RepoPlan>, tephra_cache::CacheError> {
    let repos = cache.remote_account_repos(name)?;
    let mut by_repo: HashMap<String, RepoPlan> = HashMap::new();
    let heads: HashMap<String, String> = repos
        .into_iter()
        .filter_map(|r| r.head_sha.map(|h| (format!("{}/{}", r.owner, r.repo), h)))
        .collect();
    // The pending items say which repos are not finished; every text file
    // of such a repo without a reason is read again.
    let pending = cache.remote_pending_items(name, MAX_INDEXED_BYTES)?;
    let unfinished: HashSet<String> = pending
        .iter()
        .filter_map(|i| repo_of(&i.path).map(|(r, _)| r.to_string()))
        .collect();
    for item in cache.remote_items(name)? {
        let Some((full, rel)) = repo_of(&item.path) else {
            continue;
        };
        if !unfinished.contains(full) {
            continue;
        }
        let Some(head) = heads.get(full) else {
            continue;
        };
        let plan = by_repo.entry(full.to_string()).or_insert_with(|| RepoPlan {
            full: full.to_string(),
            head_sha: head.clone(),
            listed: HashMap::new(),
            candidates: Vec::new(),
        });
        let text = item.kind.as_deref().is_some_and(is_text_item_kind)
            && !item.size.is_some_and(|s| s as u64 > MAX_INDEXED_BYTES)
            && item.reason.is_none();
        let listed = match (&item.sha, text) {
            (Some(sha), true) => {
                plan.candidates.push(rel.to_string());
                Listed::Read { sha: sha.clone() }
            }
            _ => Listed::Skip,
        };
        plan.listed.insert(rel.to_string(), listed);
    }
    let mut plans: Vec<RepoPlan> = by_repo.into_values().collect();
    plans.sort_by(|a, b| a.full.cmp(&b.full));
    Ok(plans)
}

/// `("owner/repo", "path/in/repo")` of an item path, or `None` for one
/// that has no file part.
fn repo_of(path: &str) -> Option<(&str, &str)> {
    let first = path.find('/')?;
    let second = first + 1 + path[first + 1..].find('/')?;
    Some((&path[..second], &path[second + 1..]))
}

/// A repo that failed: every file of it that was not read is marked
/// `needs_attention` with `why`, in one transaction. Files already written
/// stay as they are.
fn fail_repo(
    cache: &tephra_cache::Cache,
    name: &str,
    prefix: &str,
    why: &str,
) -> Result<(), tephra_cache::CacheError> {
    let pending = cache.remote_pending_items(name, MAX_INDEXED_BYTES)?;
    let tx = cache.connection().unchecked_transaction()?;
    for item in pending.iter().filter(|i| i.path.starts_with(prefix)) {
        cache.connection().execute(
            "UPDATE remote_items SET state = ?3, reason = ?4 WHERE source = ?1 AND path = ?2",
            rusqlite::params![name, item.path, ITEM_STATE_NEEDS_ATTENTION, why],
        )?;
    }
    tx.commit()?;
    Ok(())
}
