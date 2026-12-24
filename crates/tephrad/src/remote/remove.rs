//! Removing a remote source (atlas-27 PR-13): `source.unregister` for a GitHub
//! or Drive source.
//!
//! The decision is the daemon's. Without `force` a source that holds work the
//! remote does not have is refused, with the counts, and nothing changes.
//! With `force` that work is discarded with everything else Tephra keeps for
//! the source. Either way a removal makes no request to GitHub or Drive,
//! never touches the credential store, and never writes to a git clone
//! except by deleting its directory.
//!
//! The order, under the one removal lock (two removals never interleave):
//!
//! 1. A look at the clone or the cache as it is on the disk now (no
//!    network), and the unsent work from the cache's own count, plus the
//!    commits of a git clone that no remote-tracking branch has (a stash,
//!    another branch) and the files git ignores in it; with no git clone, the
//!    cached copies that are not what was fetched and the files the listing
//!    does not have; with or without one, the files outside `clone/` and the
//!    folders there that are a clone of their own (the whole of `clone/` too
//!    in a source for a folder of a repo, which git is not asked about). A git
//!    clone is also asked for `git status`, whatever the count of the pass
//!    says, and for the edits of the files it is told not to report
//!    (skip-worktree, assume-unchanged). Unsent work is refused here, with
//!    nothing paused, and so is a git clone that could not be looked at (git is
//!    mid-operation) or that has a submodule with anything in it.
//! 2. The source's workers are paused ([`Removal::is_removing`]): the poller
//!    makes no request, the upload job sends nothing, a download stops at its
//!    next chunk, and a pass over the clone waits on the clone's lock, which
//!    the removal holds. The downloads in flight are waited for.
//! 3. The test pause point, then the same look and count again. An edit
//!    saved since step 1 is refused here; the workers resume at once.
//! 4. Only now does anything go: the directory `remote/<name>/` (a link in
//!    it is unlinked, never followed), then the watchers, then every row of
//!    the source in ONE transaction, then the in-memory state, then ONE
//!    `removed` event. A failure to delete the directory is reported with
//!    the source and its rows untouched, so a retry finishes the job.
//!
//! A job that outlives its source (a poller asleep until its next turn) ends
//! when it next looks: the source row is gone, or its generation moved.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tephra_cache::{
    UnsentWork, REASON_DELETED_ON_REMOTE, REASON_RELISTED_KEPT, REASON_SKIPPED_KEPT,
};
use tephra_remote::github::git_blob_sha;

use crate::registry::{
    retry_cache_on_busy, RegistryError, SourceChange, SourceChangeKind, SourceRegistry,
};
use crate::remote::clone_state::{parse_status_v2_z, tip_blobs, tracking_ref, Git};
use crate::remote::clone_sync::{is_git_clone, CloneCtx, Outcome, Pass};
use crate::remote::fetch::{hash_file, Layout};
use crate::remote::safe_path;
use crate::remote_github::{refused, RemoteHub, DRIVE_KIND, GITHUB_KIND};

/// How long a removal waits for the downloads of the source to stop. They
/// stop at their next chunk; one stuck on a silent network is not waited for
/// (the leader removes its own file when it ends, see `fetch.rs`).
const DOWNLOADS_STOP_WITHIN: Duration = Duration::from_secs(5);

/// How many times the directory is deleted again when something wrote into
/// it while it was being deleted.
const DELETE_TRIES: usize = 5;

type Hook = Arc<dyn Fn() + Send + Sync>;

/// What the hub knows of removals.
#[derive(Default)]
pub(crate) struct Removal {
    /// One removal at a time.
    pub(crate) lock: Mutex<()>,
    /// The sources whose removal is under way: their workers hold still.
    pausing: Mutex<HashSet<String>>,
    /// A number per source name that moves when the source is removed. A
    /// job holds the number it started with and ends when it moved, so a
    /// source added again under the name is never served by the old job.
    generations: Mutex<HashMap<String, u64>>,
    /// Test-only: called between the workers being paused and the second
    /// look at the unsent work.
    hook: Mutex<Option<Hook>>,
}

impl RemoteHub {
    /// True while the removal of `source` is under way. The workers of the
    /// source make no request and write nothing then.
    pub(crate) fn is_removing(&self, source: &str) -> bool {
        self.removal
            .pausing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(source)
    }

    /// The generation of the source named `source`. A job reads it when it
    /// starts and ends when it is not the same any more.
    pub(crate) fn generation(&self, source: &str) -> u64 {
        self.removal
            .generations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(source)
            .copied()
            .unwrap_or(0)
    }

    /// Test-only: `f` runs in every removal that is not forced, after the
    /// source's workers are paused and before the unsent work is looked at
    /// for the last time. A test saves an edit there to prove the second
    /// look refuses the removal.
    #[doc(hidden)]
    pub fn set_removal_pause_hook(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.removal.hook.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(f));
    }

    fn run_removal_hook(&self) {
        let hook = self
            .removal
            .hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// Marks the source as being removed until it is dropped, however the
/// removal ends.
pub(crate) struct Paused<'a> {
    hub: &'a RemoteHub,
    name: &'a str,
}

impl<'a> Paused<'a> {
    pub(crate) fn new(hub: &'a RemoteHub, name: &'a str) -> Self {
        hub.removal
            .pausing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string());
        Paused { hub, name }
    }
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        self.hub
            .removal
            .pausing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(self.name);
    }
}

/// `true` for a name that is one plain path segment: what a source's
/// directory under `remote/` is called. Anything else (`..`, a separator, a
/// drive prefix, an empty name, a NUL) could name a place outside `remote/`.
pub(crate) fn is_plain_dir_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return false;
    }
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(n)), None) if n == name
    )
}

/// Deletes `dir` and everything in it. A link inside it is unlinked, never
/// followed; if `dir` is itself a link only the link goes. A directory that
/// is not there is not an error. Tries again a few times when something
/// writes into it meanwhile.
pub(crate) fn remove_dir_safely(dir: &Path) -> io::Result<()> {
    let mut last = None;
    for _ in 0..DELETE_TRIES {
        match std::fs::symlink_metadata(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(meta) if meta.file_type().is_symlink() || meta.is_file() => {
                return match std::fs::remove_file(dir) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                };
            }
            Ok(_) => {}
        }
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("the directory could not be deleted")))
}

/// Deletes the files Tephra keeps for a removed source: everything in
/// `dir` except `kept-clones`, the clones the source gave up when a child of
/// it was folded back (PR-11). Those are the person's: removing the source
/// never deletes them (E9, F4).
pub(crate) fn remove_cache_dir(dir: &Path) -> io::Result<()> {
    let is_real_dir = std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir());
    let kept = dir.join(crate::remote::unpromote::KEPT_CLONES);
    if !is_real_dir || std::fs::symlink_metadata(&kept).is_err() {
        return remove_dir_safely(dir);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == crate::remote::unpromote::KEPT_CLONES {
            continue;
        }
        remove_dir_safely(&entry.path())?;
    }
    Ok(())
}

/// How deep [`holds_clone`] looks: `remote/<x>/clone/<owner>/<repo>/.git` is
/// four folders below `remote/<x>`.
const CLONE_SEARCH_DEPTH: usize = 6;

/// Whether `dir` holds a `.git` (a clone of the person's) or the
/// `kept-clones` folder, at any depth within [`CLONE_SEARCH_DEPTH`]. A link
/// is not followed. When a folder cannot be read the answer is `true`: what
/// cannot be looked at is not deleted.
pub(crate) fn holds_clone(dir: &Path) -> bool {
    fn walk(dir: &Path, depth: usize) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return true;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".git" || name == crate::remote::unpromote::KEPT_CLONES {
                return true;
            }
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && depth > 0 && walk(&entry.path(), depth - 1) {
                return true;
            }
        }
        false
    }
    walk(dir, CLONE_SEARCH_DEPTH)
}

/// What the person is told about a directory that could not be deleted:
/// the kind of failure, never a path (the message may reach a client).
fn io_reason(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "permission denied".to_string(),
        other => other.to_string(),
    }
}

impl SourceRegistry {
    /// `source.unregister` of the remote source `name` (see the module
    /// documentation). Returns `NotFound` when the source is gone by the
    /// time this removal holds the lock (another removal got there first).
    pub(crate) fn remove_remote_source(
        &self,
        hub: &Arc<RemoteHub>,
        name: &str,
        force: bool,
    ) -> Result<(), RegistryError> {
        if !is_plain_dir_name(name) {
            return Err(refused(
                "invalid_name",
                format!("\"{name}\" is not a name a source can have"),
            ));
        }
        let _one = hub.removal.lock.lock().unwrap_or_else(|p| p.into_inner());
        let source = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.remote_source(name)?
        };
        let Some(source) = source else {
            return Err(RegistryError::NotFound(name.to_string()));
        };

        // 1. The look before anything is paused.
        if !force {
            self.refuse_unsent_work(hub, name, &source.kind, false)?;
        }

        // 2. Hold the workers still, and wait for the downloads.
        let _paused = Paused::new(hub, name);
        hub.fetches.wait_idle(name, DOWNLOADS_STOP_WITHIN);
        let clone_lock = hub.clone_lock(name);
        let _clone = clone_lock.lock().unwrap_or_else(|p| p.into_inner());

        // 3. The look again, just before the delete.
        if !force {
            hub.run_removal_hook();
            self.refuse_unsent_work(hub, name, &source.kind, true)?;
        }

        // 4. Delete: the directory first (so a failure leaves the source
        // whole), then the rows.
        if let Err(e) = remove_cache_dir(&hub.cache_dir(name)) {
            tracing::warn!(source = %name, kind = ?e.kind(), "the directory of a source being removed could not be deleted");
            return Err(RegistryError::Remote(
                crate::remote_github::RemoteAddError::Failed(format!(
                    "could not delete the files Tephra keeps for \"{name}\" ({}); the source is still registered, try again",
                    io_reason(&e)
                )),
            ));
        }
        crate::remote::upload::stop_watch(hub, name);
        crate::remote::clone_sync::stop_watch(hub, name);
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            retry_cache_on_busy(&self.gate, || cache.delete_remote_source(name))?;
        }
        self.forget_remote_source_state(hub, name);
        self.forget_runtime_state(name);
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Removed, name)]);
        Ok(())
    }

    /// What the hub holds in memory for a source that is gone, so a source
    /// added again under the name starts with nothing of the old one.
    pub(crate) fn forget_remote_source_state(&self, hub: &RemoteHub, name: &str) {
        *hub.removal
            .generations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(name.to_string())
            .or_insert(0) += 1;
        hub.polling
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        let slot = hub
            .uploaders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        if let Some(slot) = slot {
            // The job looks at its generation and ends.
            slot.poke(false);
        }
        hub.clone_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
    }

    /// Looks at the source as it is on the disk now (no network) and refuses
    /// when it holds unsent work. `locked` says the caller holds the clone's
    /// lock.
    fn refuse_unsent_work(
        &self,
        hub: &Arc<RemoteHub>,
        name: &str,
        kind: &str,
        locked: bool,
    ) -> Result<(), RegistryError> {
        let mut not_looked_at = false;
        if kind == GITHUB_KIND {
            let ctx = CloneCtx {
                name: name.to_string(),
                cache_path: self.cache_path.clone(),
                gate: self.gate.clone(),
                events_tx: self.events_tx.clone(),
                hub: hub.clone(),
            };
            let outcome = if locked {
                ctx.recount_locked()
            } else {
                ctx.run(Pass::Recount)
            };
            // The stored count is from an earlier look.
            not_looked_at =
                outcome == Outcome::Skipped && is_git_clone(&hub.cache_dir(name).join("clone"));
        } else if kind == DRIVE_KIND {
            if let Err(why) = self.scan_drive_edits_now(name) {
                tracing::warn!(source = %name, why, "the cache of a Drive source could not be looked at before its removal");
            }
        }
        let mut work = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            retry_cache_on_busy(&self.gate, || cache.remote_unsent_work(name))?
        };
        let mut ignored = Vec::new();
        let mut submodule = None;
        if kind == GITHUB_KIND {
            let branch = {
                let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                cache.remote_source(name)?.and_then(|s| s.branch)
            };
            // The pass may not have compared the clone at all (no branch, no
            // remote-tracking ref), and it does not look into submodules.
            let changed = uncommitted_files(hub, name, branch.as_deref())?;
            // The count of the pass sees the checked-out files only.
            let commits = stranded_commits(hub, name)?;
            work.not_pushed = work.not_pushed.max(commits).max(changed);
            submodule = find_submodule(hub, name)?;
            work.needs_attention += self.edited_copies(hub, name)?;
            // Nor does it see what git ignores, which is on no remote.
            ignored = ignored_files(hub, name)?;
            work.needs_attention += ignored.len() as u64;
        }
        if !work.is_empty() {
            Err(RegistryError::UnsentWork {
                name: name.to_string(),
                work,
                ignored,
            })
        } else if not_looked_at {
            Err(clone_not_looked_at(name))
        } else if let Some(submodule) = submodule {
            Err(clone_has_submodule(name, &submodule))
        } else {
            Ok(())
        }
    }

    /// What only the disk shows of the GitHub source `name`: the cached
    /// copies that are neither the blob the listing names nor the one fetched
    /// (the listing may have moved on since), and what [`look_on_disk`] finds
    /// that is no listed file's copy (a file the person saved, a clone made by
    /// hand below the source's directory). With a git clone, in a source that
    /// is not for a folder of a repo, git answers for what is inside `clone/`,
    /// so only what is outside it counts. Items the cache already counts as
    /// kept are not counted again. A copy that cannot be read counts.
    fn edited_copies(&self, hub: &RemoteHub, name: &str) -> Result<u64, RegistryError> {
        let source = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.remote_source(name)?
        };
        let Some(source) = source else {
            return Ok(0);
        };
        // Before the items are read: a download that ends meanwhile has its
        // row already, so its file is matched.
        let dir = hub.cache_dir(name);
        let git_answers = source.subpath.is_none() && is_git_clone(&dir.join("clone"));
        let mut found_on_disk = look_on_disk(&dir, git_answers);
        if git_answers {
            return Ok(found_on_disk.unlisted());
        }
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let mut edited = 0;
        for item in cache.remote_items(name)? {
            let counted = matches!(
                item.reason.as_deref(),
                Some(REASON_DELETED_ON_REMOTE | REASON_SKIPPED_KEPT | REASON_RELISTED_KEPT)
            );
            let Some(row) = cache.remote_fetch_row(name, &item.path)? else {
                continue;
            };
            let sibling = cache.remote_has_case_sibling(name, &item.path)?;
            let found = match Layout::of(hub, &source, &row, sibling).existing(false) {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(_) => {
                    edited += u64::from(!counted);
                    continue;
                }
            };
            // By identity, not by name: the disk may spell a name in another
            // letter case than the listing.
            if let Ok(md) = std::fs::symlink_metadata(&found.path) {
                found_on_disk.files.remove(&(md.dev(), md.ino()));
            }
            if counted {
                continue;
            }
            let fetched = cache.remote_copy_stamp(name, &item.path)?;
            let unedited = hash_file(&found.path).is_ok_and(|(_, got)| {
                item.sha.as_ref() == Some(&got) || fetched.as_ref() == Some(&got)
            });
            if !unedited {
                edited += 1;
            }
        }
        Ok(edited + found_on_disk.unlisted())
    }

    /// Start-up: deletes every directory under `remote/` that no remote
    /// source owns. A crash between a removal's two deletes leaves one; a
    /// source added later under its name must begin empty.
    pub(crate) fn remove_orphan_remote_dirs(&self, hub: &RemoteHub) {
        let owned: HashSet<String> = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            match cache.remote_sources() {
                Ok(rows) => rows.into_iter().map(|r| r.name).collect(),
                // Not knowing who owns what, nothing is deleted.
                Err(_) => return,
            }
        };
        let root = hub.cache_dir("");
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if owned.contains(&name) || !is_plain_dir_name(&name) {
                continue;
            }
            // Only a directory is swept: not the note of an unpromote under
            // way, and not a place that holds a clone of the person's or the
            // clones a parent kept (E9, F4).
            let is_dir =
                std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.file_type().is_dir());
            if !is_dir || holds_clone(&entry.path()) {
                tracing::info!(source = %name, "a directory no source owns was left: it is not a cache or it holds a clone");
                continue;
            }
            match remove_dir_safely(&entry.path()) {
                Ok(()) => {
                    tracing::info!(source = %name, "a directory no source owns was removed (a removal was cut short)")
                }
                Err(e) => {
                    tracing::warn!(source = %name, kind = ?e.kind(), "a directory no source owns could not be removed")
                }
            }
        }
    }
}

/// What [`look_on_disk`] finds under a source's directory.
#[derive(Default)]
struct OnDisk {
    /// The files and links, by device and inode.
    files: HashMap<(u64, u64), PathBuf>,
    /// The folders that are a clone of their own (they hold a `.git`) or that
    /// cannot be read. Nothing inside them is listed in `files`.
    clones: u64,
}

impl OnDisk {
    /// The files still there and the clones.
    fn unlisted(&self) -> u64 {
        let files = self
            .files
            .values()
            .filter(|path| std::fs::symlink_metadata(path).is_ok())
            .count();
        files as u64 + self.clones
    }
}

/// Looks at everything a removal would delete under `dir`, at any depth. A
/// link is not followed. Left out: `kept-clones` (a removal keeps it), a
/// download's temporary files and the Finder's `.DS_Store`; and `clone/` when
/// `skip_clone` is set (a git clone which git answers for).
fn look_on_disk(dir: &Path, skip_clone: bool) -> OnDisk {
    let mut found = OnDisk::default();
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return found;
    }
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries =
            std::fs::read_dir(&folder).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
        let entries = match entries {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                found.clones += 1;
                continue;
            }
        };
        if entries.iter().any(|e| e.file_name() == ".git") {
            found.clones += 1;
            continue;
        }
        for entry in entries {
            let name = entry.file_name();
            if (folder == dir && name == crate::remote::unpromote::KEPT_CLONES)
                || (folder == dir && skip_clone && name == "clone")
                || is_leftover(&name)
            {
                continue;
            }
            // `DirEntry::metadata` does not follow a link.
            let Ok(md) = entry.metadata() else {
                continue;
            };
            if md.is_dir() {
                folders.push(entry.path());
            } else {
                found.files.insert((md.dev(), md.ino()), entry.path());
            }
        }
    }
    found
}

/// A file that is nobody's work: the Finder's `.DS_Store` or a download's
/// temporary file.
fn is_leftover(name: &OsStr) -> bool {
    name == ".DS_Store" || name.to_str().is_some_and(safe_path::is_temp_name)
}

/// What git ignores in `name`'s git clone, as git names it: a file, or a
/// folder (ending in `/`) that is ignored as a whole. Leftovers do not count,
/// nor does a folder that holds nothing else. Empty with no clone. A clone git
/// cannot answer for is an error.
fn ignored_files(hub: &RemoteHub, name: &str) -> Result<Vec<String>, RegistryError> {
    let root = hub.cache_dir(name).join("clone");
    if !is_git_clone(&root) {
        return Ok(Vec::new());
    }
    let git = Git::new(hub.git_program.clone(), root);
    let list = |extra: &[&str]| {
        let mut args = vec![
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ];
        args.extend_from_slice(extra);
        let out = git
            .run(&args)
            .ok()
            .filter(|out| out.ok())
            .ok_or_else(|| clone_not_looked_at(name))?;
        Ok::<_, RegistryError>(
            out.stdout
                .split(|b| *b == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect::<Vec<_>>(),
        )
    };
    // Every ignored file, to tell the folders that hold leftovers only.
    let mut files = list(&[])?;
    files.retain(|path| !Path::new(path).file_name().is_some_and(is_leftover));
    if files.is_empty() {
        return Ok(files);
    }
    files.sort_unstable();
    let mut named = list(&["--directory", "--no-empty-directory"])?;
    named.retain(|entry| {
        let at = files.partition_point(|file| file < entry);
        files
            .get(at)
            .is_some_and(|file| file == entry || (entry.ends_with('/') && file.starts_with(entry)))
    });
    Ok(named)
}

/// The commits of `name`'s git clone that no remote-tracking branch has: on
/// any branch or tag, a detached HEAD, or in the stash. 0 with no clone. A
/// clone git cannot answer for is an error: what cannot be looked at is not
/// deleted.
fn stranded_commits(hub: &RemoteHub, name: &str) -> Result<u64, RegistryError> {
    let root = hub.cache_dir(name).join("clone");
    if !is_git_clone(&root) {
        return Ok(0);
    }
    Git::new(hub.git_program.clone(), root)
        .run(&["rev-list", "--count", "--all", "--not", "--remotes"])
        .ok()
        .filter(|out| out.ok())
        .and_then(|out| out.line().parse().ok())
        .ok_or_else(|| clone_not_looked_at(name))
}

/// How many files of `name`'s git clone hold uncommitted work: tracked files
/// with a change (a submodule with work in it too, whatever the clone's config
/// says to ignore), the edited files `git status` is told not to report (see
/// [`hidden_edits`]) and untracked files that git does not ignore. An untracked file
/// that is exactly the file of the tracked `branch` at that path (what a fetch
/// leaves before the clone fast-forwards) and a leftover do not count. 0 with
/// no clone. A clone git cannot answer for is an error.
fn uncommitted_files(
    hub: &RemoteHub,
    name: &str,
    branch: Option<&str>,
) -> Result<u64, RegistryError> {
    let root = hub.cache_dir(name).join("clone");
    if !is_git_clone(&root) {
        return Ok(0);
    }
    let git = Git::new(hub.git_program.clone(), root.clone());
    let status = git
        .run(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .ok()
        .filter(|out| out.ok())
        .ok_or_else(|| clone_not_looked_at(name))?;
    let mut status = parse_status_v2_z(&status.stdout);
    status
        .untracked
        .retain(|path| !Path::new(path).file_name().is_some_and(is_leftover));
    if let Some(branch) = branch.filter(|_| !status.untracked.is_empty()) {
        // With no such ref nothing is exempt.
        if let Ok(blobs) = tip_blobs(&git, "HEAD", &tracking_ref(branch)) {
            status.untracked.retain(|path| {
                let on_disk = root.join(path);
                !blobs.get(path).is_some_and(|sha| {
                    std::fs::symlink_metadata(&on_disk).is_ok_and(|m| m.is_file())
                        && crate::remote::poll::file_has_blob_sha(&on_disk, sha)
                })
            });
        }
    }
    let mut hidden = hidden_edits(&git, &root, name)?;
    hidden.retain(|path| !status.tracked.contains(path));
    Ok(
        (status.tracked.len() + status.unmerged.len() + status.untracked.len() + hidden.len())
            as u64,
    )
}

/// The tracked files marked skip-worktree or assume-unchanged, which `git
/// status` does not report, that are on disk and are not their index blob. One
/// that is missing (a sparse checkout) does not count. The bytes are compared
/// as they are, with no git filter, so a file a filter rewrites counts.
fn hidden_edits(git: &Git, root: &Path, name: &str) -> Result<Vec<String>, RegistryError> {
    let index = git
        .run(&["ls-files", "-v", "--stage", "-z"])
        .ok()
        .filter(|out| out.ok())
        .ok_or_else(|| clone_not_looked_at(name))?;
    let mut edited = Vec::new();
    // `<tag> <mode> <sha> <stage>\t<path>`: the tag is `S` for skip-worktree
    // and lower case for assume-unchanged.
    for entry in index.stdout.split(|b| *b == 0) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let head = String::from_utf8_lossy(&entry[..tab]);
        let mut head = head.split(' ');
        let (Some(tag), Some(mode), Some(sha)) = (head.next(), head.next(), head.next()) else {
            continue;
        };
        let flagged = tag == "S" || tag.starts_with(|c: char| c.is_ascii_lowercase());
        // A submodule is [`find_submodule`]'s.
        if !flagged || mode == "160000" {
            continue;
        }
        let path = &entry[tab + 1..];
        let on_disk = root.join(OsStr::from_bytes(path));
        let meta = match std::fs::symlink_metadata(&on_disk) {
            Ok(meta) => Some(meta),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue
            }
            Err(_) => None,
        };
        // What cannot be read, or is of another type, counts.
        let same = meta.is_some_and(|meta| {
            if mode == "120000" {
                std::fs::read_link(&on_disk)
                    .is_ok_and(|target| git_blob_sha(target.as_os_str().as_bytes()) == sha)
            } else {
                meta.is_file() && crate::remote::poll::file_has_blob_sha(&on_disk, sha)
            }
        });
        if !same {
            edited.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    Ok(edited)
}

/// A submodule of `name`'s git clone whose work a removal would delete: one
/// that is checked out, one whose folder is not but holds something (see
/// [`holds_work`]), or the git data one left in `.git/modules` (its commits and
/// stashes stay there). Its commits, stashes and ignored files are not looked
/// at, so it is refused as it is. `None` with no clone.
fn find_submodule(hub: &RemoteHub, name: &str) -> Result<Option<String>, RegistryError> {
    let root = hub.cache_dir(name).join("clone");
    if !is_git_clone(&root) {
        return Ok(None);
    }
    let index = Git::new(hub.git_program.clone(), root.clone())
        .run(&["ls-files", "--stage", "-z"])
        .ok()
        .filter(|out| out.ok())
        .ok_or_else(|| clone_not_looked_at(name))?;
    // `160000 <sha> <stage>\t<path>` is a submodule.
    let in_use = index
        .stdout
        .split(|b| *b == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t')?;
            Some(&entry[tab + 1..])
        })
        .find(|path| {
            let folder = root.join(OsStr::from_bytes(path));
            std::fs::symlink_metadata(folder.join(".git")).is_ok() || holds_work(&folder)
        });
    if let Some(path) = in_use {
        return Ok(Some(String::from_utf8_lossy(path).into_owned()));
    }
    // With a `.git` file the git data is outside the clone and stays.
    if !std::fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    match std::fs::read_dir(root.join(".git").join("modules")) {
        Ok(mut entries) => Ok(entries.next().map(|_| ".git/modules".to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(clone_not_looked_at(name)),
    }
}

/// Whether the folder of a submodule holds anything but empty folders and
/// leftovers (git lists nothing inside it when it is not checked out). A folder
/// that is not there holds nothing; one that cannot be read, or something else
/// in its place, counts.
fn holds_work(folder: &Path) -> bool {
    match std::fs::symlink_metadata(folder) {
        Err(e) => e.kind() != io::ErrorKind::NotFound,
        Ok(meta) if !meta.is_dir() => true,
        Ok(_) => std::fs::read_dir(folder).map_or(true, |mut entries| {
            entries.any(|entry| {
                entry.map_or(true, |entry| match entry.file_type() {
                    Ok(kind) if kind.is_dir() => holds_work(&entry.path()),
                    _ => !is_leftover(&entry.file_name()),
                })
            })
        }),
    }
}

/// The refusal for a git clone with a submodule.
fn clone_has_submodule(name: &str, submodule: &str) -> RegistryError {
    RegistryError::Remote(crate::remote_github::RemoteAddError::Failed(format!(
        "the clone of \"{name}\" has a submodule ({submodule}), which is not checked for unsent \
         work; the source is still registered, and removing it with force deletes the clone"
    )))
}

/// The refusal for a git clone whose unsent work cannot be counted.
fn clone_not_looked_at(name: &str) -> RegistryError {
    RegistryError::Remote(crate::remote_github::RemoteAddError::Failed(format!(
        "git could not look at the clone of \"{name}\" for unsent work (a merge or rebase may be \
         in progress, or git holds index.lock); the source is still registered, and removing it \
         with force deletes the clone"
    )))
}

/// The unsent work as the wire says it (`data` of the `unsent_work` error).
pub(crate) fn unsent_work_data(work: &UnsentWork) -> serde_json::Value {
    serde_json::json!({
        "reason": "unsent_work",
        "not_pushed": work.not_pushed,
        "pending_upload": work.pending_upload,
        "needs_attention": work.needs_attention,
    })
}

/// How many ignored files and folders a refusal names.
const IGNORED_NAMED: usize = 10;

/// The sentence of the refusal: what is held (with the names of what git
/// ignores), and that `force` discards it.
pub(crate) fn unsent_work_message(name: &str, work: &UnsentWork, ignored: &[String]) -> String {
    let mut held = Vec::new();
    if work.not_pushed > 0 {
        held.push(format!("{} not pushed", work.not_pushed));
    }
    if work.pending_upload > 0 {
        held.push(format!("{} pending upload", work.pending_upload));
    }
    if work.needs_attention > 0 {
        held.push(format!("{} needs attention", work.needs_attention));
    }
    let mut held = held.join(", ");
    if !ignored.is_empty() {
        let shown = &ignored[..ignored.len().min(IGNORED_NAMED)];
        held.push_str("; git ignores, so no remote has: ");
        held.push_str(&shown.join(", "));
        if ignored.len() > shown.len() {
            held.push_str(&format!(" and {} more", ignored.len() - shown.len()));
        }
    }
    format!(
        "\"{name}\" holds work that has not reached the remote ({held}); \
         removing it with force discards your local edits and the cache and never touches the remote"
    )
}
