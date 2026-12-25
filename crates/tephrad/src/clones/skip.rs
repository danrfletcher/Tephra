//! What a stored clone does to GitHub's copy: a repo with one is skipped.
//! A whole-account source keeps its `remote_account_repos` row, with no
//! head commit and no push time, and holds nothing of the repo in its index.
//! A cached copy with edits stays on disk, its item marked
//! [`tephra_cache::REASON_SKIPPED_KEPT`]. When the repo's last clone goes,
//! the checker asks for a full list and the account poll reads it again.
//!
//! A one-repo or repo-folder source of such a repo is suspended: registered
//! and `active`, with no items and no units, an empty cursor and a complete
//! index, so it makes no request. Its poller looks at the clones at each
//! interval and reads the whole tree again once the last clone is gone.
//!
//! [`refusal`] answers the calls that would read or write such a repo.
//!
//! [`apply_skips`] acts on what is stored, not on what changed, so a pass
//! that failed or was cut short is finished by the next one.

use std::path::Path;
use std::sync::Mutex;

use tephra_cache::{AccountRepoRow, Cache, CacheError, RemoteSourceRow, SourceStatus};
use tephra_remote::github::{AccountRepo, RepoRef};

use crate::registry::{retry_cache_on_busy, DaemonEvent};
use crate::remote::poll::{clear_account_repo, suspend_repo_source};
use crate::remote::reasons::skipped_local_primary;
use crate::remote_github::{printable, GITHUB_KIND, WHOLE_ACCOUNT_TARGET};
use crate::writer_gate::WriterGate;

/// The primary clone of a skipped repo, as the reply of an add and a
/// `source.list` row name it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkippedRepoWire {
    /// `owner/repo` in GitHub's spelling.
    pub repo: String,
    /// The local source the clone is in.
    pub source: String,
    /// The clone's folder in that source (empty for its root).
    pub rel_path: String,
    /// The clone's folder, absolute.
    pub path: String,
    /// The local source cannot be read just now.
    pub offline: bool,
}

/// The primary clone of `owner/repo`, if it has one. `offline` says only what
/// the source's row says: [`mark_offline`] looks at the disk, with no lock
/// held.
pub(crate) fn skipped_repo(
    cache: &Cache,
    owner: &str,
    repo: &str,
) -> Result<Option<SkippedRepoWire>, CacheError> {
    let Some(clone) = cache.primary_of(owner, repo)? else {
        return Ok(None);
    };
    let source = cache.get_source(&clone.source)?;
    let offline = source
        .as_ref()
        .is_some_and(|s| s.status == SourceStatus::Offline);
    let root = source.map(|s| s.path).unwrap_or_default();
    let path = if clone.rel_path.is_empty() {
        root
    } else {
        Path::new(&root)
            .join(&clone.rel_path)
            .to_string_lossy()
            .into_owned()
    };
    Ok(Some(SkippedRepoWire {
        repo: format!("{owner}/{repo}"),
        source: clone.source,
        rel_path: clone.rel_path,
        path,
        offline,
    }))
}

/// Marks the clone `offline` when its folder is not there to be read.
pub(crate) fn mark_offline(skipped: &mut SkippedRepoWire) {
    skipped.offline |= !Path::new(&skipped.path).is_dir();
}

/// Whether `source` is a one-repo or repo-folder GitHub source whose repo
/// has a local clone.
pub(crate) fn is_suspended(cache: &Cache, source: &RemoteSourceRow) -> Result<bool, CacheError> {
    if source.kind != GITHUB_KIND || source.target == WHOLE_ACCOUNT_TARGET {
        return Ok(false);
    }
    match RepoRef::parse(&source.target) {
        Ok(repo) => cache.is_skipped(repo.owner(), repo.name()),
        Err(_) => Ok(false),
    }
}

/// The repo a path of a GitHub source is in, and the path inside that repo
/// (empty for the repo itself). `None` for another kind of source, and for a
/// path that names no repo (an owner's folder).
fn repo_of(source: &RemoteSourceRow, path: &str) -> Option<(String, String, String)> {
    if source.kind != GITHUB_KIND {
        return None;
    }
    let path = path.trim_end_matches('/');
    if source.target == WHOLE_ACCOUNT_TARGET {
        let mut parts = path.splitn(3, '/');
        let owner = parts.next().filter(|p| !p.is_empty())?;
        let repo = parts.next().filter(|p| !p.is_empty())?;
        let rest = parts.next().unwrap_or("");
        return Some((owner.to_string(), repo.to_string(), rest.to_string()));
    }
    let repo = RepoRef::parse(&source.target).ok()?;
    let inside = match source.subpath.as_deref() {
        Some(sub) if path.is_empty() => sub.trim_end_matches('/').to_string(),
        Some(sub) => format!("{}/{path}", sub.trim_end_matches('/')),
        None => path.to_string(),
    };
    Some((repo.owner().to_string(), repo.name().to_string(), inside))
}

/// The `skipped_local_primary` message for `path` of `source`, if its repo
/// has a local clone. It asks the cache alone, so it answers the same before
/// and after the repo's items leave the index.
pub(crate) fn refusal(
    cache: &Cache,
    source: &RemoteSourceRow,
    path: &str,
) -> Result<Option<String>, CacheError> {
    let Some((owner, repo, inside)) = repo_of(source, path) else {
        return Ok(None);
    };
    let Some(clone) = cache.primary_of(&owner, &repo)? else {
        return Ok(None);
    };
    let root = cache
        .get_source(&clone.source)?
        .map(|s| s.path)
        .unwrap_or_default();
    let rel = [clone.rel_path.as_str(), inside.as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let absolute = if rel.is_empty() {
        root
    } else {
        Path::new(&root).join(&rel).to_string_lossy().into_owned()
    };
    Ok(Some(skipped_local_primary(
        &printable(&format!("{owner}/{repo}")),
        &clone.source,
        &printable(&rel),
        &printable(&absolute),
    )))
}

/// The row of a skipped repo, under the name `owner/repo` (GitHub's
/// spelling): what GitHub says of it, and nothing read from it.
pub(crate) fn unread_row(owner: &str, repo: &str, listed: &AccountRepo) -> AccountRepoRow {
    AccountRepoRow {
        owner: owner.to_string(),
        repo: repo.to_string(),
        default_branch: Some(listed.default_branch.clone()).filter(|b| !b.is_empty()),
        head_sha: None,
        pushed_at: None,
        // An archived repo cannot be pushed to whatever its permissions say.
        can_push: listed.can_push && !listed.archived,
        archived: listed.archived,
        fork: listed.fork,
    }
}

/// Clears every skipped repo that a whole-account source still holds
/// something read from, one transaction per repo, and suspends every one-repo
/// or repo-folder source of a skipped repo that is not suspended yet, one
/// transaction per source. Then sends one `SourceChanged` for each source
/// that changed. No request is made. A whole-account source's status is not
/// touched; a suspended source becomes `active`. With nothing to do it writes
/// nothing. The names of the whole-account sources that changed are added to
/// `changed_sources`, those of the sources suspended to `suspended`; `failed`
/// is set if a source or repo could not be written and is left for the next
/// pass.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_skips(
    cache: &Mutex<Cache>,
    gate: &WriterGate,
    events_tx: &tokio::sync::broadcast::Sender<DaemonEvent>,
    data_dir: &Path,
    stopped: &dyn Fn() -> bool,
    changed_sources: &mut Vec<String>,
    suspended: &mut Vec<String>,
    failed: &mut bool,
) -> Result<(), CacheError> {
    let lock = || cache.lock().unwrap_or_else(|p| p.into_inner());
    let sources = lock().remote_sources()?;
    for source in sources {
        if source.kind != GITHUB_KIND {
            continue;
        }
        if source.target != WHOLE_ACCOUNT_TARGET {
            if stopped() {
                break;
            }
            if suspend(cache, gate, data_dir, &source, failed) {
                announce(events_tx, &source.name);
                suspended.push(source.name);
            }
            continue;
        }
        let rows = lock().remote_account_repos(&source.name)?;
        let root = data_dir.join("remote").join(&source.name).join("clone");
        let mut changed = false;
        for row in rows {
            if stopped() {
                break;
            }
            let cleared = {
                let cache = lock();
                retry_cache_on_busy(gate, || {
                    clear_account_repo(&cache, &source.name, &row.owner, &row.repo, &root)
                })
            };
            match cleared {
                Ok(Some(cleared)) => {
                    changed = true;
                    cleared.drop_copies();
                    tracing::info!(source = %source.name, repo = %format!("{}/{}", row.owner, row.repo), "repo skipped: it has a local clone");
                }
                Ok(None) => {}
                Err(e) => {
                    *failed = true;
                    tracing::warn!(source = %source.name, repo = %format!("{}/{}", row.owner, row.repo), error = %e, "a skipped repo could not be cleared; the next clone check tries again");
                }
            }
        }
        if changed {
            announce(events_tx, &source.name);
            changed_sources.push(source.name);
        }
    }
    Ok(())
}

fn announce(events_tx: &tokio::sync::broadcast::Sender<DaemonEvent>, source: &str) {
    let _ = events_tx.send(DaemonEvent::SourceChanged {
        source: source.to_string(),
        paths: Vec::new(),
        fixes: Vec::new(),
    });
}

/// Suspends `source` if its repo is skipped. Whether it wrote anything.
fn suspend(
    cache: &Mutex<Cache>,
    gate: &WriterGate,
    data_dir: &Path,
    source: &RemoteSourceRow,
    failed: &mut bool,
) -> bool {
    // Where the source's cached copies are (`remote::subfolder`).
    let dir = data_dir.join("remote").join(&source.name);
    let root = match source.subpath {
        None => dir.join("clone"),
        Some(_) => dir,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let done = {
        let cache = cache.lock().unwrap_or_else(|p| p.into_inner());
        retry_cache_on_busy(gate, || {
            suspend_repo_source(&cache, &source.name, &root, now)
        })
    };
    match done {
        Ok(Some(cleared)) => {
            cleared.drop_copies();
            tracing::info!(source = %source.name, "source suspended: its repo has a local clone");
            true
        }
        Ok(None) => false,
        Err(e) => {
            *failed = true;
            tracing::warn!(source = %source.name, error = %e, "a source could not be suspended; the next clone check tries again");
            false
        }
    }
}
