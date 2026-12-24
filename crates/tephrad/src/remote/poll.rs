//! The per-source poller (PR-6): keeps a GitHub source current, and keeps it
//! usable when the network goes away.
//!
//! Every [`POLL_INTERVAL`] a source makes ONE conditional request (the ref's
//! ETag in `If-None-Match`). A 304 writes `last_sync_at` and nothing else. A
//! changed ref is read as a whole tree, compared with the items the index
//! has, and the difference is applied in ONE transaction together with the
//! rows of every added or changed text file, which is read again through the
//! API and parsed, the bytes dropped (nothing is written under
//! `remote/<source>/`). Exactly one `SourceChanged` event follows a poll that
//! changed something, and none follows one that did not.
//!
//! Time is the hub's clock. A poll is due when the CLOCK says so; the loop
//! looks at it every `poll_tick` of real time. (A test moves a fake clock; the
//! daemon's runtime is multi-threaded and talks to real sockets, where tokio's
//! paused time would fire every request timeout at once.)
//!
//! One loop per source, so one poll in flight per source: a slow poll delays
//! its own next one and never stacks, and two sources poll independently. A
//! shutdown cancels the loop at an await point; nothing is written before the
//! one transaction at the end, so nothing is half-applied.
//!
//! What a failed poll leaves (never a token, never a removed item):
//!
//! | the poll met                       | status          |
//! |------------------------------------|-----------------|
//! | connect error, DNS, timeout, 5xx   | `offline`       |
//! | a rate limit                       | `syncing`       |
//! | a 401 (or no token)                | `auth_required` |
//! | a 301, a 404 or a 403 on the ref   | `needs_attention` |
//!
//! The index, links and `unit.list` rows are untouched by all of them; the
//! next good poll returns the source to `active` with no re-index.

mod account;
mod drive;
mod drive_whole;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tephra_cache::{
    is_clone_reason, is_kept_deleted, AccountRepoRow, Cache, CacheError, RemoteItemRow,
    RemoteSourceRow, REASON_DELETED_ON_REMOTE, REASON_SKIPPED_KEPT, STATUS_ACTIVE,
    STATUS_AUTH_REQUIRED, STATUS_NEEDS_ATTENTION, STATUS_OFFLINE, STATUS_SYNCING,
};
use tephra_cache::{PollState, REASON_LFS_POINTER};
use tephra_remote::github::{full_tree, GitBlobHasher, RefHead, RepoRef};
use tephra_remote::{Conditional, RemoteError, UnreachableCause};

use crate::clones::{is_suspended, RepoKey};
use crate::file_kind::MAX_INDEXED_BYTES;
use crate::registry::{retry_cache_on_busy, DaemonEvent, SourceRegistry};
use crate::remote::clone_sync::{self, CloneCtx, Pass};
use crate::remote::safe_path;
use crate::remote::subfolder;
use crate::remote_github::{
    hhmm_utc, is_lfs_pointer, now_secs, printable, tree_items, IndexJob, RemoteHub, RunEnd,
    TreeItem,
};
use crate::writer_gate::WriterGate;

/// How often a source is polled.
pub const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How often a waiting poller looks at the clock (real time).
pub const DEFAULT_POLL_TICK: Duration = Duration::from_secs(1);
/// How soon a poller looks again while the first index is still reading.
const INDEX_RECHECK: Duration = Duration::from_secs(5);
/// The most file bytes one poll holds before it writes. Files past it are
/// listed and read afterwards, like the first index reads them.
const STAGE_CAP_BYTES: u64 = 64 * 1024 * 1024;
/// The longest an uncached read waits on the remote before it answers
/// `offline`.
pub const READ_BOUND: Duration = Duration::from_secs(10);
pub(crate) const REASON_TOKEN: &str = "GitHub rejected the token: run `tephractl auth github`";
/// The longest a location is quoted in a status reason.
const LOCATION_SHOWN: usize = 200;

// ---------------------------------------------------------------------------
// The registry's side: start a poller, and read one file that is not cached.
// ---------------------------------------------------------------------------

/// Why a read of a file that is not cached could not be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteReadError {
    /// The remote cannot be reached (connect, DNS, timeout, 5xx).
    Offline {
        reason: String,
    },
    /// The token is missing or was rejected.
    AuthRequired,
    RateLimited {
        retry_at: SystemTime,
    },
    /// The source or the file is not there (or the remote has no such blob).
    NotFound,
    Failed(String),
}

impl std::fmt::Display for RemoteReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteReadError::Offline { reason } => write!(f, "offline: {reason}"),
            RemoteReadError::AuthRequired => f.write_str(REASON_TOKEN),
            RemoteReadError::RateLimited { retry_at } => {
                let secs = retry_at
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                write!(f, "rate limited by GitHub until {}", hhmm_utc(secs))
            }
            RemoteReadError::NotFound => f.write_str("not found"),
            RemoteReadError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for RemoteReadError {}

impl SourceRegistry {
    /// Starts the poller of the remote source `name`: once per source,
    /// however often this is called. The first poll is one [`POLL_INTERVAL`]
    /// from now, by the hub's clock.
    pub fn spawn_remote_poll(&self, name: &str) {
        let Some(hub) = self.remote.get().cloned() else {
            return;
        };
        // What the add of a whole-Drive source learned, for this poller only.
        let seed = hub
            .whole_seeds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        if !hub
            .polling
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string())
        {
            return;
        }
        // A Drive source cut off while its folder was listed is listed again
        // at once; any other source is first polled one interval after it
        // was started.
        let listing_cut_off = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.remote_listing_pending(name).unwrap_or(false)
        };
        // A Drive source also has its upload job: edits of its cached files
        // go back to Drive (PR-11). One per source, started with the poller
        // so it also comes back after a restart.
        let is_drive = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache
                .remote_source(name)
                .ok()
                .flatten()
                .is_some_and(|row| row.kind == crate::remote_github::DRIVE_KIND)
        };
        if is_drive {
            self.spawn_drive_upload(name);
        }
        let generation = hub.generation(name);
        let job = PollJob {
            generation,
            // Fixed here, not when the task first runs.
            first_due: if listing_cut_off {
                hub.clock.now()
            } else {
                hub.clock.now() + POLL_INTERVAL
            },
            name: name.to_string(),
            cache_path: self.cache_path.clone(),
            conn: Arc::new(Mutex::new(None)),
            gate: self.gate.clone(),
            events_tx: self.events_tx.clone(),
            hub,
            folders: std::sync::Mutex::new(None),
            whole: std::sync::Mutex::new(seed.unwrap_or_default()),
            account: account::Memory::default(),
            promoted_seen: std::sync::Mutex::new(Vec::new()),
        };
        self.runtime.spawn(job.run());
    }

    /// The bytes of a file of a remote source that is not cached, read
    /// through the API: nothing is written anywhere. Blocking: call it from
    /// a thread of its own, not from the registry's runtime.
    ///
    /// An unreachable remote is [`RemoteReadError::Offline`] with a reason,
    /// and it is answered within [`READ_BOUND`] whatever the remote does.
    /// (PR-7's `unit.fetch` surfaces it.)
    pub fn read_remote_file(&self, source: &str, path: &str) -> Result<Vec<u8>, RemoteReadError> {
        let hub =
            self.remote.get().cloned().ok_or_else(|| {
                RemoteReadError::Failed("this daemon has no remote sources".into())
            })?;
        let (repo, sha) = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let row = cache
                .remote_source(source)
                .map_err(|e| RemoteReadError::Failed(e.to_string()))?
                .ok_or(RemoteReadError::NotFound)?;
            let item = cache
                .remote_items(source)
                .map_err(|e| RemoteReadError::Failed(e.to_string()))?
                .into_iter()
                .find(|i| i.path == path && !is_kept_deleted(i))
                .ok_or(RemoteReadError::NotFound)?;
            let repo = RepoRef::parse(&row.target)
                .map_err(|_| RemoteReadError::Failed("the source names no repository".into()))?;
            (repo, item.sha.ok_or(RemoteReadError::NotFound)?)
        };
        let adapter = hub.adapter.clone();
        let answer = self.runtime.block_on(async {
            tokio::time::timeout(READ_BOUND, adapter.get_blob(&repo, &sha)).await
        });
        match answer {
            Err(_) => Err(RemoteReadError::Offline {
                reason: "cannot reach GitHub (timed out)".into(),
            }),
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(RemoteError::Unreachable(cause))) => Err(RemoteReadError::Offline {
                reason: unreachable_reason(cause),
            }),
            Ok(Err(RemoteError::Server { status })) => Err(RemoteReadError::Offline {
                reason: format!("GitHub answered {status}"),
            }),
            Ok(Err(RemoteError::AuthRejected)) => Err(RemoteReadError::AuthRequired),
            Ok(Err(RemoteError::RateLimited { retry_at })) => {
                Err(RemoteReadError::RateLimited { retry_at })
            }
            Ok(Err(RemoteError::NotFound)) => Err(RemoteReadError::NotFound),
            Ok(Err(e)) => Err(RemoteReadError::Failed(format!(
                "could not read from GitHub: {e}"
            ))),
        }
    }
}

fn unreachable_reason(cause: UnreachableCause) -> String {
    format!("cannot reach GitHub ({})", cause.as_str())
}

/// The reason an `offline` source shows for `error` (a connect error, a
/// timeout or a 5xx). The poller and the first index say it the same way.
pub(crate) fn offline_reason(error: &RemoteError) -> String {
    match error {
        RemoteError::Unreachable(cause) => unreachable_reason(*cause),
        RemoteError::Server { status } => format!("cannot reach GitHub (it answered {status})"),
        other => format!("cannot reach GitHub ({other})"),
    }
}

// ---------------------------------------------------------------------------
// The poller.
// ---------------------------------------------------------------------------

/// What the loop does after a poll.
enum Step {
    /// The source is gone: stop.
    Gone,
    /// Poll again one interval from the start of this poll, or at the given
    /// time when that is later (a rate limit).
    Next(Option<SystemTime>),
    /// Look again soon: the first index is still reading, and it is what
    /// brings the source up to date. No request was made.
    Again(Duration),
}

/// Where in a poll an error was met: only the first request says what the
/// REPOSITORY is (a 404 later is a race with a push, which passes).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Head,
    Later,
}

struct PollJob {
    /// The source's generation when this poller started: a removal moves it
    /// and the poller ends, leaving the maps to the poller of a source added
    /// under the same name later.
    generation: u64,
    first_due: SystemTime,
    name: String,
    cache_path: PathBuf,
    /// The poller's one connection, opened on first use.
    conn: Arc<Mutex<Option<Cache>>>,
    gate: Arc<WriterGate>,
    events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    hub: Arc<RemoteHub>,
    /// A Drive source's folders as the last listing saw them (see
    /// `drive.rs`); unused by a GitHub source.
    folders: drive::FolderMap,
    /// What a whole-Drive source's poller remembers between polls (see
    /// `drive_whole.rs`); unused by any other source.
    whole: std::sync::Mutex<crate::remote_drive::WholeMemory>,
    /// What a whole-account GitHub source's poller remembers between polls
    /// (see `account.rs`); unused by any other source.
    account: account::Memory,
    /// The promoted Drive folder ids (sorted) a whole-Drive poll started
    /// with. A poll that commits after a promote made meanwhile is thrown
    /// away, whole: its rows may be the promoted root's (PR-9). Empty for
    /// any source that has no promoted root.
    promoted_seen: std::sync::Mutex<Vec<String>>,
}

/// What a tree changed, against the items the index has.
#[derive(Default)]
struct Plan {
    /// Indexes into the tree's items.
    added: Vec<usize>,
    changed: Vec<usize>,
    removed: Vec<Removal>,
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

/// The released repos a poll set out to read, and the source's id.
#[derive(Default)]
struct Unread {
    id: i64,
    repos: HashSet<RepoKey>,
}

/// A file the remote no longer has.
struct Removal {
    path: String,
    /// The copy has edits (or an edit is queued): it stays, marked.
    keep: bool,
    /// An unmodified cached copy, deleted after the commit.
    copy: Option<PathBuf>,
    /// The sha the copy must still have when it is deleted.
    sha: Option<String>,
}

impl PollJob {
    async fn run(self) {
        let mut due = self.first_due;
        // The clone's counts come up at start (no network), and a save in
        // it is watched from here on.
        self.look_after_clone(Pass::Recount).await;
        loop {
            self.wait_until(due).await;
            if self.superseded() {
                return;
            }
            let started = self.hub.clock.now();
            let step = self.poll().await;
            if self.superseded() {
                return;
            }
            // After every sync, the source's git clone (if it has one) is
            // fetched and looked at, whatever the poll found: its rules do
            // not depend on the API being reachable.
            if !matches!(step, Step::Again(_) | Step::Gone) {
                self.look_after_clone(Pass::Sync).await;
            }
            // After every sync the pins are looked at (PR-12): a file added
            // under a pinned folder is fetched, and a pin that could not
            // download while the source was away starts again.
            if matches!(step, Step::Next(_)) {
                crate::remote::pin::wake(&self.hub, &self.name);
            }
            if !matches!(step, Step::Again(_)) {
                self.hub
                    .polls_done
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            match step {
                Step::Gone => break,
                Step::Next(at) => {
                    due = started + POLL_INTERVAL;
                    if let Some(at) = at.filter(|at| *at > due) {
                        due = at;
                    }
                }
                Step::Again(after) => due = started + after,
            }
        }
        clone_sync::stop_watch(&self.hub, &self.name);
        self.hub
            .polling
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.name);
    }

    /// Runs one pass over the source's git clone on the blocking pool, and
    /// makes sure a save in it is watched. Nothing happens for a source
    /// whose `clone/` has no `.git`, or for a suspended one.
    async fn look_after_clone(&self, pass: Pass) {
        if !matches!(self.is_suspended().await, Ok(false)) {
            return;
        }
        let ctx = CloneCtx {
            name: self.name.clone(),
            cache_path: self.cache_path.clone(),
            gate: self.gate.clone(),
            events_tx: self.events_tx.clone(),
            hub: self.hub.clone(),
        };
        clone_sync::ensure_watch(&ctx, &tokio::runtime::Handle::current());
        let _ = tokio::task::spawn_blocking(move || ctx.run(pass)).await;
    }

    /// The source's repo has a local clone (see [`is_suspended`]).
    async fn is_suspended(&self) -> Result<bool, String> {
        self.db(|c, n| match c.remote_source(n)? {
            Some(source) => is_suspended(c, &source),
            None => Ok(false),
        })
        .await
    }

    /// The source was removed since this poller started.
    fn superseded(&self) -> bool {
        self.hub.generation(&self.name) != self.generation
    }

    /// Returns once the hub's clock is at `due`, or the source was removed.
    async fn wait_until(&self, due: SystemTime) {
        loop {
            if self.superseded() {
                return;
            }
            match due.duration_since(self.hub.clock.now()) {
                Ok(left) if !left.is_zero() => {
                    tokio::time::sleep(left.min(self.hub.poll_tick)).await
                }
                _ => return,
            }
        }
    }

    /// Runs `f` with the poller's connection on the blocking pool, under
    /// the writer gate (retried on a busy database).
    async fn db<T: Send + 'static>(
        &self,
        f: impl Fn(&Cache, &str) -> Result<T, CacheError> + Send + 'static,
    ) -> Result<T, String> {
        let path = self.cache_path.clone();
        let gate = self.gate.clone();
        let name = self.name.clone();
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut slot = conn.lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_none() {
                *slot = Some(Cache::open(&path).map_err(|e| e.to_string())?);
            }
            let cache = slot.as_ref().expect("opened above");
            retry_cache_on_busy(&gate, || f(cache, &name)).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn announce(&self) {
        let _ = self.events_tx.send(DaemonEvent::SourceChanged {
            source: self.name.clone(),
            paths: Vec::new(),
            fixes: Vec::new(),
        });
    }

    /// The released repos this source has still to read
    /// ([`CloneChecker::unread`](crate::clones::CloneChecker)).
    async fn unread_releases(&self) -> Unread {
        let Some(registry) = self.hub.registry.get().and_then(|r| r.upgrade()) else {
            return Unread::default();
        };
        let Ok(Some(id)) = self.db(|c, n| Ok(c.get_source(n)?.map(|s| s.id))).await else {
            return Unread::default();
        };
        Unread {
            id,
            repos: registry.clones.unread(id),
        }
    }

    /// The poll that took `unread` got through.
    fn read_again(&self, unread: &Unread) {
        if unread.repos.is_empty() {
            return;
        }
        if let Some(registry) = self.hub.registry.get().and_then(|r| r.upgrade()) {
            registry.clones.read_again(unread.id, &unread.repos);
        }
    }

    async fn poll(&self) -> Step {
        // A removal of the source is under way: no request, no write. The
        // poller looks again soon (the removal may be refused).
        if self.hub.is_removing(&self.name) {
            return Step::Again(self.hub.poll_tick);
        }
        let loaded = self
            .db(|c, n| Ok((c.remote_source(n)?, c.remote_poll_state(n)?)))
            .await;
        let (source, state) = match loaded {
            Ok((Some(source), Some(state))) => (source, state),
            Ok((None, _)) => return Step::Gone,
            // No cursor row: start-up makes it again.
            Ok((Some(_), None)) => return Step::Next(None),
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the source before a poll");
                return Step::Next(None);
            }
        };
        // Taken before anything is asked: a poll that gets through has read
        // these released repos again.
        let unread = self.unread_releases().await;
        // A source whose repo has a local clone is suspended (tephra-6): no
        // request, no write, no watch on a clone of its own. The loop stays,
        // so the source fills again when the last clone goes.
        match self.is_suspended().await {
            Ok(false) => {}
            Ok(true) => {
                clone_sync::stop_watch(&self.hub, &self.name);
                return Step::Again(POLL_INTERVAL);
            }
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the local clones before a poll");
                return Step::Next(None);
            }
        }
        // A Drive source cut off while its folder was being listed has the
        // feed position but no listing (E8): it is listed again from
        // scratch, with a fresh start token, before anything is read.
        if source.kind == crate::remote_github::DRIVE_KIND
            && state.etag.as_deref() == Some(tephra_cache::LISTING_MARK)
        {
            return self.recover_drive(&source).await;
        }
        // The first index is not finished: it is what brings the source up
        // to date. If a job is reading, look again soon. If none is (it
        // stopped on a network failure, or on the token), the poller runs
        // it: the source shows `offline` (or `auth_required`) while it
        // cannot, and goes on with the index when it can.
        if !state.index_complete {
            let job = IndexJob::new(
                &self.name,
                self.cache_path.clone(),
                self.gate.clone(),
                self.events_tx.clone(),
                self.hub.clone(),
            );
            return match job.run().await {
                RunEnd::Skipped => Step::Again(INDEX_RECHECK),
                RunEnd::Finished | RunEnd::Stopped => Step::Next(None),
            };
        }
        if source.kind == crate::remote_github::DRIVE_KIND {
            return self.poll_drive(&source, &state).await;
        }
        if source.kind == crate::remote_github::GITHUB_KIND
            && source.target == crate::remote_github::WHOLE_ACCOUNT_TARGET
        {
            return self.poll_account(&source, &state, &unread).await;
        }
        let Ok(repo) = RepoRef::parse(&source.target) else {
            return Step::Next(None);
        };
        let Some(branch) = source.branch.clone() else {
            return Step::Next(None);
        };
        let answer = self
            .hub
            .adapter
            .poll_ref(&repo, &branch, state.etag.as_deref())
            .await;
        match answer {
            Ok(Conditional::NotModified) => {
                let step = self.settle(&source, &state, None).await;
                self.read_again(&unread);
                self.retry_fixes(None).await;
                step
            }
            Ok(Conditional::Modified(head)) if state.commit.as_deref() == Some(&head.sha) => {
                let step = self.settle(&source, &state, Some(head)).await;
                self.read_again(&unread);
                self.retry_fixes(None).await;
                step
            }
            Ok(Conditional::Modified(head)) => self.apply(&source, &repo, head, &unread).await,
            Err(e) => self.fail(&source, &repo, &branch, e, Phase::Head).await,
        }
    }

    /// The remote has nothing new: `last_sync_at` advances, and a source
    /// that was offline (or waiting, or refused) is `active` again. The
    /// index is not touched, and nothing is announced unless the status is.
    async fn settle(
        &self,
        source: &RemoteSourceRow,
        state: &PollState,
        head: Option<RefHead>,
    ) -> Step {
        let now = now_secs(&*self.hub.clock);
        // A status the clone's pass wrote (a rewritten history, a failed
        // git fetch) is not the poll's to clear: the pass does.
        let was_active = (source.status == STATUS_ACTIVE && source.status_reason.is_none())
            || source.status_reason.as_deref().is_some_and(is_clone_reason);
        let new_etag = head.as_ref().and_then(|h| h.etag.clone());
        let commit = state.commit.clone();
        let etag_moved = head.is_some() && new_etag != state.etag;
        let wrote = self
            .db(move |c, n| {
                if etag_moved {
                    if let Some(commit) = &commit {
                        c.set_remote_poll_state(n, commit, new_etag.as_deref(), now)?;
                    }
                }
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
                    self.announce();
                }
            }
            Err(e) => tracing::warn!(source = %self.name, error = %e, "could not record a poll"),
        }
        Step::Next(None)
    }

    /// The ref moved: read the tree, apply the difference.
    async fn apply(
        &self,
        source: &RemoteSourceRow,
        repo: &RepoRef,
        head: RefHead,
        unread: &Unread,
    ) -> Step {
        let branch = source.branch.clone().unwrap_or_default();
        let tree = match full_tree(&*self.hub.adapter, repo, &head.sha).await {
            Ok(tree) => tree,
            Err(e) => return self.fail(source, repo, &branch, e, Phase::Later).await,
        };
        // A folder of a repo (PR-10) keeps what is under its folder, with
        // the folder off the paths: a push that changed nothing in it moves
        // the cursor and no item.
        let items = Arc::new(subfolder::limit_items(
            tree_items(&tree.entries),
            source.subpath.as_deref(),
        ));
        drop(tree);

        // The folder is gone from the repo (deleted, renamed, or emptied: git
        // keeps no empty folder): the child needs attention and keeps what
        // it has, as for a repo that is deleted (E7). The cursor stays, so
        // the next poll looks again and the child recovers when it is back.
        if let (Some(folder), true) = (source.subpath.as_deref(), items.is_empty()) {
            let reason = format!(
                "{} has no folder \"{}\" any more (branch {}): it may be deleted or renamed; nothing was removed",
                repo.full_name(),
                printable(folder),
                printable(&branch)
            );
            if self
                .write_status(source, STATUS_NEEDS_ATTENTION, reason)
                .await
            {
                self.announce();
            }
            return Step::Next(None);
        }

        let clone_root = subfolder::content_root(&self.hub, source);
        let plan = {
            let items = items.clone();
            let root = clone_root.clone();
            self.db(move |c, n| build_plan(c, n, "", &items, &root))
                .await
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not compare the tree with the index");
                return Step::Next(None);
            }
        };

        // Read the text of every added or changed file. Nothing is written
        // yet: a failure here (or a shutdown) leaves the index as it was.
        let (staged, left_unread) =
            match self.stage_blobs(repo, &items, &plan, &HashSet::new()).await {
                Ok(done) => done,
                Err(e) => return self.fail(source, repo, &branch, e, Phase::Later).await,
            };

        // The one transaction.
        let now = now_secs(&*self.hub.clock);
        let status_changed = (source.status != STATUS_ACTIVE || source.status_reason.is_some())
            && !source.status_reason.as_deref().is_some_and(is_clone_reason);
        let plan = Arc::new(plan);
        let staged = Arc::new(staged);
        let committed = {
            let (items, plan, staged, head) =
                (items.clone(), plan.clone(), staged.clone(), head.clone());
            self.db(move |c, n| commit_poll(c, n, &items, &plan, &staged, &head, now))
                .await
        };
        drop(staged);
        match committed {
            Ok(Committed::Stored) => {}
            // A repo with a local clone: nothing of what was read is kept,
            // so there is nothing to tidy, fix or announce.
            Ok(Committed::Discarded) => return Step::Next(None),
            Ok(Committed::Gone) => return Step::Gone,
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "a poll could not be applied; nothing was changed");
                return Step::Next(None);
            }
        }
        // A cached copy nobody edited goes with its file. Re-checked right
        // before it is deleted.
        // A git clone is Dan's working tree: a file gone from GitHub leaves
        // it when the clone fast-forwards, never by this delete.
        self.drop_copies(&plan, &clone_root).await;

        tracing::info!(
            source = %self.name,
            added = plan.added.len(),
            changed = plan.changed.len(),
            removed = plan.removed.len(),
            "remote source updated"
        );
        if !plan.is_empty() || status_changed {
            self.announce();
        }
        // The renames this tree shows are logged and fixed first, so a fix
        // that waits and whose target this tree renamed on (A to B, and now
        // B to C) finds that rename in the log and goes to C (E15). A row
        // the renames just made has its backoff running: the fixes that
        // wait are tried once each in a sync (`mark`).
        let mark = self.log_mark().await;
        self.fix_renames(&plan, &items).await;
        self.retry_fixes(mark).await;
        if left_unread {
            // Over the poll's byte budget: read like the first index reads.
            IndexJob::new(
                &self.name,
                self.cache_path.clone(),
                self.gate.clone(),
                self.events_tx.clone(),
                self.hub.clone(),
            )
            .run()
            .await;
        }
        self.read_again(unread);
        Step::Next(None)
    }

    /// Reads the text of every added or changed file of a plan, up to the
    /// poll's byte budget. The flag is `true` when some were left unread for
    /// the first index's reader. That reader skips an item with a reason, so
    /// the files in `marked` (an edited copy was kept) are read here even
    /// past the budget. Nothing is written.
    async fn stage_blobs(
        &self,
        repo: &RepoRef,
        items: &[TreeItem],
        plan: &Plan,
        marked: &HashSet<String>,
    ) -> Result<(Vec<(usize, Vec<u8>)>, bool), RemoteError> {
        let mut staged: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut staged_bytes = 0u64;
        let mut left_unread = false;
        for &i in plan.added.iter().chain(plan.changed.iter()) {
            let item = &items[i];
            if !tephra_cache::is_text_item_kind(item.kind)
                || item.size.is_some_and(|s| s as u64 > MAX_INDEXED_BYTES)
            {
                continue;
            }
            let size = item.size.unwrap_or(0) as u64;
            if staged_bytes + size > STAGE_CAP_BYTES && !marked.contains(&item.path) {
                left_unread = true;
                continue;
            }
            let bytes = self.hub.adapter.get_blob(repo, &item.sha).await?;
            staged_bytes += bytes.len() as u64;
            staged.push((i, bytes));
        }
        Ok((staged, left_unread))
    }

    /// Removes the cached copy of each removed file nobody edited. A git
    /// clone is left alone (its own pass moves it).
    async fn drop_copies(&self, plan: &Arc<Plan>, clone_root: &Path) {
        let removals = plan.clone();
        let root = clone_root.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || drop_unedited_copies(&removals, &root)).await;
    }

    /// The newest fix log entry before this sync fixes its renames.
    async fn log_mark(&self) -> Option<i64> {
        let fixer = self
            .hub
            .registry
            .get()
            .and_then(|w| w.upgrade())
            .and_then(|r| r.rename_fixer())?;
        tokio::task::spawn_blocking(move || fixer.log_mark())
            .await
            .ok()
            .flatten()
    }

    /// A sync of the source is done: the fixes that wait for one are tried
    /// again (E15). They never are on a timer.
    async fn retry_fixes(&self, newer_than: Option<i64>) {
        let Some(fixer) = self
            .hub
            .registry
            .get()
            .and_then(|w| w.upgrade())
            .and_then(|r| r.rename_fixer())
        else {
            return;
        };
        let name = self.name.clone();
        let _ = tokio::task::spawn_blocking(move || fixer.remote_synced(&name, newer_than)).await;
    }

    /// Fixes the links to the files this tree renamed (G16): a rename is a
    /// removed file and an added one with one blob between them. A removed
    /// file with a partner that is not certain is logged and never fixed.
    async fn fix_renames(&self, plan: &Plan, items: &[TreeItem]) {
        let removed: Vec<(String, String)> = plan
            .removed
            .iter()
            .filter_map(|r| Some((r.path.clone(), r.sha.clone()?)))
            .collect();
        let added: Vec<(String, String)> = plan
            .added
            .iter()
            .map(|&i| (items[i].path.clone(), items[i].sha.clone()))
            .collect();
        if removed.is_empty() || added.is_empty() {
            return;
        }
        let Some(fixer) = self
            .hub
            .registry
            .get()
            .and_then(|w| w.upgrade())
            .and_then(|r| r.rename_fixer())
        else {
            return;
        };
        let present: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
        let name = self.name.clone();
        let _ = tokio::task::spawn_blocking(move || {
            run_renames(&*fixer, &name, &removed, &added, &present)
        })
        .await;
    }

    /// Records what a failed request means for the source. Never removes an
    /// item, and never writes anything an unchanged status would not.
    async fn fail(
        &self,
        source: &RemoteSourceRow,
        repo: &RepoRef,
        branch: &str,
        error: RemoteError,
        phase: Phase,
    ) -> Step {
        let full = repo.full_name();
        let mut retry_at = None;
        let (status, reason) = match error {
            e @ (RemoteError::Unreachable(_) | RemoteError::Server { .. }) => {
                (STATUS_OFFLINE, offline_reason(&e))
            }
            RemoteError::RateLimited { retry_at: at } => {
                retry_at = Some(at);
                let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                (
                    STATUS_SYNCING,
                    format!("rate limited by GitHub; polling resumes at {}", hhmm_utc(secs)),
                )
            }
            RemoteError::AuthRejected => (STATUS_AUTH_REQUIRED, REASON_TOKEN.to_string()),
            RemoteError::Moved { location } if phase == Phase::Head => {
                let shown: String = printable(&location).chars().take(LOCATION_SHOWN).collect();
                (
                    STATUS_NEEDS_ATTENTION,
                    format!(
                        "{full} has moved to {shown}: add it under its new name; nothing was removed"
                    ),
                )
            }
            RemoteError::NotFound if phase == Phase::Head => (
                STATUS_NEEDS_ATTENTION,
                format!(
                    "GitHub no longer finds {full} (branch {}): it may be deleted, renamed or no longer shared with the token; nothing was removed",
                    printable(branch)
                ),
            ),
            RemoteError::PermissionDenied if phase == Phase::Head => (
                STATUS_NEEDS_ATTENTION,
                format!("the token is no longer allowed to read {full}; nothing was removed"),
            ),
            other => (
                STATUS_SYNCING,
                format!("a poll did not finish ({other}); trying again"),
            ),
        };
        if self.write_status(source, status, reason).await {
            self.announce();
        }
        Step::Next(retry_at)
    }

    /// Writes a failure's status and reason unless the source already shows
    /// exactly them. `true` when the row changed (the clients are news for
    /// it); the caller announces, so a poll that also changed files says it
    /// once.
    async fn write_status(
        &self,
        source: &RemoteSourceRow,
        status: &'static str,
        reason: String,
    ) -> bool {
        let unchanged =
            source.status == status && source.status_reason.as_deref() == Some(reason.as_str());
        if unchanged {
            return false;
        }
        let wrote = self
            .db(move |c, n| c.set_remote_status(n, status, Some(&reason), None))
            .await;
        match wrote {
            Ok(()) => {
                tracing::warn!(source = %self.name, status, "remote source is not being kept current");
                true
            }
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not record a failed poll");
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Blocking steps (run on the blocking pool).
// ---------------------------------------------------------------------------

/// Hands the renames `removed` and `added` show to `fixer`, in a fixed
/// order. A folder is fixed as one only when nothing of it is left on GitHub
/// (two files that left a folder that still has others are two file renames).
fn run_renames(
    fixer: &dyn crate::rename_detect::RenameFixer,
    source: &str,
    removed: &[(String, String)],
    added: &[(String, String)],
    present: &[String],
) {
    use crate::remote::github_fix::detect;
    let mut detected = detect(removed, added);
    let mut files = std::mem::take(&mut detected.files);
    let mut folders = Vec::new();
    for folder in detected.folders {
        let prefix = format!("{}/", folder.old_dir);
        if present.iter().any(|p| p.starts_with(&prefix)) {
            files.extend(folder.moves);
        } else {
            folders.push(folder);
        }
    }
    files.sort();
    fixer.start_batch();
    for (old, new) in &files {
        if let Err(e) = fixer.fix_rename(source, old, new) {
            tracing::warn!(source, error = %e, "a rename on GitHub could not be fixed");
        }
    }
    for folder in &folders {
        if let Err(e) =
            fixer.fix_folder_rename(source, &folder.old_dir, &folder.new_dir, &folder.moves)
        {
            tracing::warn!(source, error = %e, "a folder rename on GitHub could not be fixed");
        }
    }
    for path in &detected.uncertain {
        if let Err(e) = fixer.record_uncertain(source, path) {
            tracing::warn!(source, error = %e, "an uncertain rename could not be logged");
        }
    }
    fixer.finish_batch();
}

/// [`PollJob::drop_copies`], on the calling thread.
fn drop_unedited_copies(plan: &Plan, clone_root: &Path) {
    if clone_sync::is_git_clone(clone_root) {
        return;
    }
    for r in &plan.removed {
        if let (false, Some(copy), Some(sha)) = (r.keep, &r.copy, &r.sha) {
            remove_unmodified_copy(clone_root, copy, sha);
        }
    }
}

/// How a poll's commit ended.
#[derive(Debug, PartialEq, Eq)]
enum Committed {
    Stored,
    /// What was read is not the source's to store any more; nothing was
    /// written.
    Discarded,
    /// The source is gone.
    Gone,
}

/// A skipped repo just cleared from a whole-account source; its unedited
/// cached copies are still on disk.
pub(crate) struct Cleared {
    plan: Plan,
    clone_root: PathBuf,
}

impl Cleared {
    /// Deletes the cached copies nobody edited. Blocking.
    pub(crate) fn drop_copies(&self) {
        drop_unedited_copies(&self.plan, &self.clone_root);
    }
}

/// Clears `owner/repo` of the whole-account source `name` if it is skipped:
/// its items and units go and its row stays with no head commit and no push
/// time, in ONE transaction. `None` when there was nothing to do: the row
/// has neither, and no item of the repo is left but kept edited copies. The
/// caller holds the writer gate.
pub(crate) fn clear_account_repo(
    cache: &Cache,
    name: &str,
    owner: &str,
    repo: &str,
    clone_root: &Path,
) -> Result<Option<Cleared>, CacheError> {
    let Some(source) = cache.get_source(name)? else {
        return Ok(None);
    };
    if !cache.is_skipped(owner, repo)? {
        return Ok(None);
    }
    let Some(row) = cache
        .remote_account_repos(name)?
        .into_iter()
        .find(|r| r.owner == owner && r.repo == repo)
    else {
        return Ok(None);
    };
    // A repo just folded back has a row with neither, and its items still.
    if row.head_sha.is_none()
        && row.pushed_at.is_none()
        && !cache.has_unkept_items_under(name, &format!("{owner}/{repo}"))?
    {
        return Ok(None);
    }
    let plan = build_plan(cache, name, &format!("{owner}/{repo}/"), &[], clone_root)?;
    let tx = cache.connection().unchecked_transaction()?;
    apply_plan(cache, name, source.id, &[], &plan, &[], REASON_SKIPPED_KEPT)?;
    cache.upsert_account_repo(
        name,
        &AccountRepoRow {
            head_sha: None,
            pushed_at: None,
            ..row
        },
    )?;
    tx.commit()?;
    Ok(Some(Cleared {
        plan,
        clone_root: clone_root.to_path_buf(),
    }))
}

/// Suspends the one-repo or repo-folder source `name` if its repo is skipped
/// and it is not suspended already: no items (an edited cached copy keeps
/// its item, marked) and no units, an empty cursor, a complete index,
/// `active` with no reason, `last_sync_at` as it was, in ONE transaction.
/// `None` when there was nothing to do. The caller holds the writer gate.
pub(crate) fn suspend_repo_source(
    cache: &Cache,
    name: &str,
    clone_root: &Path,
    now: i64,
) -> Result<Option<Cleared>, CacheError> {
    let (Some(source), Some(remote)) = (cache.get_source(name)?, cache.remote_source(name)?) else {
        return Ok(None);
    };
    if !is_suspended(cache, &remote)? {
        return Ok(None);
    }
    let plan = build_plan(cache, name, "", &[], clone_root)?;
    let cursor_set = cache
        .remote_cursor(name)?
        .is_none_or(|c| c.index_complete && c.cursor.as_deref() == Some(""));
    if plan.removed.is_empty()
        && cursor_set
        && remote.status == STATUS_ACTIVE
        && remote.status_reason.is_none()
        && cache.unit_paths(source.id)?.is_empty()
    {
        return Ok(None);
    }
    let tx = cache.connection().unchecked_transaction()?;
    apply_plan(cache, name, source.id, &[], &plan, &[], REASON_SKIPPED_KEPT)?;
    cache.delete_units_for_source(source.id)?;
    cache.set_remote_poll_state(name, "", None, now)?;
    cache.set_remote_index_complete(name, true, now)?;
    cache.set_remote_status(name, STATUS_ACTIVE, None, None)?;
    tx.commit()?;
    Ok(Some(Cleared {
        plan,
        clone_root: clone_root.to_path_buf(),
    }))
}

/// What the tree changed against the items under `prefix` (every item for a
/// one-repo source, `owner/repo/` for one repo of a whole-account source). A
/// removed file's cached copy is looked at here, so the commit knows which
/// items to keep.
fn build_plan(
    cache: &Cache,
    name: &str,
    prefix: &str,
    items: &[TreeItem],
    clone_root: &Path,
) -> Result<Plan, CacheError> {
    let rows: Vec<RemoteItemRow> = cache
        .remote_items(name)?
        .into_iter()
        .filter(|r| r.path.starts_with(prefix))
        .collect();
    let existing: HashMap<&str, &RemoteItemRow> =
        rows.iter().map(|r| (r.path.as_str(), r)).collect();
    let present: HashSet<&str> = items.iter().map(|i| i.path.as_str()).collect();
    let mut plan = Plan::default();
    for (i, item) in items.iter().enumerate() {
        match existing.get(item.path.as_str()) {
            None => plan.added.push(i),
            // The remote has the file again; its kept copy is not forgotten.
            Some(row) if is_kept_deleted(row) => plan.added.push(i),
            Some(row) => {
                if row.sha.as_deref() != Some(item.sha.as_str())
                    || row.kind.as_deref() != Some(item.kind)
                {
                    plan.changed.push(i);
                }
            }
        }
    }
    for row in &rows {
        if present.contains(row.path.as_str()) || is_kept_deleted(row) {
            continue;
        }
        let queued = cache.has_queued_upload(name, &row.path)?;
        let mut keep = queued;
        let mut copy = None;
        if let CopyState::File(path) = clone_copy(clone_root, &row.path) {
            let same = row
                .sha
                .as_deref()
                .is_some_and(|sha| file_has_blob_sha(&path, sha));
            if same && !queued {
                copy = Some(path);
            } else {
                keep = true;
            }
        }
        plan.removed.push(Removal {
            path: row.path.clone(),
            keep,
            copy,
            sha: row.sha.clone(),
        });
    }
    Ok(plan)
}

/// Applies a poll: the rows, the staged files, the cursor and the status,
/// in one transaction. Nothing is written for a repo that is skipped.
fn commit_poll(
    cache: &Cache,
    name: &str,
    items: &[TreeItem],
    plan: &Plan,
    staged: &[(usize, Vec<u8>)],
    head: &RefHead,
    now: i64,
) -> Result<Committed, CacheError> {
    let Some(source) = cache.get_source(name)? else {
        return Ok(Committed::Gone);
    };
    let tx = cache.connection().unchecked_transaction()?;
    let target = cache.remote_source(name)?.map(|r| r.target);
    if let Some((owner, repo)) = target.as_deref().and_then(|t| t.split_once('/')) {
        if cache.is_skipped(owner, repo)? {
            return Ok(Committed::Discarded);
        }
    }
    apply_plan(
        cache,
        name,
        source.id,
        items,
        plan,
        staged,
        REASON_DELETED_ON_REMOTE,
    )?;
    cache.set_remote_poll_state(name, &head.sha, head.etag.as_deref(), now)?;
    // A status the clone's pass wrote stays (see `settle`).
    match cache
        .remote_source(name)?
        .filter(|r| r.status_reason.as_deref().is_some_and(is_clone_reason))
    {
        Some(kept) => {
            cache.set_remote_status(name, &kept.status, kept.status_reason.as_deref(), Some(now))?
        }
        None => cache.set_remote_status(name, STATUS_ACTIVE, None, Some(now))?,
    }
    tx.commit()?;
    Ok(Committed::Stored)
}

/// The rows of a plan and its staged files: removed items (kept ones marked
/// with `kept_reason`, the others deleted with their units), then added and changed ones. Opens
/// no transaction: the caller's is the one. Shared by a one-repo poll and
/// each repo of a whole-account poll.
fn apply_plan(
    cache: &Cache,
    name: &str,
    source_id: i64,
    items: &[TreeItem],
    plan: &Plan,
    staged: &[(usize, Vec<u8>)],
    kept_reason: &str,
) -> Result<(), CacheError> {
    for r in &plan.removed {
        if let Some(unit) = cache.get_unit_by_rel_path(source_id, &r.path)? {
            cache.delete_unit(unit.id)?;
        }
        if r.keep {
            cache.keep_deleted_remote_item(name, &r.path, kept_reason)?;
        } else {
            cache.delete_remote_item(name, &r.path)?;
        }
    }
    let read: HashMap<usize, &Vec<u8>> = staged.iter().map(|(i, b)| (*i, b)).collect();
    for &i in plan.added.iter().chain(plan.changed.iter()) {
        let item = &items[i];
        let new = item.as_new();
        cache.upsert_remote_item(name, &new)?;
        match read.get(&i) {
            Some(bytes) if is_lfs_pointer(bytes) => {
                cache.replace_remote_unit_listing(source_id, &new, MAX_INDEXED_BYTES)?;
                cache.set_remote_item_reason(name, &item.path, Some(REASON_LFS_POINTER))?;
            }
            Some(bytes) => {
                crate::scan::write_remote_unit(cache, source_id, &item.path, bytes)
                    .map(|_| ())
                    .map_err(crate::scan::cache_error_of)?;
            }
            None => cache.replace_remote_unit_listing(source_id, &new, MAX_INDEXED_BYTES)?,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cached copies: found only inside `remote/<source>/clone/`, never through a
// symlink, never by a name that could leave it.
// ---------------------------------------------------------------------------

/// The longest name a file system takes.
const NAME_MAX: usize = 255;

/// What is on disk for a repository path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CopyState {
    /// Nothing there.
    Absent,
    /// A regular file, reached without a symlink.
    File(PathBuf),
    /// A name that could leave the clone, a symlink on the way, or
    /// something that is not a regular file: it is not touched.
    Unsafe,
}

/// Looks for the cached copy of `rel` under `clone_root`, at the name
/// `unit.fetch` writes it under ([`safe_path::safe_segments`]).
pub(crate) fn clone_copy(clone_root: &Path, rel: &str) -> CopyState {
    if rel.is_empty() || rel.starts_with('/') {
        return CopyState::Unsafe;
    }
    let mut parts = Vec::new();
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.len() > NAME_MAX
            || part.contains(['\0', '\\'])
        {
            return CopyState::Unsafe;
        }
        // The name a fetch gives the file on disk (a `%`, a control character
        // or a `.git` is written another way; see `safe_path`).
        parts.push(safe_path::safe_segment(part));
    }
    // The root itself, then every step below it.
    let mut path = clone_root.to_path_buf();
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_dir() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CopyState::Absent,
        _ => return CopyState::Unsafe,
    }
    let last = parts.len() - 1;
    for (n, part) in parts.iter().enumerate() {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if n == last && m.file_type().is_file() => return CopyState::File(path),
            Ok(m) if n < last && m.file_type().is_dir() => {}
            Ok(_) => return CopyState::Unsafe,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CopyState::Absent,
            Err(_) => return CopyState::Unsafe,
        }
    }
    CopyState::Absent
}

/// Whether the file's bytes are the git blob `sha`: the copy is what the
/// remote had, unedited. Any doubt (unreadable, changed while read) is
/// "no".
pub(crate) fn file_has_blob_sha(path: &Path, sha: &str) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut hasher = GitBlobHasher::new(len);
    let mut buf = vec![0u8; 64 * 1024];
    let mut read = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                read += n as u64;
                hasher.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    read == len && hasher.finish() == sha
}

/// Deletes `copy` if it is still the unedited blob `sha`, then the folders
/// it leaves empty (never `clone_root`). An edit made since the poll
/// looked keeps the file.
fn remove_unmodified_copy(clone_root: &Path, copy: &Path, sha: &str) {
    if !file_has_blob_sha(copy, sha) {
        tracing::warn!(path = %copy.display(), "a cached copy changed during a poll; it was kept");
        return;
    }
    if let Err(e) = std::fs::remove_file(copy) {
        tracing::warn!(path = %copy.display(), error = %e, "could not delete a cached copy");
        return;
    }
    let mut dir = copy.parent();
    while let Some(d) = dir {
        if d == clone_root || !d.starts_with(clone_root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clone_with(files: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("remote").join("src").join("clone");
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"hello\n").unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        (dir, root)
    }

    /// A fetch writes a name under the mapped name (`%` is `%25`); the poller
    /// must look there, or a remote delete would leave the copy behind.
    #[test]
    fn a_copy_is_looked_for_under_the_name_a_fetch_gives_it() {
        let (_d, root) = clone_with(&["50%25 off/100%25.md"]);
        assert_eq!(
            clone_copy(&root, "50% off/100%.md"),
            CopyState::File(root.join("50%25 off").join("100%25.md"))
        );
        assert_eq!(clone_copy(&root, "50%25 off/100%25.md"), CopyState::Absent);
    }

    #[test]
    fn a_copy_is_found_by_its_repository_path_and_only_as_a_regular_file() {
        let (_d, root) = clone_with(&["docs/Guide.md"]);
        assert_eq!(
            clone_copy(&root, "docs/Guide.md"),
            CopyState::File(root.join("docs/Guide.md"))
        );
        assert_eq!(clone_copy(&root, "docs/Other.md"), CopyState::Absent);
        assert_eq!(clone_copy(&root, "nothing/at/all.md"), CopyState::Absent);
        assert_eq!(clone_copy(&root, "docs"), CopyState::Unsafe, "a folder");
    }

    #[test]
    fn a_name_that_could_leave_the_clone_is_never_looked_up() {
        let (d, root) = clone_with(&["a.md"]);
        std::fs::write(d.path().join("x"), b"outside").unwrap();
        let long = "n".repeat(NAME_MAX + 1);
        for bad in [
            "../../x",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a//b",
            "./a.md",
            "a\\b",
            "a\0b",
            "",
            long.as_str(),
        ] {
            assert_eq!(clone_copy(&root, bad), CopyState::Unsafe, "{bad:?}");
        }
        // 255 bytes is the longest a name may be.
        assert_eq!(clone_copy(&root, &"n".repeat(NAME_MAX)), CopyState::Absent);
        assert!(d.path().join("x").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_on_the_way_or_at_the_end_is_not_followed() {
        let (d, root) = clone_with(&["a.md"]);
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.md"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), root.join("file-link")).unwrap();
        assert_eq!(clone_copy(&root, "link/secret.md"), CopyState::Unsafe);
        assert_eq!(clone_copy(&root, "file-link"), CopyState::Unsafe);
    }

    #[test]
    fn an_unedited_copy_is_the_blob_sha_and_an_edited_one_is_not() {
        let (_d, root) = clone_with(&["a.md"]);
        let sha = tephra_remote::github::git_blob_sha(b"hello\n");
        let path = root.join("a.md");
        assert!(file_has_blob_sha(&path, &sha));
        std::fs::write(&path, b"hello!\n").unwrap();
        assert!(!file_has_blob_sha(&path, &sha));
        assert!(!file_has_blob_sha(&root.join("missing"), &sha));
    }

    #[test]
    fn removing_a_copy_removes_the_folders_it_empties_but_never_the_root() {
        let (_d, root) = clone_with(&["x/y/z.md", "x/keep.md"]);
        let sha = tephra_remote::github::git_blob_sha(b"hello\n");
        remove_unmodified_copy(&root, &root.join("x/y/z.md"), &sha);
        assert!(!root.join("x/y").exists(), "the emptied folder goes");
        assert!(
            root.join("x/keep.md").exists(),
            "a folder with a file stays"
        );
        remove_unmodified_copy(&root, &root.join("x/keep.md"), &sha);
        assert!(root.exists(), "the root stays");
        assert!(!root.join("x").exists());
    }

    #[test]
    fn a_copy_edited_after_the_poll_looked_is_kept() {
        let (_d, root) = clone_with(&["a.md"]);
        let sha = tephra_remote::github::git_blob_sha(b"hello\n");
        std::fs::write(root.join("a.md"), b"edited\n").unwrap();
        remove_unmodified_copy(&root, &root.join("a.md"), &sha);
        assert_eq!(std::fs::read(root.join("a.md")).unwrap(), b"edited\n");
    }

    #[test]
    fn a_poll_of_a_skipped_one_repo_source_commits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        cache
            .add_remote_source(
                &tephra_cache::NewRemoteSource {
                    name: "one",
                    kind: "github",
                    target: "Dan/Repo",
                    branch: Some("main"),
                    cursor: "old",
                    now: 1,
                },
                &[],
                MAX_INDEXED_BYTES,
            )
            .unwrap();
        cache
            .insert_local_clone(&tephra_cache::LocalCloneRow {
                source: "dev".into(),
                rel_path: "repo".into(),
                owner: "dan".into(),
                repo: "repo".into(),
                is_worktree: false,
            })
            .unwrap();
        cache
            .register_source("dev", "/nowhere", tephra_cache::SourceStatus::Active)
            .unwrap();
        let head = RefHead {
            sha: "new".into(),
            etag: None,
        };
        let plan = Plan {
            added: Vec::new(),
            changed: Vec::new(),
            removed: Vec::new(),
        };
        let commit = || commit_poll(&cache, "one", &[], &plan, &[], &head, 2).unwrap();
        let cursor = || cache.remote_poll_state("one").unwrap().unwrap().commit;
        assert_eq!(commit(), Committed::Discarded);
        assert_eq!(cursor(), Some("old".to_string()));
        cache.delete_local_clone("dev", "repo").unwrap();
        assert_eq!(commit(), Committed::Stored);
    }
}
