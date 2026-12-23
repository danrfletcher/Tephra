//! What a stored clone does to GitHub's copy: a repo with one is skipped.
//! A whole-account source keeps its `remote_account_repos` row, with no
//! head commit and no push time, and holds nothing of the repo in its index.
//! A cached copy with edits stays on disk, its item marked
//! [`tephra_cache::REASON_SKIPPED_KEPT`]. When the repo's last clone goes,
//! the checker asks for a full list and the account poll reads it again.
//!
//! [`refusal`] answers the calls that would read or write such a repo.
//!
//! [`apply_skips`] acts on what is stored, not on what changed, so a pass
//! that failed or was cut short is finished by the next one.

use std::path::Path;
use std::sync::Mutex;

use tephra_cache::{AccountRepoRow, Cache, CacheError, RemoteSourceRow};
use tephra_remote::github::{AccountRepo, RepoRef};

use crate::registry::{retry_cache_on_busy, DaemonEvent};
use crate::remote::poll::clear_account_repo;
use crate::remote::reasons::skipped_local_primary;
use crate::remote_github::{printable, GITHUB_KIND, WHOLE_ACCOUNT_TARGET};
use crate::writer_gate::WriterGate;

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
/// something read from, one transaction per repo, and then sends one
/// `SourceChanged` for each source that changed. No request is made and no
/// source's status is touched. With nothing to clear it writes nothing.
/// The names of the sources that changed are added to `changed_sources`.
pub(super) fn apply_skips(
    cache: &Mutex<Cache>,
    gate: &WriterGate,
    events_tx: &tokio::sync::broadcast::Sender<DaemonEvent>,
    data_dir: &Path,
    stopped: &dyn Fn() -> bool,
    changed_sources: &mut Vec<String>,
) -> Result<(), CacheError> {
    let lock = || cache.lock().unwrap_or_else(|p| p.into_inner());
    let sources = lock().remote_sources()?;
    for source in sources {
        if source.kind != GITHUB_KIND || source.target != WHOLE_ACCOUNT_TARGET {
            continue;
        }
        let rows = lock().remote_account_repos(&source.name)?;
        let root = data_dir.join("remote").join(&source.name).join("clone");
        let mut changed = false;
        for row in rows {
            if stopped() {
                break;
            }
            if row.head_sha.is_none() && row.pushed_at.is_none() {
                continue;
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
                    tracing::warn!(source = %source.name, repo = %format!("{}/{}", row.owner, row.repo), error = %e, "a skipped repo could not be cleared; the next clone check tries again");
                }
            }
        }
        if changed {
            let _ = events_tx.send(DaemonEvent::SourceChanged {
                source: source.name.clone(),
                paths: Vec::new(),
                fixes: Vec::new(),
            });
            changed_sources.push(source.name);
        }
    }
    Ok(())
}
