//! The two backend seams the RPC dispatch table (`dispatch.rs`) calls
//! through, rather than depending directly on `tephra_graph::UnitGraph`
//! or `crate::registry::SourceRegistry` — so every test in this PR
//! (and the spec's own "mocked at the trait/function-pointer
//! boundary" requirement) can substitute an in-memory fake for either
//! one without a real cache, filesystem walk, or watcher (PR-2/PR-4
//! are not exercised by this crate's RPC tests).
//!
//! This module adds no new graph or registry *logic* (F4): both
//! trait implementations below for the real types are one-line calls
//! into already-implemented PR-4/PR-5 methods, plus small `Serialize`
//! wire-shape structs ([`ScanStatsWire`], [`SourceRowWire`]) because
//! `tephrad::scan::ScanStats` and `tephra_cache::SourceRow` don't
//! derive `Serialize` themselves (and this PR does not touch those
//! other crates' structs to add it).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::Serialize;

use tephra_cache::{Cache, SourceRow, SourceStatus};
use tephra_graph::{Edge, ResolveError, ResolveResult, UnitGraph};

use crate::registry::{RegistryError, SourceListing, SourceRegistry};
use crate::remote_drive::DriveScope;
use crate::remote_github::GithubScope;
use crate::scan::ScanStats;
pub use crate::search::all_blocks::AllBlocksHitWire;
pub use crate::search::in_file::InFileSearchWire;
pub use crate::search::{SearchError, SearchHitWire};
pub use crate::unit_list::{UnitEntryWire, UnitListError, UnitListWire};

/// `unit.resolve_link` / `graph.get_*` (G4), behind a trait so tests
/// substitute a canned in-memory fixture for PR-5's real
/// [`UnitGraph`].
pub trait GraphBackend: Send + Sync {
    fn resolve_link(
        &self,
        raw: &str,
        default_source: Option<&str>,
    ) -> Result<ResolveResult, ResolveError>;
    fn get_backlinks(&self, id: &str) -> Vec<Edge>;
    /// Same lookup as [`GraphBackend::get_backlinks`], but without
    /// its query-display dedup (T1 review finding): a referring file
    /// that links to `id` more than once, via a different link kind
    /// or a differently-spelled raw target, must have *every* such
    /// occurrence found and rewritten, not just whichever one
    /// `get_backlinks`'s dedup happens to keep. Defaults to
    /// `get_backlinks` itself — correct for a test double that never
    /// populates more than one edge per `(from, resolved-target)`
    /// pair anyway — and is overridden by the real
    /// [`UnitGraph`]/[`SharedGraph`] backends below, which do need the
    /// distinction.
    fn get_backlinks_all(&self, id: &str) -> Vec<Edge> {
        self.get_backlinks(id)
    }
    fn get_forward_links(&self, id: &str) -> Vec<Edge>;
    fn get_edges(&self) -> Vec<Edge>;
    /// The new text of each wikilink of `edges` whose scope is a GitHub
    /// source, for the file moving from `old_id` to `new_id`
    /// ([`crate::fix::github_forms`]). Empty for a backend with no
    /// GitHub names.
    fn github_forms(
        &self,
        _edges: &[Edge],
        _old_id: &str,
        _new_id: &str,
    ) -> BTreeMap<(String, String), String> {
        BTreeMap::new()
    }
}

impl GraphBackend for UnitGraph {
    fn resolve_link(
        &self,
        raw: &str,
        default_source: Option<&str>,
    ) -> Result<ResolveResult, ResolveError> {
        UnitGraph::resolve_link(self, raw, default_source)
    }
    fn get_backlinks(&self, id: &str) -> Vec<Edge> {
        UnitGraph::get_backlinks(self, id)
    }
    fn get_backlinks_all(&self, id: &str) -> Vec<Edge> {
        UnitGraph::get_backlinks_all(self, id)
    }
    fn get_forward_links(&self, id: &str) -> Vec<Edge> {
        UnitGraph::get_forward_links(self, id)
    }
    fn get_edges(&self) -> Vec<Edge> {
        UnitGraph::get_edges(self)
    }
    fn github_forms(
        &self,
        edges: &[Edge],
        old_id: &str,
        new_id: &str,
    ) -> BTreeMap<(String, String), String> {
        crate::fix::github_forms(self, edges, old_id, new_id)
    }
}

/// R1 fix: a [`GraphBackend`] whose underlying [`UnitGraph`] snapshot
/// can be swapped out in place, behind a plain `RwLock` — every query
/// takes the read lock for the duration of one call, exactly like a
/// bare `UnitGraph` would; [`SharedGraph::replace`] is the only way to
/// install a fresher snapshot, under the write lock, atomically from
/// every concurrent reader's point of view.
///
/// Without this, the production daemon's in-memory graph was built
/// once at startup and never updated: a `source.register`/`rescan`
/// over RPC (or a watcher-driven change) updated `tephra-cache` on
/// disk but left every running `unit.resolve_link`/`graph.get_*` call
/// answering from the stale startup snapshot until the daemon was
/// restarted (R1 review finding). [`crate::rpc::server::AppState`]
/// holds this behind `Arc<dyn GraphBackend>` for queries, and
/// additionally keeps the concrete `Arc<SharedGraph>` alongside a
/// [`GraphRefresh`] so a successful mutating `source.*` call (and the
/// watcher's own `DaemonEvent`s) can call [`GraphRefresh::refresh`]
/// to rebuild it from the cache and swap it in.
pub struct SharedGraph {
    inner: RwLock<UnitGraph>,
}

impl SharedGraph {
    pub fn new(initial: UnitGraph) -> Self {
        SharedGraph {
            inner: RwLock::new(initial),
        }
    }

    /// Atomically swaps in a freshly built `graph` as this backend's
    /// current snapshot. Every in-flight or subsequent query call
    /// sees either the old snapshot in full or the new one in full —
    /// never a partially-updated graph.
    pub fn replace(&self, graph: UnitGraph) {
        *self.inner.write().unwrap() = graph;
    }
}

impl GraphBackend for SharedGraph {
    fn resolve_link(
        &self,
        raw: &str,
        default_source: Option<&str>,
    ) -> Result<ResolveResult, ResolveError> {
        self.inner.read().unwrap().resolve_link(raw, default_source)
    }
    fn get_backlinks(&self, id: &str) -> Vec<Edge> {
        self.inner.read().unwrap().get_backlinks(id)
    }
    fn get_backlinks_all(&self, id: &str) -> Vec<Edge> {
        self.inner.read().unwrap().get_backlinks_all(id)
    }
    fn get_forward_links(&self, id: &str) -> Vec<Edge> {
        self.inner.read().unwrap().get_forward_links(id)
    }
    fn get_edges(&self) -> Vec<Edge> {
        self.inner.read().unwrap().get_edges()
    }
    fn github_forms(
        &self,
        edges: &[Edge],
        old_id: &str,
        new_id: &str,
    ) -> BTreeMap<(String, String), String> {
        crate::fix::github_forms(&self.inner.read().unwrap(), edges, old_id, new_id)
    }
}

/// Bundles everything needed to rebuild a [`SharedGraph`] from the
/// on-disk cache: the cache's path (a fresh, short-lived [`Cache`]
/// handle is opened from it for each rebuild, exactly like
/// `main.rs`'s own startup-time build does) and the live snapshot to
/// swap the result into. Cheap to clone (two `Arc`-backed fields) so
/// every request handler can own one without borrowing from
/// [`crate::rpc::server::AppState`] across an `.await`/`spawn_blocking`
/// boundary.
///
/// R9 fix: `rebuild_lock` serializes the *entire* body of
/// [`GraphRefresh::refresh`] (cache open, rebuild, and
/// [`SharedGraph::replace`]) across every clone, rather than letting
/// several rebuilds run concurrently. Without it, two overlapping
/// `source.*` mutations (or a mutation racing a watcher-driven
/// refresh) could each read the cache and build a fresh graph in
/// parallel, and whichever `replace()` call happened to *finish*
/// last would win — even if it had started reading the cache
/// *before* the other rebuild's underlying mutation had committed.
/// That could install a snapshot missing a source whose `source.*`
/// call had already returned success (reproducing R1's
/// `unit.resolve_link` -> "no source named ... is registered" error
/// under concurrent use). Serializing the whole read-build-replace
/// sequence makes this impossible: whichever rebuild acquires the
/// lock *last* always opens the cache strictly after every earlier
/// rebuild's own triggering mutation has committed (that mutation
/// necessarily finished before the earlier rebuild's own call was
/// even made, which in turn finished — lock released — before the
/// later rebuild could acquire it), so the last one in is always the
/// most complete, and it is also always the last one to call
/// `replace()`.
#[derive(Clone)]
pub struct GraphRefresh {
    shared: Arc<SharedGraph>,
    cache_path: PathBuf,
    rebuild_lock: Arc<std::sync::Mutex<()>>,
}

impl GraphRefresh {
    pub fn new(shared: Arc<SharedGraph>, cache_path: PathBuf) -> Self {
        GraphRefresh {
            shared,
            cache_path,
            rebuild_lock: Arc::new(std::sync::Mutex::new(())),
        }
    }

    /// Rebuilds a fresh [`UnitGraph`] from the current contents of the
    /// on-disk cache (G4's already-implemented
    /// `UnitGraph::build_from_cache`, not new graph logic — R1 review
    /// finding) and swaps it into the shared backend. Synchronous and
    /// blocking (a real file open plus a full cache read): callers in
    /// `server.rs`/`main.rs` always run this inside
    /// `tokio::task::spawn_blocking`, never directly on an async
    /// worker thread (R6).
    ///
    /// Holds `rebuild_lock` for the full duration (cache open through
    /// `replace()`), so concurrent calls on different `GraphRefresh`
    /// clones are fully serialized rather than racing (R9) — see this
    /// struct's doc comment for why that ordering guarantee is what
    /// prevents a stale rebuild from clobbering a newer one.
    pub fn refresh(&self) -> Result<(), String> {
        let _guard = self
            .rebuild_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = Cache::open(&self.cache_path).map_err(|e| e.to_string())?;
        let graph = UnitGraph::build_from_cache(&cache).map_err(|e| e.to_string())?;
        self.shared.replace(graph);
        Ok(())
    }
}

/// Wire shape for [`ScanStats`] (`source.register`/`source.rescan`'s
/// successful result) — a plain field-for-field mirror, since
/// `ScanStats` itself derives no `Serialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ScanStatsWire {
    pub files_seen: usize,
    pub files_ignored: usize,
    pub units_written: usize,
    pub links_written: usize,
    pub tags_written: usize,
    pub blocks_written: usize,
    /// Set by `source.register` of a local source only (G1), which
    /// returns before the folder is indexed: `active` for a source whose
    /// initial scan was queued, with `index_done`/`index_total` its
    /// progress at that moment. Left out of every other result, so a
    /// `source.rescan` reply keeps its wire shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_total: Option<usize>,
}

impl ScanStatsWire {
    /// What `source.register` of a local source answers: the zeroed stats
    /// of a scan that has not run yet, `status: "active"` and no file
    /// processed.
    pub fn registered() -> Self {
        ScanStatsWire {
            status: Some("active"),
            index_done: Some(0),
            index_total: Some(0),
            ..ScanStatsWire::default()
        }
    }
}

impl From<ScanStats> for ScanStatsWire {
    fn from(s: ScanStats) -> Self {
        ScanStatsWire {
            files_seen: s.files_seen,
            files_ignored: s.files_ignored,
            units_written: s.units_written,
            links_written: s.links_written,
            tags_written: s.tags_written,
            blocks_written: s.blocks_written,
            status: None,
            index_done: None,
            index_total: None,
        }
    }
}

/// Wire shape for one `source.list` row. `status` is one of `active`,
/// `stale`, `offline`, or the runtime-only `permission_denied` (E13:
/// the root exists but the OS won't list it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceRowWire {
    pub name: String,
    pub path: String,
    pub status: String,
    pub last_scanned_at: Option<i64>,
    /// A local source's progress while its initial scan has not finished
    /// (G6), named as a remote row names it: files processed and files
    /// to process. Left out of a row that is not being indexed (and of
    /// every remote row, whose own `index_done`/`index_total` come with
    /// `remote`), and `status` stays `active` while they are present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_total: Option<usize>,
    /// The remote half of a row: present for a remote source only, and left
    /// out of the JSON for a local one, so a local row keeps its wire shape
    /// byte for byte.
    #[serde(flatten)]
    pub remote: Option<RemoteRowWire>,
}

/// The extra fields of a remote `source.list` row. For a remote source
/// `path` is `<kind>:<owner/repo>` (there is no folder), `status` is
/// `indexing`, `active`, `offline`, `syncing`, `auth_required` or
/// `needs_attention` (with `status_reason` saying why), and
/// `last_scanned_at` is the last sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteRowWire {
    pub kind: String,
    pub repo: String,
    pub branch: Option<String>,
    pub cache: bool,
    pub cache_bytes: u64,
    /// What the clone's `.git` takes. Left out for a folder of a repo (it
    /// has no clone slot, so no clone counts), so every other row keeps its
    /// wire shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_bytes: Option<u64>,
    /// Text files read so far, and the text files to read.
    pub index_done: usize,
    pub index_total: usize,
    /// Files of the clone that differ from the remote tip (G13): edits, new
    /// and deleted files and files only in unpushed commits. 0 with no clone.
    pub not_pushed: u64,
    /// Commits of the tracked branch the clone has not got (G15). 0 with no
    /// clone.
    pub behind: u64,
    /// How many of `behind` are Tephra's own link-fix commits (E26). Left
    /// out when 0, so a row without them keeps its wire shape.
    #[serde(skip_serializing_if = "is_zero")]
    pub fix_behind: u64,
    /// A Drive source's items waiting to be uploaded (PR-11, G14). Left out
    /// when there are none, so a GitHub row keeps its wire shape.
    #[serde(skip_serializing_if = "is_zero")]
    pub pending_upload: u64,
    /// A Drive source's items that need attention (`changed on Drive`, a
    /// refused upload): the whole number. Left out when there are none.
    #[serde(skip_serializing_if = "is_zero")]
    pub needs_attention: u64,
    /// The first few of them with their reason (see `needs_attention` for
    /// how many there are). Left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attention: Vec<HeldItemWire>,
    /// The repos a GitHub source leaves out for a local clone, sorted by
    /// `repo`. Left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_repos: Vec<crate::clones::SkippedRepoWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    /// The keys only a whole-account source (a whole GitHub account or a
    /// whole Drive) adds to its row; left out for any other, so a local row,
    /// a single-repo row and a single-folder row keep their wire shape.
    #[serde(flatten)]
    pub whole: Option<WholeRowWire>,
}

/// What a whole-account source's `source.list` row has besides the keys of
/// a remote row: `branch` is `null` there (it has no one branch) and so is
/// `head_sha` (it has no one commit); `scope` says what the source covers
/// and the count is `repo_count` (GitHub) or `folder_count` (Drive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WholeRowWire {
    /// Always `null`: a whole-account source is not at one commit.
    pub head_sha: Option<String>,
    /// The scope as words, without the kind: `all repos · forks off`,
    /// `all of Drive`.
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_count: Option<u64>,
}

/// One item of a Drive source that needs attention, in a `source.list` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldItemWire {
    pub path: String,
    pub reason: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl From<SourceRow> for SourceRowWire {
    fn from(r: SourceRow) -> Self {
        SourceRowWire {
            name: r.name,
            path: r.path,
            status: status_str(r.status).to_string(),
            last_scanned_at: r.last_scanned_at,
            index_done: None,
            index_total: None,
            remote: None,
        }
    }
}

impl From<SourceListing> for SourceRowWire {
    /// `source.list`'s row: the stored row, with `status` overridden by
    /// the runtime `permission_denied` value when it applies (E13), and
    /// the live indexing progress of a local source whose initial scan
    /// has not finished (G6; its `status` stays `active`).
    fn from(l: SourceListing) -> Self {
        let status = l.status_str().to_string();
        let mut wire = SourceRowWire::from(l.row);
        wire.status = status;
        if let Some((done, total)) = l.indexing {
            wire.index_done = Some(done);
            wire.index_total = Some(total);
        }
        if let Some(remote) = l.remote {
            wire.path = format!("{}:{}", remote.kind, remote.repo);
            let kind_is_drive = remote.kind == crate::remote_github::DRIVE_KIND;
            wire.status = remote.status;
            wire.last_scanned_at = remote.last_sync_at;
            wire.remote = Some(RemoteRowWire {
                kind: remote.kind,
                repo: remote.repo,
                // A whole-account source is on no one branch, and a Drive
                // source has none: what its `branch` holds is the Shared
                // Drive its folder is in, which is no branch to show.
                branch: if remote.whole.is_some() || kind_is_drive {
                    None
                } else {
                    remote.branch
                },
                cache: remote.cache,
                cache_bytes: remote.cache_bytes,
                git_bytes: remote.git_bytes,
                index_done: remote.index_done,
                index_total: remote.index_total,
                not_pushed: remote.not_pushed,
                behind: remote.behind,
                fix_behind: remote.fix_behind,
                pending_upload: remote.holds.pending_upload,
                needs_attention: remote.holds.needs_attention,
                attention: remote
                    .holds
                    .attention
                    .into_iter()
                    .map(|(path, reason)| HeldItemWire { path, reason })
                    .collect(),
                skipped_repos: remote.skipped_repos,
                status_reason: remote.status_reason,
                whole: remote.whole.map(|w| WholeRowWire {
                    head_sha: None,
                    scope: w.scope,
                    repo_count: (!kind_is_drive).then_some(w.count),
                    folder_count: kind_is_drive.then_some(w.count),
                }),
            });
        }
        wire
    }
}

fn status_str(status: SourceStatus) -> &'static str {
    match status {
        SourceStatus::Active => "active",
        SourceStatus::Stale => "stale",
        SourceStatus::Offline => "offline",
    }
}

/// `source.register` / `source.unregister` / `source.list` /
/// `source.rescan` (G1), behind a trait so tests substitute an
/// in-memory fake for PR-4's real [`SourceRegistry`]. Errors collapse
/// to a plain message (this server's dispatch layer maps every one to
/// [`crate::rpc::protocol::SOURCE_ERROR`] — none of this PR's
/// acceptance criteria require distinguishing *which* registry error
/// occurred over the wire).
pub trait SourceBackend: Send + Sync {
    fn register(&self, name: &str, root: &str) -> Result<ScanStatsWire, String>;

    /// [`SourceBackend::register`], with a refusal carrying its stable
    /// `reason` (G14: `name_taken`, `nested_source`, ...). What the
    /// dispatcher calls. The default has no reasons to give: a backend
    /// that does overrides it.
    fn register_checked(&self, name: &str, root: &str) -> Result<ScanStatsWire, PromoteRpcError> {
        self.register(name, root).map_err(PromoteRpcError::Failed)
    }
    fn unregister(&self, name: &str) -> Result<(), String>;

    /// [`SourceBackend::unregister`] with `force` (PR-13), and a refusal that
    /// carries its counts: what the dispatcher calls. A remote source that
    /// holds work the remote does not have is [`UnregisterError::UnsentWork`]
    /// unless `force`. The default has no refusals to give (a test double):
    /// it unregisters the plain way and ignores `force`.
    fn unregister_checked(&self, name: &str, _force: bool) -> Result<(), UnregisterError> {
        self.unregister(name).map_err(UnregisterError::Failed)
    }
    fn list(&self) -> Result<Vec<SourceRowWire>, String>;
    fn rescan(&self, name: &str) -> Result<ScanStatsWire, String>;
    /// `source.add_github` (PR-5): one repository on one branch, or with
    /// `repo` left out the whole account (`scope` holds its switches). The
    /// default refuses, so a test double needn't implement it.
    fn register_github(
        &self,
        _name: &str,
        _repo: Option<&str>,
        _branch: Option<&str>,
        _scope: GithubScope,
    ) -> Result<serde_json::Value, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.add_github is not supported by this source backend".to_string(),
        ))
    }
    /// `source.add_drive` (PR-10): one picked Drive folder, or with `folder`
    /// left out the whole Drive (`scope` holds its switches). The default
    /// refuses, so a test double needn't implement it.
    fn register_drive(
        &self,
        _name: &str,
        _folder: Option<&str>,
        _scope: DriveScope,
    ) -> Result<serde_json::Value, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.add_drive is not supported by this source backend".to_string(),
        ))
    }
    /// `unit.fetch` (G10): puts the file of a remote unit in the content
    /// cache and answers where it is. Blocks until it is there. The default
    /// refuses, so a test double needn't implement it.
    fn fetch_unit(
        &self,
        _unit: &str,
    ) -> Result<crate::remote::fetch::FetchWire, crate::remote::fetch::FetchRpcError> {
        Err(crate::remote::fetch::FetchRpcError {
            reason: "fetch_unavailable",
            message: "unit.fetch is not supported by this source backend".to_string(),
            url: None,
            kind: None,
        })
    }
    /// `unit.pin` (PR-12, G11): stores a pin and starts the background
    /// download; does not wait for the files. The default refuses.
    fn pin_unit(
        &self,
        _unit: &str,
        _confirm: bool,
    ) -> Result<crate::remote::pin::PinWire, crate::remote::fetch::FetchRpcError> {
        Err(crate::remote::fetch::FetchRpcError {
            reason: "pin_unavailable",
            message: "unit.pin is not supported by this source backend".to_string(),
            url: None,
            kind: None,
        })
    }
    /// `unit.unpin` (PR-12): removes a pin. The default refuses.
    fn unpin_unit(
        &self,
        _unit: &str,
    ) -> Result<crate::remote::pin::UnpinWire, crate::remote::fetch::FetchRpcError> {
        Err(crate::remote::fetch::FetchRpcError {
            reason: "pin_unavailable",
            message: "unit.unpin is not supported by this source backend".to_string(),
            url: None,
            kind: None,
        })
    }
    /// `resolve` (PR-11): clears the Drive conflict of a unit. Blocks. The
    /// default refuses.
    fn resolve_conflict(
        &self,
        _unit: &str,
        _keep: crate::remote::upload::Keep,
    ) -> Result<crate::remote::upload::ResolveWire, crate::remote::upload::ResolveRpcError> {
        Err(crate::remote::upload::ResolveRpcError {
            reason: "resolve_unavailable",
            message: "resolve is not supported by this source backend".to_string(),
        })
    }
    /// `cache.status` (PR-8): what the remote content cache takes, against
    /// its cap. The default refuses.
    fn cache_status(&self) -> Result<crate::remote::evict::CacheStatusWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "cache.status is not supported by this source backend".to_string(),
        ))
    }
    /// `cache.set_limit` (PR-8): saves and applies a new cap, then runs an
    /// eviction pass. The default refuses.
    fn set_cache_limit(
        &self,
        _limit: &str,
    ) -> Result<crate::remote::evict::CacheSetLimitWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "cache.set_limit is not supported by this source backend".to_string(),
        ))
    }
    /// `source.set_cache` (PR-8, G20): a remote source's cache flag. The
    /// default refuses.
    fn set_source_cache(
        &self,
        _name: &str,
        _on: bool,
    ) -> Result<crate::remote::evict::SourceCacheWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.set_cache is not supported by this source backend".to_string(),
        ))
    }
    /// `unit.list` (G1): one folder of `source` (`folder` already
    /// normalized by the dispatcher; `""` is the root). The default
    /// refuses, so a test double that only exercises the other four
    /// verbs needn't implement it; the real [`SourceRegistry`] does,
    /// and tests of `unit.list` itself substitute a stub.
    fn list_units(
        &self,
        _source: &str,
        _folder: &str,
        _recursive: bool,
    ) -> Result<UnitListWire, UnitListError> {
        Err(UnitListError::Source(
            "unit.list is not supported by this source backend".to_string(),
        ))
    }
    /// `unit.search` with `scope: "names"` (G8): the best `limit` units
    /// of every source for `query`, ranked. The dispatcher has already
    /// checked `query` and `limit`. The default refuses, like
    /// [`SourceBackend::list_units`].
    fn search_names(&self, _query: &str, _limit: usize) -> Result<Vec<SearchHitWire>, SearchError> {
        Err(SearchError::Source(
            "unit.search is not supported by this source backend".to_string(),
        ))
    }
    /// `unit.search` with `scope: "headings"` or `"blocks"` (G9): the
    /// best `limit` headings, paragraphs or symbols of the one unit
    /// `unit` (`@source:path`) for `query`, which is empty to list them
    /// all. The dispatcher has already checked `unit`'s presence,
    /// `query`'s length and `limit`. The default refuses, like
    /// [`SourceBackend::list_units`].
    fn search_in_file(
        &self,
        _unit: &str,
        _scope: tephra_cache::InFileScope,
        _query: &str,
        _limit: usize,
    ) -> Result<InFileSearchWire, SearchError> {
        Err(SearchError::Source(
            "unit.search is not supported by this source backend".to_string(),
        ))
    }
    /// `unit.search` with `scope: "all_blocks"` (G10, `^^`): the best
    /// `limit` indexed blocks of every source for `query`, ranked. The
    /// dispatcher has already checked `query` and `limit`. The default
    /// refuses, like [`SourceBackend::list_units`].
    fn search_all_blocks(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<AllBlocksHitWire>, SearchError> {
        Err(SearchError::Source(
            "unit.search is not supported by this source backend".to_string(),
        ))
    }
}

/// Why `source.unregister` did not remove the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnregisterError {
    /// The source holds work the remote does not have, and `force` was not
    /// given (PR-13). Nothing was changed.
    UnsentWork {
        message: String,
        work: tephra_cache::UnsentWork,
    },
    /// Refused for another reason, with its stable `reason`.
    Refused {
        reason: &'static str,
        message: String,
    },
    /// No such source (another removal got there first).
    NotFound(String),
    Failed(String),
}

impl SourceBackend for SourceRegistry {
    fn register(&self, name: &str, root: &str) -> Result<ScanStatsWire, String> {
        // The folder is indexed in the background (G1): the answer is the
        // zeroed stats of a scan that has not run yet.
        SourceRegistry::register(self, name, root)
            .map(|_| ScanStatsWire::registered())
            .map_err(registry_err_to_string)
    }
    fn register_checked(&self, name: &str, root: &str) -> Result<ScanStatsWire, PromoteRpcError> {
        SourceRegistry::register(self, name, root)
            .map(|_| ScanStatsWire::registered())
            .map_err(|e| match e {
                RegistryError::Validation(v) => PromoteRpcError::Refused {
                    reason: v.reason(),
                    message: v.to_string(),
                },
                e => PromoteRpcError::Failed(e.to_string()),
            })
    }
    fn register_github(
        &self,
        name: &str,
        repo: Option<&str>,
        branch: Option<&str>,
        scope: GithubScope,
    ) -> Result<serde_json::Value, PromoteRpcError> {
        SourceRegistry::register_github(self, name, repo, branch, scope)
            .map(|added| serde_json::to_value(added).expect("RemoteAddWire always serializes"))
            .map_err(|e| match e {
                RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                    reason,
                    message,
                }) => PromoteRpcError::Refused { reason, message },
                RegistryError::Validation(v) => PromoteRpcError::Refused {
                    reason: v.reason(),
                    message: v.to_string(),
                },
                e => PromoteRpcError::Failed(e.to_string()),
            })
    }
    fn register_drive(
        &self,
        name: &str,
        folder: Option<&str>,
        scope: DriveScope,
    ) -> Result<serde_json::Value, PromoteRpcError> {
        SourceRegistry::register_drive(self, name, folder, scope)
            .map(|added| serde_json::to_value(added).expect("DriveAddWire always serializes"))
            .map_err(|e| match e {
                RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                    reason,
                    message,
                }) => PromoteRpcError::Refused { reason, message },
                RegistryError::Validation(v) => PromoteRpcError::Refused {
                    reason: v.reason(),
                    message: v.to_string(),
                },
                e => PromoteRpcError::Failed(e.to_string()),
            })
    }
    fn unregister(&self, name: &str) -> Result<(), String> {
        SourceRegistry::unregister(self, name).map_err(registry_err_to_string)
    }
    fn unregister_checked(&self, name: &str, force: bool) -> Result<(), UnregisterError> {
        SourceRegistry::unregister_with(self, name, force).map_err(|e| match e {
            RegistryError::UnsentWork { work, .. } => UnregisterError::UnsentWork {
                message: e.to_string(),
                work,
            },
            RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                reason,
                message,
            }) => UnregisterError::Refused { reason, message },
            e @ RegistryError::NotFound(_) => UnregisterError::NotFound(e.to_string()),
            e => UnregisterError::Failed(registry_err_to_string(e)),
        })
    }
    fn list(&self) -> Result<Vec<SourceRowWire>, String> {
        SourceRegistry::list_with_runtime_status(self)
            .map(|rows| rows.into_iter().map(SourceRowWire::from).collect())
            .map_err(registry_err_to_string)
    }
    fn rescan(&self, name: &str) -> Result<ScanStatsWire, String> {
        SourceRegistry::rescan(self, name)
            .map(ScanStatsWire::from)
            .map_err(registry_err_to_string)
    }
    fn list_units(
        &self,
        source: &str,
        folder: &str,
        recursive: bool,
    ) -> Result<UnitListWire, UnitListError> {
        SourceRegistry::list_units(self, source, folder, recursive)
    }
    fn fetch_unit(
        &self,
        unit: &str,
    ) -> Result<crate::remote::fetch::FetchWire, crate::remote::fetch::FetchRpcError> {
        SourceRegistry::fetch_unit(self, unit)
    }
    fn pin_unit(
        &self,
        unit: &str,
        confirm: bool,
    ) -> Result<crate::remote::pin::PinWire, crate::remote::fetch::FetchRpcError> {
        SourceRegistry::pin_unit(self, unit, confirm)
    }
    fn unpin_unit(
        &self,
        unit: &str,
    ) -> Result<crate::remote::pin::UnpinWire, crate::remote::fetch::FetchRpcError> {
        SourceRegistry::unpin_unit(self, unit)
    }
    fn resolve_conflict(
        &self,
        unit: &str,
        keep: crate::remote::upload::Keep,
    ) -> Result<crate::remote::upload::ResolveWire, crate::remote::upload::ResolveRpcError> {
        SourceRegistry::resolve_conflict(self, unit, keep)
    }
    fn cache_status(&self) -> Result<crate::remote::evict::CacheStatusWire, PromoteRpcError> {
        SourceRegistry::cache_status(self)
    }
    fn set_cache_limit(
        &self,
        limit: &str,
    ) -> Result<crate::remote::evict::CacheSetLimitWire, PromoteRpcError> {
        SourceRegistry::set_cache_limit(self, limit)
    }
    fn set_source_cache(
        &self,
        name: &str,
        on: bool,
    ) -> Result<crate::remote::evict::SourceCacheWire, PromoteRpcError> {
        SourceRegistry::set_source_cache(self, name, on)
    }
    fn search_names(&self, query: &str, limit: usize) -> Result<Vec<SearchHitWire>, SearchError> {
        SourceRegistry::search_names(self, query, limit)
    }
    fn search_in_file(
        &self,
        unit: &str,
        scope: tephra_cache::InFileScope,
        query: &str,
        limit: usize,
    ) -> Result<InFileSearchWire, SearchError> {
        SourceRegistry::search_in_file(self, unit, scope, query, limit)
    }
    fn search_all_blocks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AllBlocksHitWire>, SearchError> {
        SourceRegistry::search_all_blocks(self, query, limit)
    }
}

fn registry_err_to_string(e: RegistryError) -> String {
    e.to_string()
}

/// Wire shape for one `link.preview_refactor` diff entry — a
/// field-for-field mirror of [`crate::refactor::LinkChange`], kept
/// separate (rather than deriving `Serialize` directly on that type
/// and reusing it) only to match this module's existing convention of
/// every wire shape living here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkChangeWire {
    pub file: String,
    pub line: usize,
    pub before: String,
    pub after: String,
}

impl From<crate::refactor::LinkChange> for LinkChangeWire {
    fn from(c: crate::refactor::LinkChange) -> Self {
        LinkChangeWire {
            file: c.file,
            line: c.line,
            before: c.before,
            after: c.after,
        }
    }
}

/// `link.preview_refactor`'s result shape: `{"changes": [...], "skipped": [...]}`.
/// R10 review finding: `skipped` names every referring file the
/// preview could not read or stat at all — never silently narrowing
/// `changes` with no indication anything was left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RefactorPreviewWire {
    pub changes: Vec<LinkChangeWire>,
    pub skipped: Vec<SkippedFileWire>,
}

/// One file [`crate::refactor::RefactorEngine::preview`] could not
/// read or stat — field-for-field mirror of
/// [`crate::refactor::SkippedFile`] (R10 review finding).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedFileWire {
    pub file: String,
    pub error: String,
}

impl From<crate::refactor::SkippedFile> for SkippedFileWire {
    fn from(s: crate::refactor::SkippedFile) -> Self {
        SkippedFileWire {
            file: s.file,
            error: s.error,
        }
    }
}

/// One failed file in a `"partial"` `link.apply_refactor` result —
/// field-for-field mirror of [`crate::refactor::FailedFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedFileWire {
    pub file: String,
    pub error: String,
}

impl From<crate::refactor::FailedFile> for FailedFileWire {
    fn from(f: crate::refactor::FailedFile) -> Self {
        FailedFileWire {
            file: f.file,
            error: f.error,
        }
    }
}

/// `link.apply_refactor`'s result shape. Serializes to exactly
/// `{"status":"applied","files_changed":N}`,
/// `{"status":"aborted","reason":"..."}`, or (the permission-denied-
/// mid-apply edge case) `{"status":"partial","files_changed":N,"succeeded":[...],"failed":[...]}`
/// — `tephractl`'s own PR-7 render/CLI code only ever reads `"status"`
/// and (for `"applied"`) `"files_changed"`, so `"partial"`'s extra
/// `"succeeded"`/`"failed"` fields are additive and do not change
/// that contract. `"succeeded"` names exactly which files were
/// rewritten before the first failure (R5 review finding: the spec
/// requires the response to "enumerate exactly which files succeeded
/// vs failed", which a bare count could never do).
#[derive(Debug, Clone, Serialize)]
pub struct RefactorApplyWire {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<Vec<FailedFileWire>>,
}

impl From<crate::refactor::ApplyOutcome> for RefactorApplyWire {
    fn from(outcome: crate::refactor::ApplyOutcome) -> Self {
        use crate::refactor::ApplyOutcome;
        match outcome {
            ApplyOutcome::Applied { files_changed } => RefactorApplyWire {
                status: "applied".to_string(),
                files_changed: Some(files_changed),
                reason: None,
                succeeded: None,
                failed: None,
            },
            ApplyOutcome::Aborted { reason } => RefactorApplyWire {
                status: "aborted".to_string(),
                files_changed: None,
                reason: Some(reason),
                succeeded: None,
                failed: None,
            },
            ApplyOutcome::Partial {
                files_changed,
                succeeded,
                failed,
            } => RefactorApplyWire {
                status: "partial".to_string(),
                files_changed: Some(files_changed),
                reason: None,
                succeeded: Some(succeeded),
                failed: Some(failed.into_iter().map(FailedFileWire::from).collect()),
            },
        }
    }
}

/// `link.preview_refactor` / `link.apply_refactor` (G7), behind a
/// trait for the same reason as [`GraphBackend`]/[`SourceBackend`]:
/// so a test substitutes an in-memory fake for the real
/// [`crate::refactor::RefactorEngine`] without a real graph, registry,
/// or filesystem.
pub trait RefactorBackend: Send + Sync {
    fn preview_refactor(
        &self,
        source: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<RefactorPreviewWire, String>;
    fn apply_refactor(
        &self,
        source: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<RefactorApplyWire, String>;
}

impl RefactorBackend for crate::refactor::RefactorEngine {
    fn preview_refactor(
        &self,
        source: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<RefactorPreviewWire, String> {
        self.preview(source, old_path, new_path)
            .map(|result| RefactorPreviewWire {
                changes: result
                    .changes
                    .into_iter()
                    .map(LinkChangeWire::from)
                    .collect(),
                skipped: result
                    .skipped
                    .into_iter()
                    .map(SkippedFileWire::from)
                    .collect(),
            })
    }
    fn apply_refactor(
        &self,
        source: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<RefactorApplyWire, String> {
        self.apply(source, old_path, new_path)
            .map(RefactorApplyWire::from)
    }
}

/// A [`RefactorBackend`] that always errors — for tests/fixtures that
/// construct an [`crate::rpc::server::AppState`] without exercising
/// `link.preview_refactor`/`link.apply_refactor` at all.
pub struct UnsupportedRefactor;

impl RefactorBackend for UnsupportedRefactor {
    fn preview_refactor(
        &self,
        _source: &str,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<RefactorPreviewWire, String> {
        Err("refactor backend not configured for this test fixture".to_string())
    }
    fn apply_refactor(
        &self,
        _source: &str,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<RefactorApplyWire, String> {
        Err("refactor backend not configured for this test fixture".to_string())
    }
}

/// `block.ensure_id` (G11, G12), behind a trait for the same reason as
/// [`RefactorBackend`]: the dispatch tests can drive the verb without a
/// real registry, cache or filesystem.
pub trait BlockBackend: Send + Sync {
    /// Gives the block `target` points at in the file `unit`
    /// (`"@source:path"`) a block ID if it has none, and returns the link
    /// to it: the paragraph or list item holding a line of a prose file,
    /// the symbol a line or a name points at in a code file. See
    /// [`crate::block_id::BlockIdEngine::ensure_target`].
    fn ensure_id(
        &self,
        unit: &str,
        target: &crate::block_id::BlockTarget,
    ) -> Result<crate::block_id::EnsureIdWire, crate::block_id::BlockIdError>;
}

impl BlockBackend for crate::block_id::BlockIdEngine {
    fn ensure_id(
        &self,
        unit: &str,
        target: &crate::block_id::BlockTarget,
    ) -> Result<crate::block_id::EnsureIdWire, crate::block_id::BlockIdError> {
        self.ensure_target(unit, target)
    }
}

/// A [`BlockBackend`] that always refuses, for fixtures that never write
/// a block ID.
pub struct UnsupportedBlockIds;

impl BlockBackend for UnsupportedBlockIds {
    fn ensure_id(
        &self,
        _unit: &str,
        _target: &crate::block_id::BlockTarget,
    ) -> Result<crate::block_id::EnsureIdWire, crate::block_id::BlockIdError> {
        Err(crate::block_id::BlockIdError::Refused(
            "block ID backend not configured for this test fixture".to_string(),
        ))
    }
}

/// `source.promote`'s result (G11): what was made and what it took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromoteWire {
    pub name: String,
    /// The new source's canonical root.
    pub root: String,
    /// The source the folder left, and the folder's path in it.
    pub parent: String,
    pub folder: String,
    /// Cached files that moved to the new source.
    pub units_moved: usize,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
}

impl From<crate::registry::PromoteOutcome> for PromoteWire {
    fn from(o: crate::registry::PromoteOutcome) -> Self {
        PromoteWire {
            name: o.name,
            root: o.root.display().to_string(),
            parent: o.parent,
            folder: o.folder,
            units_moved: o.units_moved,
            files_changed: o.files_changed,
            deferred: o.deferred,
            status: o.status,
        }
    }
}

/// `source.promote`'s result for a repo or a Drive folder (PR-9): what was
/// made, what it took, and the links that were not rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemotePromoteWire {
    pub name: String,
    /// `github` or `drive`.
    pub kind: String,
    /// The new source's target: `owner/repo`, or the Drive folder's id.
    pub target: String,
    /// The source the root left, and the root's path in it.
    pub parent: String,
    pub folder: String,
    /// Cached files that moved to the new source.
    pub units_moved: usize,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Links left for a retry or a person (the `skipped` ones are among
    /// them).
    pub deferred: i64,
    /// `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
    /// Links not rewritten because the file may not be written or its
    /// source is away: `{source, path, reason}`. They stay pending.
    pub skipped: Vec<crate::remote::promote::SkippedLink>,
}

impl From<crate::remote::promote::RemotePromoteOutcome> for RemotePromoteWire {
    fn from(o: crate::remote::promote::RemotePromoteOutcome) -> Self {
        RemotePromoteWire {
            name: o.name,
            kind: o.kind.to_string(),
            target: o.target,
            parent: o.parent,
            folder: o.folder,
            units_moved: o.units_moved,
            files_changed: o.files_changed,
            deferred: o.deferred,
            status: o.status,
            skipped: o.skipped,
        }
    }
}

/// `source.rename`'s result (G13): what was renamed and what it took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenameWire {
    /// The name the source had, and the one it has now (the same when the
    /// rename was a no-op).
    pub name: String,
    pub new_name: String,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
}

impl From<crate::registry::RenameOutcome> for RenameWire {
    fn from(o: crate::registry::RenameOutcome) -> Self {
        RenameWire {
            name: o.old_name,
            new_name: o.new_name,
            files_changed: o.files_changed,
            deferred: o.deferred,
            status: o.status,
        }
    }
}

/// `source.unpromote`'s result (G12): what was folded back and what it
/// took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnpromoteWire {
    pub name: String,
    /// The source that took the folder back, and the folder's path in it.
    pub parent: String,
    pub folder: String,
    /// Cached files that moved back to the parent.
    pub units_moved: usize,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
    /// `kept_clone_path`, `notices` and `skipped` of the unpromote of a
    /// repo or a Drive folder (PR-11): absent for a local source, so its
    /// answer is what it always was.
    #[serde(flatten)]
    pub remote: Option<crate::remote::unpromote::RemoteUnpromoteExtra>,
}

impl From<crate::registry::UnpromoteOutcome> for UnpromoteWire {
    fn from(o: crate::registry::UnpromoteOutcome) -> Self {
        UnpromoteWire {
            name: o.name,
            parent: o.parent,
            folder: o.folder,
            units_moved: o.units_moved,
            files_changed: o.files_changed,
            deferred: o.deferred,
            status: o.status,
            remote: o.remote,
        }
    }
}

/// Why `source.register`, `source.promote`, `source.unpromote` or
/// `source.rename` did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteRpcError {
    /// Refused with a stable `reason`; nothing was changed (E13).
    Refused {
        reason: &'static str,
        message: String,
    },
    /// Failed for another reason.
    Failed(String),
}

/// `fix.list` (G18), and the one non-RPC call the server makes after a
/// `source.rescan`: pending fixes are retried then (G9). Behind a trait
/// for the same reason as [`BlockBackend`].
pub trait FixBackend: Send + Sync {
    /// The fix log, newest first: the entries logged at or after
    /// `since` (epoch seconds), at most `limit` of them. The caller has
    /// already validated and clamped both.
    fn list(
        &self,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::fixes::FixEntryWire>, String>;

    /// `source` was just rescanned: retry its pending fixes. Has no
    /// answer to give; a failure is logged, never raised to the caller
    /// of `source.rescan`.
    fn after_rescan(&self, _source: &str) {}

    /// `source.promote` (FR22): the folder `root` of a registered source
    /// becomes the source `name`. Blocking: it scans and writes files.
    fn promote(&self, _name: &str, _root: &str) -> Result<PromoteWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.promote is not configured for this test fixture".to_string(),
        ))
    }

    /// `source.promote` of a repo or a Drive folder (PR-9): the root
    /// `folder` of the whole-account source `source` becomes the source
    /// `name`. Blocking: it reads Drive and writes files.
    fn promote_remote(
        &self,
        _name: &str,
        _source: &str,
        _folder: &str,
    ) -> Result<RemotePromoteWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.promote of a remote root is not configured for this test fixture".to_string(),
        ))
    }

    /// `source.unpromote` (FR22 reversed): the promoted source `name`
    /// folds back into its parent. Blocking: it writes files.
    fn unpromote(&self, _name: &str) -> Result<UnpromoteWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.unpromote is not configured for this test fixture".to_string(),
        ))
    }

    /// `source.rename` (G13): the source `name` is called `new_name` from
    /// now on and every `@name:` link is rewritten. Blocking: it writes
    /// files.
    fn rename(&self, _name: &str, _new_name: &str) -> Result<RenameWire, PromoteRpcError> {
        Err(PromoteRpcError::Failed(
            "source.rename is not configured for this test fixture".to_string(),
        ))
    }

    /// `source.unregister` of `name` when it is a promoted source: does
    /// what [`FixBackend::unpromote`] does and answers `Ok(true)`.
    /// `Ok(false)` when `name` is not promoted: the caller unregisters it
    /// the plain way.
    fn unregister_promoted(&self, _name: &str) -> Result<bool, PromoteRpcError> {
        Ok(false)
    }

    /// `link.rename_event` (G3): Obsidian renamed `old_path` to
    /// `new_path` (absolute paths). Fixes the links and answers with
    /// what came of it. Blocking: it writes files.
    fn rename_event(
        &self,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<crate::fixes::event::RenameEventWire, crate::fixes::event::RenameEventError> {
        Err(crate::fixes::event::RenameEventError::Failed(
            "rename events are not configured for this test fixture".to_string(),
        ))
    }
}

/// The fix log and the engine of `link.rename_event` as one backend: the
/// log and the retry are the engine's, the event handler is the one that
/// also knows the sources.
pub struct FixService {
    engine: std::sync::Arc<crate::fixes::FixEngine>,
    registry: std::sync::Arc<crate::registry::SourceRegistry>,
    events: crate::fixes::event::RenameEvents,
}

impl FixService {
    pub fn new(
        engine: std::sync::Arc<crate::fixes::FixEngine>,
        registry: std::sync::Arc<crate::registry::SourceRegistry>,
    ) -> Self {
        let events = crate::fixes::event::RenameEvents::new(registry.clone(), engine.clone());
        // A covered add (PR-12) promotes through the same engine.
        registry.set_fix_engine(engine.clone());
        FixService {
            engine,
            registry,
            events,
        }
    }
}

impl FixBackend for FixService {
    fn list(
        &self,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::fixes::FixEntryWire>, String> {
        FixBackend::list(&*self.engine, since, limit)
    }

    fn after_rescan(&self, source: &str) {
        FixBackend::after_rescan(&*self.engine, source)
    }

    fn rename_event(
        &self,
        old_path: &str,
        new_path: &str,
    ) -> Result<crate::fixes::event::RenameEventWire, crate::fixes::event::RenameEventError> {
        self.events.handle(old_path, new_path)
    }

    fn promote(&self, name: &str, root: &str) -> Result<PromoteWire, PromoteRpcError> {
        match self.registry.promote(name, root, &self.engine) {
            Ok(done) => Ok(PromoteWire::from(done)),
            Err(RegistryError::Promote(e)) => Err(PromoteRpcError::Refused {
                reason: e.reason(),
                message: e.to_string(),
            }),
            Err(e @ RegistryError::Indexing { .. }) => Err(PromoteRpcError::Refused {
                reason: RegistryError::indexing_reason(),
                message: e.to_string(),
            }),
            Err(e) => Err(PromoteRpcError::Failed(e.to_string())),
        }
    }

    fn promote_remote(
        &self,
        name: &str,
        source: &str,
        folder: &str,
    ) -> Result<RemotePromoteWire, PromoteRpcError> {
        self.registry
            .promote_remote(name, source, folder, &self.engine)
            .map(RemotePromoteWire::from)
            .map_err(|e| match e {
                RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                    reason,
                    message,
                }) => PromoteRpcError::Refused { reason, message },
                RegistryError::Validation(v) => PromoteRpcError::Refused {
                    reason: v.reason(),
                    message: v.to_string(),
                },
                e => PromoteRpcError::Failed(e.to_string()),
            })
    }

    fn unpromote(&self, name: &str) -> Result<UnpromoteWire, PromoteRpcError> {
        self.registry
            .unpromote(name, &self.engine)
            .map(UnpromoteWire::from)
            .map_err(unpromote_rpc_error)
    }

    fn rename(&self, name: &str, new_name: &str) -> Result<RenameWire, PromoteRpcError> {
        self.registry
            .rename(name, new_name, &self.engine)
            .map(RenameWire::from)
            .map_err(|e| match e {
                RegistryError::Rename(r) => PromoteRpcError::Refused {
                    reason: r.reason(),
                    message: r.to_string(),
                },
                e @ RegistryError::Indexing { .. } => PromoteRpcError::Refused {
                    reason: RegistryError::indexing_reason(),
                    message: e.to_string(),
                },
                e => PromoteRpcError::Failed(e.to_string()),
            })
    }

    fn unregister_promoted(&self, name: &str) -> Result<bool, PromoteRpcError> {
        self.registry
            .unregister_promoted(name, &self.engine)
            .map_err(unpromote_rpc_error)
    }
}

/// A refusal of an unpromote as the RPC layer reports it: an unknown
/// name is `unknown_source`, the rest carry the reason they have.
fn unpromote_rpc_error(e: RegistryError) -> PromoteRpcError {
    match e {
        RegistryError::NotFound(_) => PromoteRpcError::Refused {
            reason: "unknown_source",
            message: e.to_string(),
        },
        RegistryError::Unpromote(u) => PromoteRpcError::Refused {
            reason: u.reason(),
            message: u.to_string(),
        },
        // A repo or a Drive folder (PR-11): the reason is the one the
        // refusal carries (`queued_uploads`, `parent_indexing`, ...).
        RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
            reason,
            message,
        }) => PromoteRpcError::Refused { reason, message },
        e @ RegistryError::Indexing { .. } => PromoteRpcError::Refused {
            reason: RegistryError::indexing_reason(),
            message: e.to_string(),
        },
        e => PromoteRpcError::Failed(e.to_string()),
    }
}

impl FixBackend for crate::fixes::FixEngine {
    fn list(
        &self,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::fixes::FixEntryWire>, String> {
        crate::fixes::FixEngine::list(self, since, limit).map_err(|e| e.to_string())
    }

    fn after_rescan(&self, source: &str) {
        if let Err(e) = crate::fixes::FixEngine::after_rescan(self, source) {
            tracing::warn!(source, error = %e, "retrying pending fixes after a rescan failed");
        }
    }
}

/// A [`FixBackend`] that always refuses, for fixtures that never read
/// the fix log.
pub struct UnsupportedFixes;

impl FixBackend for UnsupportedFixes {
    fn list(
        &self,
        _since: Option<i64>,
        _limit: usize,
    ) -> Result<Vec<crate::fixes::FixEntryWire>, String> {
        Err("fix log backend not configured for this test fixture".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::SourceRegistry;
    use std::sync::mpsc;
    use std::time::Duration;

    /// R9/R10, deterministic: `refresh()` must not start (or finish) its
    /// read-build-replace while another caller holds `rebuild_lock`. The
    /// test takes the lock itself, so no wall-clock measurement of a
    /// "single call" is involved and the result does not depend on host
    /// load. While the lock is held, the cache already contains a source
    /// the shared graph does not; a refresh that ignored the lock would
    /// replace the graph with one containing it.
    #[test]
    fn refresh_waits_for_the_rebuild_lock_and_runs_once_it_is_released() {
        let data_dir = tempfile::tempdir().expect("data dir");
        let cache_path = data_dir.path().join("cache.db");

        let registry =
            SourceRegistry::new(Cache::open(&cache_path).expect("open cache")).expect("registry");
        let initial = UnitGraph::build_from_cache(&Cache::open(&cache_path).expect("open cache"))
            .expect("initial graph");
        let shared = Arc::new(SharedGraph::new(initial));
        let graph_refresh = GraphRefresh::new(shared.clone(), cache_path);

        let vault = tempfile::tempdir().expect("vault");
        std::fs::write(vault.path().join("note.md"), "# Note\n").expect("write note");
        registry.register("base", vault.path()).expect("register");
        assert!(
            shared.resolve_link("[[note]]", Some("base")).is_err(),
            "precondition: the shared graph predates the registration"
        );

        let guard = graph_refresh
            .rebuild_lock
            .lock()
            .expect("take rebuild_lock");
        let (done_tx, done_rx) = mpsc::channel();
        let worker = {
            let graph_refresh = graph_refresh.clone();
            std::thread::spawn(move || {
                let result = graph_refresh.refresh();
                done_tx.send(result).expect("report refresh result");
            })
        };

        // The refresh must stay blocked for as long as the lock is held.
        // Waiting longer only makes a wrongly-passing refresh more likely
        // to be caught; a slow host can never make this part fail.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "refresh() returned while the test held rebuild_lock"
        );
        assert!(
            shared.resolve_link("[[note]]", Some("base")).is_err(),
            "refresh() replaced the graph while the test held rebuild_lock"
        );

        drop(guard);
        done_rx
            .recv_timeout(Duration::from_secs(300))
            .expect("refresh() must finish once the lock is released")
            .expect("refresh succeeds");
        worker.join().expect("worker must not panic");
        assert!(
            shared.resolve_link("[[note]]", Some("base")).is_ok(),
            "the released refresh must install the graph built from the cache"
        );
    }
}
