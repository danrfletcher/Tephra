//! The whole-account form of `source.add_github` (ticket tephra-3, G1): no
//! `repo` given, so the signed-in account becomes ONE source
//! (`remote_sources.target = @account`) that lists every repo the token can
//! reach on its default branch, under `<owner>/<repo>/<path>`.
//!
//! What the call does, in order, and what each step costs when it fails:
//!
//! 1. The checks that touch no network (name, a stored token), as for one
//!    repo. Nothing is called.
//! 2. `whoami`, once: the signed-in login. A whole-account source for the
//!    same login (compared without regard to case) refuses with
//!    `already_covered` BEFORE any repo is listed (E5). The check is the
//!    stored login against the signed-in one, so it holds while the first
//!    source has skipped repos or is still `indexing`.
//! 3. The account's repos, a page at a time ([`GithubAdapter::list_account_repos`]),
//!    narrowed by the two switches: `include_orgs: false` keeps only repos
//!    whose owner is the signed-in login (an organisation's repo and one the
//!    account only collaborates on both drop), `include_forks: false` drops
//!    every fork.
//! 4. Each repo is listed at ITS OWN head commit: the head of its default
//!    branch is read once, and the tree is read at that sha, so the listing
//!    of a repo is one commit. [`LISTING_CONCURRENCY`] repos are read at a
//!    time. A repo with no commit is an empty folder. A repo that fails with
//!    a 403, a 404, a move, a 451 or a tree GitHub cuts short that cannot be
//!    completed is SKIPPED: it is named in the reply and the log as
//!    `needs_attention` with its reason, the add still succeeds, and the
//!    other repos are listed. A skipped repo has no `remote_account_repos`
//!    row, so a later listing sees it as new and tries it again.
//! 5. A rate limit waits until GitHub's `retry_at` (by the hub's clock) and
//!    tries the same call again, at most [`RATE_LIMIT_TRIES`] times for one
//!    call; a limit that will not lift within [`MAX_RATE_LIMIT_WAIT`], or a
//!    third refusal, fails the add. A token GitHub rejects at any point fails
//!    it too (`auth_required`). A failed add stores nothing and announces
//!    nothing: the source, its options, its repos and its items are written
//!    in ONE transaction at the very end.
//! 6. Stored: the `sources`, `remote_sources`, `remote_cursors`,
//!    `remote_items` and `units` rows, the `remote_source_options` row
//!    (login, both switches, no subpath) and one `remote_account_repos` row
//!    per listed repo. The source is `indexing`. The background first index
//!    ([`SourceRegistry::spawn_remote_index`]) starts for it once it is
//!    stored: one tarball per repo ([`super::account_index`]), after which
//!    it is `active`. The poller ([`SourceRegistry::spawn_remote_poll`])
//!    starts too and keeps it current from the account list
//!    ([`super::poll`], `poll/account.rs`).
//!
//! The add itself reads no file's bytes: no blob, no `contents` route, no
//! tarball (F1). Its one account-level call is a GET of `/user/repos`.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use tephra_cache::{
    encode_cursor, AccountRepoRow, CacheError, NewRemoteItem, NewRemoteSource, RemoteSourceOptions,
};
use tephra_remote::credentials::{credential_state, CredentialState, Provider};
use tephra_remote::github::{complete_tree, AccountRepo, GithubAdapter, RepoRef, TREE_TOO_LARGE};
use tephra_remote::{Clock, Conditional, RemoteError, RemoteResult};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::reasons;
use crate::clones::unread_row;
use crate::file_kind::MAX_INDEXED_BYTES;
use crate::registry::{
    retry_cache_on_busy, RegistryError, SourceChange, SourceChangeKind, SourceRegistry,
};
use crate::remote_github::{
    hhmm_utc, now_secs, printable, refused, tree_items, GithubScope, RemoteAddError, RemoteAddWire,
    RemoteHub, TreeItem, GITHUB_KIND, WHOLE_ACCOUNT_TARGET,
};
use tephra_cache::STATUS_INDEXING;

/// How many repos are read at once (the most tree reads in flight).
pub const LISTING_CONCURRENCY: usize = 4;

/// How many times one call is tried when GitHub rate limits it: the third
/// refusal fails the add.
pub const RATE_LIMIT_TRIES: u32 = 3;

/// The longest one add waits for a rate limit to lift. A limit that lifts
/// later than this fails the add at once, naming the time: an add is a call
/// a person is waiting on.
pub const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);

/// The most pages of repos one listing reads (100 repos a page): a server
/// that never ends its list does not keep the call open for ever.
const MAX_PAGES: u32 = 500;

/// A repo the listing left out, as `source.add_github` names it in its reply.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkippedRepo {
    /// `owner/repo`.
    pub repo: String,
    /// Always `needs_attention`.
    pub status: &'static str,
    /// Why, in words a person can act on.
    pub reason: String,
}

/// One repo's part of the listing.
enum RepoOutcome {
    Listed {
        row: AccountRepoRow,
        items: Vec<TreeItem>,
    },
    Skipped(SkippedRepo),
}

impl SourceRegistry {
    /// The whole-account form of [`SourceRegistry::register_github`]: the
    /// name has been checked and is free, the hub is there. Blocking.
    pub(crate) fn register_whole_github(
        &self,
        name: &str,
        scope: GithubScope,
        hub: &Arc<RemoteHub>,
    ) -> Result<RemoteAddWire, RegistryError> {
        match credential_state(&*hub.store, Provider::Github) {
            CredentialState::SignedIn => {}
            CredentialState::SignedOut => {
                return Err(refused(
                    reasons::AUTH_REQUIRED,
                    "no GitHub token is stored: run `tephractl auth github` first",
                ))
            }
            CredentialState::AuthRequired(reason) => {
                return Err(refused(
                    reasons::AUTH_REQUIRED,
                    format!("the GitHub token cannot be read: {reason}"),
                ))
            }
        }

        // 2. Who is signed in, and is the account already a source (E5).
        let waiter = Waiter::new(hub);
        let login = self
            .runtime
            .block_on(waiter.call(|| hub.adapter.whoami()))
            .map_err(refuse_account)?
            .login;
        self.ensure_account_free(&login)?;
        // So a clone the timer has not seen yet is left out of the listing.
        self.run_clone_check_for_add();

        // 3 and 4. The repos, then each one's tree. A repo with a local
        // clone is listed with no request for it.
        let has_clone = |owner: &str, repo: &str| {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.is_skipped(owner, repo)
        };
        let (mut rows, mut items, skipped) = self.runtime.block_on(list_account(
            hub.adapter.clone(),
            waiter,
            &login,
            scope,
            &has_clone,
        ))?;
        for s in &skipped {
            tracing::warn!(
                source = %name,
                repo = %s.repo,
                status = s.status,
                reason = %s.reason,
                "repo skipped while listing the account"
            );
        }

        // 6. One transaction. The checks are made again under the cache
        // lock, so of two adds racing for one login exactly one stores.
        let (adoption, rows, repos, files) = {
            let cache = self.cache.lock().unwrap();
            let lowered = name.to_lowercase();
            if cache
                .list_sources()?
                .iter()
                .any(|r| r.name.to_lowercase() == lowered)
            {
                return Err(refused(
                    reasons::NAME_TAKEN,
                    format!("a source named \"{name}\" (or differing only in case) already exists"),
                ));
            }
            if let Some(existing) =
                cache.whole_account_source_for(GITHUB_KIND, WHOLE_ACCOUNT_TARGET, &login)?
            {
                return Err(already_covered(&login, &existing));
            }
            // A repo that got a local clone while it was being listed is
            // stored unread.
            let mut with_clone: HashSet<String> = HashSet::new();
            for row in &mut rows {
                if cache.is_skipped(&row.owner, &row.repo)? {
                    row.head_sha = None;
                    row.pushed_at = None;
                    with_clone.insert(format!("{}/{}", row.owner, row.repo));
                }
            }
            items.retain(|i| {
                let repo = i
                    .path
                    .match_indices('/')
                    .nth(1)
                    .map(|(at, _)| &i.path[..at]);
                repo.is_none_or(|repo| !with_clone.contains(repo))
            });
            // PR-12: the single-repo sources this account covers become its
            // promoted children. Decided from the listing just taken and the
            // cache under this same lock (no request, and no single source
            // can appear before the store): the repos they hold are left out
            // of the parent's rows so a file is in one source only.
            let adoption = super::adopt::plan_github(&cache, &rows, &login)?;
            let (items, rows) =
                super::adopt::leave_out_github(items, |i| i.path.as_str(), rows, &adoption.roots);
            let new_items: Vec<NewRemoteItem<'_>> = items.iter().map(TreeItem::as_new).collect();
            let new = NewRemoteSource {
                name,
                kind: GITHUB_KIND,
                target: WHOLE_ACCOUNT_TARGET,
                branch: None,
                cursor: &encode_cursor("", None),
                now: now_secs(&*hub.clock),
            };
            let options = RemoteSourceOptions {
                account: Some(login.clone()),
                include_orgs: scope.include_orgs,
                include_forks: scope.include_forks,
                include_shared_drives: true,
                include_shared_with_me: true,
                subpath: None,
            };
            retry_cache_on_busy(&self.gate, || {
                cache.add_whole_github_source_adopting(
                    &new,
                    &options,
                    &new_items,
                    &rows,
                    &adoption.roots,
                    MAX_INDEXED_BYTES,
                )
            })?;
            // The reply's count leaves skipped repos out, as `source.list`
            // does.
            let mut repos = 0;
            for row in &rows {
                repos += usize::from(!cache.is_skipped(&row.owner, &row.repo)?);
            }
            (adoption, rows, repos, new_items.len())
        };
        tracing::info!(
            source = %name,
            repos = rows.len(),
            skipped = skipped.len(),
            adopted = adoption.adopted.len(),
            files,
            "whole-account GitHub source added"
        );

        // The clients are told once it is stored, then its repos are read in
        // the background, one tarball each, and the poller keeps it current.
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Added, name)]);
        self.spawn_remote_index(name);
        self.spawn_remote_poll(name);
        let progress = {
            let cache = self.cache.lock().unwrap();
            cache.remote_index_progress(name, MAX_INDEXED_BYTES)?
        };
        Ok(RemoteAddWire {
            name: name.to_string(),
            kind: GITHUB_KIND,
            repo: WHOLE_ACCOUNT_TARGET.to_string(),
            branch: String::new(),
            commit: String::new(),
            files,
            status: STATUS_INDEXING.to_string(),
            index_done: progress.done,
            index_total: progress.total,
            repos: Some(repos),
            skipped: Some(skipped),
            adopted: (!adoption.adopted.is_empty()).then_some(adoption.adopted),
            not_adopted: (!adoption.left.is_empty()).then_some(adoption.left),
            promoted: None,
            skipped_repos: Vec::new(),
        })
    }

    /// E5: refuses with `already_covered` when a whole-account GitHub source
    /// already holds `login`'s repos.
    fn ensure_account_free(&self, login: &str) -> Result<(), RegistryError> {
        let cache = self.cache.lock().unwrap();
        match cache.whole_account_source_for(GITHUB_KIND, WHOLE_ACCOUNT_TARGET, login)? {
            Some(existing) => Err(already_covered(login, &existing)),
            None => Ok(()),
        }
    }
}

fn already_covered(login: &str, existing: &str) -> RegistryError {
    refused(
        reasons::ALREADY_COVERED,
        format!(
            "the GitHub account \"{}\" is already covered by the source \"{}\": nothing was \
             added and no repository was listed (remove \"{}\" first to add the account again)",
            printable(login),
            printable(existing),
            printable(existing)
        ),
    )
}

/// The refusal for an adapter error met while asking about the account
/// itself (who is signed in, which repos there are).
fn refuse_account(e: RemoteError) -> RegistryError {
    match e {
        RemoteError::AuthRejected => refused(
            reasons::AUTH_REQUIRED,
            "GitHub rejected the token (it may be revoked or expired): run `tephractl auth github` and try again",
        ),
        RemoteError::RateLimited { retry_at } => {
            let secs = retry_at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            refused(
                reasons::RATE_LIMITED,
                format!(
                    "GitHub is rate limiting this token until {}: nothing was added, try again \
                     after that",
                    hhmm_utc(secs)
                ),
            )
        }
        RemoteError::PermissionDenied => refused(
            reasons::PERMISSION_DENIED,
            "the token is not allowed to list your repositories",
        ),
        other => RegistryError::Remote(RemoteAddError::Failed(format!(
            "could not reach GitHub: {other}"
        ))),
    }
}

/// Waits out GitHub's rate limits for one add.
#[derive(Clone)]
struct Waiter {
    clock: Arc<dyn Clock>,
    tick: Duration,
}

impl Waiter {
    fn new(hub: &RemoteHub) -> Self {
        Waiter {
            clock: hub.clock.clone(),
            // Real time between looks at the clock: a fake clock moves when
            // a test says so.
            tick: hub.poll_tick.min(Duration::from_secs(1)),
        }
    }

    /// `f`, tried again after a rate limit lifts, [`RATE_LIMIT_TRIES`] times
    /// at most. The last refusal, or one that lifts later than
    /// [`MAX_RATE_LIMIT_WAIT`], is returned as it is.
    async fn call<T, Fut>(&self, mut f: impl FnMut() -> Fut) -> RemoteResult<T>
    where
        Fut: Future<Output = RemoteResult<T>>,
    {
        let mut failures = 0;
        loop {
            match f().await {
                Err(RemoteError::RateLimited { retry_at }) => {
                    failures += 1;
                    let wait = retry_at
                        .duration_since(self.clock.now())
                        .unwrap_or_default();
                    if failures >= RATE_LIMIT_TRIES || wait > MAX_RATE_LIMIT_WAIT {
                        return Err(RemoteError::RateLimited { retry_at });
                    }
                    tracing::info!(
                        failures,
                        wait_secs = wait.as_secs(),
                        "GitHub rate limited the listing; waiting"
                    );
                    while retry_at > self.clock.now() {
                        tokio::time::sleep(self.tick).await;
                    }
                }
                other => return other,
            }
        }
    }
}

type Listed = (Vec<AccountRepoRow>, Vec<TreeItem>, Vec<SkippedRepo>);

/// Steps 3 and 4: the account's repos and each one's files. Any failure
/// that is not one repo's own (a rejected token, a rate limit that will not
/// lift, an unreachable GitHub) is returned and nothing is kept.
async fn list_account(
    adapter: Arc<dyn GithubAdapter>,
    waiter: Waiter,
    login: &str,
    scope: GithubScope,
    has_clone: &dyn Fn(&str, &str) -> Result<bool, CacheError>,
) -> Result<Listed, RegistryError> {
    let mut chosen: Vec<AccountRepo> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut page = 1;
    let mut pages = 0;
    loop {
        pages += 1;
        if pages > MAX_PAGES {
            return Err(RegistryError::Remote(RemoteAddError::Failed(
                "GitHub listed more repositories than this daemon reads".to_string(),
            )));
        }
        let got = waiter
            .call(|| adapter.list_account_repos(page))
            .await
            .map_err(refuse_account)?;
        for repo in got.repos {
            if !scope.include_orgs && !repo.owner.eq_ignore_ascii_case(login) {
                continue;
            }
            if !scope.include_forks && repo.fork {
                continue;
            }
            if seen.insert(repo.full_name.to_lowercase()) {
                chosen.push(repo);
            }
        }
        match got.next_page {
            Some(next) if next > page => page = next,
            _ => break,
        }
    }

    let gate = Arc::new(Semaphore::new(LISTING_CONCURRENCY));
    let mut jobs: JoinSet<Result<RepoOutcome, RemoteError>> = JoinSet::new();
    let mut rows = Vec::new();
    for repo in chosen {
        if let Some((owner, name)) = repo.full_name.split_once('/') {
            if has_clone(owner, name)? {
                rows.push(unread_row(owner, name, &repo));
                continue;
            }
        }
        let adapter = adapter.clone();
        let waiter = waiter.clone();
        let gate = gate.clone();
        jobs.spawn(async move {
            let _slot = gate
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            list_repo(&*adapter, &waiter, repo).await
        });
    }

    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut fatal: Option<RemoteError> = None;
    while let Some(done) = jobs.join_next().await {
        match done {
            Ok(Ok(RepoOutcome::Listed { row, items: files })) => {
                rows.push(row);
                items.extend(files);
            }
            Ok(Ok(RepoOutcome::Skipped(s))) => skipped.push(s),
            Ok(Err(e)) => {
                // The first failure ends the add: the repos still waiting
                // for a slot are not read.
                fatal.get_or_insert(e);
                jobs.abort_all();
            }
            Err(e) if e.is_cancelled() => {}
            Err(e) => {
                return Err(RegistryError::Remote(RemoteAddError::Failed(format!(
                    "listing a repository failed: {e}"
                ))))
            }
        }
    }
    if let Some(e) = fatal {
        return Err(refuse_account(e));
    }
    rows.sort_by(|a, b| (&a.owner, &a.repo).cmp(&(&b.owner, &b.repo)));
    items.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort_by(|a, b| a.repo.cmp(&b.repo));
    Ok((rows, items, skipped))
}

/// One repo: the head of its default branch, then its whole tree at that
/// sha. `Err` is a failure of the add, not of the repo.
async fn list_repo(
    adapter: &dyn GithubAdapter,
    waiter: &Waiter,
    repo: AccountRepo,
) -> Result<RepoOutcome, RemoteError> {
    let skip = |reason: String| {
        Ok(RepoOutcome::Skipped(SkippedRepo {
            repo: repo.full_name.clone(),
            status: "needs_attention",
            reason,
        }))
    };
    let Ok(target) = RepoRef::parse(&repo.full_name) else {
        return skip("the repository name is not one this daemon can read".to_string());
    };
    let Some((owner, name)) = repo.full_name.split_once('/') else {
        return skip("the repository name is not owner/repo".to_string());
    };
    let mut row = AccountRepoRow {
        owner: owner.to_string(),
        repo: name.to_string(),
        default_branch: Some(repo.default_branch.clone()).filter(|b| !b.is_empty()),
        head_sha: None,
        pushed_at: repo.pushed_at.clone(),
        // An archived repo cannot be pushed to whatever its permissions say.
        can_push: repo.can_push && !repo.archived,
        archived: repo.archived,
        fork: repo.fork,
    };

    let head = match waiter
        .call(|| adapter.poll_ref(&target, &repo.default_branch, None))
        .await
    {
        Ok(Conditional::Modified(head)) => head,
        Ok(Conditional::NotModified) => {
            return skip("GitHub answered 'not modified' to an unconditional request".to_string())
        }
        // No commit: an empty folder.
        Err(RemoteError::Unexpected { status: 409 }) => {
            return Ok(RepoOutcome::Listed {
                row,
                items: Vec::new(),
            })
        }
        Err(e) => return per_repo_failure(e).map_or_else(Err, skip),
    };
    let tree = match waiter
        .call(|| complete_tree(adapter, &target, &head.sha))
        .await
    {
        Ok(tree) => tree,
        Err(RemoteError::Unexpected { status: 409 }) => {
            return Ok(RepoOutcome::Listed {
                row,
                items: Vec::new(),
            })
        }
        Err(e) => return per_repo_failure(e).map_or_else(Err, skip),
    };
    row.head_sha = Some(head.sha);

    let prefix = format!("{}/", repo.full_name);
    let items = tree_items(&tree.entries)
        .into_iter()
        .map(|mut item| {
            item.path = format!("{prefix}{}", item.path);
            item
        })
        .collect();
    Ok(RepoOutcome::Listed { row, items })
}

/// What a failure of one repo's own reads means: `Ok(reason)` for a repo
/// that is skipped as `needs_attention`, `Err` for a failure that ends the
/// whole add.
pub(crate) fn per_repo_failure(e: RemoteError) -> Result<String, RemoteError> {
    Ok(match e {
        RemoteError::PermissionDenied => "GitHub answered 403: the token may not read this \
            repository (an organisation's SAML enforcement does this: authorise the token for \
            the organisation)"
            .to_string(),
        RemoteError::NotFound => {
            "GitHub answered 404: the repository is gone or the token cannot see it".to_string()
        }
        RemoteError::Moved { location } => {
            format!("the repository has moved to {}", printable(&location))
        }
        RemoteError::Unexpected { status: 451 } => {
            "GitHub answered 451: the repository is blocked".to_string()
        }
        RemoteError::Unexpected { status } => format!("GitHub answered {status}"),
        RemoteError::BadResponse(what) if what == TREE_TOO_LARGE => {
            "the tree is too large for GitHub to list completely".to_string()
        }
        RemoteError::BadResponse(what) => format!("GitHub sent an unusable answer ({what})"),
        RemoteError::Server { status } => format!("GitHub answered {status}"),
        e @ (RemoteError::AuthRejected
        | RemoteError::RateLimited { .. }
        | RemoteError::Unreachable(_)) => return Err(e),
        RemoteError::InvalidInput(what) => format!("the repository has an unusable {what}"),
    })
}
