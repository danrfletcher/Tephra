//! `source.unpromote` of a repo or a Drive folder that `source.promote` made
//! a source of its own (ticket tephra-3, PR-11): the child folds back into the
//! whole-account source it came out of.
//!
//! What goes back, in ONE cache transaction ([`FixEngine::unpromote_remote`]):
//! the child's items, units, pins, copy stamps and copy revisions, under the
//! prefix the parent spells them with (`owner/repo/...`, or the Drive
//! folder's CURRENT path, found by the folder id: the stored path can be
//! stale). The child's registry rows, its promoted-root row, its cursor and
//! its clone state go. Every `@child:x` link of every source is rewritten to
//! `@parent:<prefix>/x`, through the remote write path (a commit, an upload)
//! for a file of a remote source.
//!
//! Dan's clone is never deleted, reset or run through git. It is RENAMED,
//! with every byte as it was, to `remote/<parent>/kept-clones/<repo>` (the
//! name gets a number when another clone holds it) and is not managed from
//! then on. The path is returned and printed.
//!
//! The order, under the one promote lock:
//!
//! 1. every refusal that needs no request and no pause: the parent is gone
//!    (`not_promoted`), offline or still indexing, the child has edits queued
//!    for upload, or sources were promoted out of the child. A refusal
//!    changes nothing, sends nothing and moves nothing (E6);
//! 2. the repo's default branch is read from GitHub (one request) for the
//!    branch notice and the parent's row;
//! 3. the child's workers are paused and the clone's lock is held;
//! 4. a note of what is about to happen is written
//!    (`remote/.unpromote-<child>`), the clone is renamed into
//!    `kept-clones`;
//! 5. the cache transaction, then the cached files move back, the child's
//!    memory is forgotten, the note is dropped, and ONE push goes out.
//!
//! A failure before the transaction commits moves the clone back. A kill at
//! any step leaves the clone in exactly one place: the next start reads the
//! note and either puts the clone back (the transaction never committed) or
//! finishes what the transaction left (it did): [`SourceRegistry::complete_remote_unpromotes`].
//!
//! F4: no git command runs in the clone, and nothing here deletes a file or a
//! directory tree: the only removals are the note, and an empty directory
//! that is removed with the plain `remove_dir`, which refuses a directory
//! that holds anything.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tephra_cache::{Cache, CacheError, RemoteSourceRow, RemoteUnpromoteStep, RepoListing};
use tephra_remote::drive::{DriveAdapter, DriveFile};
use tephra_remote::github::RepoRef;

use crate::fixes::{FixEngine, FixError, RemoteUnpromoteFailure, RemoteUnpromoteSpec};
use crate::registry::{
    DaemonEvent, RegistryError, SourceChange, SourceChangeKind, SourceRegistry, UnpromoteError,
    UnpromoteOutcome,
};
use crate::remote::clone_sync::is_git_clone;
use crate::remote::promote::SkippedLink;
use crate::remote::reasons::{
    HAS_PROMOTED_CHILDREN, PARENT_INDEXING, QUEUED_UPLOADS, SKIPPED_LOCAL_PRIMARY, SOURCE_OFFLINE,
};
use crate::remote::remove::{is_plain_dir_name, Paused};
use crate::remote::safe_path;
use crate::remote_drive::{
    get_folder, list_shared_drive_list, top_segment_names, MY_DRIVE_PREFIX, SHARED_DRIVES_PREFIX,
    SHARED_WITH_ME_PREFIX,
};
use crate::remote_github::{printable, refused, RemoteHub, DRIVE_KIND, GITHUB_KIND};

/// The folder of the parent that holds the clones it gave up.
pub const KEPT_CLONES: &str = "kept-clones";

/// How the note of an unpromote under way is named: `remote/.unpromote-<child>`.
const NOTE_PREFIX: &str = ".unpromote-";

/// How long the child's downloads are waited for.
const DOWNLOADS_STOP_WITHIN: Duration = Duration::from_secs(5);

/// The deepest chain of folders walked up from a Drive folder.
const MAX_DEPTH: usize = 64;

/// What a remote unpromote adds to the answer of a local one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteUnpromoteExtra {
    /// Where the clone was kept (`remote/<parent>/kept-clones/<repo>`,
    /// absolute); `null` when the child had no clone.
    pub kept_clone_path: Option<String>,
    /// What the person should know: the parent's branch winning over the
    /// child's, a path read from the stored copy.
    pub notices: Vec<String>,
    /// The links that were not rewritten because the file may not be
    /// written or its source is away. They stay pending.
    pub skipped: Vec<SkippedLink>,
}

/// Where a test makes the unpromote stop as a kill would (nothing is rolled
/// back, nothing is finished).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnpromoteStop {
    /// Before the clone moves.
    BeforeMove,
    /// After the clone moved, before the transaction.
    AfterMove,
    /// After the transaction committed, before the cached files moved back.
    AfterCommit,
}

/// The test-only seams of an unpromote.
#[derive(Default)]
pub(crate) struct Hooks {
    stop: Mutex<Option<UnpromoteStop>>,
    fail_after: Mutex<Option<RemoteUnpromoteStep>>,
}

impl SourceRegistry {
    /// Test-only: the next unpromotes of a repo or a folder stop here as a
    /// kill would.
    #[doc(hidden)]
    pub fn set_unpromote_stop(&self, at: Option<UnpromoteStop>) {
        if let Some(hub) = self.remote.get() {
            hub.set_unpromote_stop(at);
        }
    }

    /// Test-only: the transaction of the next unpromotes fails after `step`.
    #[doc(hidden)]
    pub fn set_unpromote_fail_after(&self, step: Option<RemoteUnpromoteStep>) {
        if let Some(hub) = self.remote.get() {
            hub.set_unpromote_fail_after(step);
        }
    }
}

impl RemoteHub {
    /// Test-only: the next unpromotes stop here as a kill would.
    #[doc(hidden)]
    pub fn set_unpromote_stop(&self, at: Option<UnpromoteStop>) {
        *self
            .unpromote_hooks
            .stop
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = at;
    }

    /// Test-only: the transaction of the next unpromotes fails after this
    /// step.
    #[doc(hidden)]
    pub fn set_unpromote_fail_after(&self, step: Option<RemoteUnpromoteStep>) {
        *self
            .unpromote_hooks
            .fail_after
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = step;
    }

    fn unpromote_stop(&self) -> Option<UnpromoteStop> {
        *self
            .unpromote_hooks
            .stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn unpromote_fail_after(&self) -> Option<RemoteUnpromoteStep> {
        *self
            .unpromote_hooks
            .fail_after
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }
}

/// What the cache says of the child before anything moves.
struct Plan {
    parent: RemoteSourceRow,
    child: RemoteSourceRow,
    /// The root's path as it was stored.
    stored_prefix: String,
    drive_folder_id: Option<String>,
}

/// The note of an unpromote under way: enough to put the clone back, or to
/// finish the move of the cached files.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Note {
    child: String,
    parent: String,
    kind: String,
    prefix: String,
    /// The clone's place before, and the place it was given. Both absolute.
    clone_from: Option<PathBuf>,
    clone_to: Option<PathBuf>,
}

fn note_path(hub: &RemoteHub, child: &str) -> PathBuf {
    hub.cache_dir("").join(format!("{NOTE_PREFIX}{child}"))
}

fn write_note(hub: &RemoteHub, note: &Note) -> io::Result<()> {
    let text = serde_json::to_vec(note).map_err(io::Error::other)?;
    let path = note_path(hub, &note.child);
    if let Some(up) = path.parent() {
        std::fs::create_dir_all(up)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

/// Drops the note. The only file this module deletes: it is Tephra's own,
/// never a path in a clone.
fn drop_note(hub: &RemoteHub, child: &str) {
    let path = note_path(hub, child);
    if let Err(e) = std::fs::remove_file(&path) {
        if e.kind() != io::ErrorKind::NotFound {
            tracing::warn!(source = %child, kind = ?e.kind(), "the note of an unpromote could not be dropped");
        }
    }
}

/// The name a kept clone is given: the repo's own, or with a number when
/// another clone is there. Nothing existing is ever overwritten.
fn free_kept_name(kept: &Path, repo: &str) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let name = if n == 1 {
            repo.to_string()
        } else {
            format!("{repo}-{n}")
        };
        let at = kept.join(name);
        match std::fs::symlink_metadata(&at) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(at),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    Err(io::Error::other("no free name for the kept clone"))
}

/// Removes `dir` when it is an empty directory; anything else is left.
fn remove_if_empty(dir: &Path) {
    let _ = std::fs::remove_dir(dir);
}

/// `true` for the repo name of a prefix `owner/repo[/folder]`.
fn repo_of(prefix: &str) -> Option<&str> {
    let mut parts = prefix.split('/');
    let (_, repo) = (parts.next()?, parts.next()?);
    Some(repo)
}

impl SourceRegistry {
    /// `source.unpromote` of a remote child: see the module documentation.
    pub(crate) fn unpromote_remote(
        &self,
        hub: &Arc<RemoteHub>,
        name: &str,
        engine: &FixEngine,
    ) -> Result<UnpromoteOutcome, RegistryError> {
        // 1. Every refusal, before anything is paused or moved (E6).
        let plan = self.check_remote_unpromote(name)?;

        // 2. What the parent will list the repo as. One request, after the
        // refusals, so a refusal makes none.
        let whole_repo = plan.child.kind == GITHUB_KIND && plan.child.subpath.is_none();
        let mut notices: Vec<String> = Vec::new();
        let (prefix, listing) = if plan.child.kind == GITHUB_KIND {
            let listing = if whole_repo {
                self.read_listing(hub, &plan.stored_prefix, &mut notices)
            } else {
                None
            };
            (plan.stored_prefix.clone(), listing)
        } else {
            (self.current_drive_prefix(hub, &plan, &mut notices), None)
        };
        if let (Some(listing), Some(tracked)) = (&listing, &plan.child.branch) {
            if let Some(default) = &listing.default_branch {
                if default != tracked {
                    notices.push(format!(
                        "\"{name}\" tracked the branch \"{}\" but the default branch of the repo is \"{}\": \
                         \"{}\" follows \"{}\" from now on",
                        printable(tracked),
                        printable(default),
                        plan.parent.name,
                        printable(default)
                    ));
                }
            }
        }

        // 3. Hold the child's workers still.
        let _one_removal = hub.removal.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _paused = Paused::new(hub, name);
        hub.fetches.wait_idle(name, DOWNLOADS_STOP_WITHIN);
        let clone_lock = hub.clone_lock(name);
        let _clone = clone_lock.lock().unwrap_or_else(|p| p.into_inner());
        if hub.unpromote_stop() == Some(UnpromoteStop::BeforeMove) {
            return Err(RegistryError::Fix(FixError::Stopped.to_string()));
        }
        // Nothing may be watching the clone while it is renamed.
        crate::remote::clone_sync::stop_watch(hub, name);
        crate::remote::upload::stop_watch(hub, name);

        // The fetched copies of a whole repo are in its clone: a clone that
        // is Dan's own (a `.git` in it) is kept, so they stay behind, and
        // the parent's rows must not say it has them.
        let copies_left_behind = whole_repo
            && std::fs::symlink_metadata(hub.cache_dir(name).join("clone").join(".git")).is_ok();

        // 4. The clone moves (a rename: never copied, deleted or run).
        let moved = match self.move_clone_out(hub, &plan, &prefix, whole_repo) {
            Ok(moved) => moved,
            Err(e) => {
                self.restart_watchers(hub, name, &plan.child.kind);
                return Err(RegistryError::Remote(
                    crate::remote_github::RemoteAddError::Failed(format!(
                        "could not move the clone of \"{name}\" ({}); nothing was changed",
                        e.kind()
                    )),
                ));
            }
        };
        if hub.unpromote_stop() == Some(UnpromoteStop::AfterMove) {
            return Err(RegistryError::Fix(FixError::Stopped.to_string()));
        }

        // 5. The transaction, the cached files and the rewrites.
        let spec = RemoteUnpromoteSpec {
            name: name.to_string(),
            parent: plan.parent.name.clone(),
            prefix: prefix.clone(),
            listing,
            copies_left_behind,
            fail_after: hub.unpromote_fail_after(),
        };
        let kind = plan.child.kind.clone();
        let after = |_: &tephra_cache::RemoteUnpromoted| {
            // A kill after the commit never gets to the files.
            if hub.unpromote_stop() != Some(UnpromoteStop::AfterCommit) {
                self.finish_remote_unpromote(hub, &spec, &kind, whole_repo)
            }
        };
        let done = match engine.unpromote_remote(&spec, &after) {
            Ok(done) => done,
            Err(RemoteUnpromoteFailure::Refused(e)) => {
                self.undo_clone_move(hub, name, moved.as_ref());
                self.restart_watchers(hub, name, &plan.child.kind);
                // The clone was stored after the check before the move: say
                // where it is, as that check does.
                if matches!(
                    e,
                    tephra_cache::RemoteUnpromoteError::SkippedLocalPrimary(_)
                ) {
                    let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(message) = skipped_unpromote(&cache, &plan.child, name)? {
                        return Err(refused(SKIPPED_LOCAL_PRIMARY, message));
                    }
                }
                return Err(unpromote_refusal(name, e));
            }
            Err(RemoteUnpromoteFailure::Fix(e)) => {
                // A kill stand-in is left exactly as a kill leaves it.
                if e == FixError::Stopped {
                    return Err(RegistryError::Fix(e.to_string()));
                }
                if self.remote_unpromote_committed(name) {
                    // The rows moved: finish what is after them, and tell.
                    self.finish_remote_unpromote(hub, &spec, &kind, whole_repo);
                    let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
                        changes: vec![SourceChange::new(SourceChangeKind::Unpromoted, name)],
                        fixes: Vec::new(),
                    });
                } else {
                    self.undo_clone_move(hub, name, moved.as_ref());
                    self.restart_watchers(hub, name, &plan.child.kind);
                }
                return Err(RegistryError::Fix(e.to_string()));
            }
        };

        if hub.unpromote_stop() == Some(UnpromoteStop::AfterCommit) {
            return Err(RegistryError::Fix(FixError::Stopped.to_string()));
        }
        self.reindex_written_files(&done.announcement.written, "unpromote");
        let skipped = self.skipped_links(done.moved.fix_id);
        let deferred = done
            .announcement
            .notices
            .iter()
            .map(|n| n.deferred)
            .sum::<i64>();
        let kept_clone_path = moved
            .as_ref()
            .and_then(|m| m.clone_to.as_ref())
            .map(|p| p.display().to_string());
        if let Some(path) = &kept_clone_path {
            tracing::info!(source = %name, "the clone was kept at {path}");
        }
        let outcome = UnpromoteOutcome {
            name: name.to_string(),
            parent: plan.parent.name.clone(),
            folder: prefix,
            units_moved: done.moved.units_moved,
            files_changed: done.entry.files_changed,
            deferred,
            status: done.entry.status.clone(),
            remote: Some(RemoteUnpromoteExtra {
                kept_clone_path,
                notices,
                skipped,
            }),
        };
        // ONE push: the source-list change and the fix entry together.
        let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
            changes: vec![SourceChange::new(SourceChangeKind::Unpromoted, name)],
            fixes: done.announcement.notices,
        });
        tracing::info!(
            source = %name,
            parent = %outcome.parent,
            folder = %outcome.folder,
            units_moved = outcome.units_moved,
            files_changed = outcome.files_changed,
            "remote_source_unpromoted"
        );
        Ok(outcome)
    }

    /// Every refusal that needs no request: the child is a promoted remote
    /// root, its parent is there, online and read, nothing is queued for
    /// upload, nothing was promoted out of it, and its repo has no local
    /// clone and is not still being read again after one went.
    fn check_remote_unpromote(&self, name: &str) -> Result<Plan, RegistryError> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let not_promoted = || {
            RegistryError::Unpromote(UnpromoteError::NotPromoted {
                name: name.to_string(),
            })
        };
        let child = cache.remote_source(name)?.ok_or_else(not_promoted)?;
        let root = cache.remote_promoted_root(name)?.ok_or_else(not_promoted)?;
        let parent = cache
            .remote_source(&root.parent_source)?
            .filter(|_| {
                cache
                    .get_source(&root.parent_source)
                    .is_ok_and(|s| s.is_some())
            })
            .ok_or_else(not_promoted)?;
        if parent.status == tephra_cache::STATUS_OFFLINE {
            return Err(refused(
                SOURCE_OFFLINE,
                format!(
                    "\"{}\" is offline: fold \"{}\" back when it is back",
                    printable(&parent.name),
                    printable(name)
                ),
            ));
        }
        if parent.status == tephra_cache::STATUS_INDEXING {
            return Err(refused(
                PARENT_INDEXING,
                format!(
                    "\"{}\" is still reading its first index: fold \"{}\" back when it is done",
                    printable(&parent.name),
                    printable(name)
                ),
            ));
        }
        let queued = cache.queued_uploads(name)?;
        if queued > 0 {
            return Err(refused(
                QUEUED_UPLOADS,
                format!(
                    "{queued} edit(s) in \"{}\" are queued for upload: wait until they are sent",
                    printable(name)
                ),
            ));
        }
        let children = cache.promoted_children_of(name)?;
        if !children.is_empty() {
            return Err(refused(
                HAS_PROMOTED_CHILDREN,
                format!(
                    "\"{}\" holds the promoted source(s) {}: fold them back first",
                    printable(name),
                    children
                        .iter()
                        .map(|c| format!("\"{}\"", printable(c)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        // A suspended child has no units, so the links naming it could not
        // be rewritten (tephra-6).
        if let Some(message) = skipped_unpromote(&cache, &child, name)? {
            return Err(refused(SKIPPED_LOCAL_PRIMARY, message));
        }
        // Nor could they before its repo has been read again.
        if child.kind == GITHUB_KIND {
            if let Some((owner, repo)) = child.target.split_once('/') {
                if self
                    .clones
                    .being_read_again(&cache, &child.name, owner, repo)?
                {
                    return Err(refused(
                        PARENT_INDEXING,
                        format!(
                            "GitHub's copy of {} is still being read again: fold \"{}\" back when \
                             it is done",
                            printable(&child.target),
                            printable(name)
                        ),
                    ));
                }
            }
        }
        Ok(Plan {
            parent,
            child,
            stored_prefix: root.prefix,
            drive_folder_id: root.drive_folder_id,
        })
    }

    /// What GitHub lists the repo as now: its default branch, whether the
    /// account can push, whether it is archived. `None` (with a notice) when
    /// GitHub cannot be asked: the parent's next poll fills the row in.
    fn read_listing(
        &self,
        hub: &RemoteHub,
        prefix: &str,
        notices: &mut Vec<String>,
    ) -> Option<RepoListing> {
        let (owner, repo) = {
            let mut parts = prefix.split('/');
            (parts.next()?.to_string(), parts.next()?.to_string())
        };
        let repo_ref = RepoRef::new(&owner, &repo).ok()?;
        match self.runtime.block_on(hub.adapter.get_repo(&repo_ref)) {
            Ok(info) => Some(RepoListing {
                default_branch: Some(info.default_branch),
                can_push: info.can_push,
                archived: info.archived,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "the default branch of a repo could not be read before its unpromote");
                notices.push(format!(
                    "GitHub could not be asked for the default branch of {}/{}: the next poll reads it",
                    printable(&owner),
                    printable(&repo)
                ));
                None
            }
        }
    }

    /// The folder's path in the parent NOW, found by the folder's id (a
    /// folder renamed or moved in Drive since it was promoted is still
    /// found). The stored path when Drive cannot say.
    fn current_drive_prefix(
        &self,
        hub: &RemoteHub,
        plan: &Plan,
        notices: &mut Vec<String>,
    ) -> String {
        let Some(id) = plan.drive_folder_id.as_deref() else {
            return plan.stored_prefix.clone();
        };
        match self
            .runtime
            .block_on(drive_path_of(&*hub.drive, id, &plan.stored_prefix))
        {
            Some(path) => path,
            None => {
                notices.push(format!(
                    "Google Drive could not say where the folder is now: the path it had, {}, \
                     was used, and the next poll of \"{}\" corrects it",
                    printable(&plan.stored_prefix),
                    printable(&plan.parent.name)
                ));
                plan.stored_prefix.clone()
            }
        }
    }

    /// Renames the child's clone into `kept-clones`. `Ok(None)` when it has
    /// none (a folder of a repo, a Drive folder, a clone never made or
    /// deleted): nothing is made then, not even the folder.
    fn move_clone_out(
        &self,
        hub: &RemoteHub,
        plan: &Plan,
        prefix: &str,
        whole_repo: bool,
    ) -> io::Result<Option<Note>> {
        let child = &plan.child.name;
        let mut note = Note {
            child: child.clone(),
            parent: plan.parent.name.clone(),
            kind: plan.child.kind.clone(),
            prefix: prefix.to_string(),
            clone_from: None,
            clone_to: None,
        };
        let from = hub.cache_dir(child).join("clone");
        let has_clone = whole_repo && is_git_clone(&from);
        if has_clone {
            let repo = repo_of(prefix)
                .filter(|r| is_plain_dir_name(r))
                .ok_or_else(|| io::Error::other("the repo has no usable name"))?;
            let kept = hub.cache_dir(&plan.parent.name).join(KEPT_CLONES);
            std::fs::create_dir_all(&kept)?;
            let to = free_kept_name(&kept, repo)?;
            note.clone_from = Some(from);
            note.clone_to = Some(to);
        }
        // The note first: a kill after the rename must be able to say where
        // the clone went.
        write_note(hub, &note)?;
        if let (Some(from), Some(to)) = (&note.clone_from, &note.clone_to) {
            if let Err(e) = std::fs::rename(from, to) {
                drop_note(hub, child);
                remove_if_empty(&hub.cache_dir(&plan.parent.name).join(KEPT_CLONES));
                return Err(e);
            }
        }
        Ok(Some(note))
    }

    /// Puts the clone back where it was and forgets the note.
    fn undo_clone_move(&self, hub: &RemoteHub, child: &str, moved: Option<&Note>) {
        let Some(note) = moved else {
            return;
        };
        if let (Some(from), Some(to)) = (&note.clone_from, &note.clone_to) {
            match std::fs::rename(to, from) {
                Ok(()) => {
                    remove_if_empty(&hub.cache_dir(&note.parent).join(KEPT_CLONES));
                    drop_note(hub, child);
                }
                // The note stays: the next start puts it back.
                Err(e) => {
                    tracing::error!(source = %child, kind = ?e.kind(), "the clone could not be moved back; the next start tries again")
                }
            }
        } else {
            drop_note(hub, child);
        }
    }

    /// The watchers of a child that stays a child.
    fn restart_watchers(&self, hub: &Arc<RemoteHub>, name: &str, kind: &str) {
        if kind == GITHUB_KIND {
            let ctx = crate::remote::clone_sync::CloneCtx {
                name: name.to_string(),
                cache_path: self.cache_path.clone(),
                gate: self.gate.clone(),
                events_tx: self.events_tx.clone(),
                hub: hub.clone(),
            };
            crate::remote::clone_sync::ensure_watch(&ctx, self.runtime.handle());
        } else if kind == DRIVE_KIND {
            self.spawn_drive_upload(name);
        }
    }

    /// Whether the transaction of the unpromote of `name` committed: the
    /// child is not a source any more.
    fn remote_unpromote_committed(&self, name: &str) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        matches!(cache.remote_source(name), Ok(None))
            && matches!(cache.remote_promoted_root(name), Ok(None))
    }

    /// After the transaction: the cached files follow the rows, the child's
    /// workers and memory go, the parent reads the folder again, the note is
    /// dropped. Safe to run twice.
    fn finish_remote_unpromote(
        &self,
        hub: &Arc<RemoteHub>,
        spec: &RemoteUnpromoteSpec,
        kind: &str,
        whole_repo: bool,
    ) {
        restore_cached_files(
            hub,
            &spec.parent,
            &spec.name,
            &spec.prefix,
            kind,
            whole_repo,
        );
        crate::remote::clone_sync::stop_watch(hub, &spec.name);
        crate::remote::upload::stop_watch(hub, &spec.name);
        self.forget_remote_source_state(hub, &spec.name);
        self.forget_runtime_state(&spec.name);
        self.list_parent_again(hub, &spec.parent);
        drop_note(hub, &spec.name);
    }

    /// The parent's next poll is a full list, so it reads the repo (or the
    /// folder) that came back; a poller is started when none runs.
    pub(crate) fn list_parent_again(&self, hub: &RemoteHub, parent: &str) {
        hub.full_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(parent.to_string());
        self.spawn_remote_poll(parent);
    }

    /// Start-up: finishes every unpromote a kill cut off. An unpromote whose
    /// transaction never committed has its clone put back where it was; one
    /// that committed has its cached files moved back. The clone is in
    /// exactly one place all the while.
    pub fn complete_remote_unpromotes(&self) {
        let Some(hub) = self.remote.get().cloned() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(hub.cache_dir("")) else {
            return;
        };
        for entry in entries.flatten() {
            let is_note = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(NOTE_PREFIX));
            if !is_note {
                continue;
            }
            let Some(note) = std::fs::read(entry.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<Note>(&b).ok())
            else {
                tracing::warn!("the note of an unpromote could not be read; it is left as it is");
                continue;
            };
            let still_child = {
                let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                matches!(
                    cache.remote_promoted_root(&note.child),
                    Ok(Some(root)) if root.parent_source == note.parent
                )
            };
            if still_child {
                self.undo_cut_off_move(&hub, &note);
            } else {
                let whole_repo = note.clone_from.is_some()
                    || (note.kind == GITHUB_KIND
                        && tephra_cache::split_github_prefix(&note.prefix)
                            .is_some_and(|(_, _, folder)| folder.is_none()));
                restore_cached_files(
                    &hub,
                    &note.parent,
                    &note.child,
                    &note.prefix,
                    &note.kind,
                    whole_repo,
                );
                self.list_parent_again(&hub, &note.parent);
                drop_note(&hub, &note.child);
                tracing::info!(source = %note.child, "an unpromote cut off after it committed was finished");
            }
        }
    }

    /// An unpromote that was cut off before its transaction committed: the
    /// child is still a child, so its clone goes back.
    fn undo_cut_off_move(&self, hub: &RemoteHub, note: &Note) {
        let (Some(from), Some(to)) = (&note.clone_from, &note.clone_to) else {
            drop_note(hub, &note.child);
            return;
        };
        let to_there = std::fs::symlink_metadata(to).is_ok();
        let from_there = std::fs::symlink_metadata(from).is_ok();
        match (from_there, to_there) {
            (false, true) => match std::fs::rename(to, from) {
                Ok(()) => {
                    remove_if_empty(&hub.cache_dir(&note.parent).join(KEPT_CLONES));
                    drop_note(hub, &note.child);
                    tracing::warn!(source = %note.child, "an unpromote cut off before it committed was undone: the clone is back where it was");
                }
                Err(e) => {
                    tracing::error!(source = %note.child, kind = ?e.kind(), "the clone of a cut-off unpromote could not be moved back")
                }
            },
            (true, false) => drop_note(hub, &note.child),
            // Both or neither: the clone is where the person can find it
            // and nothing is guessed.
            _ => {
                tracing::error!(source = %note.child, "the clone of a cut-off unpromote is not where the note says; it was left alone")
            }
        }
    }
}

/// The `skipped_local_primary` message for the child `name`, if its repo has
/// a local clone.
fn skipped_unpromote(
    cache: &Cache,
    child: &RemoteSourceRow,
    name: &str,
) -> Result<Option<String>, CacheError> {
    Ok(crate::clones::refusal(cache, child, "")?.map(|message| {
        format!(
            "{message}; \"{}\" is not folded back, because links to this source would stop \
             working",
            printable(name)
        )
    }))
}

/// The refusal of the transaction as a registry error.
fn unpromote_refusal(name: &str, e: tephra_cache::RemoteUnpromoteError) -> RegistryError {
    use tephra_cache::RemoteUnpromoteError as E;
    match e {
        E::NotPromoted(n) => RegistryError::Unpromote(UnpromoteError::NotPromoted { name: n }),
        E::QueuedUploads { count } => refused(
            QUEUED_UPLOADS,
            format!(
                "{count} edit(s) in \"{}\" are queued for upload: wait until they are sent",
                printable(name)
            ),
        ),
        E::HasChildren { children } => refused(
            HAS_PROMOTED_CHILDREN,
            format!(
                "\"{}\" holds the promoted source(s) {}: fold them back first",
                printable(name),
                children
                    .iter()
                    .map(|c| format!("\"{}\"", printable(c)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        E::Collides { what } => RegistryError::Fix(format!(
            "the parent already holds {what} where one of \"{}\" would go; nothing was changed",
            printable(name)
        )),
        E::SkippedLocalPrimary(r) => refused(
            SKIPPED_LOCAL_PRIMARY,
            format!(
                "{SKIPPED_LOCAL_PRIMARY}: {} has a local clone",
                printable(&r)
            ),
        ),
        E::Cache(c) => RegistryError::Cache(c),
    }
}

/// Renames the cached files of the child back into the parent's directory:
/// the reverse of the promote's move. A git clone is never moved here (it is
/// the kept clone). Nothing is copied or deleted, and a destination that
/// holds anything is left alone, so a failure leaves the files where they
/// were and the next start tries again.
fn restore_cached_files(
    hub: &RemoteHub,
    parent: &str,
    child: &str,
    prefix: &str,
    kind: &str,
    whole_repo: bool,
) {
    let child_dir = hub.cache_dir(child);
    let github = kind == GITHUB_KIND;
    let src = if github && whole_repo {
        child_dir.join("clone")
    } else {
        child_dir.clone()
    };
    match std::fs::symlink_metadata(&src) {
        Ok(m) if m.file_type().is_dir() => {}
        _ => {
            remove_if_empty(&child_dir);
            return;
        }
    }
    // A clone of the person's is theirs: it is not the cache.
    if std::fs::symlink_metadata(src.join(".git")).is_ok() {
        return;
    }
    let mut dst = hub.cache_dir(parent);
    if github {
        dst.push("clone");
    }
    dst.extend(safe_path::safe_segments(prefix));
    match std::fs::read_dir(&dst) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return;
            }
            if std::fs::remove_dir(&dst).is_err() {
                return;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    if let Some(up) = dst.parent() {
        if std::fs::create_dir_all(up).is_err() {
            return;
        }
    }
    match std::fs::rename(&src, &dst) {
        Ok(()) => {
            if github && whole_repo {
                remove_if_empty(&child_dir);
            }
        }
        Err(e) => {
            tracing::warn!(source = %child, error = %e, "could not move the cached files of an unpromoted root back; they are tried again at the next start")
        }
    }
}

/// The path of the Drive folder `id` in the whole-Drive source, as the
/// poller spells it: `My Drive/...`, `Shared Drives/<drive>/...` or
/// `Shared with me/<top>/...`. `stored` is the path the folder had when it
/// was promoted: a top segment it already had (a `name (2)`) is kept while
/// it still fits. `None` when Drive cannot say.
async fn drive_path_of(adapter: &dyn DriveAdapter, id: &str, stored: &str) -> Option<String> {
    let folder = get_folder(adapter, id).await.ok()?;
    if !folder.is_folder() || folder.trashed {
        return None;
    }
    let stored_segment = |after: &str| -> Option<String> {
        stored
            .strip_prefix(after)
            .and_then(|rest| rest.split('/').next())
            .map(str::to_string)
    };
    // Names from the folder up, the top excluded when it is a root.
    let mut names: Vec<String> = Vec::new();
    let mut cur: DriveFile = folder;
    for _ in 0..MAX_DEPTH {
        let shared_root = cur.drive_id.as_deref() == Some(cur.id.as_str());
        if shared_root {
            let drives = list_shared_drive_list(adapter).await.ok()?;
            let drive = drives.iter().find(|d| d.id == cur.id)?;
            let segment = stored_segment(SHARED_DRIVES_PREFIX)
                .filter(|s| top_segment_names(&drive.name, s, true))
                .unwrap_or_else(|| safe_path::safe_segment(&drive.name));
            names.reverse();
            return Some(join_path(
                &format!("{SHARED_DRIVES_PREFIX}{segment}"),
                &names,
            ));
        }
        let Some(parent) = cur.parents.first().cloned() else {
            names.reverse();
            let my_root = adapter.get_file("root").await.ok().map(|f| f.id);
            if cur.drive_id.is_none() && my_root.as_deref() == Some(cur.id.as_str()) {
                return Some(join_path(MY_DRIVE_PREFIX.trim_end_matches('/'), &names));
            }
            // The top of a tree shared with the account: its own name is
            // the first segment.
            return Some(join_shared_with_me(&cur, &names, stored));
        };
        names.push(cur.name.clone());
        cur = get_folder(adapter, &parent).await.ok()?;
        if cur.trashed {
            return None;
        }
    }
    None
}

fn join_path(base: &str, names: &[String]) -> String {
    let mut out = base.to_string();
    for n in names {
        out.push('/');
        out.push_str(n);
    }
    out
}

/// `Shared with me/<top>/<names...>`, the top segment kept as the stored
/// path had it while it still fits.
fn join_shared_with_me(top: &DriveFile, names: &[String], stored: &str) -> String {
    let segment = stored
        .strip_prefix(SHARED_WITH_ME_PREFIX)
        .and_then(|rest| rest.split('/').next())
        .filter(|s| top_segment_names(&top.name, s, true))
        .map(str::to_string)
        .unwrap_or_else(|| safe_path::safe_segment(&top.name));
    join_path(&format!("{SHARED_WITH_ME_PREFIX}{segment}"), names)
}
