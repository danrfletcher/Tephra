//! `source.promote` of a repo or a Drive folder of a whole-account source
//! (ticket tephra-3, PR-9): `{name, source, folder}` turns
//! `@gh:danrfletcher/Tephra` or `@gdrive:My Drive/Notes/2026` into a source
//! of its own, and leaves it out of the parent from then on.
//!
//! The order is the local promote's:
//!
//! 1. **Validate, with no remote request.** Every refusal below is decided
//!    from the text and the cache alone, so a refused promote changes
//!    nothing and sends nothing (F7). Each has its own stable `data.reason`
//!    ([`crate::remote::reasons::PROMOTE_ALL`]).
//! 2. **Resolve a Drive folder's id** (reads only: a folder's metadata, and
//!    no file content). The id is what excludes the folder from the
//!    parent's listings, whatever it is called or wherever it is moved to
//!    later (E11). A GitHub repo is named by `owner/repo`.
//! 3. **One transaction** ([`FixEngine::promote_remote`]) moves every row,
//!    writes the child's cursor and the `remote_promoted_roots` row, and
//!    logs the entry of kind `promote` with every crossing link.
//! 4. **The content cache follows**: the files already downloaded for the
//!    root are renamed (never copied, never deleted) into the child's
//!    directory, and the child's poller starts. A kill between 3 and 4 is
//!    finished by the next start ([`SourceRegistry::complete_remote_promotes`]).
//! 5. **The link rewrites** run through the same write loop as any fix. A
//!    file of a read-only repo, a view-only Drive file or an offline source
//!    is not written and no write request is made for it: it is told in
//!    `skipped`, and its row stays pending for a later retry.
//!
//! A repo's FOLDER (`@gh:danrfletcher/atlas/docs`, PR-10) is promoted the
//! same way. The child is a GitHub source of the whole repo
//! (`target = owner/repo`) limited to the folder: its `subpath` is in
//! `remote_source_options`, its paths lose the folder, its poll keeps only
//! what is under the folder, its writes go to `<subpath>/<path>`, and it has
//! no clone slot ([`crate::remote::subfolder`]). The repo stays in the
//! parent's list, minus the folder.
//!
//! The promote makes no remote delete, move or rename (F3, F6), downloads
//! no content (F1, F2), never writes under an existing clone (F4), and runs
//! no `ALTER TABLE` (F8).

use std::path::{Path, PathBuf};

use tephra_cache::{Cache, RemotePromoteError, RemoteSourceRow};
use tephra_remote::drive::{DriveAdapter, DriveFile};

use crate::fixes::{FixEngine, FixError, RemotePromoteFailure, RemotePromoteSpec};
use crate::registry::{
    check_source_name, DaemonEvent, RegistryError, SourceChange, SourceChangeKind, SourceRegistry,
};
use crate::remote::reasons::{
    ALREADY_PROMOTED, AMBIGUOUS_FOLDER, BARE_OWNER, COVERS_PROMOTED, INVALID_FOLDER, INVALID_NAME,
    MY_DRIVE_ROOT, NAME_TAKEN, NOT_A_FOLDER, NOT_FOUND, NOT_WHOLE_ACCOUNT, PARENT_INDEXING,
    QUEUED_UPLOADS, READ_ONLY, SHARED_DRIVES_ROOT, SHARED_WITH_ME_ROOT, SKIPPED_LOCAL_PRIMARY,
    SOURCE_OFFLINE,
};
use crate::remote::safe_path;
use crate::remote::subfolder;
use crate::remote_drive::{
    get_folder, list_shared_drive_list, refuse_drive, walk_path, MY_DRIVE_PREFIX,
    SHARED_DRIVES_PREFIX, SHARED_WITH_ME_PREFIX, WHOLE_DRIVE_TARGET,
};
use crate::remote_github::{
    printable, refused, RemoteHub, DRIVE_KIND, GITHUB_KIND, WHOLE_ACCOUNT_TARGET,
};

/// A link the promote did not rewrite, and why. The row stays pending in
/// the fix engine: a later retry writes it once the file is writable or the
/// source is back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkippedLink {
    /// The source of the linking file.
    pub source: String,
    /// The linking file, relative to its source.
    pub path: String,
    /// Starts with a stable code (`read_only`, `source_offline`) and says
    /// the cause in plain words.
    pub reason: String,
}

/// What a remote promote did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePromoteOutcome {
    /// The new source.
    pub name: String,
    /// `github` or `drive`.
    pub kind: &'static str,
    /// The whole-account source it came out of.
    pub parent: String,
    /// The root's path in the parent as it was promoted.
    pub folder: String,
    /// The new source's target: `owner/repo`, or the folder id.
    pub target: String,
    /// The units and the items that moved.
    pub units_moved: usize,
    pub items_moved: usize,
    /// Files whose links were rewritten, and links left for a retry.
    pub files_changed: i64,
    pub deferred: i64,
    /// The fix entry's status (`applied`, `partial`, ...).
    pub status: String,
    /// The links that were not rewritten because the file may not be
    /// written, or its source is away.
    pub skipped: Vec<SkippedLink>,
    /// `true` when the promote had been made already and nothing was done.
    pub already: bool,
}

/// What the text of a promote names, checked against the cache.
struct Checked {
    parent: RemoteSourceRow,
    /// The root's path in the parent, no trailing slash.
    prefix: String,
    /// The GitHub repo's `owner/repo` as the parent stores it (the target of
    /// the child, whole repo or folder of it); `None` for Drive.
    repo: Option<String>,
}

impl SourceRegistry {
    /// `source.promote` for `{name, source, folder}`: see the module doc.
    /// Blocking: call it from a blocking thread (a Drive folder is read
    /// from Drive).
    pub fn promote_remote(
        &self,
        name: &str,
        parent: &str,
        folder: &str,
        engine: &FixEngine,
    ) -> Result<RemotePromoteOutcome, RegistryError> {
        let _one_at_a_time = self.promote_lock.lock().unwrap_or_else(|p| p.into_inner());

        // 1. Everything that needs no request.
        let checked = self.check_remote_promote(name, parent, folder)?;
        let hub = self.remote.get().cloned().ok_or_else(|| {
            refused(
                "auth_required",
                "this daemon has no credential store, so no remote source can be promoted",
            )
        })?;

        // 2. What names the root: the repo, or the folder's id.
        let (target, drive_folder_id, shared_drive) = match &checked.repo {
            Some(repo) => (repo.clone(), None, None),
            None => {
                let file = self.runtime.block_on(resolve_drive_folder(
                    &*hub.drive,
                    &self.cache_path,
                    &checked.parent.name,
                    &checked.prefix,
                ))?;
                self.check_resolved_folder(&checked.parent.name, &file)?;
                (
                    file.id.clone(),
                    Some(file.id.clone()),
                    file.drive_id.clone(),
                )
            }
        };
        let spec = RemotePromoteSpec {
            parent: checked.parent.name.clone(),
            name: name.to_string(),
            prefix: checked.prefix.clone(),
            target: target.clone(),
            drive_folder_id,
            shared_drive,
        };

        // 3-5. The transaction, the content cache and the rewrites.
        let kind = if checked.repo.is_some() {
            GITHUB_KIND
        } else {
            DRIVE_KIND
        };
        let after =
            |_: &tephra_cache::RemotePromoted| self.finish_remote_promote(&hub, &spec, kind);
        let done = match engine.promote_remote(&spec, &after) {
            Ok(done) => done,
            // The clone was stored after `check_repo_text` looked: say
            // where it is, as that check does.
            Err(RemotePromoteFailure::Refused(e @ RemotePromoteError::SkippedLocalPrimary(_))) => {
                let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                return Err(
                    match crate::clones::refusal(&cache, &checked.parent, &spec.prefix)? {
                        Some(message) => refused(SKIPPED_LOCAL_PRIMARY, message),
                        None => refusal(e),
                    },
                );
            }
            Err(RemotePromoteFailure::Refused(e)) => return Err(refusal(e)),
            Err(RemotePromoteFailure::Fix(e)) => {
                // A kill stand-in is left exactly as a kill leaves it. Any
                // other failure after the transaction committed must not
                // leave the new source without its poller and without a
                // push until the next start.
                if e != FixError::Stopped && self.remote_promote_committed(&spec) {
                    self.finish_remote_promote(&hub, &spec, kind);
                    let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
                        changes: vec![SourceChange::new(SourceChangeKind::Promoted, name)],
                        fixes: Vec::new(),
                    });
                }
                return Err(RegistryError::Fix(e.to_string()));
            }
        };

        self.reindex_written_files(&done.announcement.written, "promote");
        let skipped = match done.moved.fix_id {
            Some(fix_id) => self.skipped_links(fix_id),
            None => Vec::new(),
        };
        let (files_changed, status) = match &done.entry {
            Some(entry) => (entry.files_changed, entry.status.clone()),
            None => (0, "applied".to_string()),
        };
        let deferred = done
            .announcement
            .notices
            .iter()
            .map(|n| n.deferred)
            .sum::<i64>();
        let outcome = RemotePromoteOutcome {
            name: name.to_string(),
            kind,
            parent: checked.parent.name.clone(),
            folder: checked.prefix.clone(),
            target,
            units_moved: done.moved.units_moved,
            items_moved: done.moved.items_moved,
            files_changed,
            deferred,
            status,
            skipped,
            already: done.moved.already,
        };
        if !done.moved.already {
            // ONE push: the source-list change and the fix entry together.
            let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
                changes: vec![SourceChange::new(SourceChangeKind::Promoted, name)],
                fixes: done.announcement.notices,
            });
            tracing::info!(
                source = %name,
                parent = %outcome.parent,
                folder = %outcome.folder,
                units_moved = outcome.units_moved,
                files_changed = outcome.files_changed,
                skipped = outcome.skipped.len(),
                "remote_source_promoted"
            );
        }
        Ok(outcome)
    }

    /// Everything a promote can be refused for without a request: the name,
    /// the text of the folder, the parent, and what the cache holds.
    fn check_remote_promote(
        &self,
        name: &str,
        parent: &str,
        folder: &str,
    ) -> Result<Checked, RegistryError> {
        check_source_name(name).map_err(|why| {
            refused(
                INVALID_NAME,
                format!("\"{}\" is not a usable source name: {why}", printable(name)),
            )
        })?;
        let (row, status) = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if cache.get_source(parent)?.is_none() {
                return Err(refused(
                    NOT_FOUND,
                    format!("no source named \"{}\"", printable(parent)),
                ));
            }
            let Some(row) = cache.remote_source(parent)? else {
                return Err(refused(
                    NOT_WHOLE_ACCOUNT,
                    format!(
                        "\"{}\" is a local source: give the folder's path to promote it",
                        printable(parent)
                    ),
                ));
            };
            let whole = (row.kind == GITHUB_KIND && row.target == WHOLE_ACCOUNT_TARGET)
                || (row.kind == DRIVE_KIND && row.target == WHOLE_DRIVE_TARGET);
            if !whole {
                return Err(refused(
                    NOT_WHOLE_ACCOUNT,
                    format!(
                        "\"{}\" is the source of one repo or one folder: only a whole-account \
                         GitHub source or a whole-Drive source has roots to promote",
                        printable(parent)
                    ),
                ));
            }
            let status = row.status.clone();
            (row, status)
        };
        self.ensure_name_free(name)?;
        if status == tephra_cache::STATUS_OFFLINE {
            return Err(refused(
                SOURCE_OFFLINE,
                format!(
                    "\"{}\" is offline: promote when it is back",
                    printable(parent)
                ),
            ));
        }
        if status == tephra_cache::STATUS_INDEXING {
            return Err(refused(
                PARENT_INDEXING,
                format!(
                    "\"{}\" is still reading its first index: promote when it is done",
                    printable(parent)
                ),
            ));
        }
        let (prefix, repo) = if row.kind == GITHUB_KIND {
            let (prefix, repo) = self.check_repo_text(&row, folder)?;
            (prefix, Some(repo))
        } else {
            (self.check_drive_text(&row, folder)?, None)
        };
        // A prefix with edits queued for upload would leave them behind.
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let queued = cache.queued_uploads_under(&row.name, &prefix)?;
        if queued > 0 {
            return Err(refused(
                QUEUED_UPLOADS,
                format!(
                    "{queued} edit(s) in \"{}\" are queued for upload: wait until they are sent",
                    printable(&prefix)
                ),
            ));
        }
        drop(cache);
        Ok(Checked {
            parent: row,
            prefix,
            repo,
        })
    }

    /// The root the text names, as the parent stores it: `(prefix, target)`,
    /// the prefix `owner/repo` for a whole repo or `owner/repo/folder` for a
    /// folder of one, the target always `owner/repo`.
    fn check_repo_text(
        &self,
        parent: &RemoteSourceRow,
        folder: &str,
    ) -> Result<(String, String), RegistryError> {
        let parts = split_folder(folder)?;
        if parts.len() == 1 {
            return Err(refused(
                BARE_OWNER,
                format!(
                    "\"{}\" is an owner, not a repo: name one repo as owner/repo",
                    printable(&parts[0])
                ),
            ));
        }
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let wanted = format!("{}/{}", parts[0], parts[1]).to_lowercase();
        let repos = cache.remote_account_repos(&parent.name)?;
        let found = repos
            .iter()
            .find(|r| format!("{}/{}", r.owner, r.repo).to_lowercase() == wanted);
        // The text in the spelling the parent stores: the repo as listed,
        // the folder as typed (a folder's name is case-exact).
        let repo_name = found.map(|r| format!("{}/{}", r.owner, r.repo));
        let whole = match (&repo_name, parts.get(2..)) {
            (Some(repo), Some(rest)) if !rest.is_empty() => format!("{repo}/{}", rest.join("/")),
            (Some(repo), _) => repo.clone(),
            (None, _) => parts.join("/"),
        };
        // A root that is a source of its own already (or holds one, E4).
        let key = root_key(&whole);
        for root in cache.remote_promoted_roots_of(&parent.name)? {
            let theirs = root_key(&root.prefix);
            // Inside a folder that is a source already: the parent no longer
            // lists it, and the message says which source holds it (E4).
            if key != theirs
                && key.starts_with(&format!("{theirs}/"))
                && theirs.split('/').count() >= 3
            {
                return Err(refused(
                    NOT_FOUND,
                    format!(
                        "\"{}\" is no longer in \"{}\": it is in the source \"{}\"",
                        printable(&whole),
                        printable(&parent.name),
                        printable(&root.source)
                    ),
                ));
            }
            if theirs == key || key.starts_with(&format!("{theirs}/")) {
                return Err(refused(
                    ALREADY_PROMOTED,
                    format!(
                        "{} is already the source \"{}\"",
                        printable(&root.prefix),
                        printable(&root.source)
                    ),
                ));
            }
            if theirs.starts_with(&format!("{key}/")) {
                return Err(refused(
                    COVERS_PROMOTED,
                    format!(
                        "\"{}\" holds the promoted source \"{}\": fold it back before \
                         promoting the folder around it",
                        printable(&whole),
                        printable(&root.source)
                    ),
                ));
            }
        }
        let Some(repo_name) = repo_name else {
            return Err(refused(
                NOT_FOUND,
                format!(
                    "the account has no repo \"{}\" in \"{}\"",
                    printable(&format!("{}/{}", parts[0], parts[1])),
                    printable(&parent.name)
                ),
            ));
        };
        // A repo with a local clone is not promoted (tephra-6). It has no
        // items, so this comes before the folder checks.
        if let Some(message) = crate::clones::refusal(&cache, parent, &whole)? {
            return Err(refused(SKIPPED_LOCAL_PRIMARY, message));
        }
        // Nor, for the same reason, is one released from its clone that has
        // not been read again.
        if let Some((owner, repo)) = repo_name.split_once('/') {
            if self
                .clones
                .being_read_again(&cache, &parent.name, owner, repo)?
            {
                return Err(refused(
                    PARENT_INDEXING,
                    format!(
                        "GitHub's copy of {} is still being read again: promote when it is done",
                        printable(&repo_name)
                    ),
                ));
            }
        }
        if parts.len() == 2 {
            return Ok((repo_name.clone(), repo_name));
        }
        // A folder of the repo: it must be one the listing has files in.
        if cache.remote_item_exists(&parent.name, &whole)? {
            return Err(refused(
                NOT_A_FOLDER,
                format!("\"{}\" is a file, not a folder", printable(&whole)),
            ));
        }
        if cache.remote_items_under(&parent.name, &whole)? == 0 {
            return Err(refused(
                NOT_FOUND,
                format!(
                    "\"{}\" has no folder \"{}\" in \"{}\"",
                    printable(&repo_name),
                    printable(&parts[2..].join("/")),
                    printable(&parent.name)
                ),
            ));
        }
        Ok((whole, repo_name))
    }

    /// The Drive path the text names, checked against the cache: the
    /// synthetic roots, a file, a root that is a source already, a root that
    /// holds one (E4).
    fn check_drive_text(
        &self,
        parent: &RemoteSourceRow,
        folder: &str,
    ) -> Result<String, RegistryError> {
        let parts = split_folder(folder)?;
        let prefix = parts.join("/");
        let top_only = parts.len() == 1;
        match parts[0].as_str() {
            "My Drive" if top_only => {
                return Err(refused(
                    MY_DRIVE_ROOT,
                    "\"My Drive\" is the whole of My Drive, not one folder: name a folder in it",
                ))
            }
            "Shared Drives" if top_only => {
                return Err(refused(
                    SHARED_DRIVES_ROOT,
                    "\"Shared Drives\" is the list of your Shared Drives, not one folder: name \
                     a Shared Drive or a folder in one",
                ))
            }
            "Shared with me" if top_only => {
                return Err(refused(
                    SHARED_WITH_ME_ROOT,
                    "\"Shared with me\" is the list of what others shared with you, not one \
                     folder: name a folder in it",
                ))
            }
            "My Drive" | "Shared Drives" | "Shared with me" => {}
            other => {
                return Err(refused(
                    INVALID_FOLDER,
                    format!(
                        "\"{}\" is not a path of a whole-Drive source: it starts with {}, {} \
                         or {}",
                        printable(other),
                        MY_DRIVE_PREFIX.trim_end_matches('/'),
                        SHARED_DRIVES_PREFIX.trim_end_matches('/'),
                        SHARED_WITH_ME_PREFIX.trim_end_matches('/'),
                    ),
                ))
            }
        }
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.remote_item_exists(&parent.name, &prefix)? {
            return Err(refused(
                NOT_A_FOLDER,
                format!("\"{}\" is a file, not a folder", printable(&prefix)),
            ));
        }
        for root in cache.remote_promoted_roots_of(&parent.name)? {
            if root.prefix == prefix || prefix.starts_with(&format!("{}/", root.prefix)) {
                return Err(refused(
                    ALREADY_PROMOTED,
                    format!(
                        "\"{}\" is already the source \"{}\"",
                        printable(&root.prefix),
                        printable(&root.source)
                    ),
                ));
            }
            if root.prefix.starts_with(&format!("{prefix}/")) {
                return Err(refused(
                    COVERS_PROMOTED,
                    format!(
                        "\"{}\" holds the promoted source \"{}\": fold it back before \
                         promoting the folder around it",
                        printable(&prefix),
                        printable(&root.source)
                    ),
                ));
            }
        }
        Ok(prefix)
    }

    /// What is known only once Drive has answered: the folder is a folder,
    /// is not in the trash, and is not a source's root already.
    fn check_resolved_folder(&self, parent: &str, file: &DriveFile) -> Result<(), RegistryError> {
        if !file.is_folder() {
            return Err(refused(
                NOT_A_FOLDER,
                format!("\"{}\" is a file, not a folder", printable(&file.name)),
            ));
        }
        if file.trashed {
            return Err(refused(
                NOT_FOUND,
                format!("the folder \"{}\" is in the trash", printable(&file.name)),
            ));
        }
        // The same folder under another name or place (E11): the id is the
        // identity.
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        for root in cache.remote_promoted_roots_of(parent)? {
            if root.drive_folder_id.as_deref() == Some(file.id.as_str()) {
                return Err(refused(
                    ALREADY_PROMOTED,
                    format!(
                        "that folder is already the source \"{}\"",
                        printable(&root.source)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether the transaction of `spec` committed: the child is registered
    /// and its `remote_promoted_roots` row is this promote's.
    fn remote_promote_committed(&self, spec: &RemotePromoteSpec) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        matches!(
            cache.remote_promoted_root(&spec.name),
            Ok(Some(root)) if root.parent_source == spec.parent && root.prefix == spec.prefix
        )
    }

    /// After the transaction: the cached files follow the rows, and the new
    /// source is kept current by its own poller. Safe to run twice.
    fn finish_remote_promote(&self, hub: &RemoteHub, spec: &RemotePromoteSpec, kind: &str) {
        move_cached_files(hub, &spec.parent, &spec.name, &spec.prefix, kind);
        self.spawn_remote_poll(&spec.name);
    }

    /// The links of the entry `fix_id` that were left pending because the
    /// file may not be written (a read-only repo, a view-only file) or its
    /// source is offline.
    pub(crate) fn skipped_links(&self, fix_id: i64) -> Vec<SkippedLink> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(rows) = cache.pending_fixes(None, Some(fix_id)) else {
            return Vec::new();
        };
        let mut skipped = Vec::new();
        for row in rows {
            if row.state != tephra_cache::STATE_PENDING {
                continue;
            }
            let offline = cache
                .remote_source(&row.source)
                .ok()
                .flatten()
                .is_some_and(|r| r.status == tephra_cache::STATUS_OFFLINE);
            let reason = match row.reason.as_deref() {
                Some(r) if r.starts_with(READ_ONLY) => r.to_string(),
                _ if offline => format!(
                    "{SOURCE_OFFLINE}: \"{}\" is offline, so its links are rewritten when it is back",
                    row.source
                ),
                _ => continue,
            };
            skipped.push(SkippedLink {
                source: row.source,
                path: row.file_path,
                reason,
            });
        }
        skipped
    }

    /// Start-up: finishes every remote promote a kill cut off between its
    /// transaction and the move of the cached files, and starts the poller
    /// of each promoted child. The rows themselves are never half moved (one
    /// transaction); the pending links are retried like any other.
    pub fn complete_remote_promotes(&self) {
        let Some(hub) = self.remote.get().cloned() else {
            return;
        };
        let roots = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            match cache.remote_promoted_roots() {
                Ok(roots) => roots,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read the promoted roots at start");
                    return;
                }
            }
        };
        for root in roots {
            let kind = {
                let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                match cache.remote_source(&root.source) {
                    Ok(Some(row)) => row.kind,
                    // The child was removed: the root belongs to the parent
                    // again.
                    _ => continue,
                }
            };
            move_cached_files(&hub, &root.parent_source, &root.source, &root.prefix, &kind);
        }
    }
}

/// The refusal for a refusal of the transaction.
fn refusal(e: RemotePromoteError) -> RegistryError {
    match e {
        RemotePromoteError::NoParent(p) => refused(
            NOT_FOUND,
            format!("no remote source named \"{}\"", printable(&p)),
        ),
        RemotePromoteError::NameTaken(n) => refused(
            NAME_TAKEN,
            format!("a source named \"{}\" already exists", printable(&n)),
        ),
        RemotePromoteError::AlreadyPromoted { child } => refused(
            ALREADY_PROMOTED,
            format!("that is already the source \"{}\"", printable(&child)),
        ),
        RemotePromoteError::CoversChild { child } => refused(
            COVERS_PROMOTED,
            format!(
                "it holds the promoted source \"{}\": fold it back first",
                printable(&child)
            ),
        ),
        RemotePromoteError::QueuedUploads { count } => refused(
            QUEUED_UPLOADS,
            format!("{count} edit(s) in it are queued for upload: wait until they are sent"),
        ),
        RemotePromoteError::NoSuchRepo(r) => refused(
            NOT_FOUND,
            format!("the account has no repo \"{}\"", printable(&r)),
        ),
        RemotePromoteError::NoSuchFolder(p) => refused(
            NOT_FOUND,
            format!("the account has no folder \"{}\"", printable(&p)),
        ),
        RemotePromoteError::SkippedLocalPrimary(r) => refused(
            SKIPPED_LOCAL_PRIMARY,
            format!(
                "{SKIPPED_LOCAL_PRIMARY}: {} has a local clone",
                printable(&r)
            ),
        ),
        RemotePromoteError::Cache(e) => RegistryError::Cache(e),
    }
}

/// A root's path as a key for comparing: the repo (the first two names) is
/// compared without regard to letter case, like every GitHub name, and the
/// rest as it is. A Drive path has no repo and is taken whole.
fn root_key(path: &str) -> String {
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(o), Some(r), Some(rest)) => {
            format!("{}/{}/{rest}", o.to_lowercase(), r.to_lowercase())
        }
        (Some(o), Some(r), None) => format!("{}/{}", o.to_lowercase(), r.to_lowercase()),
        _ => path.to_string(),
    }
}

/// The names of a folder text: no empty one, no `.` or `..`, no control
/// character. Leading and trailing `/` are dropped.
fn split_folder(text: &str) -> Result<Vec<String>, RegistryError> {
    subfolder::names(text).map_err(|why| match why {
        subfolder::BadText::Empty => refused(
            INVALID_FOLDER,
            "the folder text is empty or has a control character in it",
        ),
        subfolder::BadText::BadName => refused(
            INVALID_FOLDER,
            format!(
                "\"{}\" is not a path (an empty, \".\" or \"..\" part)",
                printable(text.trim().trim_matches('/'))
            ),
        ),
    })
}

// ---------------------------------------------------------------------------
// The Drive folder's id
// ---------------------------------------------------------------------------

/// How many cached files are tried to find a folder's id.
const PROBES: usize = 4;

/// The folder at `prefix` in the whole-Drive source `parent`, from Drive.
///
/// A file the index holds in it says where it is: the parent of the file
/// (and of its parents, one step for each folder between) is the folder, by
/// id, whatever the folders are called. That is also what makes the path of
/// a `name (2)` Shared Drive or a `Shared with me` top exact. A folder with
/// no cached file in it (an empty one) is found by its names, from My Drive,
/// the Shared Drives or `Shared with me`.
async fn resolve_drive_folder(
    adapter: &dyn DriveAdapter,
    cache_path: &Path,
    parent: &str,
    prefix: &str,
) -> Result<DriveFile, RegistryError> {
    let candidates = Cache::open(cache_path)
        .and_then(|c| c.remote_files_under(parent, prefix, PROBES))
        .map_err(RegistryError::Cache)?;
    let depth_of = |path: &str| {
        path.split('/')
            .count()
            .saturating_sub(prefix.split('/').count() + 1)
    };
    'next: for (path, file_id) in candidates {
        let Ok(file) = get_folder(adapter, &file_id).await else {
            continue;
        };
        let mut up = file;
        for _ in 0..=depth_of(&path) {
            let [only] = up.parents.as_slice() else {
                continue 'next;
            };
            up = match get_folder(adapter, only).await {
                Ok(next) => next,
                Err(_) => continue 'next,
            };
        }
        return Ok(up);
    }
    resolve_by_names(adapter, prefix).await
}

/// The folder at `prefix`, by walking names.
async fn resolve_by_names(
    adapter: &dyn DriveAdapter,
    prefix: &str,
) -> Result<DriveFile, RegistryError> {
    let parts: Vec<String> = prefix.split('/').map(str::to_string).collect();
    match parts[0].as_str() {
        "My Drive" => walk_path(adapter, &parts[1..]).await,
        "Shared Drives" => {
            let drives = list_shared_drive_list(adapter)
                .await
                .map_err(refuse_drive)?;
            let named: Vec<_> = drives.iter().filter(|d| d.name == parts[1]).collect();
            let start = match named.as_slice() {
                [one] => get_folder(adapter, &one.id).await.map_err(refuse_drive)?,
                [] => {
                    return Err(refused(
                        NOT_FOUND,
                        format!("no Shared Drive named \"{}\"", printable(&parts[1])),
                    ))
                }
                _ => {
                    return Err(refused(
                        AMBIGUOUS_FOLDER,
                        format!(
                            "more than one Shared Drive is named \"{}\"",
                            printable(&parts[1])
                        ),
                    ))
                }
            };
            walk_below(adapter, start, &parts[2..]).await
        }
        _ => {
            // Shared with me: the top of each shared tree.
            let mut tops: Vec<DriveFile> = Vec::new();
            let mut token: Option<String> = None;
            loop {
                let page = adapter
                    .list_shared_with_me(token.as_deref())
                    .await
                    .map_err(refuse_drive)?;
                tops.extend(
                    page.files
                        .into_iter()
                        .filter(|f| !f.trashed && f.name == parts[1]),
                );
                match page.next_page_token {
                    Some(next) => token = Some(next),
                    None => break,
                }
            }
            match tops.len() {
                0 => Err(refused(
                    NOT_FOUND,
                    format!(
                        "nothing named \"{}\" is shared with you",
                        printable(&parts[1])
                    ),
                )),
                1 => walk_below(adapter, tops.remove(0), &parts[2..]).await,
                _ => Err(refused(
                    AMBIGUOUS_FOLDER,
                    format!(
                        "more than one item shared with you is named \"{}\": the folder is found \
                         by its files instead; try again once it has one",
                        printable(&parts[1])
                    ),
                )),
            }
        }
    }
}

/// The folder `names` below `start`, one level at a time, in a Shared Drive
/// or a shared tree.
async fn walk_below(
    adapter: &dyn DriveAdapter,
    start: DriveFile,
    names: &[String],
) -> Result<DriveFile, RegistryError> {
    let mut at = start;
    for name in names {
        let mut found: Vec<DriveFile> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = adapter
                .list_children_anywhere(&at.id, at.drive_id.as_deref(), token.as_deref())
                .await
                .map_err(refuse_drive)?;
            found.extend(
                page.files
                    .into_iter()
                    .filter(|f| f.is_folder() && !f.trashed && f.name == *name),
            );
            match page.next_page_token {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        at = match found.len() {
            1 => found.remove(0),
            0 => {
                return Err(refused(
                    NOT_FOUND,
                    format!(
                        "no folder named \"{}\" in \"{}\"",
                        printable(name),
                        printable(&at.name)
                    ),
                ))
            }
            _ => {
                return Err(refused(
                    AMBIGUOUS_FOLDER,
                    format!("more than one folder is named \"{}\"", printable(name)),
                ))
            }
        };
    }
    Ok(at)
}

// ---------------------------------------------------------------------------
// The content cache
// ---------------------------------------------------------------------------

/// Whether the repo the cached root is in has git data of its own: `.git` in
/// the root, or (for a folder of a repo) in the repo's folder above it.
/// `segments` are `clone`, the owner, the repo and then the folder's names.
fn has_git_data(parent_dir: &std::path::Path, segments: &[String], in_repo: bool) -> bool {
    let repo_depth = if in_repo { 3 } else { segments.len() };
    let mut dir = parent_dir.to_path_buf();
    dir.extend(segments.iter().take(repo_depth));
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
        || (in_repo && {
            let mut inner = parent_dir.to_path_buf();
            inner.extend(segments);
            std::fs::symlink_metadata(inner.join(".git")).is_ok()
        })
}

/// Renames the cached files of the root into the child's directory: for a
/// repo `remote/<parent>/clone/<owner>/<repo>` becomes `remote/<child>/clone`,
/// for a folder of a repo `remote/<parent>/clone/<owner>/<repo>/<folder>`
/// becomes `remote/<child>` (it has no clone slot), for a Drive folder
/// `remote/<parent>/<folder path>` becomes `remote/<child>`. Nothing is
/// copied or deleted, so a failure leaves the
/// files where they were and the next start tries again.
///
/// Left alone, always: a `.git` directory (the person's own clone), and any
/// destination that exists with something in it (F4: nothing is written,
/// reset or deleted under an existing clone).
fn move_cached_files(hub: &RemoteHub, parent: &str, child: &str, prefix: &str, kind: &str) {
    let parent_dir = hub.cache_dir(parent);
    let child_dir = hub.cache_dir(child);
    let github = kind == GITHUB_KIND;
    let mut segments: Vec<String> = Vec::new();
    if github {
        segments.push("clone".to_string());
    }
    segments.extend(safe_path::safe_segments(prefix));
    // The names a fetch gives the directories; no link is followed: a
    // component that is a link, or is not a directory, ends the walk.
    let mut src = parent_dir.clone();
    for name in &segments {
        src.push(name);
        match std::fs::symlink_metadata(&src) {
            Ok(m) if m.file_type().is_dir() => {}
            _ => return,
        }
    }
    let in_repo = github
        && tephra_cache::split_github_prefix(prefix).is_some_and(|(_, _, folder)| folder.is_some());
    let dst: PathBuf = if github && !in_repo {
        child_dir.join("clone")
    } else {
        child_dir.clone()
    };
    // A clone is the person's working tree: not the repo's folder, and not a
    // folder of it, is moved out of one (F4).
    if github && has_git_data(&parent_dir, &segments, in_repo) {
        tracing::info!(source = %child, "a clone of the repo is left where it is");
        return;
    }
    match std::fs::read_dir(&dst) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return;
            }
            // An empty directory is made way for.
            if std::fs::remove_dir(&dst).is_err() {
                return;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    if let Some(up) = dst.parent() {
        if std::fs::create_dir_all(up).is_err() {
            return;
        }
    }
    if let Err(e) = std::fs::rename(&src, &dst) {
        tracing::warn!(source = %child, error = %e, "could not move the cached files of a promoted root; they are tried again at the next start");
    }
}
