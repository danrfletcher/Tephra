//! Adoption and the covered add (ticket tephra-3, PR-12).
//!
//! **Adoption.** A whole-account GitHub source or a whole-Drive source added
//! while single-repo or single-folder sources exist takes in the ones inside
//! its scope: each becomes a promoted child of the new source
//! (`remote_promoted_roots`), exactly as if it had been promoted out of it
//! (PR-9), except that nothing moves. The child keeps its name, branch,
//! clone, pins, cursor, items, units and links; no file is written, no fix
//! entry is logged and no pending row is made, because no path a link names
//! changes. The parent is stored WITHOUT the root's items, so a file is in
//! one source only, and every later listing and poll leaves the root out
//! (the helpers PR-9 and PR-10 added).
//!
//! What is inside the scope is what the listing holds, after the switches:
//! a repo with a `remote_account_repos` row (GitHub), a folder id in the
//! listing's folders, drives or tops (Drive). A repo or folder the switches
//! leave out is not in the listing, so it is not adopted and stays a source
//! of its own. The decision is made from the listing the add already took
//! and the cache: it asks the remote nothing more.
//!
//! The rows are written by the transaction that stores the whole source
//! ([`tephra_cache::Cache::add_whole_github_source_adopting`],
//! [`tephra_cache::Cache::fill_whole_drive_source`]), so the source is stored
//! with every adoption or not at all, and the adoption is made BEFORE the
//! first index starts.
//!
//! Two single sources on one repo (two branches): the older by `created_at`,
//! then by name, is adopted. The other stays standalone and the reply says
//! why (`not_adopted`). A repo folder and the repo around it count as the
//! same root.
//!
//! **The covered add.** `source add github <name> <owner/repo>` for a repo a
//! whole-account source covers, or `source add drive <name> <folder>` for a
//! folder a whole-Drive source covers, does what `source promote` does
//! ([`SourceRegistry::promote_remote`]), under the name given, with the same
//! refusals (a parent still `indexing` or `offline`, a root that is a source
//! already or holds one). The checks are made from the cache alone, so a
//! refusal makes no request (F7).
//!
//! Neither path downloads content, deletes, moves or renames anything on a
//! remote, writes under a clone, or runs an `ALTER TABLE` (F1-F4, F6, F8).

use tephra_cache::{AccountRepoRow, AdoptedRoot, Cache, CacheError, RemoteSourceRow};

use crate::clones::skipped_repo;
use crate::registry::{RegistryError, SourceRegistry};
use crate::remote::reasons;
use crate::remote_github::{
    printable, refused, RemoteAddWire, DRIVE_KIND, GITHUB_KIND, WHOLE_ACCOUNT_TARGET,
};
use tephra_remote::github::RepoRef;

/// Why a single source the listing holds was left standalone.
pub const OVERLAPS_ADOPTED: &str = "overlaps_adopted";

/// A single source the add adopted, as the reply names it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AdoptedWire {
    /// The child's name: unchanged.
    pub source: String,
    /// The root's path in the new source: `owner/repo` (or
    /// `owner/repo/folder`), or a Drive path such as `My Drive/Notes/2026`.
    pub folder: String,
    /// The child's branch (GitHub); left out for a Drive folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// A single source in scope that was left standalone, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NotAdoptedWire {
    pub source: String,
    /// A stable code: [`OVERLAPS_ADOPTED`].
    pub reason: &'static str,
    pub message: String,
}

/// What an add adopted and what it left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Adoption {
    pub roots: Vec<AdoptedRoot>,
    pub adopted: Vec<AdoptedWire>,
    pub left: Vec<NotAdoptedWire>,
}

impl Adoption {
    /// `prefix` (any case) is, holds or lies inside a root already taken.
    fn overlapping(&self, prefix: &str) -> Option<&AdoptedRoot> {
        let mine = prefix.to_lowercase();
        self.roots.iter().find(|r| {
            let theirs = r.prefix.to_lowercase();
            mine == theirs
                || mine.starts_with(&format!("{theirs}/"))
                || theirs.starts_with(&format!("{mine}/"))
        })
    }

    fn take(&mut self, source: &RemoteSourceRow, prefix: String, folder_id: Option<String>) {
        if let Some(other) = self.overlapping(&prefix) {
            let other = other.source.clone();
            self.left.push(NotAdoptedWire {
                source: source.name.clone(),
                reason: OVERLAPS_ADOPTED,
                message: format!(
                    "\"{}\" holds {} like \"{}\", which is older and was adopted: it stays a \
                     source of its own",
                    printable(&source.name),
                    printable(&prefix),
                    printable(&other)
                ),
            });
            return;
        }
        self.adopted.push(AdoptedWire {
            source: source.name.clone(),
            folder: prefix.clone(),
            branch: (source.kind == GITHUB_KIND)
                .then(|| source.branch.clone())
                .flatten(),
        });
        self.roots.push(AdoptedRoot {
            source: source.name.clone(),
            prefix,
            drive_folder_id: folder_id,
        });
    }
}

/// The single sources of `kind` that are no promoted child and no whole
/// source, oldest first, and not added for another account than `account`
/// (F9): the ones a new whole source may adopt.
fn singles(
    cache: &Cache,
    kind: &str,
    whole_target: &str,
    account: Option<&str>,
) -> Result<Vec<RemoteSourceRow>, CacheError> {
    let children: std::collections::HashSet<String> = cache
        .remote_promoted_roots()?
        .into_iter()
        .map(|r| r.source)
        .collect();
    let mut found = Vec::new();
    for s in cache.remote_sources()? {
        if s.kind == kind
            && s.target != whole_target
            && !children.contains(&s.name)
            && !other_account(cache, &s.name, account)?
        {
            found.push(s);
        }
    }
    Ok(found)
}

/// Whether `source` was added for another account than `account` (F9): the
/// single add stores the signed-in login (GitHub) or Google user id (Drive)
/// in the source's `remote_source_options` row, and the two differ. A source
/// with no recorded account (added before the account was kept, or one whose
/// identity could not be read) is taken to be of the same account: the
/// daemon holds one credential per provider.
fn other_account(cache: &Cache, source: &str, account: Option<&str>) -> Result<bool, CacheError> {
    let theirs = cache.remote_source_options(source)?.and_then(|o| o.account);
    Ok(match (theirs, account) {
        (Some(t), Some(a)) => !t.eq_ignore_ascii_case(a),
        _ => false,
    })
}

/// The single GitHub sources a whole-account source for `login` adopts, from
/// the repos it listed (`rows`, after the switches). Reads the cache only.
pub(crate) fn plan_github(
    cache: &Cache,
    rows: &[AccountRepoRow],
    login: &str,
) -> Result<Adoption, CacheError> {
    let mut plan = Adoption::default();
    for single in singles(cache, GITHUB_KIND, WHOLE_ACCOUNT_TARGET, Some(login))? {
        let Some((owner, repo)) = single.target.split_once('/') else {
            continue;
        };
        let wanted = format!("{owner}/{repo}").to_lowercase();
        let Some(row) = rows
            .iter()
            .find(|r| format!("{}/{}", r.owner, r.repo).to_lowercase() == wanted)
        else {
            continue;
        };
        let mut prefix = format!("{}/{}", row.owner, row.repo);
        if let Some(sub) = single.subpath.as_deref().filter(|s| !s.is_empty()) {
            prefix = format!("{prefix}/{}", sub.trim_matches('/'));
        }
        plan.take(&single, prefix, None);
    }
    Ok(plan)
}

/// The listing without what the adopted roots hold: the repos adopted whole
/// lose their `remote_account_repos` row (as in a promote) and every item
/// under a root's prefix goes.
pub(crate) fn leave_out_github<T>(
    items: Vec<T>,
    path_of: impl Fn(&T) -> &str,
    rows: Vec<AccountRepoRow>,
    roots: &[AdoptedRoot],
) -> (Vec<T>, Vec<AccountRepoRow>) {
    if roots.is_empty() {
        return (items, rows);
    }
    let items = leave_out_items(items, path_of, roots);
    let whole: std::collections::HashSet<String> = roots
        .iter()
        .map(|r| r.prefix.to_lowercase())
        .filter(|p| p.matches('/').count() == 1)
        .collect();
    let rows = rows
        .into_iter()
        .filter(|r| !whole.contains(&format!("{}/{}", r.owner, r.repo).to_lowercase()))
        .collect();
    (items, rows)
}

/// `items` without the ones under a root's prefix.
pub(crate) fn leave_out_items<T>(
    items: Vec<T>,
    path_of: impl Fn(&T) -> &str,
    roots: &[AdoptedRoot],
) -> Vec<T> {
    if roots.is_empty() {
        return items;
    }
    let prefixes: Vec<String> = roots
        .iter()
        .map(|r| format!("{}/", r.prefix.to_lowercase()))
        .collect();
    items
        .into_iter()
        .filter(|i| {
            let path = path_of(i).to_lowercase();
            !prefixes.iter().any(|p| path.starts_with(p.as_str()))
        })
        .collect()
}

/// The single Drive-folder sources a whole-Drive source adopts: those whose
/// folder id the listing holds (a folder of My Drive or of a Shared Drive,
/// a Shared Drive itself, a top item of Shared with me). A switch turned
/// off leaves its roots out of the listing, so their folders stay sources of
/// their own. A folder added for another Google account is left out too
/// (F9). Reads the cache only.
pub(crate) fn plan_drive(
    cache: &Cache,
    listing: &crate::remote_drive::WholeListing,
    account: Option<&str>,
) -> Result<Adoption, CacheError> {
    plan_drive_in(cache, &drive_places(listing), account)
}

/// Every folder id the listing holds, with its path in the whole-Drive
/// source: a folder of My Drive or of a Shared Drive, a Shared Drive itself,
/// a top item of Shared with me. Owned, so a poller can carry it into a
/// cache call.
pub(crate) fn drive_places(
    listing: &crate::remote_drive::WholeListing,
) -> std::collections::HashMap<String, String> {
    let mut places: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for folders in listing.folders.values() {
        for (id, path) in folders {
            places.insert(id.clone(), path.trim_end_matches('/').to_string());
        }
    }
    for (id, segment) in &listing.drives {
        places
            .entry(id.clone())
            .or_insert_with(|| format!("{}{segment}", crate::remote_drive::SHARED_DRIVES_PREFIX));
    }
    for (id, segment) in &listing.tops {
        places
            .entry(id.clone())
            .or_insert_with(|| format!("{}{segment}", crate::remote_drive::SHARED_WITH_ME_PREFIX));
    }
    places
}

/// [`plan_drive`] from the places of a listing ([`drive_places`]).
pub(crate) fn plan_drive_in(
    cache: &Cache,
    places: &std::collections::HashMap<String, String>,
    account: Option<&str>,
) -> Result<Adoption, CacheError> {
    let mut plan = Adoption::default();
    for single in singles(
        cache,
        DRIVE_KIND,
        crate::remote_drive::WHOLE_DRIVE_TARGET,
        account,
    )? {
        if let Some(path) = places.get(single.target.as_str()) {
            plan.take(&single, path.clone(), Some(single.target.clone()));
        }
    }
    Ok(plan)
}

/// E5 for Drive: a second whole-Drive source for one Google account is
/// refused, whatever its switches.
pub(crate) fn drive_already_covered(account: &str, existing: &str) -> RegistryError {
    refused(
        reasons::ALREADY_COVERED,
        format!(
            "the Google Drive of \"{}\" is already covered by the source \"{}\": nothing was \
             added and nothing was listed (remove \"{}\" first to add the Drive again)",
            printable(account),
            printable(existing),
            printable(existing)
        ),
    )
}

/// The whole-account GitHub source that covers `repo`, with the repo's
/// default branch when the source still lists it (a repo that is promoted
/// already has no row, and no branch).
pub(crate) fn covering_github(
    cache: &Cache,
    owner: &str,
    repo: &str,
) -> Result<Option<(RemoteSourceRow, Option<String>)>, CacheError> {
    let wanted = format!("{owner}/{repo}").to_lowercase();
    for parent in cache.remote_sources()? {
        if parent.kind != GITHUB_KIND || parent.target != WHOLE_ACCOUNT_TARGET {
            continue;
        }
        if let Some(row) = cache
            .remote_account_repos(&parent.name)?
            .into_iter()
            .find(|r| format!("{}/{}", r.owner, r.repo).to_lowercase() == wanted)
        {
            return Ok(Some((parent, row.default_branch)));
        }
        let held = cache
            .remote_promoted_roots_of(&parent.name)?
            .into_iter()
            .filter(|r| r.drive_folder_id.is_none())
            .any(|r| {
                tephra_cache::split_github_prefix(&r.prefix)
                    .is_some_and(|(o, n, _)| format!("{o}/{n}").to_lowercase() == wanted)
            });
        if held {
            return Ok(Some((parent, None)));
        }
    }
    Ok(None)
}

/// The refusal of a covered add for a branch the whole source does not hold:
/// it lists `owner/repo` on its default branch `have` only, a promote can
/// only hand over that, and a source of its own on `asked` would hold the
/// repo a second time. `already_covered`, nothing changed.
fn other_branch_refused(full: &str, parent: &str, asked: &str, have: &str) -> RegistryError {
    refused(
        reasons::ALREADY_COVERED,
        format!(
            "{} is covered by \"{}\" on its default branch \"{}\": a source on \"{}\" would \
             hold the repo a second time, so nothing was added (add it without a branch to \
             promote it out of \"{}\")",
            printable(full),
            printable(parent),
            printable(have),
            printable(asked),
            printable(parent)
        ),
    )
}

/// What a covered add says: [`RemoteAddWire`] with the promote's counts.
pub(crate) fn promoted_wire(
    outcome: crate::remote::promote::RemotePromoteOutcome,
    child: Option<&RemoteSourceRow>,
    progress: Option<tephra_cache::IndexProgress>,
) -> RemoteAddWire {
    let (index_done, index_total) = progress.map_or((0, 0), |p| (p.done, p.total));
    RemoteAddWire {
        name: outcome.name.clone(),
        kind: if outcome.kind == DRIVE_KIND {
            DRIVE_KIND
        } else {
            GITHUB_KIND
        },
        repo: outcome.target.clone(),
        branch: child.and_then(|c| c.branch.clone()).unwrap_or_default(),
        commit: String::new(),
        files: outcome.items_moved,
        status: child.map_or_else(|| outcome.status.clone(), |c| c.status.clone()),
        index_done,
        index_total,
        repos: None,
        skipped: None,
        adopted: None,
        not_adopted: None,
        promoted: Some(crate::rpc::backend::RemotePromoteWire::from(outcome)),
        skipped_repos: Vec::new(),
    }
}

/// The refusal of an add of a skipped repo that a whole-account source
/// covers: nothing can be promoted, the local clone is the copy to use.
/// `Ok(None)` for a repo with no local clone.
fn skipped_refused(cache: &Cache, full: &str) -> Result<Option<RegistryError>, RegistryError> {
    let (owner, short) = full.split_once('/').unwrap_or((full, ""));
    Ok(skipped_repo(cache, owner, short)?.map(|primary| {
        refused(
            reasons::SKIPPED_LOCAL_PRIMARY,
            reasons::skipped_local_primary(
                &printable(full),
                &primary.source,
                &printable(&primary.rel_path),
                &printable(&primary.path),
            ),
        )
    }))
}

impl SourceRegistry {
    /// The covered add for one GitHub repo: when a whole-account source
    /// covers `repo`, the add is the promote of `owner/repo` out of it,
    /// under `name`, on the branch the parent lists it on (its default
    /// branch). A `branch` that names another one is refused
    /// (`already_covered`, nothing changed): the parent holds no other
    /// branch to promote, and a source of its own would hold the repo twice.
    /// `Ok(None)` when none covers the repo:
    /// the caller adds a single source as before (F5). The name is checked
    /// by the caller, before this. No request is made here; a refusal is the
    /// promote's (`parent_indexing`, `source_offline`, `already_promoted`,
    /// `covers_promoted`, ...).
    pub(crate) fn covered_github_add(
        &self,
        name: &str,
        repo: &RepoRef,
        branch: Option<&str>,
    ) -> Result<Option<RemoteAddWire>, RegistryError> {
        let full = repo.full_name();
        let (owner, short) = full.split_once('/').unwrap_or((&full, ""));
        let covering = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            covering_github(&cache, owner, short)?
        };
        let Some((parent, default_branch)) = covering else {
            return Ok(None);
        };
        // A repo with a local clone is not promoted (tephra-6). One that is
        // promoted whole already still says so: that refusal comes first.
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let promoted_whole = cache
                .remote_promoted_roots_of(&parent.name)?
                .into_iter()
                .filter(|r| r.drive_folder_id.is_none())
                .any(|r| {
                    tephra_cache::split_github_prefix(&r.prefix).is_some_and(|(o, n, folder)| {
                        folder.is_none() && format!("{o}/{n}").eq_ignore_ascii_case(&full)
                    })
                });
            if !promoted_whole {
                if let Some(refusal) = skipped_refused(&cache, &full)? {
                    return Err(refusal);
                }
            }
        }
        // The whole source lists a repo on its default branch only. A
        // promote hands the child exactly what the parent holds, so a
        // different branch cannot be promoted, and a source of its own would
        // hold the repo a second time (G9: the repo is in one source): the
        // add is refused, changing nothing.
        if let (Some(asked), Some(have)) = (branch, default_branch.as_deref()) {
            if asked != have {
                return Err(other_branch_refused(&full, &parent.name, asked, have));
            }
        }
        let Some(engine) = self.fix_engine() else {
            return Err(RegistryError::Remote(
                crate::remote_github::RemoteAddError::Failed(format!(
                    "\"{}\" is covered by \"{}\": this daemon has no fix engine, so the add \
                     cannot promote it",
                    printable(&full),
                    printable(&parent.name)
                )),
            ));
        };
        let outcome = self.promote_remote(name, &parent.name, &full, &engine)?;
        let (child, progress) = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            (
                cache.remote_source(name)?,
                cache
                    .remote_index_progress(name, crate::file_kind::MAX_INDEXED_BYTES)
                    .ok(),
            )
        };
        Ok(Some(promoted_wire(outcome, child.as_ref(), progress)))
    }

    /// The race of a single add and a whole add for one repo: the single
    /// listed the repo, the whole source was stored meanwhile and covers it.
    /// Called under the cache lock just before the single would be stored:
    /// the repo ends in exactly one source.
    pub(crate) fn ensure_not_covered_now(
        cache: &Cache,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<(), RegistryError> {
        let full = repo.full_name();
        let (owner, short) = full.split_once('/').unwrap_or((&full, ""));
        let Some((parent, default_branch)) = covering_github(cache, owner, short)? else {
            return Ok(());
        };
        // Adding it again would be refused too, so that is what this says.
        if let Some(refusal) = skipped_refused(cache, &full)? {
            return Err(refusal);
        }
        if let Some(have) = default_branch.as_deref().filter(|d| *d != branch) {
            return Err(other_branch_refused(&full, &parent.name, branch, have));
        }
        Err(refused(
            reasons::ALREADY_COVERED,
            format!(
                "{} is covered by \"{}\" now: nothing was added (add it again to promote it \
                 out of \"{}\")",
                printable(&full),
                printable(&parent.name),
                printable(&parent.name)
            ),
        ))
    }
}
