//! GitHub remote sources (PR-5): `source.add_github`, the first index, and
//! what `source.list` says about a remote source.
//!
//! A remote source is added in two steps. The first runs inside the call:
//! the checks that touch no network (name, one `owner/repo`, a token), then
//! the repository, the branch and its head commit, and the whole tree at
//! THAT commit ([`tephra_remote::github::full_tree`]). It is stored, every
//! file in state `remote`, and the call returns: the listing is there
//! within seconds. A refusal at any point changes nothing and announces
//! nothing.
//!
//! The second step is the first index, in the background on the registry's
//! runtime. Each text file is read ONCE through the API by its blob sha
//! (a sha names its bytes, so a branch that moves meanwhile changes
//! nothing), parsed by the same code a local file goes through
//! ([`crate::scan::write_remote_unit`]) and the bytes are dropped: nothing
//! is written to disk (F1, F12). A symlink or a submodule is listed by name
//! and never followed (F11), a file over [`MAX_INDEXED_BYTES`] or with a
//! known binary extension is never read, and a Git LFS pointer is kept by
//! name and its object never fetched (F11). Each file is written in ONE
//! transaction, so a file has its content hash only when all its rows are
//! there. An index cut short by a kill is read again from scratch at the
//! next start (nothing it read is trusted). One cut short by a network
//! failure while the daemon runs is finished from what has no content hash
//! yet by the source's poller (the source shows `offline` meanwhile).
//!
//! The indexer holds no `Arc<SourceRegistry>` (the registry owns the runtime
//! it runs on, and the last drop of the registry must not happen on one of
//! that runtime's workers): only the cache path, the writer gate, the event
//! sender and the hub.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tephra_cache::{
    encode_cursor, Cache, DriveHolds, NewRemoteItem, NewRemoteSource, RemoteSourceRow,
    ITEM_KIND_SUBMODULE, ITEM_KIND_SYMLINK, REASON_LFS_POINTER, STATUS_ACTIVE,
    STATUS_AUTH_REQUIRED, STATUS_INDEXING, STATUS_OFFLINE,
};
use tephra_remote::credentials::{credential_state, CredentialState, CredentialStore, Provider};
use tephra_remote::drive::{DriveAdapter, DriveClient, DriveUploader};
use tephra_remote::github::{
    full_tree, GithubAdapter, GithubClient, RepoRef, TreeEntry, TreeEntryKind,
};
use tephra_remote::{AdapterOptions, Clock, Conditional, RemoteError};

use crate::clones::{is_suspended, mark_offline, skipped_repo, SkippedRepoWire};
use crate::file_kind::{kind_from_name, MAX_INDEXED_BYTES};
use crate::registry::{
    check_source_name, retry_cache_on_busy, DaemonEvent, RegistryError, SourceChange,
    SourceChangeKind, SourceRegistry,
};
use crate::writer_gate::WriterGate;

/// The `kind` of a GitHub source in `remote_sources` and on the wire.
pub const GITHUB_KIND: &str = "github";
/// The `kind` of a Google Drive source in `remote_sources`.
pub const DRIVE_KIND: &str = "drive";

/// Git's mode for a symlink: listed by name, never followed.
const MODE_SYMLINK: &str = "120000";

/// The first line of a Git LFS pointer file.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1";

/// An LFS pointer is a few lines; a file past this is not one.
const LFS_POINTER_MAX_BYTES: usize = 1024;

/// The longest the indexer sleeps at one time while a rate limit holds, so
/// a shutdown is noticed.
const RATE_LIMIT_SLICE: Duration = Duration::from_secs(1);

/// Tries a file's read gets for a failure that may pass (a dropped
/// connection, a 5xx) before the pass stops and the source is `offline`.
const READ_TRIES: u32 = 3;

/// Why `source.add_github` refused or failed. A refusal changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAddError {
    /// Refused, with the stable `reason` the wire carries and a plain
    /// message for a person. Never holds a token.
    Refused {
        reason: &'static str,
        message: String,
    },
    /// Failed for a reason that is not the caller's (the network, the
    /// cache).
    Failed(String),
}

impl std::fmt::Display for RemoteAddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteAddError::Refused { message, .. } | RemoteAddError::Failed(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for RemoteAddError {}

pub(crate) fn refused(reason: &'static str, message: impl Into<String>) -> RegistryError {
    RegistryError::Remote(RemoteAddError::Refused {
        reason,
        message: message.into(),
    })
}

/// What a GitHub source needs from the daemon: the adapter (which reads the
/// token from `store` on every call), the clock, and where the remote
/// content cache would live.
pub struct RemoteHub {
    pub(crate) adapter: Arc<dyn GithubAdapter>,
    /// The Drive adapter: `unit.fetch` reads a Drive file through it, a
    /// Drive source is added, indexed and polled through it (it reads the
    /// Google token from `store` on every call).
    pub(crate) drive: Arc<dyn DriveAdapter>,
    pub(crate) store: Arc<dyn CredentialStore>,
    options: AdapterOptions,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) data_dir: PathBuf,
    /// How often a waiting poller looks at the clock. Real time, whatever
    /// the clock is: a poll is due when the CLOCK says so (a test moves a
    /// fake clock), and this only bounds how late it notices.
    pub(crate) poll_tick: Duration,
    /// The sources that have a poller: one each, however often it is asked
    /// for.
    pub(crate) polling: Mutex<HashSet<String>>,
    /// The sources with an index job reading right now: one each. A job
    /// that finds its source here does nothing.
    indexing: Mutex<HashSet<String>>,
    /// How many polls the pollers have finished (a poll that only found the
    /// first index still reading is not one). A test waits on it to know a
    /// poller has acted when nothing else shows it (a network that is away).
    pub(crate) polls_done: std::sync::atomic::AtomicUsize,
    /// The downloads of `unit.fetch` running now, and the disk they write to.
    pub(crate) fetches: Arc<crate::remote::fetch::FetchEngine>,
    /// The cap on the content cache (PR-8): what `cache set-limit` changes
    /// live, and what the eviction pass reads.
    pub(crate) cache_limit: Mutex<CacheLimit>,
    /// What saves a new limit to the config file (`cache set-limit`); the
    /// daemon's binary gives it, since the config file is its own. `None`
    /// keeps the change for this run only (a test daemon with no file).
    pub(crate) limit_saver: Option<LimitSaver>,
    /// How long a file must be unused before the cache may drop it: ten
    /// minutes, or the test-only config key.
    pub(crate) idle_secs: i64,
    /// How often the eviction pass looks at the clock. Real time, whatever
    /// the clock is (see `poll_tick`).
    pub(crate) evict_tick: Duration,
    pub(crate) clone_tick: Duration,
    /// The git program the clone's pass runs (PR-9): `git` on the path, or a
    /// test's recording wrapper.
    pub(crate) git_program: PathBuf,
    /// One lock per source: a pass over its clone holds it, so there is one
    /// git pass at a time.
    pub(crate) clone_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// The watchers of the clones of the sources, one each.
    pub(crate) clone_watchers: Mutex<HashMap<String, crate::watcher::WatcherHandle>>,
    /// The one call that writes to Drive (PR-11): new content for a file
    /// that exists. Kept apart from `drive`, which only reads.
    pub(crate) drive_uploader: Arc<dyn DriveUploader>,
    /// The two writes into a native Google Doc (PR-16): its own handle, so
    /// no code that only reads Drive is given the means to write.
    pub(crate) docs: Arc<dyn tephra_remote::docs::DocsEditor>,
    /// How a link fix is committed to GitHub (PR-14): the one way Tephra
    /// writes to a GitHub repository.
    pub(crate) github_committer: Arc<dyn tephra_remote::github_commit::GithubCommitter>,
    /// The upload jobs of the Drive sources, one each.
    pub(crate) uploaders: Mutex<HashMap<String, Arc<crate::remote::upload::UploadSlot>>>,
    /// The watchers of the content caches of the Drive sources, one each.
    pub(crate) drive_watchers: Mutex<HashMap<String, crate::watcher::WatcherHandle>>,
    /// One `resolve` at a time.
    pub(crate) resolve_lock: Mutex<()>,
    /// What the add of a whole-Drive source learned from its listing, for
    /// the poller started right after it (taken once, by name).
    pub(crate) whole_seeds: Mutex<HashMap<String, crate::remote_drive::WholeMemory>>,
    /// Whole-account sources whose next poll is a full list whatever the
    /// clock says (a repo was folded back into one: PR-11), taken once.
    pub(crate) full_requests: Mutex<std::collections::HashSet<String>>,
    /// The pin downloads running now (PR-12), one per source.
    pub(crate) pin_jobs: crate::remote::pin::PinJobs,
    /// What the removal of a source (PR-13) shares with its workers.
    pub(crate) removal: crate::remote::remove::Removal,
    /// The test-only seams of a remote unpromote (PR-11).
    pub(crate) unpromote_hooks: crate::remote::unpromote::Hooks,
    /// The registry the pin downloads fetch through: set by
    /// [`SourceRegistry::set_remote_hub`]. Weak, so the hub never keeps a
    /// registry alive.
    pub(crate) registry: std::sync::OnceLock<std::sync::Weak<SourceRegistry>>,
}

/// Saves a cache limit to where the daemon keeps it (its config file).
pub type LimitSaver = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// The cache cap as set: the text the person wrote (kept for the config
/// file and for `cache status`) and its value in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheLimit {
    pub(crate) text: String,
    pub(crate) bytes: u64,
}

impl RemoteHub {
    /// `github_api_url` is the config key (`None`: the real API).
    pub fn new(
        store: Arc<dyn CredentialStore>,
        github_api_url: Option<&str>,
        clock: Arc<dyn Clock>,
        data_dir: PathBuf,
    ) -> Result<Self, String> {
        Self::with_options(
            store,
            github_api_url,
            clock,
            data_dir,
            AdapterOptions::default(),
        )
    }

    /// [`RemoteHub::new`] with the adapter's timeouts given (a test makes
    /// them short).
    pub fn with_options(
        store: Arc<dyn CredentialStore>,
        github_api_url: Option<&str>,
        clock: Arc<dyn Clock>,
        data_dir: PathBuf,
        options: AdapterOptions,
    ) -> Result<Self, String> {
        let client =
            GithubClient::with_options(github_api_url, store.clone(), clock.clone(), options)
                .map_err(|e| e.to_string())?;
        let drive = Arc::new(
            DriveClient::with_options(None, store.clone(), clock.clone(), options)
                .map_err(|e| e.to_string())?,
        );
        let client = Arc::new(client);
        Ok(RemoteHub {
            github_committer: client.clone(),
            adapter: client,
            drive_uploader: drive.clone(),
            docs: drive.clone(),
            drive,
            store,
            options,
            clock,
            data_dir,
            poll_tick: crate::remote::poll::DEFAULT_POLL_TICK,
            polling: Mutex::new(HashSet::new()),
            indexing: Mutex::new(HashSet::new()),
            polls_done: std::sync::atomic::AtomicUsize::new(0),
            fetches: Arc::new(crate::remote::fetch::FetchEngine::new(Arc::new(
                crate::remote::fetch::RealDisk,
            ))),
            cache_limit: Mutex::new(CacheLimit {
                text: crate::cache_limit::DEFAULT_CACHE_LIMIT_TEXT.to_string(),
                bytes: crate::cache_limit::DEFAULT_CACHE_LIMIT_BYTES,
            }),
            limit_saver: None,
            idle_secs: tephra_cache::DEFAULT_IDLE_SECS,
            evict_tick: crate::remote::evict::DEFAULT_EVICT_TICK,
            clone_tick: crate::clones::DEFAULT_CLONE_TICK,
            git_program: PathBuf::from("git"),
            clone_locks: Mutex::new(HashMap::new()),
            clone_watchers: Mutex::new(HashMap::new()),
            uploaders: Mutex::new(HashMap::new()),
            drive_watchers: Mutex::new(HashMap::new()),
            resolve_lock: Mutex::new(()),
            whole_seeds: Mutex::new(HashMap::new()),
            full_requests: Mutex::new(std::collections::HashSet::new()),
            pin_jobs: Mutex::new(HashMap::new()),
            removal: crate::remote::remove::Removal::default(),
            unpromote_hooks: crate::remote::unpromote::Hooks::default(),
            registry: std::sync::OnceLock::new(),
        })
    }

    /// Reads Drive files from `drive_api_url` (the config key; `None`: the
    /// real API) instead of the default.
    pub fn with_drive_api_url(mut self, drive_api_url: Option<&str>) -> Result<Self, String> {
        let client = DriveClient::with_options(
            drive_api_url,
            self.store.clone(),
            self.clock.clone(),
            self.options,
        )
        .map_err(|e| e.to_string())?;
        let client = Arc::new(client);
        self.drive_uploader = client.clone();
        self.docs = client.clone();
        self.drive = client;
        Ok(self)
    }

    /// Edits native Docs through `docs` instead of the real client (a test
    /// scripts the answers).
    pub fn with_docs_editor(mut self, docs: Arc<dyn tephra_remote::docs::DocsEditor>) -> Self {
        self.docs = docs;
        self
    }

    /// Commits link fixes through `committer` instead of the real client
    /// (a test scripts the answers).
    pub fn with_github_committer(
        mut self,
        committer: Arc<dyn tephra_remote::github_commit::GithubCommitter>,
    ) -> Self {
        self.github_committer = committer;
        self
    }

    /// The disk a fetch writes to (a test makes it fail the way a full
    /// disk does).
    pub fn with_disk(mut self, disk: Arc<dyn crate::remote::fetch::Disk>) -> Self {
        self.fetches = Arc::new(crate::remote::fetch::FetchEngine::new(disk));
        self
    }

    /// How often a waiting poller looks at the clock (default one second).
    pub fn with_poll_tick(mut self, tick: Duration) -> Self {
        self.poll_tick = tick;
        self
    }

    /// The cap on the content cache, as the config file has it (`text` is
    /// what the person wrote, already validated: `bytes` its value).
    pub fn with_cache_limit(mut self, text: &str, bytes: u64) -> Self {
        self.cache_limit = Mutex::new(CacheLimit {
            text: text.to_string(),
            bytes,
        });
        self
    }

    /// What `cache set-limit` calls to save the new limit (its text, already
    /// checked) before it takes effect. An error refuses the change.
    pub fn with_limit_saver(mut self, saver: LimitSaver) -> Self {
        self.limit_saver = Some(saver);
        self
    }

    /// How long a file must be unused before the cache may drop it (default
    /// ten minutes; a test makes it short). Whole seconds, at least 1.
    pub fn with_cache_idle_secs(mut self, secs: u64) -> Self {
        self.idle_secs = i64::try_from(secs.max(1)).unwrap_or(i64::MAX);
        self
    }

    /// How often the clone checker runs a pass (default 60 s).
    pub fn with_clone_tick(mut self, tick: Duration) -> Self {
        self.clone_tick = tick;
        self
    }

    /// How often the eviction pass looks at the clock (default 30 s).
    pub fn with_evict_tick(mut self, tick: Duration) -> Self {
        self.evict_tick = tick;
        self
    }

    /// The git program a clone's pass runs (default `git` on the path; a test
    /// gives a wrapper that records what it is asked).
    pub fn with_git_program(mut self, program: PathBuf) -> Self {
        self.git_program = program;
        self
    }

    /// The cap now, in bytes.
    pub(crate) fn limit_bytes(&self) -> u64 {
        self.cache_limit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bytes
    }

    /// What the git data of `source` takes: the `.git` folder of its clone,
    /// at the source's root or under `clone/`. Not part of the cap and
    /// never evicted (see `docs/ARCHITECTURE.md`).
    pub(crate) fn git_bytes(&self, source: &str) -> u64 {
        let dir = self.cache_dir(source);
        dir_bytes(&dir.join(".git")) + dir_bytes(&dir.join("clone").join(".git"))
    }

    /// The directory the content cache of `source` would use. Nothing here
    /// creates it.
    pub fn cache_dir(&self, source: &str) -> PathBuf {
        self.data_dir.join("remote").join(source)
    }
}

/// The two switches of a whole-account `source.add_github`, on unless the
/// caller turned them off. `include_orgs: false` leaves out the repos of
/// organisations and the ones the account only collaborates on;
/// `include_forks: false` leaves out forks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubScope {
    pub include_orgs: bool,
    pub include_forks: bool,
}

impl Default for GithubScope {
    fn default() -> Self {
        GithubScope {
            include_orgs: true,
            include_forks: true,
        }
    }
}

/// The target of a whole-account GitHub source in `remote_sources.target`
/// (no `owner/repo` can look like it).
pub const WHOLE_ACCOUNT_TARGET: &str = "@account";

/// What `source.add_github` answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteAddWire {
    pub name: String,
    pub kind: &'static str,
    pub repo: String,
    pub branch: String,
    /// The commit the listing was taken at; empty for a repository with no
    /// commit.
    pub commit: String,
    /// Files in the listing (symlinks and submodules included).
    pub files: usize,
    pub status: String,
    pub index_done: usize,
    pub index_total: usize,
    /// The repos listed, less those with a local clone (a whole-account
    /// add only; left out for one repo).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repos: Option<usize>,
    /// The repos a whole-account add left out, each `needs_attention` with
    /// its reason (left out of the reply for one repo).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Vec<crate::remote::github_account::SkippedRepo>>,
    /// The single sources a whole-account add took in as promoted children
    /// (PR-12; left out of the reply for one repo and for a covered add).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopted: Option<Vec<crate::remote::adopt::AdoptedWire>>,
    /// The single sources in scope that stayed standalone, each with why
    /// (left out whenever `adopted` is).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_adopted: Option<Vec<crate::remote::adopt::NotAdoptedWire>>,
    /// What the promote did, when the add was a covered one (PR-12): the
    /// repo or folder a whole-account source covers was promoted out of it
    /// under this name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promoted: Option<crate::rpc::backend::RemotePromoteWire>,
    /// The repo this add left out because it has a local clone, with where
    /// the clone is: the source is then suspended. Left out when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_repos: Vec<SkippedRepoWire>,
}

/// The remote part of one `source.list` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListing {
    pub kind: String,
    pub repo: String,
    pub branch: Option<String>,
    pub cache: bool,
    pub cache_bytes: u64,
    /// What the clone's `.git` takes. `None` for a folder of a repo (its
    /// `subpath` is set): it has no clone slot, so there is no figure.
    pub git_bytes: Option<u64>,
    pub status: String,
    pub status_reason: Option<String>,
    pub index_done: usize,
    pub index_total: usize,
    pub last_sync_at: Option<i64>,
    /// Files of the clone that differ from the remote tip (G13); 0 for a
    /// source with no clone.
    pub not_pushed: u64,
    /// Commits of the tracked branch the clone lacks (G15).
    pub behind: u64,
    /// How many of `behind` are Tephra's own link-fix commits (E26).
    pub fix_behind: u64,
    /// A Drive source's unsent work (PR-11, G14); empty for any other.
    pub holds: DriveHolds,
    /// What a whole-account GitHub source or a whole-Drive source adds to
    /// its row: its scope and its count. `None` for a single repo or
    /// folder.
    pub whole: Option<WholeListing>,
    /// The repos left out of a GitHub source for a local clone, by `repo`.
    pub skipped_repos: Vec<SkippedRepoWire>,
}

/// The scope and the count of a whole-account source's `source.list` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeListing {
    /// The scope as words, without the kind: `all repos · forks off`,
    /// `all of Drive · shared with me off`.
    pub scope: String,
    /// Repos (GitHub) or folders (Drive).
    pub count: u64,
}

pub(crate) fn now_secs(clock: &dyn Clock) -> i64 {
    clock
        .now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The bytes of the regular files under `dir`, never following a symlink;
/// 0 when it is not there.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// A repo spec that names exactly one repository: `owner/repo`.
fn parse_one_repo(text: &str) -> Result<RepoRef, RegistryError> {
    let pick_one = || {
        refused(
            "pick_one_repo",
            format!(
                "\"{}\" is not one repository: give owner/repo (pick one repo: an owner alone, a \
                 wildcard, a URL or a path inside a repo is not one)",
                printable(text)
            ),
        )
    };
    if text.contains(['*', ':', ' ', '\\', '?', '#']) || text.matches('/').count() != 1 {
        return Err(pick_one());
    }
    RepoRef::parse(text).map_err(|_| pick_one())
}

/// `text` with control characters shown as `?`, for a message.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The refusal for an adapter error met while checking the repository or
/// the branch. The messages say what the person can do; none holds a token
/// (an adapter error never carries one).
fn refuse_remote(e: RemoteError, repo: &RepoRef, branch: Option<&str>) -> RegistryError {
    let full = repo.full_name();
    match e {
        RemoteError::AuthRejected => refused(
            "auth_required",
            "GitHub rejected the token (it may be revoked or expired): run `tephractl auth github` and try again",
        ),
        RemoteError::PermissionDenied => refused(
            "permission_denied",
            format!("the token is not allowed to read {full}"),
        ),
        RemoteError::NotFound => match branch {
            Some(b) => refused(
                "unknown_branch",
                format!("{full} has no branch \"{}\"", printable(b)),
            ),
            None => refused(
                "not_found",
                format!(
                    "{full} was not found: GitHub answers the same when the repository does not \
                     exist and when the token has no access to it"
                ),
            ),
        },
        RemoteError::InvalidInput(_) => refused(
            "unknown_branch",
            format!("{full} has no branch \"{}\"", printable(branch.unwrap_or(""))),
        ),
        RemoteError::Unexpected { status: 422 } if branch.is_some() => refused(
            "unknown_branch",
            format!(
                "{full} has no branch \"{}\"",
                printable(branch.unwrap_or(""))
            ),
        ),
        RemoteError::Moved { location } => refused(
            "repo_moved",
            format!(
                "{full} has moved to {}: add it under its new name",
                printable(&location)
            ),
        ),
        RemoteError::RateLimited { .. } => refused(
            "rate_limited",
            "GitHub is rate limiting this token: try again in a few minutes",
        ),
        other => RegistryError::Remote(RemoteAddError::Failed(format!(
            "could not reach GitHub: {other}"
        ))),
    }
}

/// One file of a repository's tree, as the index lists it: a symlink and a
/// submodule by name only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeItem {
    pub path: String,
    pub kind: &'static str,
    pub sha: String,
    pub size: Option<i64>,
}

impl TreeItem {
    pub(crate) fn as_new(&self) -> NewRemoteItem<'_> {
        NewRemoteItem {
            path: &self.path,
            kind: self.kind,
            sha: &self.sha,
            size: self.size,
            file_id: None,
            revision: None,
        }
    }
}

/// The files of a tree (directories are not items; an empty path or one
/// with a NUL is skipped).
pub(crate) fn tree_items(tree: &[TreeEntry]) -> Vec<TreeItem> {
    let mut items = Vec::with_capacity(tree.len());
    for entry in tree {
        if entry.path.is_empty() || entry.path.contains('\0') {
            continue;
        }
        let name_part = entry.path.rsplit('/').next().unwrap_or(&entry.path);
        let (kind, size) = match entry.kind {
            TreeEntryKind::Tree => continue,
            TreeEntryKind::Commit => (ITEM_KIND_SUBMODULE, None),
            TreeEntryKind::Blob if entry.mode == MODE_SYMLINK => {
                (ITEM_KIND_SYMLINK, entry.size.map(|s| s as i64))
            }
            TreeEntryKind::Blob => (
                kind_from_name(name_part).as_str(),
                entry.size.map(|s| s as i64),
            ),
        };
        items.push(TreeItem {
            path: entry.path.clone(),
            kind,
            sha: entry.sha.clone(),
            size,
        });
    }
    items
}

impl SourceRegistry {
    /// Gives the registry what it needs to add and index remote sources.
    /// Set once; a second call is ignored.
    pub fn set_remote_hub(self: &Arc<Self>, hub: Arc<RemoteHub>) {
        let _ = hub.registry.set(Arc::downgrade(self));
        if self.remote.set(hub.clone()).is_ok() {
            self.start_clone_checker(&hub);
            // The cache cap is enforced from here on (PR-8).
            self.start_eviction(hub);
        }
    }

    /// How many polls the remote pollers have finished since the daemon
    /// started (0 with no remote hub). See [`RemoteHub::polls_done`].
    pub fn remote_polls_done(&self) -> usize {
        self.remote.get().map_or(0, |h| {
            h.polls_done.load(std::sync::atomic::Ordering::SeqCst)
        })
    }

    /// Test-only (PR-13): `f` runs in every removal of a remote source that
    /// is not forced, after its workers are paused and before the unsent
    /// work is looked at for the last time. Does nothing with no hub.
    #[doc(hidden)]
    pub fn set_removal_pause_hook(&self, f: impl Fn() + Send + Sync + 'static) {
        if let Some(hub) = self.remote.get() {
            hub.set_removal_pause_hook(f);
        }
    }

    /// `name_taken` when a source (local or remote) already has this name,
    /// compared without regard to case. The one check every add call makes
    /// before it stores anything.
    pub(crate) fn ensure_name_free(&self, name: &str) -> Result<(), RegistryError> {
        let lowered = name.to_lowercase();
        let cache = self.cache.lock().unwrap();
        if cache
            .list_sources()?
            .iter()
            .any(|r| r.name.to_lowercase() == lowered)
        {
            return Err(refused(
                "name_taken",
                format!("a source named \"{name}\" (or differing only in case) already exists"),
            ));
        }
        Ok(())
    }

    /// `source.add_github`: registers ONE repository on ONE branch and takes
    /// its listing at one commit (see the module doc). Blocking: call it
    /// from a blocking thread.
    ///
    /// `branch` is the repository's default branch when `None`.
    ///
    /// With `repo_text` left out (`None`) the call is the whole-account
    /// form (`scope` holds its two switches): the name is checked
    /// (`invalid_name`, then `name_taken`), then the signed-in account is
    /// listed as one source (see [`crate::remote::github_account`]).
    /// `branch` and a switch turned off belong to the two forms
    /// respectively; [`crate::rpc::dispatch`] refuses the other
    /// combinations before this is reached, so this does not look at them.
    pub fn register_github(
        &self,
        name: &str,
        repo_text: Option<&str>,
        branch: Option<&str>,
        scope: GithubScope,
    ) -> Result<RemoteAddWire, RegistryError> {
        // 1. What needs no network.
        check_source_name(name).map_err(|why| {
            refused(
                "invalid_name",
                format!("\"{}\" is not a usable source name: {why}", printable(name)),
            )
        })?;
        let Some(repo_text) = repo_text else {
            self.ensure_name_free(name)?;
            let Some(hub) = self.remote.get().cloned() else {
                return Err(refused(
                    "auth_required",
                    "this daemon has no credential store, so no GitHub source can be added",
                ));
            };
            return self.register_whole_github(name, scope, &hub);
        };
        let repo = parse_one_repo(repo_text)?;
        if let Some(b) = branch {
            if b.is_empty() || b.chars().any(|c| c.is_control()) {
                return Err(refused(
                    "unknown_branch",
                    "the branch name is empty or unusable",
                ));
            }
        }
        self.ensure_name_free(name)?;
        // tephra-6: a clone made since the last check is found before
        // anything is decided. No lock is held here.
        self.run_clone_check_for_add();
        // PR-12: a repo a whole-account source covers is promoted out of it
        // under this name. Decided from the cache, before any request.
        if let Some(done) = self.covered_github_add(name, &repo, branch)? {
            return Ok(done);
        }
        let Some(hub) = self.remote.get().cloned() else {
            return Err(refused(
                "auth_required",
                "this daemon has no credential store, so no GitHub source can be added",
            ));
        };
        match credential_state(&*hub.store, Provider::Github) {
            CredentialState::SignedIn => {}
            CredentialState::SignedOut => {
                return Err(refused(
                    "auth_required",
                    "no GitHub token is stored: run `tephractl auth github` first",
                ))
            }
            CredentialState::AuthRequired(reason) => {
                return Err(refused(
                    "auth_required",
                    format!("the GitHub token cannot be read: {reason}"),
                ))
            }
        }

        // 2. The repository, the branch and the tree at one commit. A repo
        // with a local clone (tephra-6) is not listed: the source is stored
        // suspended.
        let adapter = hub.adapter.clone();
        let skipped = {
            let cache = self.cache.lock().unwrap();
            cache.is_skipped(repo.owner(), repo.name())?
        };
        let (branch_name, commit, etag, tree, account, spelled) = self.runtime.block_on(async {
            let info = adapter
                .get_repo(&repo)
                .await
                .map_err(|e| refuse_remote(e, &repo, None))?;
            // Who the token is, kept with the source so a whole-account
            // source added later adopts it only for the same account (F9).
            // Best effort: the repo was just read with this token, so a
            // failure here changes nothing about the add, and the account
            // stays unknown.
            let account = adapter.whoami().await.ok().map(|u| u.login);
            let spelled = info.full_name.clone();
            let branch_name = branch.map_or(info.default_branch, str::to_string);
            let head = match adapter.poll_ref(&repo, &branch_name, None).await {
                Ok(Conditional::Modified(head)) => head,
                Ok(Conditional::NotModified) => {
                    return Err(RegistryError::Remote(RemoteAddError::Failed(
                        "GitHub answered 'not modified' to an unconditional request".into(),
                    )))
                }
                // A repository with no commit: 0 files, nothing to index.
                Err(RemoteError::Unexpected { status: 409 }) => {
                    return Ok((
                        branch_name,
                        String::new(),
                        None,
                        Vec::new(),
                        account,
                        spelled,
                    ))
                }
                Err(e) => return Err(refuse_remote(e, &repo, Some(&branch_name))),
            };
            if skipped {
                return Ok((
                    branch_name,
                    String::new(),
                    None,
                    Vec::new(),
                    account,
                    spelled,
                ));
            }
            let tree = full_tree(&*adapter, &repo, &head.sha)
                .await
                .map_err(|e| refuse_remote(e, &repo, Some(&branch_name)))?;
            Ok::<_, RegistryError>((
                branch_name,
                head.sha,
                head.etag,
                tree.entries,
                account,
                spelled,
            ))
        })?;

        // 3. The listing, as rows: a symlink and a submodule by name only.
        let listed = tree_items(&tree);
        let mut items: Vec<NewRemoteItem<'_>> = listed.iter().map(TreeItem::as_new).collect();
        let (files, commit, mut primary) = {
            let cache = self.cache.lock().unwrap();
            // PR-12: a whole-account source stored while this repo was
            // listed may cover it now. The repo is then in exactly one
            // source: this add is refused, and adding it again promotes it.
            Self::ensure_not_covered_now(&cache, &repo, &branch_name)?;
            // A clone may have come or gone while GitHub answered.
            let primary = skipped_repo(&cache, repo.owner(), repo.name())?;
            let empty = skipped || primary.is_some();
            let (commit, etag) = if empty {
                items.clear();
                (String::new(), None)
            } else {
                (commit, etag)
            };
            let now = now_secs(&*hub.clock);
            let new = NewRemoteSource {
                name,
                kind: GITHUB_KIND,
                target: &repo.full_name(),
                branch: Some(&branch_name),
                cursor: &encode_cursor(&commit, etag.as_deref()),
                now,
            };
            retry_cache_on_busy(&self.gate, || {
                cache.add_remote_source_for(&new, &items, MAX_INDEXED_BYTES, account.as_deref())?;
                // Stored suspended: nothing to index, and the poller reads
                // the tree once no clone is left.
                if empty {
                    cache.set_remote_index_complete(name, true, now)?;
                    cache.set_remote_status(name, STATUS_ACTIVE, None, None)?;
                }
                Ok(())
            })?;
            (items.len(), commit, primary)
        };
        tracing::info!(source = %name, repo = %repo.full_name(), branch = %branch_name, files, "remote source added");

        // 4. Tell the clients, then read the text in the background.
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Added, name)]);
        if let Some(primary) = &mut primary {
            primary.repo = spelled;
            mark_offline(primary);
        } else if !skipped {
            self.spawn_remote_index(name);
        }
        self.spawn_remote_poll(name);
        let (status, progress) = {
            let cache = self.cache.lock().unwrap();
            (
                cache
                    .remote_source(name)?
                    .map_or_else(|| STATUS_ACTIVE.to_string(), |r| r.status),
                cache.remote_index_progress(name, MAX_INDEXED_BYTES)?,
            )
        };
        let status = if skipped || primary.is_some() {
            status
        } else {
            STATUS_INDEXING.to_string()
        };
        Ok(RemoteAddWire {
            name: name.to_string(),
            kind: GITHUB_KIND,
            repo: repo.full_name(),
            branch: branch_name,
            commit,
            files,
            status,
            index_done: progress.done,
            index_total: progress.total,
            repos: None,
            skipped: None,
            adopted: None,
            not_adopted: None,
            promoted: None,
            skipped_repos: primary.into_iter().collect(),
        })
    }

    /// Starts the background first index of the remote source `name`, if
    /// the registry has a hub. One run per call: a caller starts it once
    /// per source per start.
    pub fn spawn_remote_index(&self, name: &str) {
        // A whole-account source is read by the same job: `IndexJob::index`
        // hands it to the account indexer (`remote::account_index`), one
        // tarball per repo. A whole-Drive source's listing is already
        // stored, so the Drive indexer reads its pending files, across all
        // three roots, each once.
        let Some(hub) = self.remote.get().cloned() else {
            tracing::warn!(source = %name, "no remote hub: the source is listed but not indexed");
            return;
        };
        let job = IndexJob::new(
            name,
            self.cache_path.clone(),
            self.gate.clone(),
            self.events_tx.clone(),
            hub,
        );
        self.runtime.spawn(job.run());
    }

    /// Start-up for the remote sources: makes again the rows a schema
    /// rebuild dropped (from `remote_items`, with no remote call), then
    /// indexes again from scratch every source whose first index was cut
    /// short or whose cursor row is lost. A source whose index is complete
    /// costs no adapter call.
    ///
    /// A directory under `remote/` that no source owns (a removal cut short
    /// after its rows went) is deleted.
    ///
    /// No download survives a restart: an item that says `downloading` is
    /// `remote` again and the temporary files of a fetch that was cut off
    /// are swept ([`SourceRegistry::clean_up_after_downloads`]).
    pub fn resume_remote_sources(&self) {
        if let Some(hub) = self.remote.get() {
            // A removal cut short between its two deletes (PR-13).
            self.complete_remote_unpromotes();
            self.remove_orphan_remote_dirs(hub);
            // A promote of a repo or folder cut off before its cached files
            // moved (PR-9).
            self.complete_remote_promotes();
            self.clean_up_after_downloads(hub);
            self.reconcile_cache_copies();
        }
        // The pins' downloads go on where a restart cut them off (PR-12).
        self.resume_pin_downloads();
        let rows = {
            let cache = self.cache.lock().unwrap();
            match cache.remote_sources() {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(error = %e, "could not list the remote sources at start");
                    return;
                }
            }
        };
        for row in rows {
            // A whole-account GitHub source is kept current by its own poller
            // (`remote::poll::account`). Its rows are made again from its items when a rebuild
            // dropped them, and a first index that did not finish goes on:
            // the account indexer reads again, from scratch, every repo
            // whose pass did not finish and sends no request for a repo
            // that did. Nothing is reset here, so a finished repo keeps
            // its rows.
            if row.kind == GITHUB_KIND && row.target == WHOLE_ACCOUNT_TARGET {
                let (restored, complete) = {
                    let cache = self.cache.lock().unwrap();
                    let restored = retry_cache_on_busy(&self.gate, || {
                        cache.restore_remote_units(&row.name, MAX_INDEXED_BYTES)
                    });
                    let complete = matches!(
                        cache.remote_cursor(&row.name),
                        Ok(Some(c)) if c.index_complete
                    );
                    (restored, complete)
                };
                if let Err(e) = restored {
                    tracing::warn!(source = %row.name, error = %e, "could not restore a whole-account source");
                    continue;
                }
                if !complete {
                    tracing::info!(source = %row.name, "the first index did not finish; each repo it did not finish is read again from scratch");
                    self.spawn_remote_index(&row.name);
                }
                // Kept current from the account list (`remote::poll::account`).
                self.spawn_remote_poll(&row.name);
                continue;
            }
            // A whole-Drive source is kept current by its own poller
            // (`remote::poll::drive_whole`). Its rows are made again from
            // its items when a rebuild dropped them. A first index that did
            // not finish reads again only the files not read yet. A listing
            // cut off before it was stored is made again by the poller, at
            // once (its target is not a folder id, so the single-root
            // recovery below must not see it).
            if row.kind == DRIVE_KIND && row.target == crate::remote_drive::WHOLE_DRIVE_TARGET {
                let (restored, complete, listing_cut_off) = {
                    let cache = self.cache.lock().unwrap();
                    let restored = retry_cache_on_busy(&self.gate, || {
                        cache.restore_remote_units(&row.name, MAX_INDEXED_BYTES)
                    });
                    let complete = matches!(
                        cache.remote_cursor(&row.name),
                        Ok(Some(c)) if c.index_complete
                    );
                    let cut = cache.remote_listing_pending(&row.name).unwrap_or(false);
                    (restored, complete, cut)
                };
                if let Err(e) = restored {
                    tracing::warn!(source = %row.name, error = %e, "could not restore a whole-Drive source");
                    continue;
                }
                if !complete && !listing_cut_off {
                    tracing::info!(source = %row.name, "the first index did not finish; the files not read yet are read");
                    self.spawn_remote_index(&row.name);
                }
                self.spawn_remote_poll(&row.name);
                continue;
            }
            // A Drive source cut off while its folder was listed has its
            // feed position and no listing: the poller lists it again from
            // scratch (`recover_drive`), so nothing is reset here.
            let listing_cut_off = {
                let cache = self.cache.lock().unwrap();
                cache.remote_listing_pending(&row.name).unwrap_or(false)
            };
            if row.kind == DRIVE_KIND && listing_cut_off {
                tracing::info!(source = %row.name, "the listing was cut short; the source is listed again from scratch");
                self.spawn_remote_poll(&row.name);
                continue;
            }
            // A source whose cursor row is lost, or whose first index was
            // cut short (a kill), is read again from scratch: nothing it
            // has read is trusted to be current.
            let from_scratch = {
                let cache = self.cache.lock().unwrap();
                match cache.remote_cursor(&row.name) {
                    Ok(Some(c)) => (!c.index_complete).then_some("the first index was cut short"),
                    Ok(None) => Some("the cursor row was lost"),
                    Err(_) => None,
                }
            };
            if let Some(why) = from_scratch {
                let now = self.remote.get().map_or(0, |h| now_secs(&*h.clock));
                let reset = {
                    let cache = self.cache.lock().unwrap();
                    // A Drive source's feed position was stored before its
                    // first listing and is still good after a cut-short
                    // index: it is kept, so what changed meanwhile is in the
                    // feed once the index is done (E8). A lost cursor row
                    // has none to keep.
                    let kept = (row.kind == DRIVE_KIND)
                        .then(|| cache.remote_poll_state(&row.name).ok().flatten())
                        .flatten()
                        .and_then(|s| s.commit);
                    retry_cache_on_busy(&self.gate, || {
                        let done = cache.reset_remote_index(&row.name, now, MAX_INDEXED_BYTES)?;
                        if let (true, Some(token)) = (done, &kept) {
                            cache.set_remote_poll_state(&row.name, token, None, now)?;
                        }
                        Ok(done)
                    })
                };
                match reset {
                    Ok(_) => {
                        tracing::info!(source = %row.name, "{why}; the source is indexed again from scratch");
                        self.spawn_remote_index(&row.name);
                        self.spawn_remote_poll(&row.name);
                    }
                    Err(e) => {
                        tracing::warn!(source = %row.name, error = %e, "could not reset a remote source that must be indexed again");
                    }
                }
                continue;
            }
            let restored = {
                let cache = self.cache.lock().unwrap();
                retry_cache_on_busy(&self.gate, || {
                    cache.restore_remote_units(&row.name, MAX_INDEXED_BYTES)
                })
            };
            match restored {
                Ok(true) => {
                    tracing::info!(source = %row.name, "remote source rows made again from its items")
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(source = %row.name, error = %e, "could not restore a remote source");
                    continue;
                }
            }
            self.spawn_remote_poll(&row.name);
        }
    }

    /// The remote part of the `source.list` row of `row`, from the cache
    /// alone. `None` for a local source.
    pub(crate) fn remote_listing_of(
        &self,
        cache: &Cache,
        source: &RemoteSourceRow,
    ) -> Option<RemoteListing> {
        let progress = cache
            .remote_index_progress(&source.name, MAX_INDEXED_BYTES)
            .ok()?;
        let clone = cache.remote_clone_state(&source.name).ok().flatten();
        let whole = whole_listing(cache, source);
        Some(RemoteListing {
            kind: source.kind.clone(),
            repo: source.target.clone(),
            branch: source.branch.clone(),
            cache: source.cache,
            cache_bytes: cache.remote_cache_bytes(&source.name).unwrap_or(0),
            git_bytes: if source.subpath.is_some() {
                None
            } else {
                Some(
                    self.remote
                        .get()
                        .map_or(0, |hub| hub.git_bytes(&source.name)),
                )
            },
            status: source.status.clone(),
            status_reason: source.status_reason.clone(),
            index_done: progress.done,
            index_total: progress.total,
            last_sync_at: source.last_sync_at,
            not_pushed: clone.as_ref().map_or(0, |c| c.not_pushed),
            behind: clone.as_ref().map_or(0, |c| c.behind),
            fix_behind: cache.remote_clone_fix_behind(&source.name).unwrap_or(0),
            holds: if source.kind == "drive" {
                cache.drive_holds(&source.name).unwrap_or_default()
            } else {
                DriveHolds::default()
            },
            whole,
            skipped_repos: skipped_listing(cache, source),
        })
    }
}

/// The skipped repos a GitHub source's `source.list` row names, sorted by
/// `repo`: for a whole account, those its repo rows list (in GitHub's
/// spelling); for a one-repo or repo-folder source, its own repo if it is
/// suspended. Empty for any other source. `offline` is not final: the caller
/// looks at the disk once the cache connection is closed.
fn skipped_listing(cache: &Cache, source: &RemoteSourceRow) -> Vec<SkippedRepoWire> {
    if source.kind != GITHUB_KIND {
        return Vec::new();
    }
    let repos: Vec<(String, String)> = if source.target == WHOLE_ACCOUNT_TARGET {
        cache
            .remote_account_repos(&source.name)
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.owner, r.repo))
            .collect()
    } else {
        RepoRef::parse(&source.target)
            .map(|r| vec![(r.owner().to_string(), r.name().to_string())])
            .unwrap_or_default()
    };
    let mut skipped: Vec<SkippedRepoWire> = repos
        .iter()
        .filter_map(|(owner, repo)| skipped_repo(cache, owner, repo).ok().flatten())
        .collect();
    skipped.sort_by(|a, b| a.repo.cmp(&b.repo));
    skipped
}

/// The scope and count of `source` when it is a whole-account GitHub source
/// (`target` `@account`) or a whole-Drive source (`@drive`), else `None`.
/// The switches come from the source's `remote_source_options` row (all on
/// when it has none); the count is the repos of its last listing that are
/// not skipped (GitHub) or the folders its items sit in (Drive).
fn whole_listing(cache: &Cache, source: &RemoteSourceRow) -> Option<WholeListing> {
    const SEP: &str = " · ";
    let options = cache.remote_source_options(&source.name).ok().flatten();
    let on =
        |pick: fn(&tephra_cache::RemoteSourceOptions) -> bool| options.as_ref().is_none_or(pick);
    match (source.kind.as_str(), source.target.as_str()) {
        (GITHUB_KIND, WHOLE_ACCOUNT_TARGET) => {
            let mut parts = vec!["all repos"];
            if !on(|o| o.include_forks) {
                parts.push("forks off");
            }
            if !on(|o| o.include_orgs) {
                parts.push("orgs off");
            }
            Some(WholeListing {
                scope: parts.join(SEP),
                count: cache.remote_account_repo_count(&source.name).unwrap_or(0),
            })
        }
        (DRIVE_KIND, crate::remote_drive::WHOLE_DRIVE_TARGET) => {
            let mut parts = vec!["all of Drive"];
            if !on(|o| o.include_shared_drives) {
                parts.push("shared drives off");
            }
            if !on(|o| o.include_shared_with_me) {
                parts.push("shared with me off");
            }
            Some(WholeListing {
                scope: parts.join(SEP),
                count: cache.remote_folder_count(&source.name).unwrap_or(0),
            })
        }
        _ => None,
    }
}

/// One background first index (and the catch-up of a poll that left files
/// unread).
pub(crate) struct IndexJob {
    pub(crate) name: String,
    cache_path: PathBuf,
    /// The job's one connection, opened on first use (a connection per
    /// file would cost more than the file's rows).
    conn: Arc<std::sync::Mutex<Option<Cache>>>,
    /// A reason is set on the source (a rate-limit wait): the next
    /// successful read clears it, and only then is there a write to do.
    pub(crate) reason_set: std::sync::atomic::AtomicBool,
    gate: Arc<WriterGate>,
    events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    pub(crate) hub: Arc<RemoteHub>,
    /// The job runs inside a poll of a whole-account source: the poll tells
    /// the clients once, so the job says nothing, and a rate limit ends the
    /// pass (the poll shows it and waits) instead of being waited out here.
    from_poll: bool,
    /// When a pass of a poll was stopped by a rate limit: the time it lifts.
    limited_until: Arc<std::sync::Mutex<Option<SystemTime>>>,
}

/// The job's one cache connection and what it needs to use it, cheap to
/// clone into a blocking task.
#[derive(Clone)]
pub(crate) struct DbHandle {
    path: PathBuf,
    gate: Arc<WriterGate>,
    name: String,
    conn: Arc<std::sync::Mutex<Option<Cache>>>,
}

impl DbHandle {
    /// Runs `f` on the job's connection (opened on first use), under the
    /// writer gate, retried while the database is busy. Blocking.
    pub(crate) fn run<T>(
        &self,
        f: impl Fn(&Cache, &str) -> Result<T, tephra_cache::CacheError>,
    ) -> Result<T, String> {
        let mut slot = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(Cache::open(&self.path).map_err(|e| e.to_string())?);
        }
        let cache = slot.as_ref().expect("opened above");
        retry_cache_on_busy(&self.gate, || f(cache, &self.name)).map_err(|e| e.to_string())
    }
}

/// How a pass over the pending files ended.
pub(crate) enum PassEnd {
    Done,
    /// Stopped (the failure is recorded on the source). Another run, from
    /// the source's poller or the next start, reads what is left.
    Stopped,
}

/// What one [`IndexJob::run`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// Another job was already reading this source: nothing was done.
    Skipped,
    /// Every pending file was read; the source is `active`.
    Finished,
    /// Stopped before the end (offline, a rejected token, a failure).
    Stopped,
}

/// Holds a source's place among the running index jobs.
struct IndexingSlot {
    hub: Arc<RemoteHub>,
    name: String,
}

impl Drop for IndexingSlot {
    fn drop(&mut self) {
        self.hub
            .indexing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.name);
    }
}

impl IndexJob {
    pub(crate) fn new(
        name: &str,
        cache_path: PathBuf,
        gate: Arc<WriterGate>,
        events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
        hub: Arc<RemoteHub>,
    ) -> Self {
        IndexJob {
            name: name.to_string(),
            cache_path,
            conn: Arc::new(std::sync::Mutex::new(None)),
            reason_set: std::sync::atomic::AtomicBool::new(false),
            gate,
            events_tx,
            hub,
            from_poll: false,
            limited_until: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The job as a poll of a whole-account source runs it for the repos
    /// the poll found: silent, and stopped (not waiting) by a rate limit.
    /// The poll keeps [`IndexJob::limit_cell`] to learn when it lifts.
    pub(crate) fn for_poll(mut self) -> Self {
        self.from_poll = true;
        self
    }

    /// Where a rate limit that stopped the pass is noted (see
    /// [`IndexJob::for_poll`]); read it after `run` has consumed the job.
    pub(crate) fn limit_cell(&self) -> Arc<std::sync::Mutex<Option<SystemTime>>> {
        self.limited_until.clone()
    }

    pub(crate) fn note_limit(&self, until: SystemTime) {
        *self.limited_until.lock().unwrap_or_else(|p| p.into_inner()) = Some(until);
    }

    pub(crate) fn is_from_poll(&self) -> bool {
        self.from_poll
    }

    /// Runs the whole first index, unless another job is reading this
    /// source. Never panics the runtime: every failure is recorded on the
    /// source and logged.
    pub(crate) async fn run(self) -> RunEnd {
        let name = self.name.clone();
        let first = self
            .hub
            .indexing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.clone());
        if !first {
            return RunEnd::Skipped;
        }
        let _slot = IndexingSlot {
            hub: self.hub.clone(),
            name: name.clone(),
        };
        match self.index().await {
            Ok(PassEnd::Done) => {
                tracing::info!(source = %name, "first index finished");
                RunEnd::Finished
            }
            Ok(PassEnd::Stopped) => {
                tracing::warn!(source = %name, "first index stopped; the source's poller tries again");
                RunEnd::Stopped
            }
            Err(e) => {
                tracing::warn!(source = %name, error = %e, "first index failed");
                let _ = self
                    .db(move |c, name| c.set_remote_status(name, STATUS_INDEXING, Some(&e), None))
                    .await;
                RunEnd::Stopped
            }
        }
    }

    /// Runs `f` with a fresh cache connection on the blocking pool, under
    /// the writer gate (retried on a busy database).
    pub(crate) async fn db<T: Send + 'static>(
        &self,
        f: impl Fn(&Cache, &str) -> Result<T, tephra_cache::CacheError> + Send + 'static,
    ) -> Result<T, String> {
        let handle = self.db_handle();
        tokio::task::spawn_blocking(move || handle.run(f))
            .await
            .map_err(|e| e.to_string())?
    }

    /// The job's connection, for code that is already on the blocking pool
    /// (the account indexer writes a file from inside the tarball reader's
    /// sink, so it cannot await [`IndexJob::db`]).
    pub(crate) fn db_handle(&self) -> DbHandle {
        DbHandle {
            path: self.cache_path.clone(),
            gate: self.gate.clone(),
            name: self.name.clone(),
            conn: self.conn.clone(),
        }
    }

    pub(crate) fn announce(&self) {
        if self.from_poll {
            return;
        }
        let _ = self.events_tx.send(DaemonEvent::SourceChanged {
            source: self.name.clone(),
            paths: Vec::new(),
            fixes: Vec::new(),
        });
    }

    async fn index(&self) -> Result<PassEnd, String> {
        let source = self
            .db(|c, n| c.remote_source(n))
            .await?
            .ok_or_else(|| "the source is gone".to_string())?;
        if source.kind == DRIVE_KIND {
            return Ok(if self.index_drive(&source).await? {
                PassEnd::Done
            } else {
                PassEnd::Stopped
            });
        }
        if source.kind == GITHUB_KIND && source.target == WHOLE_ACCOUNT_TARGET {
            return self.index_account(&source).await;
        }
        let repo = RepoRef::parse(&source.target).map_err(|e| e.to_string())?;
        // A suspended source reads nothing (tephra-6).
        if self.is_suspended().await? {
            return Ok(PassEnd::Stopped);
        }
        // A run after a stop starts on a source that says `offline` or
        // `auth_required`: its first good read puts `indexing` back.
        if source.status == STATUS_OFFLINE || source.status == STATUS_AUTH_REQUIRED {
            self.reason_set
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let pending = self
            .db(|c, n| c.remote_pending_items(n, MAX_INDEXED_BYTES))
            .await?;
        let mut since_announce = 0usize;
        for item in pending {
            let Some(sha) = item.sha.clone() else {
                continue;
            };
            let read = self.read_blob(&repo, &sha).await;
            // A clone found while the read waited: nothing of it is stored,
            // no error either, and nothing more is asked for.
            if self.is_suspended().await? {
                return Ok(PassEnd::Stopped);
            }
            let bytes = match read {
                Ok(bytes) => bytes,
                Err(ReadStop::Gone) => {
                    let path = item.path.clone();
                    self.db(move |c, n| c.set_remote_item_reason(n, &path, Some("not_found")))
                        .await?;
                    continue;
                }
                Err(ReadStop::AuthRejected) => {
                    self.stop_with(
                        &source,
                        STATUS_AUTH_REQUIRED,
                        "GitHub rejected the token: run `tephractl auth github`".to_string(),
                    )
                    .await?;
                    return Ok(PassEnd::Stopped);
                }
                // The remote cannot be reached: the source is `offline`, as
                // a failed poll makes it, and the poller reads again.
                Err(ReadStop::Offline(why)) => {
                    self.stop_with(&source, STATUS_OFFLINE, why).await?;
                    return Ok(PassEnd::Stopped);
                }
                Err(ReadStop::Failed(why)) => {
                    self.db(move |c, n| c.set_remote_status(n, STATUS_INDEXING, Some(&why), None))
                        .await?;
                    return Ok(PassEnd::Stopped);
                }
                Err(ReadStop::Shutdown) => return Ok(PassEnd::Stopped),
            };
            let path = item.path.clone();
            // The bytes are parsed on the blocking pool, written, and
            // dropped there.
            self.write_one(path, bytes).await?;
            since_announce += 1;
            if since_announce >= 200 {
                since_announce = 0;
                self.announce();
            }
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

    /// The source's repo has a local clone.
    async fn is_suspended(&self) -> Result<bool, String> {
        self.db(|c, n| match c.remote_source(n)? {
            Some(source) => is_suspended(c, &source),
            None => Ok(false),
        })
        .await
    }

    /// Records why the pass stops (the status and its reason) and tells the
    /// clients when that is news. Nothing is written for a status the source
    /// already has: a poller that tries again every interval while the
    /// remote stays away leaves the index and the row alone.
    pub(crate) async fn stop_with(
        &self,
        source: &RemoteSourceRow,
        status: &'static str,
        reason: String,
    ) -> Result<(), String> {
        let unchanged =
            source.status == status && source.status_reason.as_deref() == Some(reason.as_str());
        if unchanged {
            return Ok(());
        }
        self.db(move |c, n| c.set_remote_status(n, status, Some(&reason), None))
            .await?;
        self.announce();
        Ok(())
    }

    /// Writes the rows of one file from its bytes, or notes it is an LFS
    /// pointer and keeps it by name. The file's rows go in one transaction:
    /// a reader sees the file as it was or whole, and a kill leaves no unit
    /// with a content hash and part of its rows.
    async fn write_one(&self, path: String, bytes: Vec<u8>) -> Result<(), String> {
        // The bytes move into the blocking task, are parsed there and
        // dropped there.
        self.db(move |cache, name| write_file(cache, name, &path, &bytes))
            .await
    }

    /// One blob, with the waits a rate limit asks for and a few tries for a
    /// failure that may pass. A rate limit loses nothing and marks nothing
    /// broken.
    async fn read_blob(&self, repo: &RepoRef, sha: &str) -> Result<Vec<u8>, ReadStop> {
        let mut tries = 0;
        loop {
            match self.hub.adapter.get_blob(repo, sha).await {
                Ok(bytes) => {
                    if self
                        .reason_set
                        .swap(false, std::sync::atomic::Ordering::Relaxed)
                    {
                        let _ = self
                            .db(|c, n| c.set_remote_status(n, STATUS_INDEXING, None, None))
                            .await;
                    }
                    return Ok(bytes);
                }
                Err(RemoteError::RateLimited { retry_at }) => {
                    self.wait_out(retry_at).await?;
                }
                Err(RemoteError::NotFound) => return Err(ReadStop::Gone),
                Err(RemoteError::AuthRejected) => return Err(ReadStop::AuthRejected),
                Err(e @ (RemoteError::Unreachable(_) | RemoteError::Server { .. })) => {
                    tries += 1;
                    if tries >= READ_TRIES {
                        return Err(ReadStop::Offline(crate::remote::poll::offline_reason(&e)));
                    }
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(tries))).await;
                }
                Err(e) => return Err(ReadStop::Failed(format!("could not read from GitHub: {e}"))),
            }
        }
    }

    /// Sleeps until `retry_at`, noting it on the source (status stays
    /// `indexing`).
    pub(crate) async fn wait_out(&self, retry_at: SystemTime) -> Result<(), ReadStop> {
        let secs = retry_at
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let reason = format!(
            "rate limited by GitHub; reading resumes at {}",
            hhmm_utc(secs)
        );
        self.reason_set
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .db(move |c, n| c.set_remote_status(n, STATUS_INDEXING, Some(&reason), None))
            .await;
        loop {
            let left = retry_at
                .duration_since(self.hub.clock.now())
                .unwrap_or_default();
            if left.is_zero() {
                return Ok(());
            }
            if self.source_gone().await {
                return Err(ReadStop::Shutdown);
            }
            tokio::time::sleep(left.min(RATE_LIMIT_SLICE)).await;
        }
    }

    pub(crate) async fn source_gone(&self) -> bool {
        matches!(self.db(|c, n| c.remote_source(n)).await, Ok(None))
    }
}

pub(crate) enum ReadStop {
    /// The blob is no longer there.
    Gone,
    AuthRejected,
    /// GitHub cannot be reached (a connect error, a timeout, a 5xx), with
    /// the reason the source shows.
    Offline(String),
    Failed(String),
    Shutdown,
}

/// Writes the rows of one file from its bytes, or notes it is an LFS
/// pointer and keeps it by name. Nothing is written unless the file still
/// has its `remote_items` row (a skipped repo's are gone) and that row is not
/// a kept edited copy. The file's rows go in ONE transaction: a reader sees
/// the file as it was or whole, and a kill leaves no unit with a content
/// hash and part of its rows. Shared by the one-repo indexer and the account
/// indexer.
pub(crate) fn write_file(
    cache: &Cache,
    name: &str,
    path: &str,
    bytes: &[u8],
) -> Result<(), tephra_cache::CacheError> {
    let Some(row) = cache.get_source(name)? else {
        return Ok(());
    };
    let tx = cache.connection().unchecked_transaction()?;
    match cache.remote_item_reason(name, path)? {
        None => return Ok(()),
        Some(reason) if tephra_cache::is_kept_reason(reason.as_deref()) => return Ok(()),
        Some(_) => {}
    }
    if is_lfs_pointer(bytes) {
        cache.set_remote_item_reason(name, path, Some(REASON_LFS_POINTER))?;
    } else {
        crate::scan::write_remote_unit(cache, row.id, path, bytes)
            .map_err(crate::scan::cache_error_of)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn is_lfs_pointer(bytes: &[u8]) -> bool {
    bytes.len() <= LFS_POINTER_MAX_BYTES && bytes.starts_with(LFS_POINTER_PREFIX)
}

/// `HH:MM` (UTC) of a Unix time in seconds.
pub(crate) fn hhmm_utc(secs: u64) -> String {
    let day = secs % 86_400;
    format!("{:02}:{:02} UTC", day / 3600, (day % 3600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_repo_means_exactly_owner_slash_repo() {
        assert!(parse_one_repo("danrfletcher/atlas").is_ok());
        assert!(parse_one_repo("a.b/c_d-e").is_ok());
        for bad in [
            "danrfletcher",
            "danrfletcher/*",
            "*/*",
            "https://github.com/danrfletcher",
            "https://github.com/danrfletcher/atlas",
            "owner/repo/extra",
            "",
            "/",
            "owner/",
            "/repo",
            "owner/re po",
            "owner/..",
        ] {
            let err = parse_one_repo(bad).expect_err(bad);
            assert!(
                matches!(
                    &err,
                    RegistryError::Remote(RemoteAddError::Refused {
                        reason: "pick_one_repo",
                        ..
                    })
                ),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn an_lfs_pointer_is_a_short_file_that_starts_with_the_spec_line() {
        let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 12\n";
        assert!(is_lfs_pointer(pointer));
        assert!(!is_lfs_pointer(b"# a readme\n"));
        let mut long = pointer.to_vec();
        long.extend(vec![b'x'; LFS_POINTER_MAX_BYTES]);
        assert!(!is_lfs_pointer(&long));
    }

    #[test]
    fn hhmm_is_utc_wall_time() {
        assert_eq!(hhmm_utc(0), "00:00 UTC");
        assert_eq!(hhmm_utc(13 * 3600 + 7 * 60 + 59), "13:07 UTC");
    }

    #[test]
    fn a_file_is_written_only_while_its_item_row_stands_and_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let item = |path: &'static str| tephra_cache::NewRemoteItem {
            revision: None,
            path,
            kind: "prose",
            sha: "abc",
            size: Some(5),
            file_id: None,
        };
        let id = cache
            .add_remote_source(
                &tephra_cache::NewRemoteSource {
                    name: "one",
                    kind: "github",
                    target: "dan/repo",
                    branch: Some("main"),
                    cursor: "c",
                    now: 1,
                },
                &[item("a.md"), item("kept.md")],
                MAX_INDEXED_BYTES,
            )
            .unwrap();
        cache
            .set_remote_item_reason(
                "one",
                "kept.md",
                Some(tephra_cache::REASON_DELETED_ON_REMOTE),
            )
            .unwrap();
        let pointer: &[u8] =
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 12\n";
        let hashed = |path: &str| {
            cache
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM units \
                     WHERE source_id = ?1 AND rel_path = ?2 AND hash IS NOT NULL",
                    rusqlite::params![id, path],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        let reason = |path: &str| cache.remote_item_reason("one", path).unwrap();

        // The item row is gone (the repo was skipped).
        write_file(&cache, "one", "gone.md", b"# x\n").unwrap();
        assert_eq!((hashed("gone.md"), reason("gone.md")), (0, None));
        // A kept edited copy keeps its reason, LFS pointer or not.
        for bytes in [b"# x\n".as_slice(), pointer] {
            write_file(&cache, "one", "kept.md", bytes).unwrap();
            assert_eq!(hashed("kept.md"), 0);
            assert_eq!(
                reason("kept.md"),
                Some(Some(tephra_cache::REASON_DELETED_ON_REMOTE.to_string()))
            );
        }
        write_file(&cache, "one", "a.md", b"# x\n").unwrap();
        assert_eq!(hashed("a.md"), 1);
        write_file(&cache, "one", "a.md", pointer).unwrap();
        assert_eq!(reason("a.md"), Some(Some(REASON_LFS_POINTER.to_string())));
    }
}
