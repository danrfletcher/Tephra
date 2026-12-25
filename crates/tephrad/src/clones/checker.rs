//! The clone checker: the one task that keeps the `local_clones` table
//! right. It finds clones inside local sources, follows a change of origin
//! and drops a clone that is really gone. It makes no request.
//!
//! A pass checks the stored clones first, then discovers new ones, then
//! acts on what is stored ([`apply_skips`]). A repo that was skipped at the
//! previous pass and is not now is released: each whole-account source that
//! lists it takes a full list at its next poll, and until a poll of a source
//! that holds it has finished, the repo is remembered, in memory only, as
//! still being read again ([`CloneChecker::being_read_again`]). A pass runs
//! every [`DEFAULT_CLONE_TICK`] once a remote hub is set, once during
//! start-up, and on [`SourceRegistry::check_clones_now`]. Only a counting
//! pass (the timer's) counts misses; a clone is dropped at its second miss
//! in a row.
//!
//! The cache is read and written under its lock, a write under the writer
//! gate too; neither is held while the disk is looked at. Since a source can
//! be removed or renamed in between, every write checks the source by id in
//! its own transaction.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tephra_cache::{Cache, CacheError, LocalCloneRow, SourceRow};

use super::skip::apply_skips;
use super::{read_origin, GithubOrigin};
use crate::registry::{retry_cache_on_busy, DaemonEvent, SourceRegistry};
use crate::remote_github::{RemoteHub, GITHUB_KIND, WHOLE_ACCOUNT_TARGET};
use crate::writer_gate::WriterGate;

/// How often the timer runs a pass.
pub const DEFAULT_CLONE_TICK: Duration = Duration::from_secs(60);

/// Every this many counting passes, discovery searches every source,
/// changed or not: `git init` and `git remote add` change no indexed file.
const SEARCH_ALL_EVERY: u64 = 10;

/// Called with a folder just before a pass looks at it. A test seam.
pub type CloneLookHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// What lasts from one pass to the next. Its lock is held for a whole pass,
/// so passes run one after the other.
#[derive(Default)]
struct State {
    counting_passes: u64,
    /// The stored clones missed by the last counting look, by `(source,
    /// rel_path)`, with the source's id then (`None`: not registered). A
    /// source removed and added again has another id, so starts at none.
    missed: HashMap<(String, String), Option<i64>>,
    /// Each searched source's unit count and highest unit id at its last
    /// search, by source id.
    searched: HashMap<i64, (i64, i64)>,
}

/// A repo as `(owner, repo)` in lower case.
pub(crate) type RepoKey = (String, String);

/// What is known of repos released from their clones. Its lock is taken
/// with the cache locked or not, and nothing else is locked under it.
#[derive(Default)]
struct Releases {
    /// The repos skipped at the last pass. Empty after a start, whose first
    /// poll is a full list anyway.
    skipped: HashSet<RepoKey>,
    /// By the id of each GitHub source: the released repos that no poll of
    /// it has read since.
    unread: HashMap<i64, HashSet<RepoKey>>,
}

/// What a look at a stored clone says.
enum Look {
    Good,
    Miss,
    /// Nothing can be told: the row and its count stay as they are.
    Unknown,
    /// The source's root is not there to look in: the count goes back to 0.
    Away,
}

#[derive(PartialEq)]
enum Root {
    Readable,
    /// Missing, unreadable, not a folder, or with no entry at all: an
    /// unplugged disk or an empty mount point looks like this.
    Away,
    Unknown,
}

fn root_state(root: &Path) -> Root {
    match fs::read_dir(root) {
        Ok(mut entries) => match entries.next() {
            Some(Ok(_)) => Root::Readable,
            Some(Err(_)) => Root::Unknown,
            None => Root::Away,
        },
        Err(e) => match e.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied => {
                Root::Away
            }
            _ => Root::Unknown,
        },
    }
}

/// `root/rel`, without the trailing separator that joining an empty `rel`
/// would add.
fn folder(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

/// Every folder above one of `files`, the root (`""`) included, each once
/// and each after its parent.
fn ancestors(files: &[String]) -> BTreeSet<&str> {
    let mut dirs = BTreeSet::new();
    for file in files {
        let mut rest = file.as_str();
        while let Some((dir, _)) = rest.rsplit_once('/') {
            if !dirs.insert(dir) {
                break;
            }
            rest = dir;
        }
        dirs.insert("");
    }
    dirs
}

pub(crate) struct CloneChecker {
    cache: Arc<Mutex<Cache>>,
    gate: Arc<WriterGate>,
    events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    state: Mutex<State>,
    releases: Mutex<Releases>,
    stop: AtomicBool,
    hook: Mutex<Option<CloneLookHook>>,
}

/// What a pass leaves to do.
#[derive(Default)]
struct Passed {
    /// The whole-account sources that hold a repo this pass saw released.
    released: Vec<String>,
    /// The sources this pass cleared a skipped repo from.
    cleared: Vec<String>,
    /// The one-repo and repo-folder sources this pass suspended.
    suspended: Vec<String>,
}

/// One pass under way.
struct Pass<'a> {
    checker: &'a CloneChecker,
    /// Tephra's own data folder, resolved: no clone at or below it counts.
    data_dir: PathBuf,
    count_misses: bool,
    /// Discovery searches every source, changed or not.
    search_all: bool,
    should_stop: &'a dyn Fn() -> bool,
}

impl CloneChecker {
    pub(crate) fn new(
        cache: Arc<Mutex<Cache>>,
        gate: Arc<WriterGate>,
        events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    ) -> Self {
        CloneChecker {
            cache,
            gate,
            events_tx,
            state: Mutex::new(State::default()),
            releases: Mutex::new(Releases::default()),
            stop: AtomicBool::new(false),
            hook: Mutex::new(None),
        }
    }

    /// A running pass stops before its next folder; later ones do nothing.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn releases(&self) -> MutexGuard<'_, Releases> {
        self.releases.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether GitHub's copy of `owner/repo`, released from its clone, has
    /// not been read again by the GitHub source `source` yet. A repo whose
    /// last clone went since the last pass counts too.
    pub(crate) fn being_read_again(
        &self,
        cache: &Cache,
        source: &str,
        owner: &str,
        repo: &str,
    ) -> Result<bool, CacheError> {
        let Some(row) = cache.get_source(source)? else {
            return Ok(false);
        };
        let key = (owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
        let releases = self.releases();
        Ok(releases
            .unread
            .get(&row.id)
            .is_some_and(|repos| repos.contains(&key))
            || (releases.skipped.contains(&key) && !cache.is_skipped(owner, repo)?))
    }

    /// The released repos the source `id` has still to read. A poll takes
    /// this before it asks GitHub anything.
    pub(crate) fn unread(&self, id: i64) -> HashSet<RepoKey> {
        self.releases().unread.get(&id).cloned().unwrap_or_default()
    }

    /// A poll of the source `id` that started with `repos` unread finished.
    pub(crate) fn read_again(&self, id: i64, repos: &HashSet<RepoKey>) {
        let mut releases = self.releases();
        if let Some(unread) = releases.unread.get_mut(&id) {
            unread.retain(|r| !repos.contains(r));
            if unread.is_empty() {
                releases.unread.remove(&id);
            }
        }
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One pass. `should_stop` is asked before each folder. Returns what is
    /// left to do, outside the checker's locks.
    #[must_use]
    fn pass(
        &self,
        data_dir: &Path,
        count_misses: bool,
        search_all: bool,
        should_stop: &dyn Fn() -> bool,
    ) -> Passed {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let pass = Pass {
            checker: self,
            data_dir: fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf()),
            count_misses,
            search_all,
            should_stop,
        };
        let mut passed = Passed::default();
        if let Err(e) = pass.run(&mut state, &mut passed) {
            tracing::warn!(error = %e, "the clone check could not finish");
        }
        passed
    }
}

impl Pass<'_> {
    fn stopped(&self) -> bool {
        self.checker.stop.load(Ordering::SeqCst) || (self.should_stop)()
    }

    fn looking_at(&self, dir: &Path) {
        let hook = self
            .checker
            .hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(dir);
        }
    }

    fn run(&self, state: &mut State, passed: &mut Passed) -> Result<(), CacheError> {
        if self.stopped() {
            return Ok(());
        }
        if self.count_misses {
            state.counting_passes += 1;
        }
        let (sources, stored) = {
            let cache = self.checker.cache();
            let mut sources = cache.list_sources()?;
            sources.retain(|s| !s.is_remote());
            (sources, cache.local_clones()?)
        };

        let mut failed = false;
        let done = self.act(state, &sources, &stored, passed, &mut failed);
        // The graph names local files by the stored clones, so a change to
        // them needs a rebuild even when no GitHub source changed (a second
        // clone taking over, say). Any event of `apply_skips` gives one. A
        // skip that failed is left whole: the pass that finishes it sends
        // the event.
        if !failed && passed.cleared.is_empty() && passed.suspended.is_empty() {
            self.announce_changed_clones(&stored)?;
        }
        done
    }

    /// The writes of a pass.
    fn act(
        &self,
        state: &mut State,
        sources: &[SourceRow],
        stored: &[LocalCloneRow],
        passed: &mut Passed,
        failed: &mut bool,
    ) -> Result<(), CacheError> {
        self.check_stored(state, sources, stored)?;
        self.discover(state, sources)?;
        passed.released = self.released()?;
        apply_skips(
            &self.checker.cache,
            &self.checker.gate,
            &self.checker.events_tx,
            &self.data_dir,
            &|| self.stopped(),
            &mut passed.cleared,
            &mut passed.suspended,
            failed,
        )
    }

    /// Sends one `SourceChanged` with no paths if the stored clones are not
    /// those of `before`.
    fn announce_changed_clones(&self, before: &[LocalCloneRow]) -> Result<(), CacheError> {
        let now = self.checker.cache().local_clones()?;
        let changed = now
            .iter()
            .find(|c| !before.contains(c))
            .or_else(|| before.iter().find(|c| !now.contains(c)));
        if let Some(clone) = changed {
            let _ = self.checker.events_tx.send(DaemonEvent::SourceChanged {
                source: clone.source.clone(),
                paths: Vec::new(),
                fixes: Vec::new(),
            });
        }
        Ok(())
    }

    /// Compares the skipped repos with those of the previous pass. A repo
    /// never pushed to has a row like a released one, so the rows alone
    /// cannot tell. Each GitHub source that holds a released repo has it to
    /// read again; the whole-account ones are returned.
    fn released(&self) -> Result<Vec<String>, CacheError> {
        let cache = self.checker.cache();
        let mut skipped = HashSet::new();
        for clone in cache.local_clones()? {
            if cache.is_skipped(&clone.owner, &clone.repo)? {
                skipped.insert((clone.owner, clone.repo));
            }
        }
        let gone: HashSet<RepoKey> = self
            .checker
            .releases()
            .skipped
            .difference(&skipped)
            .cloned()
            .collect();
        let mut accounts = Vec::new();
        let mut unread: Vec<(i64, HashSet<RepoKey>)> = Vec::new();
        if !gone.is_empty() {
            for (owner, repo) in &gone {
                tracing::info!(%owner, %repo, "repo released: it has no local clone any more");
            }
            let key = |owner: &str, repo: &str| -> RepoKey {
                (owner.to_ascii_lowercase(), repo.to_ascii_lowercase())
            };
            for source in cache.remote_sources()? {
                if source.kind != GITHUB_KIND {
                    continue;
                }
                let whole = source.target == WHOLE_ACCOUNT_TARGET;
                let held: HashSet<RepoKey> = if whole {
                    cache
                        .remote_account_repos(&source.name)?
                        .iter()
                        .map(|r| key(&r.owner, &r.repo))
                        .collect()
                } else {
                    source
                        .target
                        .split_once('/')
                        .map(|(o, r)| key(o, r))
                        .into_iter()
                        .collect()
                };
                let held: HashSet<RepoKey> = held.intersection(&gone).cloned().collect();
                if held.is_empty() {
                    continue;
                }
                if let Some(row) = cache.get_source(&source.name)? {
                    unread.push((row.id, held));
                }
                if whole {
                    accounts.push(source.name);
                }
            }
        }
        // Stored only now, so a failed look is made again.
        let mut releases = self.checker.releases();
        for (id, repos) in unread {
            releases.unread.entry(id).or_default().extend(repos);
        }
        releases.skipped = skipped;
        Ok(accounts)
    }

    fn write(
        &self,
        source: &str,
        source_id: Option<i64>,
        write: impl Fn(&Cache) -> Result<bool, CacheError>,
    ) -> Result<bool, CacheError> {
        let cache = self.checker.cache();
        retry_cache_on_busy(&self.checker.gate, || {
            cache.write_for_local_source(source, source_id, &write)
        })
    }

    fn check_stored(
        &self,
        state: &mut State,
        sources: &[SourceRow],
        stored: &[LocalCloneRow],
    ) -> Result<(), CacheError> {
        let keys: HashSet<(&str, &str)> = stored
            .iter()
            .map(|c| (c.source.as_str(), c.rel_path.as_str()))
            .collect();
        state
            .missed
            .retain(|(source, rel), _| keys.contains(&(source.as_str(), rel.as_str())));

        for row in stored {
            if self.stopped() {
                return Ok(());
            }
            let source = sources.iter().find(|s| s.name == row.source);
            let source_id = source.map(|s| s.id);
            let (look, origin) = match source {
                // No source, so no indexed file.
                None => (Look::Miss, None),
                Some(source) => self.look(source, &row.rel_path)?,
            };
            let key = (row.source.clone(), row.rel_path.clone());
            if let Some(origin) = origin {
                let now = LocalCloneRow {
                    owner: origin.owner,
                    repo: origin.repo,
                    is_worktree: origin.is_worktree,
                    ..row.clone()
                };
                if now != *row
                    && self.write(&row.source, source_id, |c| c.update_local_clone(&now))?
                {
                    tracing::info!(source = %row.source, folder = %row.rel_path, owner = %now.owner, repo = %now.repo, "local clone changed");
                }
            }
            match look {
                Look::Good | Look::Away => {
                    state.missed.remove(&key);
                }
                Look::Unknown => {}
                Look::Miss if !self.count_misses => {}
                Look::Miss => {
                    if state.missed.get(&key) == Some(&source_id) {
                        if self.write(&row.source, source_id, |c| {
                            c.delete_local_clone(&row.source, &row.rel_path)
                        })? {
                            tracing::info!(source = %row.source, folder = %row.rel_path, owner = %row.owner, repo = %row.repo, "local clone gone");
                        }
                        state.missed.remove(&key);
                    } else {
                        state.missed.insert(key, source_id);
                    }
                }
            }
        }
        Ok(())
    }

    /// The stored clone of `source` at `rel`, as the disk and the index
    /// have it now; its origin too, when the look could read one.
    fn look(
        &self,
        source: &SourceRow,
        rel: &str,
    ) -> Result<(Look, Option<GithubOrigin>), CacheError> {
        let root = Path::new(&source.path);
        let dir = folder(root, rel);
        self.looking_at(&dir);
        match root_state(root) {
            Root::Readable => {}
            Root::Away => return Ok((Look::Away, None)),
            Root::Unknown => return Ok((Look::Unknown, None)),
        }
        let origin = match read_origin(&dir) {
            Ok(Some(origin)) => origin,
            Ok(None) => return Ok((Look::Miss, None)),
            Err(e) => {
                tracing::debug!(dir = %dir.display(), error = %e, "clone not checked");
                return Ok((Look::Unknown, None));
            }
        };
        let (finished, indexed) = self.checker.cache().indexed_below(source.id, rel)?;
        let look = match (finished, indexed) {
            (false, _) => Look::Unknown,
            (true, true) => Look::Good,
            (true, false) => Look::Miss,
        };
        Ok((look, Some(origin)))
    }

    /// Looks for clones in the folders of indexed files. Only inserts.
    fn discover(&self, state: &mut State, sources: &[SourceRow]) -> Result<(), CacheError> {
        state
            .searched
            .retain(|id, _| sources.iter().any(|s| s.id == *id));
        let search_all = self.search_all
            || (self.count_misses && state.counting_passes.is_multiple_of(SEARCH_ALL_EVERY));

        for source in sources {
            if self.stopped() {
                return Ok(());
            }
            let root = Path::new(&source.path);
            let (finished, signature) = self.checker.cache().index_signature(source.id)?;
            if !finished || root_state(root) != Root::Readable {
                // Forgotten, so it is searched as soon as this ends.
                state.searched.remove(&source.id);
                continue;
            }
            if !search_all && state.searched.get(&source.id) == Some(&signature) {
                continue;
            }
            let (files, stored) = {
                let cache = self.checker.cache();
                (cache.unit_paths(source.id)?, cache.local_clones()?)
            };
            let stored: HashSet<&str> = stored
                .iter()
                .filter(|c| c.source == source.name)
                .map(|c| c.rel_path.as_str())
                .collect();
            let real_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            // Folders that are not real ones (a symlink, say), and all
            // below them.
            let mut not_followed: HashSet<&str> = HashSet::new();
            for rel in ancestors(&files) {
                if self.stopped() {
                    return Ok(());
                }
                if !rel.is_empty() {
                    let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
                    let real = !not_followed.contains(parent)
                        && fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.is_dir());
                    if !real {
                        not_followed.insert(rel);
                        continue;
                    }
                }
                if stored.contains(rel) || folder(&real_root, rel).starts_with(&self.data_dir) {
                    continue;
                }
                let dir = folder(root, rel);
                self.looking_at(&dir);
                // An unreadable folder is tried again at the next search.
                let Ok(Some(origin)) = read_origin(&dir) else {
                    continue;
                };
                let clone = LocalCloneRow {
                    source: source.name.clone(),
                    rel_path: rel.to_string(),
                    owner: origin.owner,
                    repo: origin.repo,
                    is_worktree: origin.is_worktree,
                };
                if self.write(&source.name, Some(source.id), |c| {
                    c.insert_local_clone(&clone)
                })? {
                    state
                        .missed
                        .remove(&(clone.source.clone(), clone.rel_path.clone()));
                    tracing::info!(source = %clone.source, folder = %clone.rel_path, owner = %clone.owner, repo = %clone.repo, "local clone found");
                }
            }
            state.searched.insert(source.id, signature);
        }
        Ok(())
    }
}

impl SourceRegistry {
    /// One clone check pass, done when this returns. `count_misses` is what
    /// the timer passes: a missing clone counts towards being dropped.
    /// Blocking.
    pub fn check_clones_now(&self, count_misses: bool) {
        self.run_clone_check(count_misses, &|| false);
    }

    pub(crate) fn run_clone_check(&self, count_misses: bool, should_stop: &dyn Fn() -> bool) {
        let data_dir = self.clone_data_dir(self.remote.get().map(Arc::as_ref));
        let passed = self
            .clones
            .pass(&data_dir, count_misses, false, should_stop);
        self.after_pass(&passed);
    }

    /// The pass `source.add_github` runs before it lists: it counts no
    /// misses and searches every source, so a `git remote add` that changed
    /// no indexed file is seen too. Blocking.
    pub(crate) fn run_clone_check_for_add(&self) {
        let data_dir = self.clone_data_dir(self.remote.get().map(Arc::as_ref));
        let passed = self.clones.pass(&data_dir, false, true, &|| false);
        self.after_pass(&passed);
    }

    /// Asks each account for the full list that brings a released repo back,
    /// and retries once the waiting fixes of each source a repo was cleared
    /// from, and of each source just suspended (whatever their backoff: it
    /// has no syncs to try them again). Blocking: a retry may make requests.
    fn after_pass(&self, passed: &Passed) {
        if let Some(hub) = self.remote.get() {
            for account in &passed.released {
                self.list_parent_again(hub, account);
            }
        }
        if let Some(fixer) = self.rename_fixer() {
            for source in &passed.cleared {
                fixer.remote_synced(source, None);
            }
            for source in &passed.suspended {
                fixer.remote_suspended(source);
            }
        }
    }

    /// Tephra's own data folder: the hub's, or the cache file's folder.
    fn clone_data_dir(&self, hub: Option<&RemoteHub>) -> PathBuf {
        match hub {
            Some(hub) => hub.data_dir.clone(),
            None => match self.cache_path.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
                _ => PathBuf::from("."),
            },
        }
    }

    /// Starts the clone check timer. Called once, when the hub is set.
    pub(crate) fn start_clone_checker(&self, hub: &RemoteHub) {
        let tick = hub.clone_tick;
        let data_dir = self.clone_data_dir(Some(hub));
        let checker = Arc::clone(&self.clones);
        let registry = hub.registry.get().cloned();
        self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(tick).await;
                let checker = Arc::clone(&checker);
                let data_dir = data_dir.clone();
                let registry = registry.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let passed = checker.pass(&data_dir, true, false, &|| false);
                    if let Some(registry) = registry.and_then(|r| r.upgrade()) {
                        registry.after_pass(&passed);
                    }
                })
                .await;
            }
        });
    }

    /// Test seam: see [`CloneLookHook`]. Not for the daemon's own use.
    #[doc(hidden)]
    pub fn set_clone_look_hook(&self, hook: Option<CloneLookHook>) {
        *self.clones.hook.lock().unwrap_or_else(|p| p.into_inner()) = hook;
    }
}
