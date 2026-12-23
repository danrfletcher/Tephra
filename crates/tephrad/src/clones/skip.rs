//! What a stored clone does to GitHub's copy: a repo with one is skipped.
//! A whole-account source keeps its `remote_account_repos` row, with no
//! head commit and no push time, and holds nothing of the repo in its index.
//! A cached copy with edits stays on disk, its item marked
//! [`tephra_cache::REASON_SKIPPED_KEPT`]. When the repo's last clone goes,
//! the checker asks for a full list and the account poll reads it again.
//!
//! [`apply_skips`] acts on what is stored, not on what changed, so a pass
//! that failed or was cut short is finished by the next one.

use std::path::Path;
use std::sync::Mutex;

use tephra_cache::{AccountRepoRow, Cache, CacheError};
use tephra_remote::github::AccountRepo;

use crate::registry::{retry_cache_on_busy, DaemonEvent};
use crate::remote::poll::clear_account_repo;
use crate::remote_github::{GITHUB_KIND, WHOLE_ACCOUNT_TARGET};
use crate::writer_gate::WriterGate;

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
pub(super) fn apply_skips(
    cache: &Mutex<Cache>,
    gate: &WriterGate,
    events_tx: &tokio::sync::broadcast::Sender<DaemonEvent>,
    data_dir: &Path,
    stopped: &dyn Fn() -> bool,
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
                source: source.name,
                paths: Vec::new(),
                fixes: Vec::new(),
            });
        }
    }
    Ok(())
}
