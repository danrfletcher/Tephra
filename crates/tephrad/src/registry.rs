//! Source management lifecycle (G1): `source.register` /
//! `source.unregister` / `source.list` / `source.rescan`, exposed as a
//! callable Rust API (not JSON-RPC — that's PR-6) against the
//! `tephra-cache` schema.
//!
//! Split into two layers, deliberately:
//! - Pure, injectable validation ([`probe_path`], [`validate_register`],
//!   [`Source`]) that the `#[cfg(test)] mod tests` below exercises
//!   directly against in-memory `Source` structs — no real `Cache`, no
//!   real watcher, no 100k-file fixture, just the duplicate/nested/
//!   non-existent-path decision logic. `probe_path` itself does touch
//!   the real filesystem (there is no other way to answer "does this
//!   path exist"), but every test below passes it a `tempfile`
//!   tempdir or a path that's guaranteed not to exist — no shared
//!   fixture tree, no parsing, no SQLite.
//! - [`SourceRegistry`]: the real orchestrator wiring validation,
//!   `tephra_cache::Cache`, [`crate::scan`], and [`crate::watcher`]
//!   together. Exercised by the integration tests under `tests/`
//!   (and by `tests/registry_lifecycle.rs` specifically for
//!   register/rescan/unregister against a real cache and filesystem).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tephra_cache::{Cache, CacheError, SourceRow, SourceStatus};

use crate::catch_up::{self, BootHooks};
use crate::ignore::{is_google_drive_folder, IgnoreRules};
use crate::local_scan::{JobOutcome, ScanJob, ScanPool};
use crate::purge::{self, PurgeBatchHook, PurgeLimits, PurgeOutcome, PurgeQueue};
use crate::rename_detect::{self, RenameFixer, RenamePool, SourceRenames};
use crate::scan::{self, ScanError, ScanStats};
use crate::watcher::{self, WatchError, WatcherHandle};
use crate::writer_gate::{self, WriterGate};

// ---- pure validation -------------------------------------------------

/// The outcome of checking whether a candidate source root is usable,
/// injected rather than computed inline so [`validate_register`] stays
/// pure and testable without a real filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathProbe {
    Ok,
    Missing,
    NotADirectory,
    /// Exists but its contents can't be listed (e.g. `chmod 000`).
    NotReadable,
    /// Exists but the OS refused with EPERM ("Operation not permitted")
    /// on macOS: the signature of a missing Full Disk Access grant
    /// (TCC), as opposed to ordinary file modes, which give EACCES.
    /// Reported with the Full Disk Access fix line (E13).
    NotReadablePrivacy,
}

impl PathProbe {
    /// Whether the path exists but the OS won't list it: a permission
    /// problem, not a missing or offline source (E13).
    pub fn is_permission_denied(self) -> bool {
        matches!(self, PathProbe::NotReadable | PathProbe::NotReadablePrivacy)
    }
}

/// Real-filesystem [`PathProbe`]: does `path` exist, is it a
/// directory, and can its contents actually be listed. Used by
/// [`SourceRegistry::register`]; unit tests below use `PathProbe`
/// values directly instead of calling this.
///
/// A listing that fails with EPERM on macOS is
/// [`PathProbe::NotReadablePrivacy`] (TCC / Full Disk Access); any
/// other failure to list is [`PathProbe::NotReadable`].
pub fn probe_path(path: &Path) -> PathProbe {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_dir() => PathProbe::NotADirectory,
        Ok(_) => match std::fs::read_dir(path) {
            Ok(_) => PathProbe::Ok,
            Err(e) if is_privacy_block(&e) => PathProbe::NotReadablePrivacy,
            Err(_) => PathProbe::NotReadable,
        },
        // A stat the OS refuses is a permission problem, not a missing
        // path: a source under a protected folder must never be taken
        // for offline just because it can't be looked at (E13).
        Err(e) if is_privacy_block(&e) => PathProbe::NotReadablePrivacy,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => PathProbe::NotReadable,
        Err(_) => PathProbe::Missing,
    }
}

/// Whether `err` is macOS's privacy block: EPERM ("Operation not
/// permitted"), which TCC returns for a protected folder, whereas an
/// ordinary mode/ACL denial is EACCES.
fn is_privacy_block(err: &std::io::Error) -> bool {
    cfg!(target_os = "macos") && err.raw_os_error() == Some(1)
}

/// An in-memory record of one registered source's name and root, the
/// fixture [`validate_register`]'s unit tests use directly (spec:
/// "fixtures are in-memory `Source` structs, no real filesystem").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictReason {
    /// The candidate root is exactly an existing source's root.
    SameRoot,
    /// The candidate root is nested inside an existing source's root.
    NestedInsideExisting,
    /// An existing source's root is nested inside the candidate root
    /// (the candidate would be an ancestor of it).
    ExistingIsNestedInside,
}

impl fmt::Display for ConflictReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConflictReason::SameRoot => write!(f, "duplicates its root"),
            ConflictReason::NestedInsideExisting => write!(f, "is nested inside its root"),
            ConflictReason::ExistingIsNestedInside => write!(f, "is an ancestor of its root"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    InvalidPath {
        path: PathBuf,
        reason: PathProbe,
    },
    DuplicateName(String),
    Conflict {
        with: String,
        reason: ConflictReason,
    },
    /// The root is Google Drive's own folder, or inside it (G17).
    GoogleDriveFolder {
        path: PathBuf,
    },
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegisterError::InvalidPath {
                path,
                reason: PathProbe::NotReadablePrivacy,
            } => {
                // Same text as the plain NotReadable case, plus the
                // Full Disk Access fix line (E13).
                write!(
                    f,
                    "path {path:?} is invalid: {:?}. {}",
                    PathProbe::NotReadable,
                    crate::access::fix_line(&path.display().to_string())
                )
            }
            RegisterError::InvalidPath { path, reason } => {
                write!(f, "path {path:?} is invalid: {reason:?}")
            }
            RegisterError::DuplicateName(name) => {
                write!(f, "a source named \"{name}\" is already registered")
            }
            RegisterError::Conflict { with, reason } => {
                write!(f, "conflicts with existing source \"{with}\": {reason}")
            }
            RegisterError::GoogleDriveFolder { path } => f.write_str(&google_drive_refusal(path)),
        }
    }
}

impl RegisterError {
    /// The stable reason string clients branch on (`data.reason`, G14):
    /// a root nested in or above a registered one is `nested_source`
    /// (F10), the same root is `is_a_source_root`.
    pub fn reason(&self) -> &'static str {
        match self {
            RegisterError::InvalidPath {
                reason: PathProbe::Missing | PathProbe::NotADirectory,
                ..
            } => "not_a_folder",
            RegisterError::InvalidPath { .. } => "not_readable",
            RegisterError::DuplicateName(_) => "name_taken",
            RegisterError::Conflict {
                reason: ConflictReason::SameRoot,
                ..
            } => "is_a_source_root",
            RegisterError::Conflict { .. } => "nested_source",
            RegisterError::GoogleDriveFolder { .. } => "google_drive_folder",
        }
    }
}

impl std::error::Error for RegisterError {}

/// The sentence of the `google_drive_folder` refusal, the same from
/// `source.register` and `source.promote`.
fn google_drive_refusal(path: &Path) -> String {
    format!(
        "{} is in Google Drive's own folder, and Tephra reads Drive through its own connection: \
         use `tephractl source add drive <name> <folder>`",
        path.display()
    )
}

/// Validates a candidate `(name, root)` registration against the
/// already-registered `existing` sources and a pre-computed `probe`
/// of the candidate root. Pure: no filesystem access, no SQLite — see
/// the module doc comment.
///
/// `root` must already be the *canonical* form of the candidate path
/// (see [`SourceRegistry::register`]) when `existing`'s roots are
/// themselves canonical, as they are in production: comparing a
/// non-canonical candidate (a symlink, a trailing slash, macOS's
/// `/var` vs `/private/var`) against canonical stored roots would
/// silently miss an exact-duplicate or nested/ancestor conflict (R1
/// review finding) — this function itself doesn't canonicalize
/// anything, since it must stay callable with purely synthetic,
/// nonexistent `Source` fixtures in the unit tests below.
///
/// Checked in this order: path validity first (an invalid path is
/// rejected regardless of what else is registered), then Google Drive's
/// own folder ([`is_google_drive_folder`]), then name
/// duplication (compared without regard to case, like promote and
/// rename: `BIG` clashes with an active `big`), then the three
/// path-conflict shapes (exact duplicate,
/// nested inside an existing source, or an ancestor of one) —
/// matching the spec's "duplicates ... root, or is nested inside (or
/// is an ancestor of) an existing source's root" wording exactly.
pub fn validate_register<'a>(
    existing: impl IntoIterator<Item = &'a Source>,
    name: &str,
    root: &Path,
    probe: PathProbe,
) -> Result<(), RegisterError> {
    if probe != PathProbe::Ok {
        return Err(RegisterError::InvalidPath {
            path: root.to_path_buf(),
            reason: probe,
        });
    }
    if is_google_drive_folder(root) {
        return Err(RegisterError::GoogleDriveFolder {
            path: root.to_path_buf(),
        });
    }

    let lower = name.to_lowercase();
    for src in existing {
        if src.name.to_lowercase() == lower {
            return Err(RegisterError::DuplicateName(name.to_string()));
        }
        if src.root == root {
            return Err(RegisterError::Conflict {
                with: src.name.clone(),
                reason: ConflictReason::SameRoot,
            });
        }
        if root.starts_with(&src.root) {
            return Err(RegisterError::Conflict {
                with: src.name.clone(),
                reason: ConflictReason::NestedInsideExisting,
            });
        }
        if src.root.starts_with(root) {
            return Err(RegisterError::Conflict {
                with: src.name.clone(),
                reason: ConflictReason::ExistingIsNestedInside,
            });
        }
    }

    Ok(())
}

/// Why `source.promote` refused (E13). Each has a stable machine-readable
/// [`PromoteError::reason`]; a refusal changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteError {
    /// The path is not a folder: a file, or nothing at all.
    NotAFolder { path: PathBuf },
    /// The OS will not let `tephrad` read the folder.
    Unreadable { path: PathBuf, reason: PathProbe },
    /// The folder is the root of a registered source (a whole vault, or an
    /// already-promoted folder).
    IsASourceRoot { path: PathBuf, source: String },
    /// The folder is inside no registered source.
    NotInsideASource { path: PathBuf },
    /// The source the folder is in is offline.
    SourceOffline { source: String },
    /// The new name breaks the name rules ([`check_source_name`]).
    InvalidName { name: String, why: &'static str },
    /// A source already has this name, compared without regard to case
    /// (FR14).
    NameTaken { name: String, with: String },
    /// The folder is Google Drive's own folder, or inside it (G17).
    GoogleDriveFolder { path: PathBuf },
}

impl PromoteError {
    /// The stable reason string clients branch on (`data.reason`).
    pub fn reason(&self) -> &'static str {
        match self {
            PromoteError::NotAFolder { .. } => "not_a_folder",
            PromoteError::Unreadable { .. } => "not_readable",
            PromoteError::IsASourceRoot { .. } => "is_a_source_root",
            PromoteError::NotInsideASource { .. } => "not_inside_a_source",
            PromoteError::SourceOffline { .. } => "source_offline",
            PromoteError::InvalidName { .. } => "invalid_name",
            PromoteError::NameTaken { .. } => "name_taken",
            PromoteError::GoogleDriveFolder { .. } => "google_drive_folder",
        }
    }
}

impl fmt::Display for PromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PromoteError::NotAFolder { path } => {
                write!(f, "{} is not a folder", path.display())
            }
            PromoteError::Unreadable { path, reason } => {
                write!(f, "{} can't be read: {reason:?}", path.display())
            }
            PromoteError::IsASourceRoot { path, source } => write!(
                f,
                "{} is already the root of the source \"{source}\"",
                path.display()
            ),
            PromoteError::NotInsideASource { path } => {
                write!(f, "{} is not inside any registered source", path.display())
            }
            PromoteError::SourceOffline { source } => {
                write!(f, "the source \"{source}\" is offline")
            }
            PromoteError::InvalidName { name, why } => {
                write!(f, "invalid source name \"{name}\": {why}")
            }
            PromoteError::NameTaken { name, with } => {
                write!(f, "the name \"{name}\" is taken by the source \"{with}\"")
            }
            PromoteError::GoogleDriveFolder { path } => f.write_str(&google_drive_refusal(path)),
        }
    }
}

impl std::error::Error for PromoteError {}

/// Why `source.unpromote` refused (G14). Each has a stable
/// machine-readable [`UnpromoteError::reason`]; a refusal changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpromoteError {
    /// The source exists but was not made by a promote, or its parent
    /// was unregistered (it is top-level now).
    NotPromoted { name: String },
    /// The source it would fold back into is offline.
    SourceOffline { source: String },
}

impl UnpromoteError {
    /// The stable reason string clients branch on (`data.reason`).
    pub fn reason(&self) -> &'static str {
        match self {
            UnpromoteError::NotPromoted { .. } => "not_promoted",
            UnpromoteError::SourceOffline { .. } => "source_offline",
        }
    }
}

impl fmt::Display for UnpromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnpromoteError::NotPromoted { name } => {
                write!(f, "the source \"{name}\" was not promoted out of another")
            }
            UnpromoteError::SourceOffline { source } => {
                write!(f, "the source \"{source}\" is offline")
            }
        }
    }
}

impl std::error::Error for UnpromoteError {}

/// Why `source.rename` refused (G13, G14). Each has a stable
/// machine-readable [`RenameError::reason`]; a refusal changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameError {
    /// No source has the name to rename.
    UnknownSource { name: String },
    /// The new name breaks the name rules ([`check_source_name`]).
    InvalidName { name: String, why: &'static str },
    /// Another source has this name, compared without regard to case
    /// (FR14).
    NameTaken { name: String, with: String },
    /// The source to rename is offline: its files cannot be reached.
    SourceOffline { source: String },
}

impl RenameError {
    /// The stable reason string clients branch on (`data.reason`).
    pub fn reason(&self) -> &'static str {
        match self {
            RenameError::UnknownSource { .. } => "unknown_source",
            RenameError::InvalidName { .. } => "invalid_name",
            RenameError::NameTaken { .. } => "name_taken",
            RenameError::SourceOffline { .. } => "source_offline",
        }
    }
}

impl fmt::Display for RenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenameError::UnknownSource { name } => {
                write!(f, "there is no source named \"{name}\"")
            }
            RenameError::InvalidName { name, why } => {
                write!(f, "\"{name}\" is not a valid source name: {why}")
            }
            RenameError::NameTaken { name, with } => {
                write!(f, "the name \"{name}\" is taken by the source \"{with}\"")
            }
            RenameError::SourceOffline { source } => {
                write!(
                    f,
                    "the source \"{source}\" is offline, so its links cannot be rewritten"
                )
            }
        }
    }
}

impl std::error::Error for RenameError {}

/// What a valid `source.rename` comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameCheck {
    /// The new name is the source's own: nothing to do, and nothing is
    /// rewritten, logged or pushed.
    Unchanged,
    /// Rename the source.
    Rename,
}

/// Validates a `source.rename {name, new_name}` against the registered
/// `existing` sources. Pure, like [`validate_register`]: no filesystem, no
/// SQLite. `offline` says whether the source `name` is offline.
///
/// Checked in this order: the source must exist (`unknown_source`); the
/// same name is a no-op success whatever the name rules say (an existing
/// name is never re-checked, FR14); then the new name (`invalid_name`,
/// then `name_taken`, compared without regard to case, the source's own
/// name not counting); then `source_offline`.
pub fn validate_rename(
    existing: &[Source],
    offline: bool,
    name: &str,
    new_name: &str,
) -> Result<RenameCheck, RenameError> {
    if !existing.iter().any(|s| s.name == name) {
        return Err(RenameError::UnknownSource {
            name: name.to_string(),
        });
    }
    if name == new_name {
        return Ok(RenameCheck::Unchanged);
    }
    if let Err(why) = check_source_name(new_name) {
        return Err(RenameError::InvalidName {
            name: new_name.to_string(),
            why,
        });
    }
    let lower = new_name.to_lowercase();
    if let Some(taken) = existing
        .iter()
        .find(|s| s.name != name && s.name.to_lowercase() == lower)
    {
        return Err(RenameError::NameTaken {
            name: new_name.to_string(),
            with: taken.name.clone(),
        });
    }
    if offline {
        return Err(RenameError::SourceOffline {
            source: name.to_string(),
        });
    }
    Ok(RenameCheck::Rename)
}

/// The most characters a new source name may have.
pub const MAX_SOURCE_NAME_CHARS: usize = 64;

/// The name rules for a NEW source name (FR14: an existing name is never
/// re-checked): not empty, at most [`MAX_SOURCE_NAME_CHARS`] characters,
/// no whitespace or control character, none of the characters that mean
/// something in a link or a glob (`/ \\ @ : # ^ | [ ] *`), and not `.` or
/// `..`. Used by `source.promote` and `source.rename`.
pub fn check_source_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("it must not be empty");
    }
    if name.chars().count() > MAX_SOURCE_NAME_CHARS {
        return Err("it must be at most 64 characters");
    }
    if name == "." || name == ".." {
        return Err("it must not be '.' or '..'");
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("it must not contain spaces or control characters");
    }
    if name.chars().any(|c| {
        matches!(
            c,
            '/' | '\\' | '@' | ':' | '#' | '^' | '|' | '[' | ']' | '*'
        )
    }) {
        return Err("it must not contain any of / \\ @ : # ^ | [ ] *");
    }
    Ok(())
}

/// The registered source that owns `path`: the one with the deepest root
/// that contains it (a file belongs to the deepest registered root above
/// it). `path` equal to a root is that source's own root.
pub fn deepest_owner<'a>(existing: &'a [Source], path: &Path) -> Option<&'a Source> {
    existing
        .iter()
        .filter(|s| path.starts_with(&s.root))
        .max_by_key(|s| s.root.components().count())
}

/// Validates a `source.promote {name, root}` against the registered
/// `existing` sources and a pre-computed `probe` of `root`. Pure, like
/// [`validate_register`]: no filesystem, no SQLite. `root` must be
/// canonical (see [`SourceRegistry::promote`]). On success returns the
/// name of the source the folder is in, the one that gives it up.
///
/// Checked in this order: the folder itself (a file or a path that is
/// not there: `not_a_folder`; one the OS will not list), whether it is
/// Google Drive's own folder (`google_drive_folder`), whether it is a
/// registered root (`is_a_source_root`), whether it is inside a source
/// at all (`not_inside_a_source`), then the name (`invalid_name`, then
/// `name_taken`, case-insensitively). A folder that already holds a
/// promoted source is fine: the inner source stays its own.
pub fn validate_promote(
    existing: &[Source],
    name: &str,
    root: &Path,
    probe: PathProbe,
) -> Result<String, PromoteError> {
    match probe {
        PathProbe::Ok => {}
        PathProbe::Missing | PathProbe::NotADirectory => {
            return Err(PromoteError::NotAFolder {
                path: root.to_path_buf(),
            })
        }
        PathProbe::NotReadable | PathProbe::NotReadablePrivacy => {
            return Err(PromoteError::Unreadable {
                path: root.to_path_buf(),
                reason: probe,
            })
        }
    }
    if is_google_drive_folder(root) {
        return Err(PromoteError::GoogleDriveFolder {
            path: root.to_path_buf(),
        });
    }
    if let Some(src) = existing.iter().find(|s| s.root == root) {
        return Err(PromoteError::IsASourceRoot {
            path: root.to_path_buf(),
            source: src.name.clone(),
        });
    }
    let Some(parent) = deepest_owner(existing, root) else {
        return Err(PromoteError::NotInsideASource {
            path: root.to_path_buf(),
        });
    };
    if let Err(why) = check_source_name(name) {
        return Err(PromoteError::InvalidName {
            name: name.to_string(),
            why,
        });
    }
    if let Some(taken) = existing
        .iter()
        .find(|s| s.name.to_lowercase() == name.to_lowercase())
    {
        return Err(PromoteError::NameTaken {
            name: name.to_string(),
            with: taken.name.clone(),
        });
    }
    Ok(parent.name.clone())
}

// ---- orchestration ----------------------------------------------------

/// One internal `source_changed` event (GP6) — the seam a later
/// broadcaster (PR-6's JSON-RPC/WebSocket layer) subscribes to rather
/// than reimplementing change detection itself. `paths` only ever
/// contains absolute paths that were actually upserted or deleted in
/// the cache (R5) — never a raw, unfiltered watcher event batch.
/// `paths` is empty when no file changed but the source as a whole did
/// (a finished startup rescan, or the source's root vanishing and the
/// source going `offline`): the graph still has to be rebuilt, because
/// it carries each source's offline flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEvent {
    /// `fixes` is empty for every event but Tephra's own link fix (G17):
    /// then `paths` are the files it rewrote, already indexed again, and
    /// `fixes` the log entries of the renames fixed. The forwarder
    /// refreshes the graph and sends ONE `graph:changed`; the entries
    /// were written to the fix log before the event was sent. `paths` is
    /// empty when no file could be written.
    SourceChanged {
        source: String,
        paths: Vec<PathBuf>,
        fixes: Vec<crate::fixes::FixNotice>,
    },
    /// The list of sources changed (G16, FR12): a source was added,
    /// removed, renamed, promoted or un-promoted. Sent only by
    /// [`SourceRegistry::announce_sources_changed`], after the change is
    /// made, and never for a file change or a fix. The forwarder refreshes
    /// the graph and sends ONE `graph:changed` carrying `sources_changed`.
    ///
    /// `fixes` is empty for every change but a promote (FR22), whose link
    /// rewrites go out in the same push: the log entry of kind `promote`,
    /// with its `files_changed`.
    SourceListChanged {
        changes: Vec<SourceChange>,
        fixes: Vec<crate::fixes::FixNotice>,
    },
}

/// How the source list changed (FR12). The wire name is the lowercase
/// variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceChangeKind {
    Added,
    Removed,
    Renamed,
    Promoted,
    Unpromoted,
}

/// One entry of the `sources_changed` list on `graph:changed`: `kind`
/// and `name`, plus `old_name` for a rename (`name` is then the new name,
/// an additive wire detail).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceChange {
    pub kind: SourceChangeKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_name: Option<String>,
}

impl SourceChange {
    pub fn new(kind: SourceChangeKind, name: impl Into<String>) -> Self {
        SourceChange {
            kind,
            name: name.into(),
            old_name: None,
        }
    }

    /// A rename: `name` is the new name, `old_name` the old one.
    pub fn renamed(old_name: impl Into<String>, new_name: impl Into<String>) -> Self {
        SourceChange {
            kind: SourceChangeKind::Renamed,
            name: new_name.into(),
            old_name: Some(old_name.into()),
        }
    }

    /// The JSON object sent in `sources_changed`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("SourceChange always serializes")
    }
}

#[derive(Debug)]
pub enum RegistryError {
    Validation(RegisterError),
    Cache(CacheError),
    Io(std::io::Error),
    Watch(WatchError),
    Scan(ScanError),
    NotFound(String),
    /// `source.promote` refused (E13): nothing was changed.
    Promote(PromoteError),
    /// `source.unpromote` refused (G14): nothing was changed.
    Unpromote(UnpromoteError),
    /// `source.rename` refused (G13, G14): nothing was changed.
    Rename(RenameError),
    /// The link rewrites of a promote or an unpromote failed after it was
    /// recorded; what is left is finished at the next start.
    Fix(String),
    /// A remote (GitHub) source call refused or failed.
    Remote(crate::remote_github::RemoteAddError),
    /// `source.unregister` of a remote source refused (PR-13): it holds
    /// work the remote does not have, and `force` was not given. Nothing
    /// was changed.
    UnsentWork {
        name: String,
        work: tephra_cache::UnsentWork,
        /// What git ignores in the source's clone, counted in
        /// `work.needs_attention` and named in the message.
        ignored: Vec<String>,
    },
    /// `source.promote`, `source.unpromote` or `source.rename` refused
    /// (E9, `source_indexing`): `source` is a local source whose
    /// background scan has not finished, and these would move its rows
    /// and files while the scan writes them. Nothing was changed.
    Indexing {
        source: String,
        action: &'static str,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::Validation(e) => write!(f, "{e}"),
            RegistryError::Cache(e) => write!(f, "{e}"),
            RegistryError::Io(e) => write!(f, "{e}"),
            RegistryError::Watch(e) => write!(f, "{e}"),
            RegistryError::Scan(e) => write!(f, "{e}"),
            RegistryError::NotFound(name) => write!(f, "no source named \"{name}\""),
            RegistryError::Promote(e) => write!(f, "{e}"),
            RegistryError::Unpromote(e) => write!(f, "{e}"),
            RegistryError::Rename(e) => write!(f, "{e}"),
            RegistryError::Fix(m) => write!(f, "{m}"),
            RegistryError::Remote(e) => write!(f, "{e}"),
            RegistryError::UnsentWork {
                name,
                work,
                ignored,
            } => f.write_str(&crate::remote::remove::unsent_work_message(
                name, work, ignored,
            )),
            RegistryError::Indexing { source, action } => write!(
                f,
                "\"{source}\" is still being indexed, so it cannot {action} yet; try again when its indexing has finished"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

impl RegistryError {
    /// The stable `data.reason` of a refusal that has one the RPC layer
    /// reports as such (E9).
    pub fn indexing_reason() -> &'static str {
        "source_indexing"
    }
}

impl From<RegisterError> for RegistryError {
    fn from(e: RegisterError) -> Self {
        RegistryError::Validation(e)
    }
}
impl From<RenameError> for RegistryError {
    fn from(e: RenameError) -> Self {
        RegistryError::Rename(e)
    }
}
impl From<UnpromoteError> for RegistryError {
    fn from(e: UnpromoteError) -> Self {
        RegistryError::Unpromote(e)
    }
}
impl From<PromoteError> for RegistryError {
    fn from(e: PromoteError) -> Self {
        RegistryError::Promote(e)
    }
}
impl From<CacheError> for RegistryError {
    fn from(e: CacheError) -> Self {
        RegistryError::Cache(e)
    }
}
impl From<std::io::Error> for RegistryError {
    fn from(e: std::io::Error) -> Self {
        RegistryError::Io(e)
    }
}
impl From<WatchError> for RegistryError {
    fn from(e: WatchError) -> Self {
        RegistryError::Watch(e)
    }
}
impl From<ScanError> for RegistryError {
    fn from(e: ScanError) -> Self {
        RegistryError::Scan(e)
    }
}

struct RunningSource {
    handle: WatcherHandle,
    /// GP8's pause/resume control, wrapping the same `on_batch` this
    /// source's watcher was started with (see `start_watcher`) — so
    /// [`SourceRegistry::pause_all_watchers`]/[`resume_all_watchers`]
    /// can gate every running source's debounced reindex around a
    /// `link.apply_refactor`'s own writes.
    pause: watcher::WatcherPause,
    /// Shared with the live watcher's event filter (R12 review
    /// finding): `rescan` writes a freshly-reloaded `.tephraignore`
    /// into this same lock so the running watcher's filtering (and
    /// every subsequent debounced batch's re-parse filtering)
    /// reflects the rescan's rules immediately, rather than only the
    /// stale rules captured when the watcher was first started.
    ignore_rules: Arc<RwLock<IgnoreRules>>,
    /// `true` while the source is registered. Every `SourceChanged` the
    /// watcher's batch or root-gone callback sends is sent holding this
    /// lock and only while it is `true`; [`SourceRegistry::unregister`]
    /// sets it `false` before it announces the removal, so a batch that
    /// was mid-flight cannot send an event for the name after `removed`.
    live: Arc<Mutex<bool>>,
}

/// The shared pieces a watcher is started from. The registry owns them
/// behind `Arc`s so a background scan worker, which outlives the call
/// that queued it, can start a source's watcher itself once the scan has
/// finished cleanly.
#[derive(Clone)]
struct WatchCtx {
    cache: Arc<Mutex<Cache>>,
    cache_path: PathBuf,
    gate: Arc<WriterGate>,
    handle: tokio::runtime::Handle,
    running: Arc<Mutex<HashMap<String, RunningSource>>>,
    events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    renames: Arc<RenamePool>,
    rename_fixer: Arc<RwLock<Option<Arc<dyn RenameFixer>>>>,
    permission_denied: Arc<Mutex<HashSet<String>>>,
}

impl WatchCtx {
    fn start_watcher(
        &self,
        name: String,
        source_id: i64,
        root: PathBuf,
        ignore_rules: Arc<RwLock<IgnoreRules>>,
        tap: watcher::WatcherTap,
    ) -> Result<Arc<SourceRenames>, RegistryError> {
        // A dedicated connection, guarded by its own mutex, for this
        // source's debounced batch-apply path (R8): independent of
        // `self.cache` and of every other source's own dedicated
        // connection, so one source's batch work can never block
        // another's, nor a `list`/`register`/`rescan` call against
        // the shared registry cache.
        let batch_cache = Arc::new(Mutex::new(Cache::open(&self.cache_path)?));
        let events_tx = self.events_tx.clone();
        let live = Arc::new(Mutex::new(true));
        let live_for_batch = Arc::clone(&live);
        let source_name = name.clone();
        let source_root = root.clone();
        let blocking_handle = self.handle.clone();
        let ignore_for_batch = Arc::clone(&ignore_rules);
        let hints = tap.hints();
        let renames = Arc::new(SourceRenames::new(
            name.clone(),
            root.clone(),
            Arc::clone(&self.renames),
        ));
        let renames_for_batch = Arc::clone(&renames);
        let fixer_for_batch = Arc::clone(&self.rename_fixer);

        let on_batch = move |mut changed: std::collections::HashSet<PathBuf>| {
            // What the OS said about the paths of this batch, taken now
            // so an event that arrives while it is applied belongs to
            // the next one.
            let os_marks = hints.take();
            // G19: the file events of Tephra's own duplicate ID rename
            // are not changes to react to: the file was indexed again
            // as part of the rename. A batch made only of them stops
            // here, so a rename never starts another batch.
            let own = crate::dup_ids::drop_self_writes(&mut changed);
            if own > 0 && changed.is_empty() {
                tracing::debug!(source = %source_name, own, "debounce_fired for Tephra's own write; skipped");
                return;
            }
            tracing::info!(
                source = %source_name,
                batch_size = changed.len(),
                "debounce_fired"
            );

            let batch_cache = Arc::clone(&batch_cache);
            let events_tx = events_tx.clone();
            let live = Arc::clone(&live_for_batch);
            let source_name = source_name.clone();
            let source_root = source_root.clone();
            let ignore_for_batch = Arc::clone(&ignore_for_batch);
            let renames = Arc::clone(&renames_for_batch);
            let fixer_slot = Arc::clone(&fixer_for_batch);

            // Offloaded to tokio's dedicated blocking thread pool
            // (R8): this closure is invoked synchronously from the
            // per-source debounce task, and the work inside it
            // (genuinely blocking SQLite writes) must never occupy
            // one of the daemon's fixed async worker threads for the
            // whole batch — doing so would stall every other
            // source's watcher sharing that runtime.
            let join_handle = blocking_handle.spawn_blocking(move || {
                // A file whose duplicate ID rename could not be written
                // yet (another writer holds it, or it changed under the
                // read) comes back as deferred and is tried again after
                // a pause, with no lock of ours held in between: a held
                // file lock raises no file event, so nothing else would
                // bring the file back, and its cached rows would stay
                // stale (`block.ensure_id` refuses against them).
                let result = scan::settle_deferred(
                    changed,
                    scan::DEFER_RETRY_DELAY,
                    |paths, can_defer| {
                        // R12: read the *current* shared rules, not a
                        // snapshot reloaded from disk independently of
                        // the watcher's own event filter — a rescan
                        // writes its freshly reloaded rules into this
                        // same lock, so the batch-apply path and the
                        // event filter always agree on what's ignored.
                        let ignore_rules = ignore_for_batch.read().unwrap().clone();
                        let cache = batch_cache.lock().unwrap();
                        scan::apply_change_batch_deferring(
                            &cache,
                            source_id,
                            &source_root,
                            paths,
                            &ignore_rules,
                            &crate::refactor::RealFs,
                            can_defer,
                        )
                    },
                    |outcome| {
                        // R5: report only the paths that were actually
                        // upserted or deleted, and skip the event
                        // entirely when nothing really changed (e.g. a
                        // batch made entirely of ignored/directory-only
                        // paths that the watcher-level filter let
                        // through anyway).
                        if !outcome.changed_paths.is_empty() {
                            tracing::info!(
                                source = %source_name,
                                paths = ?outcome.changed_paths,
                                "source_changed"
                            );
                            send_if_live(
                                &live,
                                &events_tx,
                                DaemonEvent::SourceChanged {
                                    source: source_name.clone(),
                                    paths: outcome.changed_paths.clone(),
                                    fixes: Vec::new(),
                                },
                            );
                        }
                    },
                );
                match result {
                    Ok(total) => {
                        // G1: what this batch found gone and new is
                        // matched up, and a certain rename fixed.
                        let fixer = fixer_slot
                            .read()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        if let Some(fixer) = fixer {
                            renames.on_batch(&*fixer, &os_marks, total.vanished, total.appeared);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(source = %source_name, error = %e, "failed to apply change batch");
                    }
                }
            });
            // Fire-and-forget: `on_batch` itself is a synchronous
            // `Fn`, invoked from the debounce loop's async task, so
            // there's nothing further to await here — the spawned
            // blocking task reports its own success/failure via the
            // `tracing`/broadcast calls above. Dropped explicitly
            // (rather than via `let _ =`) so this fire-and-forget is
            // a documented choice, not a `clippy::let_underscore_future`
            // warning silenced away.
            drop(join_handle);
        };

        let cache_for_offline = Arc::clone(&self.cache);
        let name_for_offline = name.clone();
        let gate_for_offline = Arc::clone(&self.gate);
        let events_for_offline = self.events_tx.clone();
        let live_for_offline = Arc::clone(&live);
        let on_root_removed = move || {
            let cache = cache_for_offline.lock().unwrap();
            if let Err(e) = retry_cache_on_busy(&gate_for_offline, || {
                cache.transition_source_status(&name_for_offline, SourceStatus::Offline)
            }) {
                tracing::warn!(source = %name_for_offline, error = %e, "failed to mark source offline");
            } else {
                tracing::warn!(source = %name_for_offline, "source root is missing; marked offline");
                // The in-memory graph carries each source's offline flag
                // (it is built from the cache), so a status flip has to
                // reach it the way a file change does: announce it, and
                // the daemon refreshes the graph and tells clients.
                // `paths` is empty because no file changed.
                send_if_live(
                    &live_for_offline,
                    &events_for_offline,
                    DaemonEvent::SourceChanged {
                        source: name_for_offline.clone(),
                        paths: Vec::new(),
                        fixes: Vec::new(),
                    },
                );
            }
        };

        // GP8: wrap `on_batch` behind a pause/resume gate so a
        // `link.apply_refactor` can hold off this source's debounced
        // reindex for the duration of its own writes (see
        // `crate::refactor::RefactorEngine::apply` and
        // `SourceRegistry::pause_all_watchers`/`resume_all_watchers`
        // below) without losing any event that fires during that
        // window — only deferring it past the matching `resume_all`.
        let pause = watcher::WatcherPause::new(on_batch);
        let pause_for_handler = pause.clone();

        self.renames.add_source(&name, root.clone(), pause.clone());

        let handle = watcher::spawn_debounce(
            tap,
            root,
            self.handle.clone(),
            move |batch| pause_for_handler.handle(batch),
            on_root_removed,
        );
        self.running.lock().unwrap().insert(
            name,
            RunningSource {
                handle,
                pause,
                ignore_rules,
                live,
            },
        );
        Ok(renames)
    }
}

/// A test seam: called with the source's name and the files done so far
/// after every chunk of a background scan is committed, with the chunk's
/// writer-gate permit already released. A hook that blocks holds the scan
/// between two chunks.
pub type ScanChunkHook = Arc<dyn Fn(&str, usize) + Send + Sync>;

/// What a background scan worker needs besides its job.
#[derive(Clone)]
struct ScanCtx {
    watch: WatchCtx,
    /// The sources with a background scan that has not finished, by name.
    jobs: Arc<Mutex<HashMap<String, Arc<ScanJob>>>>,
    hook: Arc<RwLock<Option<ScanChunkHook>>>,
}

impl ScanCtx {
    /// One background initial scan, start to finish (G1), on a pool
    /// worker thread:
    ///
    /// 1. the OS watch is subscribed (R13), so an edit made while the
    ///    walk runs queues instead of being missed; nothing drains the
    ///    queue yet;
    /// 2. the fast ignore-aware pre-count sets `index_total`;
    /// 3. the walk indexes the folder in chunks of
    ///    [`scan::SCAN_COMMIT_CHUNK_SIZE`] files, one write transaction
    ///    each, moving `index_done`;
    /// 4. only when the walk finished cleanly the watcher starts draining
    ///    its queue, and ONE `source_changed` is sent (the forwarder
    ///    rebuilds the graph and pushes one `graph:changed`), never one per
    ///    chunk.
    ///
    /// An unrecoverable error (the root went away, the OS refused it)
    /// leaves the source registered, marks it `offline` or
    /// `permission_denied`, clears its progress and sends one
    /// `source_changed` ([`ScanCtx::fail`]). A cancelled job does none of
    /// that: whoever cancelled it owns what happens next.
    fn run(&self, job: &Arc<ScanJob>) -> JobOutcome {
        if job.cancelled() {
            return JobOutcome::Cancelled;
        }
        let tap = match watcher::start(job.root.clone(), Arc::clone(&job.ignore_rules)) {
            Ok(tap) => tap,
            Err(e) => return self.fail(job, false, e.to_string()),
        };
        let ignore = job
            .ignore_rules
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match scan::count_files(&job.root, &ignore, &job.cancel) {
            Ok(n) => job.total.store(n, std::sync::atomic::Ordering::SeqCst),
            Err(e) => return self.end_with_error(job, e),
        }
        let cache = match Cache::open(&self.watch.cache_path) {
            Ok(cache) => cache,
            Err(e) => return self.fail(job, false, e.to_string()),
        };
        let hook = self.hook.read().unwrap_or_else(|p| p.into_inner()).clone();
        let name = job.name.clone();
        let on_chunk = move |done: usize| {
            if let Some(hook) = &hook {
                hook(&name, done);
            }
        };
        let ctl = scan::ScanControl {
            cancel: &job.cancel,
            done: &job.done,
            total: &job.total,
            on_chunk: Some(&on_chunk),
            incremental: job.incremental,
        };
        let stats =
            match scan::scan_source_controlled(&cache, job.source_id, &job.root, &ignore, &ctl) {
                Ok(stats) => stats,
                Err(e) => return self.end_with_error(job, e),
            };
        drop(cache);
        self.complete(job, stats, tap)
    }

    fn end_with_error(&self, job: &Arc<ScanJob>, err: ScanError) -> JobOutcome {
        match err {
            ScanError::Cancelled => JobOutcome::Cancelled,
            ScanError::PermissionDenied(_) => self.fail(job, true, err.to_string()),
            e => self.fail(job, false, e.to_string()),
        }
    }

    /// `true` while `job` is still the registered scan of its source and
    /// nobody cancelled it. Checked holding the `jobs` lock by everything
    /// that ends a job, so an unregister or a rescan restart that took the
    /// entry out can never be followed by a watcher or a status change
    /// for it.
    fn is_current(jobs: &HashMap<String, Arc<ScanJob>>, job: &Arc<ScanJob>) -> bool {
        !job.cancelled() && jobs.get(&job.name).is_some_and(|j| Arc::ptr_eq(j, job))
    }

    /// The scan ended cleanly: records it, starts the watcher, clears the
    /// progress and sends the one completion `source_changed`.
    fn complete(
        &self,
        job: &Arc<ScanJob>,
        stats: ScanStats,
        tap: watcher::WatcherTap,
    ) -> JobOutcome {
        let recorded = {
            let cache = self.watch.cache.lock().unwrap();
            retry_cache_on_busy(&self.watch.gate, || {
                // A scan resumed for a source stored `offline` or `stale`
                // (its root is back, since the scan walked it) ends with
                // the source `active`, as a rescan does.
                if let Some(row) = cache.get_source(&job.name)? {
                    if row.status == SourceStatus::Offline {
                        cache.transition_source_status(&job.name, SourceStatus::Stale)?;
                    }
                    if row.status != SourceStatus::Active {
                        cache.transition_source_status(&job.name, SourceStatus::Active)?;
                    }
                }
                cache.set_last_scanned(&job.name, now_unix())
            })
        };
        if let Err(e) = recorded {
            return self.fail(job, false, e.to_string());
        }
        let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        if !Self::is_current(&jobs, job) {
            return JobOutcome::Cancelled;
        }
        if let Err(e) = self.watch.start_watcher(
            job.name.clone(),
            job.source_id,
            job.root.clone(),
            Arc::clone(&job.ignore_rules),
            tap,
        ) {
            drop(jobs);
            return self.fail(job, false, e.to_string());
        }
        jobs.remove(&job.name);
        drop(jobs);
        tracing::info!(
            source = %job.name,
            source_id = job.source_id,
            files_seen = stats.files_seen,
            files_ignored = stats.files_ignored,
            units_written = stats.units_written,
            links_written = stats.links_written,
            tags_written = stats.tags_written,
            blocks_written = stats.blocks_written,
            "scan_complete"
        );
        if job.incremental {
            tracing::info!(
                source = %job.name,
                units_written = stats.units_written,
                "interrupted scan redone"
            );
        }
        let _ = self.watch.events_tx.send(DaemonEvent::SourceChanged {
            source: job.name.clone(),
            paths: Vec::new(),
            fixes: Vec::new(),
        });
        JobOutcome::Done(stats)
    }

    /// A scan that cannot go on (G1): the source stays registered and
    /// keeps the rows already written. A root the OS refuses
    /// (`permission_denied`) is marked so at runtime, as a rescan does;
    /// anything else (the root deleted, a write that keeps failing)
    /// moves the source to `offline`. Its progress is cleared and ONE
    /// `source_changed` says the state changed. The scan stays recorded
    /// as unfinished, so the next start rescans it.
    fn fail(&self, job: &Arc<ScanJob>, permission_denied: bool, why: String) -> JobOutcome {
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            if !Self::is_current(&jobs, job) {
                return JobOutcome::Cancelled;
            }
            jobs.remove(&job.name);
        }
        if permission_denied {
            self.watch
                .permission_denied
                .lock()
                .unwrap()
                .insert(job.name.clone());
            tracing::warn!(
                source = %job.name,
                root = %job.root.display(),
                error = %why,
                "source root can't be read (permission denied); the scan stopped"
            );
        } else {
            let cache = self.watch.cache.lock().unwrap();
            if let Err(e) = retry_cache_on_busy(&self.watch.gate, || {
                cache.transition_source_status(&job.name, SourceStatus::Offline)
            }) {
                tracing::warn!(source = %job.name, error = %e, "failed to mark a source offline after its scan failed");
            }
            tracing::warn!(
                source = %job.name,
                root = %job.root.display(),
                error = %why,
                "the scan could not finish; source marked offline"
            );
        }
        let _ = self.watch.events_tx.send(DaemonEvent::SourceChanged {
            source: job.name.clone(),
            paths: Vec::new(),
            fixes: Vec::new(),
        });
        JobOutcome::Failed(why)
    }
}

/// Sends `event` unless the source it belongs to has been unregistered.
fn send_if_live(
    live: &Mutex<bool>,
    tx: &tokio::sync::broadcast::Sender<DaemonEvent>,
    event: DaemonEvent,
) {
    let alive = live.lock().unwrap_or_else(|p| p.into_inner());
    if *alive {
        let _ = tx.send(event);
    }
}

/// Aborts its task when dropped, so the task cannot outlive the source
/// that owns it however the source is removed.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// How many times a `SQLITE_BUSY` [`CacheError`] is retried, and the
/// backoff slept between attempts, for the handful of quick writes
/// this module makes against the shared `self.cache` connection (R16
/// review finding) — `register()`'s insert and `on_root_removed`'s
/// offline transition specifically, named in the review, but every
/// other write below the same `self.cache.lock()` mutex is wrapped
/// too (status transitions, `set_last_scanned`, `delete_source`),
/// since any of them can just as easily land while another source's
/// scan is mid-chunk and briefly holding the write lock. Mirrors
/// `scan::retry_on_busy`'s shape (same retry count and backoff), but
/// against [`CacheError`] rather than `ScanError` since every write
/// here goes through `tephra_cache::Cache`'s typed API, not this
/// crate's own transaction helpers.
const MAX_CACHE_BUSY_RETRIES: u32 = 8;
const CACHE_BUSY_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(150);
/// How often a fix's announcement tries again to index a file it rewrote.
const ANNOUNCE_REINDEX_RETRIES: u32 = 3;

/// Whether `err` is SQLite's `SQLITE_BUSY`, the same classification
/// `scan::is_database_busy` applies to a `ScanError`.
fn is_cache_busy(err: &CacheError) -> bool {
    matches!(
        err,
        CacheError::Sqlite(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::DatabaseBusy
    )
}

/// Retries `attempt` up to [`MAX_CACHE_BUSY_RETRIES`] times, sleeping
/// [`CACHE_BUSY_RETRY_BACKOFF`] between attempts, whenever it fails
/// with a `SQLITE_BUSY`-classified [`CacheError`] (R16) — any other
/// error is returned immediately on its first occurrence. Before this
/// fix, a scan whose chunked commits held the write lock past the
/// 5-second `busy_timeout` pragma (R11) made every one of these
/// quick registry writes fail outright with "database is locked"
/// rather than simply waiting its turn.
///
/// `gate` is acquired fresh for each individual attempt, not held
/// across the whole retry loop (R18): this is the same writer gate
/// `crate::scan`'s chunked scan commits and debounced batch-apply
/// acquire around their own `BEGIN IMMEDIATE`/commit cycles against
/// this very same database file, so a quick registry write queued up
/// on it is handed the gate deterministically the moment a scan's
/// current chunk releases it, instead of relying on winning a race
/// against that scan's own immediate reacquire. Releasing it between
/// retries (rather than holding it for the whole backoff loop) means
/// a write that's genuinely stuck waiting on a database held busy by
/// something outside this gate (e.g. a real external connection, as
/// in `tests/register_busy_retry.rs`) never also blocks some other,
/// unrelated source's writes against the same gate for the whole
/// retry window.
pub(crate) fn retry_cache_on_busy<T>(
    gate: &WriterGate,
    mut attempt: impl FnMut() -> Result<T, CacheError>,
) -> Result<T, CacheError> {
    let mut tries = 0;
    loop {
        let result = {
            let _permit = gate.acquire();
            attempt()
        };
        match result {
            Ok(v) => return Ok(v),
            Err(e) if is_cache_busy(&e) && tries < MAX_CACHE_BUSY_RETRIES => {
                tries += 1;
                std::thread::sleep(CACHE_BUSY_RETRY_BACKOFF);
            }
            Err(e) => return Err(e),
        }
    }
}

/// The live orchestrator: owns the shared `Cache` (used only for
/// quick, infrequent operations — registering/listing/transitioning a
/// source row), the path that `Cache` was opened against (so a scan
/// or a source's debounced batch-apply path can open its own,
/// independent connection to the same WAL-mode database rather than
/// contending for the shared one — R8), a dedicated tokio runtime for
/// watcher tasks (independent of whatever runtime a caller/test
/// happens to be in), and the map of currently-running per-source
/// watchers.
///
/// Every source's watcher task, `notify` watcher instance, ignore
/// evaluation, and scan/batch-apply SQLite connection are independent
/// of every other source's (GP4): the only state ever shared across
/// sources is the one `Cache` connection behind `cache` (used
/// sparingly and briefly — see above) and the broadcast event
/// channel. A large initial scan or a slow batch for one source does
/// not hold that shared lock, and so cannot stall another source's
/// `list`/`register`/`rescan` call or its own debounced watcher.
pub struct SourceRegistry {
    pub(crate) cache: Arc<Mutex<Cache>>,
    pub(crate) cache_path: PathBuf,
    /// The same fair writer gate (R18, see `crate::writer_gate`)
    /// every write against `cache_path`'s database file goes through
    /// — this registry's own quick writes below, and (via
    /// `writer_gate::for_path`, keyed by the identical path) every
    /// scan/rescan/batch-apply connection `crate::scan` opens
    /// independently. Stored here (rather than looked up fresh each
    /// time) purely so every call site shares one `Arc` without
    /// re-hashing the path on every write; `writer_gate::for_path`
    /// would return the exact same instance either way.
    pub(crate) gate: Arc<WriterGate>,
    pub(crate) runtime: tokio::runtime::Runtime,
    running: Arc<Mutex<HashMap<String, RunningSource>>>,
    pub(crate) events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    /// What a remote (GitHub) source needs: the credential store, the
    /// adapter, the clock. Set once by the daemon; while unset a remote
    /// source cannot be added and none is indexed.
    pub(crate) remote: std::sync::OnceLock<Arc<crate::remote_github::RemoteHub>>,
    /// Runs the cache's eviction passes (PR-8). Set with the hub.
    pub(crate) evict: std::sync::OnceLock<Arc<crate::remote::evict::EvictRunner>>,
    /// The clone checker. Its timer starts with the hub.
    pub(crate) clones: Arc<crate::clones::CloneChecker>,
    /// Sources whose root exists but the OS won't list (E13: macOS
    /// Full Disk Access not granted). A runtime status only: it is
    /// never written to the `sources` table (whose `status` CHECK
    /// constraint stays `active|stale|offline`), it starts empty on
    /// every start, and it is set by the startup access sweep
    /// ([`SourceRegistry::refresh_access`]) and by [`SourceRegistry::rescan`].
    /// [`SourceRegistry::list_with_runtime_status`] overlays it on the
    /// stored status, so `source.list` reports `permission_denied`.
    permission_denied: Arc<Mutex<HashSet<String>>>,
    /// Every local source whose background initial scan has not finished
    /// yet (G1), by name: the per-source cancellation token and the live
    /// `index_done`/`index_total` counters `source.list` merges into its
    /// rows. A source leaves it when its scan ends, however it ends.
    scan_jobs: Arc<Mutex<HashMap<String, Arc<ScanJob>>>>,
    /// The bounded pool of workers that run those scans.
    scans: ScanPool,
    scan_hook: Arc<RwLock<Option<ScanChunkHook>>>,
    /// The one worker that deletes the rows of tombstoned sources in
    /// small batches after `source.unregister` returned (G3).
    purge: PurgeQueue,
    /// A test seam: called after every purge batch. Never set by the daemon.
    purge_hook: Arc<RwLock<Option<PurgeBatchHook>>>,
    /// How big a purge batch is and how long the worker pauses after one.
    purge_limits: Arc<Mutex<PurgeLimits>>,
    /// Every writer that pauses the watchers around its own writes
    /// (`link.apply_refactor`, `block.ensure_id`) goes through this one
    /// count, see [`SourceRegistry::pause_for_write`].
    write_pause: Mutex<WritePause>,
    /// What a certain rename seen by a watcher is handed to (G1): the
    /// fix engine, set once by the daemon. While unset, watchers index
    /// a rename as a delete and a create, as before.
    rename_fixer: Arc<RwLock<Option<Arc<dyn RenameFixer>>>>,
    /// The engine a covered add (PR-12) promotes through: `source add` of a
    /// repo or folder a whole-account source covers does what `source
    /// promote` does. Set once by [`crate::rpc::backend::FixService::new`];
    /// while unset, such an add is refused rather than stored twice.
    fix_engine: std::sync::OnceLock<std::sync::Weak<crate::fixes::FixEngine>>,
    /// The pending-delete pool every source's watcher feeds: what
    /// vanished and appeared and is not paired yet, across ALL sources
    /// (G6), and where each source is. The hold a rename the OS did not
    /// identify waits is [`watcher::RENAME_HOLD`] unless a test shortens
    /// it ([`SourceRegistry::set_rename_hold`]).
    renames: Arc<RenamePool>,
    /// Held for the whole of a `source.promote`: two promotes, however
    /// they overlap, run one after the other.
    pub(crate) promote_lock: Mutex<()>,
    /// The one task that wakes the pool's detector when a hold ends
    /// ([`rename_detect::run_holds`]).
    _hold_task: AbortOnDrop,
}

impl Drop for SourceRegistry {
    /// Stops the background scans and purges before the registry's own
    /// state goes ([`SourceRegistry::shutdown_background`]), so nothing
    /// outlives the registry and writes into a cache that is being closed.
    fn drop(&mut self) {
        self.shutdown_background();
    }
}

/// What a `source.promote` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteOutcome {
    pub name: String,
    /// The new source's canonical root.
    pub root: PathBuf,
    /// The source that gave the folder up, and the folder's path in it.
    pub parent: String,
    pub folder: String,
    /// Cached rows that moved to the new source.
    pub units_moved: usize,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// The fix-log status: `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
}

/// What a `source.unpromote` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpromoteOutcome {
    /// The source that was folded back.
    pub name: String,
    /// The source that took the folder back, and the folder's path in it.
    pub parent: String,
    pub folder: String,
    /// Cached rows that moved back to the parent.
    pub units_moved: usize,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// The fix-log status: `applied`, `partial` or `needs_manual_fix`.
    pub status: String,
    /// What the unpromote of a repo or a Drive folder adds (PR-11): the
    /// kept clone, the notices, the links not rewritten. `None` for a local
    /// source.
    pub remote: Option<crate::remote::unpromote::RemoteUnpromoteExtra>,
}

/// What a `source.rename` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameOutcome {
    pub old_name: String,
    pub new_name: String,
    /// `true` when the new name was the source's own: nothing was done.
    pub unchanged: bool,
    /// Linking files rewritten.
    pub files_changed: i64,
    /// Linking files left for a retry or a person.
    pub deferred: i64,
    /// The fix-log status: `applied`, `partial` or `needs_manual_fix`
    /// (`applied` when nothing was done).
    pub status: String,
}

/// What [`SourceRegistry::start_all`] did with one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootOutcome {
    /// Compared with the cache (`paths` files brought up to date) and
    /// watched from now on.
    CaughtUp { paths: usize },
    /// Watched from now on, with no comparison: the source has no
    /// finished scan to compare with, or it was already watched.
    Watching,
    /// Skipped: its root is missing. Marked `offline`, rows kept.
    Offline,
    /// Skipped: the OS will not list its root. Rows kept.
    PermissionDenied,
    /// Its watcher could not be started (nothing was written for it,
    /// and it is not watched), or its root's ignore rules could not be
    /// read; or its comparison or catch-up failed (the cache is as it
    /// was, and the source IS watched from now on, without a rename
    /// pairing); or it was unregistered while it was starting (no
    /// watcher is left).
    Failed(String),
    /// A shutdown arrived first: nothing was written for it.
    Stopped,
    /// Skipped: its initial or resumed scan is still running. That scan
    /// walks the source and starts its watcher when it finishes, so there
    /// is nothing to compare and nothing to watch yet.
    Indexing,
}

/// What [`SourceRegistry::rescan_unfinished`] did with one source whose
/// last scan never finished.
#[derive(Clone)]
pub enum ResumedScan {
    /// Queued on the background scan pool; the job carries its progress and
    /// can be waited for.
    Queued(Arc<ScanJob>),
    /// Not queued: it already has a scan in flight, or it was removed
    /// meanwhile.
    AlreadyIndexing,
    /// Not queued: its root is missing; the source is `offline`, its rows
    /// kept, its scan still unfinished.
    Offline,
    /// Not queued: the OS will not list its root; its rows are kept.
    PermissionDenied,
    /// Not queued: its ignore rules could not be read.
    Failed(String),
}

/// The writers currently holding the watchers paused, and the paths
/// they have finished writing so far.
#[derive(Default)]
struct WritePause {
    active: usize,
    written: HashSet<PathBuf>,
}

/// Sets `offline` of every skipped repo from the disk: true when the root of
/// its primary's source cannot be read now, whatever the stored status says.
/// Each root is read at most once.
fn mark_unreadable_primaries(
    rows: &[SourceRow],
    remotes: &mut HashMap<String, crate::remote_github::RemoteListing>,
) {
    let mut unreadable: HashMap<String, bool> = HashMap::new();
    for skipped in remotes.values_mut().flat_map(|l| &mut l.skipped_repos) {
        skipped.offline = *unreadable.entry(skipped.source.clone()).or_insert_with(|| {
            rows.iter()
                .find(|r| r.name == skipped.source)
                .is_none_or(|r| std::fs::read_dir(&r.path).is_err())
        });
    }
}

/// One `source.list` row: the stored row plus the runtime
/// `permission_denied` overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceListing {
    pub row: SourceRow,
    pub permission_denied: bool,
    /// `(index_done, index_total)` while the source's background initial
    /// scan has not finished (G6); `None` otherwise, and always for a
    /// remote source (its progress is in `remote`).
    pub indexing: Option<(usize, usize)>,
    /// Set for a remote source: its kind, repository, branch, progress and
    /// cache sizes, all read from the cache.
    pub remote: Option<crate::remote_github::RemoteListing>,
}

impl SourceListing {
    /// The status shown to clients: `permission_denied` wins over the
    /// stored `active|stale|offline` (the source's rows are kept
    /// either way).
    pub fn status_str(&self) -> &'static str {
        if self.permission_denied {
            PERMISSION_DENIED_STATUS
        } else {
            self.row.status.as_str()
        }
    }
}

/// The runtime-only `source.list` status for a source the OS won't let
/// `tephrad` read (E13).
pub const PERMISSION_DENIED_STATUS: &str = "permission_denied";

impl SourceRegistry {
    pub fn new(cache: Cache) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let (events_tx, _rx) = tokio::sync::broadcast::channel(1024);
        let cache_path = cache.path().to_path_buf();
        let gate = writer_gate::for_path(&cache_path);
        let renames = Arc::new(RenamePool::new(watcher::RENAME_HOLD));
        let rename_fixer: Arc<RwLock<Option<Arc<dyn RenameFixer>>>> = Arc::new(RwLock::new(None));
        // G2, G6: a rename the OS did not identify waits a hold. The
        // task that ends it runs on the registry's runtime and hands the
        // fix to the blocking pool, like a batch. Its clock stands still
        // while a pause or the writer gate is active.
        let hold_task = {
            let pool = Arc::clone(&renames);
            let pool_for_blocked = Arc::clone(&renames);
            let fixer_slot = Arc::clone(&rename_fixer);
            let blocking = runtime.handle().clone();
            let gate = Arc::clone(&gate);
            runtime.spawn(rename_detect::run_holds(
                Arc::clone(&renames.detector),
                Arc::clone(&renames.wake),
                move || pool_for_blocked.any_paused() || gate.is_busy(),
                move |decisions| {
                    let fixer = fixer_slot.read().unwrap_or_else(|p| p.into_inner()).clone();
                    let Some(fixer) = fixer else { return };
                    let pool = Arc::clone(&pool);
                    drop(blocking.spawn_blocking(move || {
                        pool.dispatch(&*fixer, decisions);
                    }));
                },
            ))
        };
        let cache = Arc::new(Mutex::new(cache));
        let running = Arc::new(Mutex::new(HashMap::new()));
        let permission_denied = Arc::new(Mutex::new(HashSet::new()));
        let scan_jobs = Arc::new(Mutex::new(HashMap::new()));
        let scan_hook = Arc::new(RwLock::new(None));
        let scan_ctx = ScanCtx {
            watch: WatchCtx {
                cache: Arc::clone(&cache),
                cache_path: cache_path.clone(),
                gate: Arc::clone(&gate),
                handle: runtime.handle().clone(),
                running: Arc::clone(&running),
                events_tx: events_tx.clone(),
                renames: Arc::clone(&renames),
                rename_fixer: Arc::clone(&rename_fixer),
                permission_denied: Arc::clone(&permission_denied),
            },
            jobs: Arc::clone(&scan_jobs),
            hook: Arc::clone(&scan_hook),
        };
        let scans = ScanPool::new(Arc::new(move |job| scan_ctx.run(job)));
        let purge_hook: Arc<RwLock<Option<PurgeBatchHook>>> = Arc::new(RwLock::new(None));
        let purge_limits = Arc::new(Mutex::new(PurgeLimits::default()));
        let purge = {
            let cache_path = cache_path.clone();
            let gate = Arc::clone(&gate);
            let hook = Arc::clone(&purge_hook);
            let limits = Arc::clone(&purge_limits);
            PurgeQueue::new(Arc::new(move |source_id, stop| {
                // The purge has its own connection, like a scan, so it
                // never takes the shared `cache` lock a request may hold.
                let cache = match Cache::open(&cache_path) {
                    Ok(cache) => cache,
                    Err(e) => return PurgeOutcome::GaveUp(e.to_string()),
                };
                let limits = *limits.lock().unwrap_or_else(|p| p.into_inner());
                let hook = hook.read().unwrap_or_else(|p| p.into_inner()).clone();
                purge::purge_tombstone(&cache, &gate, source_id, limits, stop, hook.as_ref())
            }))
        };
        let clones = Arc::new(crate::clones::CloneChecker::new(
            Arc::clone(&cache),
            Arc::clone(&gate),
            events_tx.clone(),
        ));
        Ok(SourceRegistry {
            clones,
            cache,
            cache_path,
            gate,
            runtime,
            running,
            events_tx,
            remote: std::sync::OnceLock::new(),
            evict: std::sync::OnceLock::new(),
            permission_denied,
            scan_jobs,
            scans,
            scan_hook,
            purge,
            purge_hook,
            purge_limits,
            write_pause: Mutex::new(WritePause::default()),
            rename_fixer,
            fix_engine: std::sync::OnceLock::new(),
            renames,
            promote_lock: Mutex::new(()),
            _hold_task: AbortOnDrop(hold_task),
        })
    }

    /// Replaces the hold a hash-only rename waits ([`watcher::RENAME_HOLD`]),
    /// for the one pool every source shares. For a test that cannot
    /// wait the real two seconds.
    pub fn set_rename_hold(&self, hold: std::time::Duration) {
        self.renames.set_hold(hold);
    }

    /// Subscribes to this registry's internal `source_changed` event
    /// stream (GP6) — the seam a later broadcaster (PR-6) uses.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// `source.register` (G1): validates the candidate root, registers it
    /// in the cache and queues its initial scan on the background local
    /// scan pool ([`crate::local_scan`]), then returns at once with zeroed
    /// stats. The folder is walked, chunk by chunk, after the call has
    /// returned; `source.list` shows the source as `active` with live
    /// `index_done`/`index_total` until the scan has finished, and only
    /// then does its watcher start (so no file is indexed twice) and one
    /// completion `source_changed` go out. A scan that cannot finish
    /// leaves the source registered, marked `offline` or
    /// `permission_denied` ([`ScanCtx::fail`]); it is not rolled back.
    ///
    /// Everything that can refuse the call is checked before the row is
    /// written, in the call itself: the name, the canonical root, the
    /// conflicts with other sources, whether the root can be read, and
    /// that its `.tephraignore` can be read. A refusal changes nothing
    /// and sends nothing. One push (`added`) is sent once the row is in
    /// place and the scan is queued.
    ///
    /// Use [`SourceRegistry::register_and_wait`] where the finished scan
    /// is needed.
    pub fn register(&self, name: &str, root: impl AsRef<Path>) -> Result<ScanStats, RegistryError> {
        self.register_job(name, root.as_ref())
            .map(|_| ScanStats::default())
    }

    /// [`SourceRegistry::register`], then waits for the background scan
    /// and returns its stats: the call the `register_sources` bin and the
    /// tests that read the index right after registering use. A scan that
    /// failed or was cancelled is an `Err` (the source stays registered,
    /// as for `register`).
    pub fn register_and_wait(
        &self,
        name: &str,
        root: impl AsRef<Path>,
    ) -> Result<ScanStats, RegistryError> {
        let job = self.register_job(name, root.as_ref())?;
        match job.wait() {
            JobOutcome::Done(stats) => Ok(stats),
            JobOutcome::Failed(why) => Err(RegistryError::Io(std::io::Error::other(why))),
            JobOutcome::Cancelled => Err(RegistryError::Io(std::io::Error::other(
                "the scan was cancelled",
            ))),
        }
    }

    fn register_job(&self, name: &str, root: &Path) -> Result<Arc<ScanJob>, RegistryError> {
        let probe = probe_path(root);

        // Canonicalize *before* validating (R1): every existing
        // source's stored root is already canonical (this same
        // method canonicalizes before inserting, below), so comparing
        // a non-canonical candidate against those would miss an exact
        // duplicate or a nested/ancestor conflict spelled differently
        // — a symlink, a trailing slash, or (on macOS) `/var` versus
        // its canonical `/private/var`. Only attempted once `probe`
        // has confirmed the path exists and is readable;
        // `canonicalize()` would just fail the same way otherwise, so
        // the original (invalid) path is kept for `validate_register`
        // to report the real reason against.
        let canonical_root = if probe == PathProbe::Ok {
            root.canonicalize()?
        } else {
            root.to_path_buf()
        };

        // Validate-then-insert happens under one, uninterrupted hold
        // of the cache lock (R1 related fix): otherwise two
        // concurrent `register` calls for overlapping roots could
        // each read "no conflict exists yet" before either one's
        // insert becomes visible to the other.
        let job = {
            let cache = self.cache.lock().unwrap();
            let existing: Vec<Source> = cache
                .list_sources()?
                .into_iter()
                .map(|r| Source {
                    name: r.name,
                    root: PathBuf::from(r.path),
                })
                .collect();
            validate_register(&existing, name, &canonical_root, probe)?;
            // The rules are read before the row is written: a
            // `.tephraignore` that cannot be read refuses the call like
            // any other validation, leaving no row behind.
            let ignore_rules = Arc::new(RwLock::new(self.load_rules(name, &canonical_root)?));
            let source_id = retry_cache_on_busy(&self.gate, || {
                cache.register_source(
                    name,
                    &canonical_root.to_string_lossy(),
                    SourceStatus::Active,
                )
            })?;
            // The job is entered while the cache lock is still held, so
            // no call can see the row without also seeing its scan.
            let job = ScanJob::new(name, source_id, canonical_root.clone(), ignore_rules);
            self.scan_jobs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(name.to_string(), Arc::clone(&job));
            job
        };

        let source_id = job.source_id;
        self.scans.submit(Arc::clone(&job));
        tracing::info!(
            source = %name,
            source_id,
            root = %canonical_root.display(),
            "source_registered"
        );
        // G16: one push, once the row is in place and the scan is queued
        // (the forwarder refreshes the graph before it broadcasts, off
        // the reply path). A refused register returned above and sent
        // nothing.
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Added, name)]);
        Ok(job)
    }

    /// Cancels the background scan of `name`, if it has one, and waits
    /// until its worker has stopped (its open chunk rolled back). `true`
    /// when there was a scan to cancel. The entry is taken out of the
    /// registry first, so the worker, if it was just finishing, finds it
    /// is no longer the source's scan and starts nothing.
    fn cancel_scan(&self, name: &str) -> bool {
        let job = self
            .scan_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        match job {
            Some(job) => {
                self.scans.cancel_and_wait(&job);
                true
            }
            None => false,
        }
    }

    /// Whether the background initial scan of `name` has not finished
    /// (queued or running).
    pub fn is_indexing(&self, name: &str) -> bool {
        self.scan_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(name)
    }

    /// `(index_done, index_total)` of the unfinished initial scan of
    /// `name`, `None` once it has finished (or when there is none).
    pub fn index_progress(&self, name: &str) -> Option<(usize, usize)> {
        self.scan_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
            .map(|job| job.progress())
    }

    /// How many initial scans wait for a free worker.
    pub fn queued_scans(&self) -> usize {
        self.scans.queued()
    }

    /// Installs (or, with `None`, removes) the [`ScanChunkHook`]. A test
    /// seam; the daemon never sets one.
    pub fn set_scan_chunk_hook(&self, hook: Option<ScanChunkHook>) {
        *self.scan_hook.write().unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// Refuses (`source_indexing`, E9) an action that would move the rows
    /// or files of `name` while its background scan is still writing
    /// them. `action` completes "cannot ...".
    fn refuse_if_indexing(&self, name: &str, action: &'static str) -> Result<(), RegistryError> {
        if self.is_indexing(name) {
            return Err(RegistryError::Indexing {
                source: name.to_string(),
                action,
            });
        }
        Ok(())
    }

    /// `source.promote` (FR22): the folder `root` of a registered source
    /// becomes the source `name`. The order is the plan's:
    ///
    /// 1. validate ([`validate_promote`], on the canonical root, like
    ///    `register`), and refuse an offline parent;
    /// 2. the watchers are paused, so nothing interleaves;
    /// 3. [`FixEngine::promote`]: ONE transaction (the registry row, the
    ///    parent's exclusion, the log entry, every crossing link), the
    ///    units re-owned, the parent's live watcher told to skip the
    ///    folder, then the link rewrites;
    /// 4. the files written are indexed, and the new source is scanned
    ///    and watched;
    /// 5. the watchers resume (a change made meanwhile is applied now,
    ///    except Tephra's own writes), and ONE push goes out.
    ///
    /// A refusal ([`PromoteError`]) changes nothing and sends nothing.
    pub fn promote(
        &self,
        name: &str,
        root: impl AsRef<Path>,
        engine: &crate::fixes::FixEngine,
    ) -> Result<PromoteOutcome, RegistryError> {
        let _one_at_a_time = self.promote_lock.lock().unwrap_or_else(|p| p.into_inner());
        let root = root.as_ref();
        let probe = probe_path(root);
        // Canonical before validating, as `register` does: stored roots
        // are canonical, and a symlink out of the parent must be seen
        // for where it really goes.
        let canonical_root = if probe == PathProbe::Ok {
            root.canonicalize()?
        } else {
            root.to_path_buf()
        };

        let (parent, folder) = {
            let cache = self.cache.lock().unwrap();
            let rows = cache.list_sources()?;
            let existing: Vec<Source> = rows
                .iter()
                .map(|r| Source {
                    name: r.name.clone(),
                    root: PathBuf::from(&r.path),
                })
                .collect();
            let parent_name = validate_promote(&existing, name, &canonical_root, probe)?;
            let parent = rows
                .into_iter()
                .find(|r| r.name == parent_name)
                .ok_or_else(|| RegistryError::NotFound(parent_name.clone()))?;
            if parent.status == SourceStatus::Offline {
                return Err(PromoteError::SourceOffline {
                    source: parent.name,
                }
                .into());
            }
            let folder = canonical_root
                .strip_prefix(&parent.path)
                .map_err(|_| PromoteError::NotInsideASource {
                    path: canonical_root.clone(),
                })?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            (parent, folder)
        };
        // E9: the folder is inside a source whose initial scan is still
        // writing its rows; moving them now would race that scan.
        self.refuse_if_indexing(&parent.name, "have a folder promoted out of it")?;

        let spec = crate::fixes::PromoteSpec {
            parent: parent.name.clone(),
            name: name.to_string(),
            root: canonical_root.clone(),
            folder: folder.clone(),
        };

        self.pause_for_write();
        let result = self.promote_paused(&spec, &parent, engine);
        // No path is discarded on resume (FR24): the rewrites are indexed
        // here and recorded with size and mtime by the write loop's sink
        // (`FixEngine::set_sink`), so the watcher drops the event of
        // exactly those bytes and no other. A discard by path alone would
        // also throw away a user's save made after Tephra's write.
        self.resume_after_write(&HashSet::new());
        let (done, scanned) = result?;

        let mut outcome = PromoteOutcome {
            name: name.to_string(),
            root: canonical_root,
            parent: parent.name,
            folder,
            units_moved: done.units_moved,
            files_changed: done.entry.files_changed,
            deferred: 0,
            status: done.entry.status.clone(),
        };
        outcome.deferred = done
            .announcement
            .notices
            .iter()
            .map(|n| n.deferred)
            .sum::<i64>();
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
            "source_promoted"
        );
        scanned?;
        Ok(outcome)
    }

    /// The part of [`SourceRegistry::promote`] that runs with the
    /// watchers paused. `Err` only when the promote did not get past the
    /// link rewrites; a failure of the new source's own scan or watcher
    /// (the promote is recorded and the rewrites are done) comes back
    /// beside the result, so the caller still pushes the change.
    fn promote_paused(
        &self,
        spec: &crate::fixes::PromoteSpec,
        parent: &SourceRow,
        engine: &crate::fixes::FixEngine,
    ) -> Result<(crate::fixes::PromoteDone, Result<(), RegistryError>), RegistryError> {
        let parent_root = PathBuf::from(&parent.path);
        let skip_folder = || {
            // From here the parent's live watcher drops every event in
            // the folder, and every load of its rules skips it.
            let rules = self.load_rules(&parent.name, &parent_root);
            let running = self.running.lock().unwrap();
            if let (Some(running), Ok(rules)) = (running.get(&parent.name), rules) {
                *running
                    .ignore_rules
                    .write()
                    .unwrap_or_else(|p| p.into_inner()) = rules;
            }
        };
        let done = match engine.promote(spec, &skip_folder) {
            Ok(done) => done,
            Err(e) => {
                // A kill stand-in ([`crate::fixes::FixError::Stopped`]) is
                // left exactly as a kill leaves it. Any other failure
                // after the transaction committed must not leave the new
                // source without a watcher and without a push until the
                // next start: it is finished here, and the rewrites still
                // pending are retried like any other.
                if e != crate::fixes::FixError::Stopped {
                    self.finish_committed_promote(spec, &skip_folder);
                }
                return Err(RegistryError::Fix(e.to_string()));
            }
        };
        for file in &done.announcement.written {
            if let Err(e) = self.reindex_quietly(&file.source, &file.path) {
                tracing::warn!(source = %file.source, path = %file.path.display(), error = %e, "could not index a file the promote rewrote");
            }
        }
        let scanned = self
            .scan_and_watch(&spec.name, done.source_id, &spec.root)
            .map(|_| ());
        Ok((done, scanned))
    }

    /// After [`FixEngine::promote`] failed: when its transaction had
    /// committed (the new source's row exists), finishes what the rest of
    /// the promote would have done, so the source is not left unwatched
    /// and unannounced until the next start: the rows still in the parent
    /// are re-owned, the parent skips the folder, the new source is
    /// scanned and watched, and ONE push says the source list changed
    /// (with no fix entry: the pending rewrites are retried later). A
    /// failure before the commit changed nothing and is left alone.
    ///
    /// "Committed" means the row named `spec.name` is THIS promote's: its
    /// path is `spec.root` and a live `promoted_roots` row ties it to
    /// `spec.parent` and `spec.folder`. A source of the same name that
    /// `register` added meanwhile (it does not take `promote_lock`) makes
    /// `begin_promote` fail with a duplicate; that source is not ours, and
    /// is left exactly as it is.
    fn finish_committed_promote(&self, spec: &crate::fixes::PromoteSpec, skip_folder: &dyn Fn()) {
        let source_id = {
            let cache = self.cache.lock().unwrap();
            let row = match cache.get_source(&spec.name) {
                Ok(Some(row)) => row,
                _ => return,
            };
            if Path::new(&row.path) != spec.root.as_path() {
                return;
            }
            let ours = cache.live_promoted_roots().is_ok_and(|roots| {
                roots.iter().any(|r| {
                    r.source == spec.name && r.parent == spec.parent && r.rel_path == spec.folder
                })
            });
            if !ours {
                return;
            }
            row.id
        };
        self.complete_promotes();
        skip_folder();
        if let Err(e) = self.scan_and_watch(&spec.name, source_id, &spec.root) {
            tracing::warn!(source = %spec.name, error = %e, "could not scan and watch a promoted source after its fix failed");
        }
        let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
            changes: vec![SourceChange::new(SourceChangeKind::Promoted, &spec.name)],
            fixes: Vec::new(),
        });
    }

    /// `true` when `name` is a source made by a promote and still tied to
    /// the parent it was promoted out of: a LIVE `promoted_roots` row
    /// (`Cache::live_promoted_roots`: the parent is registered and
    /// `name`'s root is the parent's root plus the row's folder). The
    /// cache keeps the row after the parent is unregistered, as history;
    /// such a source is top-level, also when another source has since
    /// taken the parent's name.
    pub fn is_promoted(&self, name: &str) -> Result<bool, RegistryError> {
        let cache = self.cache.lock().unwrap();
        Ok(cache
            .live_promoted_roots()?
            .iter()
            .any(|root| root.source == name))
    }

    /// `source.unpromote` (FR22 reversed): the promoted source `name`
    /// folds back into the source it was promoted out of. The order is
    /// the promote's:
    ///
    /// 1. validate: `name` is a source, is promoted and its parent is
    ///    online ([`UnpromoteError`]; a refusal changes nothing);
    /// 2. the watchers are paused, so nothing interleaves;
    /// 3. [`FixEngine::unpromote`]: ONE transaction (the units back in
    ///    the parent, the registry row and the exclusion gone, the log
    ///    entry, every crossing link), the promoted source's watcher
    ///    stopped and the parent's told to read the folder again, then
    ///    the link rewrites;
    /// 4. the files written are indexed;
    /// 5. the watchers resume (a change made meanwhile is applied now,
    ///    except Tephra's own writes), and ONE push goes out.
    ///
    /// A crash after step 3's transaction leaves the pending list; the
    /// next start finishes the rewrites.
    pub fn unpromote(
        &self,
        name: &str,
        engine: &crate::fixes::FixEngine,
    ) -> Result<UnpromoteOutcome, RegistryError> {
        let _one_at_a_time = self.promote_lock.lock().unwrap_or_else(|p| p.into_inner());
        // E9: a source still being indexed is refused before anything else
        // about it is looked at.
        self.refuse_if_indexing(name, "be unpromoted")?;
        // A repo or a Drive folder promoted out of a whole-account source
        // (PR-11) folds back through its own path: the clone is kept.
        if let Some(hub) = self.remote.get().cloned() {
            let is_remote = {
                let cache = self.cache.lock().unwrap();
                cache.get_source(name)?.is_some() && cache.remote_source(name)?.is_some()
            };
            if is_remote {
                return self.unpromote_remote(&hub, name, engine);
            }
        }
        let (parent, folder) = {
            let cache = self.cache.lock().unwrap();
            if cache.get_source(name)?.is_none() {
                return Err(RegistryError::NotFound(name.to_string()));
            }
            let not_promoted = || UnpromoteError::NotPromoted {
                name: name.to_string(),
            };
            let root = cache
                .live_promoted_roots()?
                .into_iter()
                .find(|r| r.source == name)
                .ok_or_else(not_promoted)?;
            let parent = cache.get_source(&root.parent)?.ok_or_else(not_promoted)?;
            if parent.status == SourceStatus::Offline {
                return Err(UnpromoteError::SourceOffline {
                    source: parent.name,
                }
                .into());
            }
            (parent, root.rel_path)
        };
        // E9: the source it folds back into is still being indexed.
        self.refuse_if_indexing(&parent.name, "take a folder back")?;

        let spec = crate::fixes::UnpromoteSpec {
            name: name.to_string(),
            parent: parent.name.clone(),
            folder: folder.clone(),
        };
        self.pause_for_write();
        let result = self.unpromote_paused(&spec, &parent, engine);
        // As in `promote`: no path is discarded on resume (FR24).
        self.resume_after_write(&HashSet::new());
        let done = result?;

        let mut outcome = UnpromoteOutcome {
            name: name.to_string(),
            parent: parent.name,
            folder,
            units_moved: done.units_moved,
            files_changed: done.entry.files_changed,
            deferred: 0,
            status: done.entry.status.clone(),
            remote: None,
        };
        outcome.deferred = done
            .announcement
            .notices
            .iter()
            .map(|n| n.deferred)
            .sum::<i64>();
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
            "source_unpromoted"
        );
        Ok(outcome)
    }

    /// The part of [`SourceRegistry::unpromote`] that runs with the
    /// watchers paused.
    fn unpromote_paused(
        &self,
        spec: &crate::fixes::UnpromoteSpec,
        parent: &SourceRow,
        engine: &crate::fixes::FixEngine,
    ) -> Result<crate::fixes::UnpromoteDone, RegistryError> {
        let parent_root = PathBuf::from(&parent.path);
        let fold = || {
            // The promoted source is gone from the cache: its watcher
            // stops for good, and the parent's reads the folder again.
            if let Some(running) = self.running.lock().unwrap().remove(&spec.name) {
                running.handle.stop();
                *running.live.lock().unwrap_or_else(|p| p.into_inner()) = false;
            }
            self.renames.remove_source(&spec.name);
            self.set_permission_denied(&spec.name, false);
            let rules = self.load_rules(&parent.name, &parent_root);
            let running = self.running.lock().unwrap();
            if let (Some(running), Ok(rules)) = (running.get(&parent.name), rules) {
                *running
                    .ignore_rules
                    .write()
                    .unwrap_or_else(|p| p.into_inner()) = rules;
            }
        };
        let done = engine
            .unpromote(spec, &fold)
            .map_err(|e| RegistryError::Fix(e.to_string()))?;
        for file in &done.announcement.written {
            if let Err(e) = self.reindex_quietly(&file.source, &file.path) {
                tracing::warn!(source = %file.source, path = %file.path.display(), error = %e, "could not index a file the unpromote rewrote");
            }
        }
        Ok(done)
    }

    /// `source.unregister` of a promoted source behaves as
    /// [`SourceRegistry::unpromote`] (FR22): the same rewrites, the same
    /// log entry, the same push. `Ok(true)` when it did that, `Ok(false)`
    /// when `name` is not promoted (a normal source, an unknown name, or
    /// one already unregistered): nothing was done and the caller
    /// unregisters it the plain way. A refusal of the unpromote (the
    /// parent is offline) is an error and changes nothing, except
    /// `skipped_local_primary` (tephra-6): a suspended child cannot be
    /// folded back, so it answers `Ok(false)` and is removed the plain way.
    pub fn unregister_promoted(
        &self,
        name: &str,
        engine: &crate::fixes::FixEngine,
    ) -> Result<bool, RegistryError> {
        if !self.is_promoted(name)? {
            return Ok(false);
        }
        match self.unpromote(name, engine) {
            Ok(_) => Ok(true),
            // Another call unpromoted it between the check and here.
            Err(RegistryError::NotFound(_))
            | Err(RegistryError::Unpromote(UnpromoteError::NotPromoted { .. })) => Ok(false),
            // It is the last check of an unpromote: every other refusal
            // has had its say.
            Err(RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                reason: crate::remote::reasons::SKIPPED_LOCAL_PRIMARY,
                ..
            })) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// `source.rename` (G13): the source `name` is called `new_name` from
    /// now on, and every `@name:` link of every source is rewritten to
    /// `@new_name:`. The order is a promote's:
    ///
    /// 1. validate ([`validate_rename`]; a refusal changes nothing and
    ///    sends nothing; the same name is a no-op success, and so is a
    ///    repeat of a rename that already committed, `name` gone and
    ///    `new_name` registered with a logged `source_rename` between
    ///    the two);
    /// 2. the watchers are paused, so nothing interleaves (and the rename
    ///    is serialised with every promote, unpromote and other rename);
    /// 3. [`FixEngine::rename_source`]: ONE transaction (the registry row,
    ///    everything that holds the name, the log entry, every file to
    ///    rewrite), the source's live watcher moved to the new name, then
    ///    the link rewrites;
    /// 4. the files written are indexed;
    /// 5. the watchers resume (a change made meanwhile is applied now,
    ///    except Tephra's own writes), and ONE push goes out.
    ///
    /// A crash after step 3's transaction leaves the pending list; the
    /// next start finishes the rewrites.
    pub fn rename(
        &self,
        name: &str,
        new_name: &str,
        engine: &crate::fixes::FixEngine,
    ) -> Result<RenameOutcome, RegistryError> {
        let _one_at_a_time = self.promote_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refuse_if_remote(name, "be renamed")?;
        // E9: nothing is renamed under a scan that is still writing the
        // source's rows; refused before anything else is looked at.
        self.refuse_if_indexing(name, "be renamed")?;
        let check = {
            let cache = self.cache.lock().unwrap();
            let rows = cache.list_sources()?;
            let existing: Vec<Source> = rows
                .iter()
                .map(|r| Source {
                    name: r.name.clone(),
                    root: PathBuf::from(&r.path),
                })
                .collect();
            let offline = rows
                .iter()
                .any(|r| r.name == name && r.status == SourceStatus::Offline);
            // A retry of a rename that already committed (a client that
            // never saw the answer, E9): `name` is gone and `new_name` is
            // the source the logged rename made of it. Same answer as
            // the first time, so it is a no-op success. A name that was
            // simply unregistered has no such log entry and stays
            // `unknown_source`. Names are compared without regard to case,
            // as `name_taken` does: a retry that spells the new name
            // differently is still the same rename.
            let retry = !existing.iter().any(|s| s.name == name)
                && existing
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(new_name))
                && cache.source_rename_logged(name, new_name)?;
            if retry {
                RenameCheck::Unchanged
            } else {
                validate_rename(&existing, offline, name, new_name)?
            }
        };
        if check == RenameCheck::Unchanged {
            return Ok(RenameOutcome {
                old_name: name.to_string(),
                new_name: new_name.to_string(),
                unchanged: true,
                files_changed: 0,
                deferred: 0,
                status: crate::fixes::log::STATUS_APPLIED.to_string(),
            });
        }

        let spec = crate::fixes::SourceRenameSpec {
            old_name: name.to_string(),
            new_name: new_name.to_string(),
        };
        self.pause_for_write();
        let result = self.rename_paused(&spec, engine);
        // As in `promote`: no path is discarded on resume (FR24).
        self.resume_after_write(&HashSet::new());
        let done = result?;

        let deferred = done
            .announcement
            .notices
            .iter()
            .map(|n| n.deferred)
            .sum::<i64>();
        let outcome = RenameOutcome {
            old_name: name.to_string(),
            new_name: new_name.to_string(),
            unchanged: false,
            files_changed: done.entry.files_changed,
            deferred,
            status: done.entry.status.clone(),
        };
        // ONE push: the source-list change and the fix entry together.
        let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
            changes: vec![SourceChange::renamed(name, new_name)],
            fixes: done.announcement.notices,
        });
        tracing::info!(
            source = %name,
            new_name = %new_name,
            files_changed = outcome.files_changed,
            "source_renamed"
        );
        Ok(outcome)
    }

    /// The part of [`SourceRegistry::rename`] that runs with the
    /// watchers paused.
    fn rename_paused(
        &self,
        spec: &crate::fixes::SourceRenameSpec,
        engine: &crate::fixes::FixEngine,
    ) -> Result<crate::fixes::SourceRenameDone, RegistryError> {
        use crate::fixes::FixError;

        let swap = || self.move_watcher(&spec.old_name, &spec.new_name);
        let done = engine.rename_source(spec, &swap).map_err(|e| match e {
            FixError::NameTaken(name) => RegistryError::Rename(RenameError::NameTaken {
                with: name.clone(),
                name,
            }),
            FixError::UnknownSource(name) => {
                RegistryError::Rename(RenameError::UnknownSource { name })
            }
            e => RegistryError::Fix(e.to_string()),
        })?;
        for file in &done.announcement.written {
            if let Err(e) = self.reindex_quietly(&file.source, &file.path) {
                tracing::warn!(source = %file.source, path = %file.path.display(), error = %e, "could not index a file the rename rewrote");
            }
        }
        Ok(done)
    }

    /// Moves the live watcher of `old` to the name `new`, after the cache
    /// row was renamed: the old one stops for good and one under the new
    /// name starts on the same root, paused like every other watcher
    /// while a writer is working (it is resumed with them). Nothing is
    /// scanned: no unit changed. A source with no live watcher (it never
    /// started, or failed to) gets none now.
    fn move_watcher(&self, old: &str, new: &str) {
        let was_running = match self.running.lock().unwrap().remove(old) {
            Some(running) => {
                running.handle.stop();
                *running.live.lock().unwrap_or_else(|p| p.into_inner()) = false;
                true
            }
            None => false,
        };
        // Known limit: the old name's pending-delete pool goes with its
        // detector. A file that vanished from this source just before the
        // rename and was still waiting out the hold for a twin is no
        // longer paired by the live watcher, and nothing is logged for
        // it. The watchers are paused for the whole rename, so the window
        // is the hold itself; a file really gone is found by the next
        // start's catch-up against the cache.
        self.renames.remove_source(old);
        if self.is_permission_denied(old) {
            self.set_permission_denied(old, false);
            self.set_permission_denied(new, true);
        }
        if !was_running {
            return;
        }
        let row = Cache::open_read_only(&self.cache_path)
            .and_then(|cache| cache.get_source(new))
            .ok()
            .flatten();
        let Some(row) = row else {
            tracing::warn!(source = %new, "renamed source has no row; no watcher started");
            return;
        };
        let root = PathBuf::from(&row.path);
        let started = self
            .load_rules(new, &root)
            .map_err(RegistryError::from)
            .and_then(|rules| {
                let rules = Arc::new(RwLock::new(rules));
                let tap = watcher::start(root.clone(), Arc::clone(&rules))?;
                self.start_watcher(new.to_string(), row.id, root.clone(), rules, tap)?;
                Ok(())
            });
        match started {
            Ok(()) => {
                if let Some(running) = self.running.lock().unwrap().get(new) {
                    running.pause.pause();
                }
            }
            Err(e) => {
                tracing::warn!(source = %new, error = %e, "could not start the watcher of a renamed source")
            }
        }
    }

    /// Finishes the re-owning of any promote that was recorded and not
    /// completed (a kill between its transaction and the move of the
    /// rows). Idempotent; run before anything compares the cache with a
    /// disk, since the parent no longer reads the folder and would
    /// otherwise see its rows as deleted.
    pub fn complete_promotes(&self) {
        let result = {
            let cache = self.cache.lock().unwrap();
            let _permit = self.gate.acquire();
            crate::fixes::complete_promotes(&cache)
        };
        match result {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                units = n,
                "finished the re-owning of an interrupted promote"
            ),
            Err(e) => tracing::warn!(error = %e, "could not finish an interrupted promote"),
        }
    }

    /// The rest of `register`'s work once the source row exists:
    /// initial scan, then start the watcher. Split out so `register`
    /// can roll the row back on any failure from this point on (R2).
    fn scan_and_watch(
        &self,
        name: &str,
        source_id: i64,
        root: &Path,
    ) -> Result<ScanStats, RegistryError> {
        let ignore_rules = Arc::new(RwLock::new(self.load_rules(name, root)?));

        // R13: subscribe the real watcher *before* the walk, not
        // after. `watcher::start` returns as soon as the OS-level
        // `notify` watch is live; any edit landing from this point on
        // — including one that lands while the walk below is still
        // in progress — queues up on the tap's unbounded channel.
        // Only once the scan has committed does `start_watcher`
        // (below) actually start draining that channel into debounced
        // batches, so nothing that happened mid-scan is silently
        // missed the way it was when the watcher didn't exist yet
        // until after the walk returned.
        let tap = watcher::start(root.to_path_buf(), Arc::clone(&ignore_rules))?;

        // A dedicated connection for the initial scan (R8/GP4): never
        // holds `self.cache`'s shared mutex across the whole walk, so
        // a large source's scan can't stall another source's `list`,
        // `register`, `rescan`, or debounced batch-apply while it
        // runs.
        let scan_cache = Cache::open(&self.cache_path)?;
        let ignore_snapshot = ignore_rules.read().unwrap().clone();
        let stats = scan::scan_source(&scan_cache, source_id, root, &ignore_snapshot)?;
        drop(scan_cache);

        tracing::info!(
            source = %name,
            source_id,
            files_seen = stats.files_seen,
            files_ignored = stats.files_ignored,
            units_written = stats.units_written,
            links_written = stats.links_written,
            tags_written = stats.tags_written,
            blocks_written = stats.blocks_written,
            "scan_complete"
        );

        {
            let cache = self.cache.lock().unwrap();
            retry_cache_on_busy(&self.gate, || cache.set_last_scanned(name, now_unix()))?;
        }

        self.start_watcher(
            name.to_string(),
            source_id,
            root.to_path_buf(),
            ignore_rules,
            tap,
        )?;
        Ok(stats)
    }

    /// The ignore rules of source `name` at `root`: the defaults, its
    /// `.tephraignore`, and the folders it gave up to a source of their
    /// own (`promoted_roots`, FR22), which it never scans, watches or
    /// lists. Read from the cache each time, so a promote that has
    /// committed is honored by every load after it.
    fn load_rules(&self, name: &str, root: &Path) -> std::io::Result<IgnoreRules> {
        let rules = IgnoreRules::load(root)?;
        let promoted = Cache::open_read_only(&self.cache_path)
            .and_then(|cache| cache.promoted_roots_of(name))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(rules.with_promoted(promoted.iter().map(|r| r.rel_path.as_str())))
    }

    /// Hands every certain rename a watcher sees to `fixer` from now
    /// on, in every running source and every one started later (G1).
    pub fn set_rename_fixer(&self, fixer: Arc<dyn RenameFixer>) {
        *self.rename_fixer.write().unwrap_or_else(|p| p.into_inner()) = Some(fixer);
    }

    /// Gives the registry the engine a covered add promotes through (PR-12).
    /// Set once; a second call is ignored.
    pub fn set_fix_engine(&self, engine: Arc<crate::fixes::FixEngine>) {
        // Weak: the engine reaches the registry, and a strong hold here
        // would keep a stopped daemon's registry (and its pollers) alive.
        let _ = self.fix_engine.set(Arc::downgrade(&engine));
    }

    /// The engine a covered add promotes through, once one is set.
    pub(crate) fn fix_engine(&self) -> Option<Arc<crate::fixes::FixEngine>> {
        self.fix_engine.get().and_then(std::sync::Weak::upgrade)
    }

    /// The fixer the rename detections go to, once one is set.
    pub(crate) fn rename_fixer(&self) -> Option<Arc<dyn RenameFixer>> {
        self.rename_fixer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn start_watcher(
        &self,
        name: String,
        source_id: i64,
        root: PathBuf,
        ignore_rules: Arc<RwLock<IgnoreRules>>,
        tap: watcher::WatcherTap,
    ) -> Result<Arc<SourceRenames>, RegistryError> {
        self.watch_ctx()
            .start_watcher(name, source_id, root, ignore_rules, tap)
    }

    /// The shared pieces a watcher is started from.
    fn watch_ctx(&self) -> WatchCtx {
        WatchCtx {
            cache: Arc::clone(&self.cache),
            cache_path: self.cache_path.clone(),
            gate: Arc::clone(&self.gate),
            handle: self.runtime.handle().clone(),
            running: Arc::clone(&self.running),
            events_tx: self.events_tx.clone(),
            renames: Arc::clone(&self.renames),
            rename_fixer: Arc::clone(&self.rename_fixer),
            permission_denied: Arc::clone(&self.permission_denied),
        }
    }

    /// GP8: pauses every currently-running source's watcher batch
    /// handler (see [`watcher::WatcherPause`]) — a filesystem event
    /// that fires while paused is queued, not dropped, and only
    /// processed into a reindex once [`SourceRegistry::resume_all_watchers`]
    /// is called. Idempotent; a source with no running watcher (not
    /// yet started, or already stopped) is simply skipped.
    pub fn pause_all_watchers(&self) {
        for running in self.running.lock().unwrap().values() {
            running.pause.pause();
        }
    }

    /// GP8: resumes every currently-running source's watcher, after
    /// [`pause_all_watchers`](Self::pause_all_watchers), flushing
    /// anything that fired during the pause window as one merged
    /// batch per source. Idempotent. Equivalent to
    /// `resume_all_watchers_except(&HashSet::new())`.
    pub fn resume_all_watchers(&self) {
        self.resume_all_watchers_except(&HashSet::new());
    }

    /// Same as [`resume_all_watchers`](Self::resume_all_watchers), but
    /// every absolute path in `written_paths` is discarded from each
    /// source's pending batch before it's flushed (R4 review finding
    /// — see `crate::refactor::WatcherPauseControl`'s doc comment).
    pub fn resume_all_watchers_except(&self, written_paths: &HashSet<PathBuf>) {
        for running in self.running.lock().unwrap().values() {
            running.pause.resume_except(written_paths);
        }
    }

    /// Whether a watcher is running for `name`: started by
    /// [`SourceRegistry::register`] or by [`SourceRegistry::start_all`].
    pub fn is_watching(&self, name: &str) -> bool {
        self.running.lock().unwrap().contains_key(name)
    }

    /// Whether any running source's watcher is currently paused.
    pub fn watchers_paused(&self) -> bool {
        self.running
            .lock()
            .unwrap()
            .values()
            .any(|running| running.pause.is_paused())
    }

    /// Pauses every watcher for one writer's own writes. Writers
    /// overlap (an `ensure_id` while an `apply_refactor` is writing):
    /// the first one in pauses, and the watchers stay paused until the
    /// matching [`resume_after_write`](Self::resume_after_write) of the
    /// last one out, so one writer finishing never resumes the watchers
    /// under another that is still writing.
    pub fn pause_for_write(&self) {
        let mut gate = self.write_pause.lock().unwrap_or_else(|p| p.into_inner());
        if gate.active == 0 {
            self.pause_all_watchers();
        }
        gate.active += 1;
    }

    /// One writer is done: `written_paths` are the absolute paths it
    /// wrote. The last writer out resumes the watchers, discarding
    /// every path any of the overlapping writers wrote. Each writer
    /// waits out the debounce window before calling this, so the
    /// events of its own writes are already queued by then. Must pair
    /// with a [`pause_for_write`](Self::pause_for_write).
    pub fn resume_after_write(&self, written_paths: &HashSet<PathBuf>) {
        let mut gate = self.write_pause.lock().unwrap_or_else(|p| p.into_inner());
        gate.written.extend(written_paths.iter().cloned());
        gate.active = gate.active.saturating_sub(1);
        if gate.active == 0 {
            let all = std::mem::take(&mut gate.written);
            self.resume_all_watchers_except(&all);
        }
    }

    /// `source.unregister` (G1, G3): removes a source from every client's
    /// view at once and returns; its rows are deleted afterwards, in the
    /// background. For a local source, in order:
    ///
    /// 1. its background scan, if it has one, is cancelled and waited for
    ///    (an open chunk rolled back), so no chunk of it can be written
    ///    after the next step;
    /// 2. its watcher is stopped, its rename-guard entries and its
    ///    permission-denied mark are dropped;
    /// 3. the `sources` row is tombstoned in ONE short transaction
    ///    ([`Cache::tombstone_source`]): every reader skips it from then on,
    ///    and its name and root are free for a new source that same
    ///    instant;
    /// 4. ONE `removed` push is sent (G16; the forwarder rebuilds the
    ///    graph and broadcasts `graph:changed` off the reply path);
    /// 5. its id is queued on the purge worker, which deletes the
    ///    tombstoned source's rows in batches ([`crate::purge`]). A restart
    ///    before it is done resumes it ([`SourceRegistry::resume_purges`]).
    ///
    /// Nothing here walks or deletes the source's rows, so the call does
    /// not depend on the source's size. Idempotent: an unknown name, or one
    /// already unregistered, returns `Ok(())` and sends nothing, since
    /// nothing changed. Files on disk are never touched.
    ///
    /// A promoted source is turned back into a folder of its parent by the
    /// caller first (`unregister_promoted`, run by the RPC layer).
    ///
    /// A remote source with work the remote does not have is refused
    /// ([`RegistryError::UnsentWork`]); [`SourceRegistry::unregister_with`]
    /// with `force` removes it anyway.
    pub fn unregister(&self, name: &str) -> Result<(), RegistryError> {
        self.unregister_with(name, false)
    }

    /// [`SourceRegistry::unregister`] with `force` (PR-13): a remote source
    /// is removed even when it holds work the remote does not have, and
    /// that work is discarded with the rest of what Tephra keeps for it
    /// (see `remote/remove.rs`). `force` changes nothing for a local source.
    /// A remote source that another removal took away first is
    /// [`RegistryError::NotFound`]; any other unknown name is still `Ok`.
    pub fn unregister_with(&self, name: &str, force: bool) -> Result<(), RegistryError> {
        let remote = {
            let cache = self.cache.lock().unwrap();
            cache.get_source(name)?.is_some_and(|row| row.is_remote())
        };
        if remote {
            let Some(hub) = self.remote.get().cloned() else {
                return Err(RegistryError::Remote(
                    crate::remote_github::RemoteAddError::Failed(format!(
                        "\"{name}\" is a remote source and this daemon has no remote support"
                    )),
                ));
            };
            return self.remove_remote_source(&hub, name, force);
        }
        // A local source still being indexed: its scan is cancelled and
        // waited for first, so no chunk of it can be written after the
        // source is tombstoned.
        self.cancel_scan(name);
        if let Some(running) = self.running.lock().unwrap().remove(name) {
            running.handle.stop();
            // A batch already running for this source can no longer send
            // an event once this is set, so none follows `removed`.
            *running.live.lock().unwrap_or_else(|p| p.into_inner()) = false;
        }
        self.renames.remove_source(name);
        self.set_permission_denied(name, false);
        let tombstoned = {
            let cache = self.cache.lock().unwrap();
            retry_cache_on_busy(&self.gate, || cache.tombstone_source(name))?
        };
        // Only a call that really removed a registered source announces it
        // and queues a purge; a second call finds nothing to tombstone.
        if let Some(source_id) = tombstoned {
            tracing::info!(source = %name, source_id, "source_unregistered");
            self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Removed, name)]);
            self.purge.enqueue(source_id);
        }
        Ok(())
    }

    /// Queues the purge of every tombstoned source still in the cache
    /// (E3): what a start does after a restart interrupted the batched
    /// deletion of a source that `source.unregister` had already removed.
    /// Returns how many it queued. Returns at once; the worker does the
    /// deleting.
    pub fn resume_purges(&self) -> Result<usize, RegistryError> {
        let ids = Cache::open_read_only(&self.cache_path)?.list_tombstoned_sources()?;
        let mut queued = 0;
        for id in ids {
            if self.purge.enqueue(id) {
                queued += 1;
            }
        }
        if queued > 0 {
            tracing::info!(
                sources = queued,
                "resuming the removal of unregistered sources"
            );
        }
        Ok(queued)
    }

    /// How many tombstoned sources wait for, or are in, their purge.
    pub fn purges_pending(&self) -> usize {
        self.purge.pending()
    }

    /// Waits until the purge worker has nothing queued or running, or
    /// `timeout` passes; `true` when it is idle. For callers (and tests)
    /// that need the rows to be gone.
    pub fn wait_for_purges(&self, timeout: std::time::Duration) -> bool {
        self.purge.wait_idle(timeout)
    }

    /// Installs (or, with `None`, removes) the hook called after every
    /// purge batch with the source id and the batch's unit count. A test
    /// seam; the daemon never sets one.
    pub fn set_purge_batch_hook(&self, hook: Option<PurgeBatchHook>) {
        *self.purge_hook.write().unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// Replaces the purge's batch size and its pause between batches
    /// ([`PurgeLimits`]). A test seam; the daemon keeps the defaults.
    pub fn set_purge_limits(&self, limits: PurgeLimits) {
        *self.purge_limits.lock().unwrap_or_else(|p| p.into_inner()) = limits;
    }

    /// The start of a shutdown (G4): tells every background worker to stop
    /// at its next file or batch, without waiting. A scan stopped this way
    /// stays recorded as unfinished and a purge stays tombstoned, so the
    /// next start resumes both. Nothing queued afterwards starts.
    pub fn begin_shutdown(&self) {
        for job in self
            .scan_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            job.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.purge.request_stop();
        self.clones.stop();
    }

    /// [`SourceRegistry::begin_shutdown`], then joins the scan workers and
    /// the purge worker, so none outlives the caller. Safe to call twice
    /// (the daemon calls it before it leaves its runtime; `drop` calls it
    /// again).
    pub fn shutdown_background(&self) {
        self.begin_shutdown();
        self.scans.shutdown();
        self.purge.shutdown();
    }

    /// The one way a change to the source list reaches clients (G16): sends
    /// ONE [`DaemonEvent::SourceListChanged`] for `changes`, which the
    /// forwarder turns into one `graph:changed` with `sources_changed`,
    /// through the same path as the `fixes` push. `register` and
    /// `unregister` call it; the `renamed`, `promoted` and `unpromoted`
    /// kinds are for the rename, promote and un-promote work to call, once
    /// the change is made. An empty list sends nothing. With nobody
    /// subscribed the event is dropped, not buffered.
    ///
    /// Every caller of `register`/`unregister` pushes, the
    /// `register_sources` bin included; that bin has no forwarder, so
    /// there the event goes to no one.
    pub fn announce_sources_changed(&self, changes: Vec<SourceChange>) {
        if changes.is_empty() {
            return;
        }
        let _ = self.events_tx.send(DaemonEvent::SourceListChanged {
            changes,
            fixes: Vec::new(),
        });
    }

    /// `source.list` (G1): the stored rows, with their stored status, read
    /// on a short-lived read-only connection (G6): it never takes the
    /// shared `self.cache` lock or the writer gate, so it answers while a
    /// background scan or any other writer is busy. Clients use
    /// [`SourceRegistry::list_with_runtime_status`], which adds the
    /// runtime `permission_denied` overlay and the live indexing
    /// progress.
    pub fn list(&self) -> Result<Vec<SourceRow>, RegistryError> {
        let cache = Cache::open_read_only(&self.cache_path)?;
        Ok(cache.list_sources()?)
    }

    /// `source.list` as clients see it (E13, G6): every stored row plus
    /// whether it is currently `permission_denied`, and, for a local
    /// source whose initial scan has not finished, the live
    /// `(index_done, index_total)` counters. Like [`SourceRegistry::list`]
    /// it reads on its own read-only connection and takes no cache lock.
    /// Whether a skipped repo's local copy is offline is read from the
    /// disk, one read per local source root.
    pub fn list_with_runtime_status(&self) -> Result<Vec<SourceListing>, RegistryError> {
        let cache = Cache::open_read_only(&self.cache_path)?;
        let rows = cache.list_sources()?;
        let mut remotes: HashMap<String, crate::remote_github::RemoteListing> =
            if rows.iter().any(|r| r.is_remote()) {
                cache
                    .remote_sources()?
                    .iter()
                    .filter_map(|s| {
                        self.remote_listing_of(&cache, s)
                            .map(|l| (s.name.clone(), l))
                    })
                    .collect()
            } else {
                HashMap::new()
            };
        drop(cache);
        mark_unreadable_primaries(&rows, &mut remotes);
        let denied = self.permission_denied.lock().unwrap();
        let jobs = self.scan_jobs.lock().unwrap_or_else(|p| p.into_inner());
        Ok(rows
            .into_iter()
            .map(|row| {
                let permission_denied = denied.contains(&row.name);
                let remote = remotes.get(&row.name).cloned();
                let indexing = if remote.is_some() {
                    None
                } else {
                    jobs.get(&row.name).map(|job| job.progress())
                };
                SourceListing {
                    row,
                    permission_denied,
                    indexing,
                    remote,
                }
            })
            .collect())
    }

    /// `unit.list` (G1): one folder of `source`, from a fresh read-only
    /// cache connection — it never takes the shared `self.cache` lock or
    /// the writer gate, so a listing can't stall a scan or a register,
    /// nor they it. See [`crate::unit_list`].
    pub fn list_units(
        &self,
        source: &str,
        folder: &str,
        recursive: bool,
    ) -> Result<crate::unit_list::UnitListWire, crate::unit_list::UnitListError> {
        crate::unit_list::list_units(&self.cache_path, source, folder, recursive)
    }

    /// `unit.search` with `scope: "names"` (G8): the best `limit` units
    /// of every source for `query`, from a fresh read-only cache
    /// connection, like [`SourceRegistry::list_units`]: it never takes the
    /// shared `self.cache` lock or the writer gate. See [`crate::search`].
    pub fn search_names(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::search::SearchHitWire>, crate::search::SearchError> {
        crate::search::search_names(&self.cache_path, query, limit)
    }

    /// `unit.search` with `scope: "headings"` or `"blocks"` (G9): the
    /// best `limit` headings, paragraphs or symbols of the one unit
    /// `unit_id` (`@source:path`), from a fresh read-only cache
    /// connection, like [`SourceRegistry::search_names`]. See
    /// [`crate::search::in_file`].
    pub fn search_in_file(
        &self,
        unit_id: &str,
        scope: tephra_cache::InFileScope,
        query: &str,
        limit: usize,
    ) -> Result<crate::search::in_file::InFileSearchWire, crate::search::SearchError> {
        crate::search::in_file::search_in_file(&self.cache_path, unit_id, scope, query, limit)
    }

    /// `unit.search` with `scope: "all_blocks"` (G10, `^^`): the best
    /// `limit` indexed paragraphs, comment blocks, symbols, headings and
    /// document paragraphs of every source for `query`, from a fresh
    /// read-only cache connection, like [`SourceRegistry::search_names`]:
    /// it never takes the shared `self.cache` lock or the writer gate.
    /// See [`crate::search::all_blocks`].
    pub fn search_all_blocks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::search::all_blocks::AllBlocksHitWire>, crate::search::SearchError> {
        crate::search::all_blocks::search_all_blocks(&self.cache_path, query, limit)
    }

    /// Whether `name` is currently marked `permission_denied`.
    pub fn is_permission_denied(&self, name: &str) -> bool {
        self.permission_denied.lock().unwrap().contains(name)
    }

    /// Drops what the registry keeps in memory for the source `name`: its
    /// rename-guard entries and its permission-denied mark.
    pub(crate) fn forget_runtime_state(&self, name: &str) {
        self.renames.remove_source(name);
        self.set_permission_denied(name, false);
    }

    fn set_permission_denied(&self, name: &str, denied: bool) {
        let mut set = self.permission_denied.lock().unwrap();
        if denied {
            set.insert(name.to_string());
        } else {
            set.remove(name);
        }
    }

    /// The startup access sweep (E13): checks each registered source's
    /// root once and marks the ones the OS refuses to list as
    /// `permission_denied` (clearing the mark on the ones that list
    /// fine). It reads nothing else and changes no cached row. A
    /// missing root is left alone: that is `offline`, handled by the
    /// watcher and by [`SourceRegistry::rescan`]. Returns the names
    /// newly marked.
    pub fn refresh_access(&self) -> Result<Vec<String>, RegistryError> {
        let mut marked = Vec::new();
        for row in self.list()? {
            if row.is_remote() {
                continue;
            }
            let probe = probe_path(Path::new(&row.path));
            if probe.is_permission_denied() {
                if !self.is_permission_denied(&row.name) {
                    tracing::warn!(
                        source = %row.name,
                        root = %row.path,
                        "source root can't be read (permission denied); marked permission_denied"
                    );
                }
                self.set_permission_denied(&row.name, true);
                marked.push(row.name);
            } else if probe == PathProbe::Ok {
                self.set_permission_denied(&row.name, false);
            }
        }
        Ok(marked)
    }

    /// The boot's last two steps (G5), after
    /// [`SourceRegistry::rescan_unfinished`]: for every registered
    /// source that is online and readable, a startup catch-up (what
    /// changed on disk while `tephrad` was down, found by comparing the
    /// disk with the cached rows, a certain rename fixed under the live
    /// rules), then a watcher, in the same `running` map
    /// [`SourceRegistry::register`] fills.
    ///
    /// Per source, in this order: the OS watch is subscribed first (an
    /// edit made while the catch-up runs queues and is indexed once the
    /// watcher drains it, never missed); the source is compared with its
    /// cache and the new files that could be a vanished file's twin are
    /// hashed; then, one source at a time, the changed files are indexed
    /// in one transaction (through the writer gate, so an RPC that
    /// arrives meanwhile waits its turn), the source is compared a second
    /// time and a file whose row no longer matches (edited while the
    /// catch-up ran) is indexed too, so that edit does not rest on the
    /// OS delivering its event, one `source_changed` is sent
    /// if anything changed, the watcher is started, and what vanished
    /// and appeared is handed to the source's rename detector, which
    /// applies a unique hash pair after the hold
    /// ([`SourceRegistry::set_rename_hold`]) and logs the vanished that
    /// got no pair as `uncertain`. Before that hand-over one clone check
    /// pass runs, counting no misses. `rescan_source` is never used: it
    /// deletes the rows first, which would leave nothing to compare.
    ///
    /// Skipped, with nothing written and no watcher: a source whose root
    /// is missing (marked `offline`, rows kept) and one the OS will not
    /// list. A source whose scan never finished has no baseline to
    /// compare with, so it is only watched. A source stored as `offline`
    /// whose root is back is compared like any other and goes
    /// `offline` -> `stale` -> `active` around the catch-up, and all of
    /// it is announced as ONE `source_changed` once the status is final.
    /// A source whose comparison or catch-up fails is logged and watched
    /// all the same (see [`BootOutcome::Failed`]); one whose watcher
    /// cannot start is logged and skipped; the others carry on.
    /// `should_stop` is checked before each source; one already being
    /// indexed finishes, since its batch is a single transaction.
    pub fn start_all(&self, should_stop: impl Fn() -> bool) -> Vec<(String, BootOutcome)> {
        self.start_all_with(should_stop, &BootHooks::default())
    }

    /// [`SourceRegistry::start_all`] with how a new file is hashed and
    /// how a source's watcher is started supplied by the caller.
    pub fn start_all_with(
        &self,
        should_stop: impl Fn() -> bool,
        hooks: &BootHooks<'_>,
    ) -> Vec<(String, BootOutcome)> {
        /// One online source on its way to a watcher.
        struct Boot {
            row: SourceRow,
            root: PathBuf,
            ignore_rules: Arc<RwLock<IgnoreRules>>,
            tap: watcher::WatcherTap,
            /// `None` when there is no baseline to compare with.
            diff: Option<catch_up::Diff>,
            vanished: Vec<crate::rename_detect::Vanished>,
            appeared: Vec<crate::rename_detect::Appeared>,
            /// Why the comparison or the catch-up did not happen; the
            /// source is watched all the same.
            catch_up_failed: Option<String>,
        }

        self.complete_promotes();
        let rows = match self.list() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "could not list the sources to start their watchers");
                return Vec::new();
            }
        };
        let mut outcomes: Vec<(String, BootOutcome)> = Vec::new();
        let mut boots: Vec<Boot> = Vec::new();
        let registered: HashSet<String> = rows.iter().map(|r| r.name.clone()).collect();

        // 1. Which sources are online, and their OS watch.
        for row in rows {
            // A remote source has no folder to watch, scan or catch up.
            if row.is_remote() {
                continue;
            }
            if should_stop() {
                outcomes.push((row.name, BootOutcome::Stopped));
                continue;
            }
            if self.running.lock().unwrap().contains_key(&row.name) {
                outcomes.push((row.name, BootOutcome::Watching));
                continue;
            }
            if self.is_indexing(&row.name) {
                outcomes.push((row.name, BootOutcome::Indexing));
                continue;
            }
            let root = PathBuf::from(&row.path);
            match probe_path(&root) {
                PathProbe::Ok => self.set_permission_denied(&row.name, false),
                PathProbe::NotReadable | PathProbe::NotReadablePrivacy => {
                    tracing::warn!(source = %row.name, root = %root.display(), "source root can't be read (permission denied); no catch-up and no watcher");
                    self.set_permission_denied(&row.name, true);
                    outcomes.push((row.name, BootOutcome::PermissionDenied));
                    continue;
                }
                PathProbe::Missing | PathProbe::NotADirectory => {
                    self.mark_offline(&row);
                    outcomes.push((row.name, BootOutcome::Offline));
                    continue;
                }
            }
            let ignore_rules = match self.load_rules(&row.name, &root) {
                Ok(rules) => Arc::new(RwLock::new(rules)),
                Err(e) => {
                    tracing::warn!(source = %row.name, error = %e, "could not read the source's ignore rules; no catch-up and no watcher");
                    outcomes.push((row.name, BootOutcome::Failed(e.to_string())));
                    continue;
                }
            };
            let tap = match (hooks.start_tap)(&root, Arc::clone(&ignore_rules)) {
                Ok(tap) => tap,
                Err(e) => {
                    tracing::warn!(source = %row.name, error = %e, "the source's watcher could not be started; skipping the source");
                    outcomes.push((row.name, BootOutcome::Failed(e.to_string())));
                    continue;
                }
            };
            boots.push(Boot {
                row,
                root,
                ignore_rules,
                tap,
                diff: None,
                vanished: Vec::new(),
                appeared: Vec::new(),
                catch_up_failed: None,
            });
        }

        // 2. Compare each source with its cache (reads only).
        let mut stopped = false;
        for boot in boots.iter_mut() {
            if should_stop() {
                stopped = true;
                break;
            }
            let compared = self.compare_with_cache(&boot.row, &boot.root, &boot.ignore_rules);
            match compared {
                Ok(diff) => boot.diff = diff,
                Err(e) => {
                    // The root is readable and its watch is subscribed:
                    // only the comparison failed, so the source is still
                    // watched (a source with no watcher until the next
                    // restart would miss every edit and rename), with
                    // the outcome saying the catch-up did not happen.
                    tracing::warn!(source = %boot.row.name, error = %e, "catch-up could not compare the source with its cache; watching it without a catch-up");
                    boot.catch_up_failed = Some(e);
                }
            }
        }

        // 3. Hash the new files that could be a vanished file's twin
        // (size equal to a vanished file's, in any source). Whether a
        // hash is unique across the sources (FR21) is for the pool the
        // sources share ([`rename_detect::pair`]).
        if !stopped {
            let sizes = catch_up::size_matches(boots.iter().filter_map(|b| b.diff.as_ref()));
            for boot in boots.iter_mut() {
                let Some(diff) = &boot.diff else { continue };
                let hashes = catch_up::hash_new_files(diff, &boot.root, &sizes, hooks.hash_file);
                boot.vanished = catch_up::vanished_facts(diff);
                boot.appeared = catch_up::appeared_facts(diff, &hashes);
            }
        }

        // What a run that stopped was holding when it stopped (a hash pair
        // waiting out its hold): handed to the detector again below, so
        // the rename is fixed or logged this time (PR-9 R3, R8). A file
        // of a source that is gone is settled here.
        let fixer = self
            .rename_fixer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let (mut recalled_v, mut recalled_a) = match &fixer {
            Some(f) => f.recall(),
            None => (Vec::new(), Vec::new()),
        };
        if let Some(f) = &fixer {
            let gone_v: Vec<(String, String)> = recalled_v
                .iter()
                .filter(|v| !registered.contains(&v.source))
                .map(|v| (v.source.clone(), v.path.clone()))
                .collect();
            let gone_a: Vec<(String, String)> = recalled_a
                .iter()
                .filter(|a| !registered.contains(&a.source))
                .map(|a| (a.source.clone(), a.path.clone()))
                .collect();
            recalled_v.retain(|v| registered.contains(&v.source));
            recalled_a.retain(|a| registered.contains(&a.source));
            f.release(&gone_v, &gone_a);
        }

        // 4. One source at a time: index what changed and start the watcher.
        // What vanished and appeared is kept and handed to the rename
        // detector once every source has been brought up to date (below),
        // not one source at a time: a hash pair waits a hold for a twin to
        // turn up, and the twin may be a new file of a source that is
        // still being indexed. Handing the facts over as each source
        // finishes would start the first source's hold before the last
        // source's facts exist, and a slow catch-up in a later source
        // (a large source, a busy host) could outlast the hold, so a
        // rename would be paired, or a move missed, on a partial view.
        let mut to_detect: Vec<(
            Arc<SourceRenames>,
            Vec<crate::rename_detect::Vanished>,
            Vec<crate::rename_detect::Appeared>,
        )> = Vec::new();
        for boot in boots {
            if stopped || should_stop() {
                stopped = true;
                outcomes.push((boot.row.name, BootOutcome::Stopped));
                continue;
            }
            let Boot {
                row,
                root,
                ignore_rules,
                tap,
                mut diff,
                vanished,
                appeared,
                mut catch_up_failed,
            } = boot;
            let mut paths = 0;
            let mut announce: Vec<PathBuf> = Vec::new();
            let mut status_changed = false;
            if let Some(d) = &diff {
                if row.status == SourceStatus::Offline {
                    // The root is back and its cached rows are the
                    // baseline just compared: stale while they are
                    // brought up to date (offline cannot go straight
                    // to active).
                    status_changed |= self.set_status(&row, SourceStatus::Stale);
                }
                let changed = d.changed_paths(&root);
                // Before the vanished rows are deleted below: what is
                // about to wait out a hold is kept durably, so a stop
                // during the hold does not lose the rename (PR-9 R8).
                if let (Some(f), false) = (&fixer, vanished.is_empty()) {
                    let named = |source: &str| source.to_string();
                    let mut v = vanished.clone();
                    let mut a = appeared.clone();
                    v.iter_mut().for_each(|x| x.source = named(&row.name));
                    a.iter_mut().for_each(|x| x.source = named(&row.name));
                    f.hold(&v, &a);
                }
                if !changed.is_empty() || !d.unlisted.is_empty() {
                    match self.index_catch_up(&row, &root, &ignore_rules, changed, &d.unlisted) {
                        Ok(done) => {
                            paths = done.len();
                            announce = done;
                        }
                        Err(e) => {
                            // Nothing was written; the source is
                            // watched all the same, and not paired.
                            tracing::warn!(source = %row.name, error = %e, "catch-up could not bring the cache up to date; watching the source without it");
                            catch_up_failed = Some(e);
                        }
                    }
                }
                // A file edited between the comparison above and now (the
                // catch-up hashes files and takes its turn at the writer
                // gate in between) is in none of `changed`, and its OS
                // event is the only thing that would bring it back: the
                // watch is subscribed, but an OS can drop or merge an
                // event, and this window is where a save is most likely to
                // land. Compare again and index the files whose rows no
                // longer match. Only edited files: a new or vanished file
                // is the rename detector's business and is left to the
                // watcher, so a rename made in this window is still seen
                // as one.
                if catch_up_failed.is_none() {
                    if let Ok(Some(again)) = self.compare_with_cache(&row, &root, &ignore_rules) {
                        let late: HashSet<PathBuf> =
                            again.edited.iter().map(|rel| root.join(rel)).collect();
                        if !late.is_empty() {
                            match self.index_catch_up(&row, &root, &ignore_rules, late, &[]) {
                                Ok(done) => {
                                    paths += done.len();
                                    announce.extend(done);
                                }
                                Err(e) => {
                                    tracing::warn!(source = %row.name, error = %e, "catch-up could not index a file edited while it ran; the watcher will see it");
                                }
                            }
                        }
                    }
                }
            }
            if catch_up_failed.is_some() {
                diff = None;
            }
            if diff.is_some() && row.status != SourceStatus::Active {
                status_changed |= self.set_status(&row, SourceStatus::Active);
            }
            // ONE push for the whole catch-up, after the status is final
            // (a client that rebuilds from the push sees `active`, not
            // `stale`): the files that changed and, if it moved, the
            // status.
            if !announce.is_empty() || status_changed {
                self.send_source_changed(&row.name, announce, Vec::new());
            }
            let renames = match self.start_watcher(
                row.name.clone(),
                row.id,
                root,
                ignore_rules,
                tap,
            ) {
                Ok(renames) => renames,
                Err(e) => {
                    tracing::warn!(source = %row.name, error = %e, "the source's watcher could not be started");
                    outcomes.push((row.name, BootOutcome::Failed(e.to_string())));
                    continue;
                }
            };
            // `source.unregister` can land between the list at the top
            // and the watcher going into the running map: it would find
            // nothing to stop and leave this one running on a source
            // that is gone. Look again, and take the watcher back out
            // if the row is not this one any more.
            if !self.is_still_registered(&row) {
                self.stop_watcher_of(&row.name);
                outcomes.push((
                    row.name,
                    BootOutcome::Failed("unregistered while starting".to_string()),
                ));
                continue;
            }
            if let Some(e) = catch_up_failed {
                outcomes.push((row.name, BootOutcome::Failed(e)));
            } else if diff.is_some() {
                if let Some(fixer) = &fixer {
                    let (mut vanished, mut appeared) = (vanished, appeared);
                    // The held files of this source that are still true:
                    // a vanished file that is back on disk, or a new one
                    // that is gone, is not a rename any more.
                    let mut stale_v = Vec::new();
                    let mut stale_a = Vec::new();
                    let mut keep =
                        |held_v: &mut Vec<crate::rename_detect::Vanished>,
                         held_a: &mut Vec<crate::rename_detect::Appeared>| {
                            let (mine_v, rest_v): (Vec<_>, Vec<_>) = std::mem::take(held_v)
                                .into_iter()
                                .partition(|v| v.source == row.name);
                            let (mine_a, rest_a): (Vec<_>, Vec<_>) = std::mem::take(held_a)
                                .into_iter()
                                .partition(|a| a.source == row.name);
                            *held_v = rest_v;
                            *held_a = rest_a;
                            for v in mine_v {
                                if root_exists(&row.path, &v.path) {
                                    stale_v.push((v.source, v.path));
                                } else if !vanished.iter().any(|x| x.path == v.path) {
                                    vanished.push(v);
                                }
                            }
                            for a in mine_a {
                                if !root_exists(&row.path, &a.path) {
                                    stale_a.push((a.source, a.path));
                                } else if !appeared.iter().any(|x| x.path == a.path) {
                                    appeared.push(a);
                                }
                            }
                        };
                    keep(&mut recalled_v, &mut recalled_a);
                    fixer.release(&stale_v, &stale_a);
                    to_detect.push((renames, vanished, appeared));
                }
                tracing::info!(source = %row.name, paths, "catch_up_complete");
                outcomes.push((row.name, BootOutcome::CaughtUp { paths }));
            } else {
                outcomes.push((row.name, BootOutcome::Watching));
            }
        }
        // The clones are stored before any rename is handed on. Nothing
        // counts as missed: a clone gone while the daemon was down is left
        // to the timer's passes.
        if !stopped {
            self.run_clone_check(false, &should_stop);
        }
        // 5. Every source's facts are in: now the holds start, together,
        // under one hold of the detector's lock (no hold can end between
        // one source's facts and the next's).
        if let Some(fixer) = &fixer {
            SourceRenames::on_boot_batches(&**fixer, to_detect);
        }
        outcomes
    }

    /// The source's cached rows against its disk, for the startup
    /// catch-up (reads only). `Ok(None)` when no scan of it ever
    /// finished: there is no baseline to compare with.
    fn compare_with_cache(
        &self,
        row: &SourceRow,
        root: &Path,
        ignore_rules: &Arc<RwLock<IgnoreRules>>,
    ) -> Result<Option<catch_up::Diff>, String> {
        let cache = Cache::open_read_only(&self.cache_path).map_err(|e| e.to_string())?;
        if !cache.scan_finished(row.id).map_err(|e| e.to_string())? {
            tracing::info!(source = %row.name, "no finished scan to compare with; watching only");
            return Ok(None);
        }
        let cached = catch_up::cached_files(&cache, &row.name).map_err(|e| e.to_string())?;
        let rules = ignore_rules.read().unwrap().clone();
        let disk = catch_up::list_disk(root, &rules).map_err(|e| e.to_string())?;
        Ok(Some(catch_up::diff(cached, disk, |rel| {
            catch_up::is_gone(root, rel)
        })))
    }

    /// Whether the registry still holds the source `row` (same name, same
    /// id): a `source.unregister` or an unregister and register of the
    /// name does not leave this boot a watcher.
    fn is_still_registered(&self, row: &SourceRow) -> bool {
        let cache = self.cache.lock().unwrap();
        matches!(cache.get_source(&row.name), Ok(Some(now)) if now.id == row.id)
    }

    /// Stops and forgets the watcher of `name`, as `unregister` does.
    fn stop_watcher_of(&self, name: &str) {
        if let Some(running) = self.running.lock().unwrap().remove(name) {
            running.handle.stop();
            *running.live.lock().unwrap_or_else(|p| p.into_inner()) = false;
        }
        self.renames.remove_source(name);
    }

    /// Brings the cache up to date with `changed` in one transaction, as
    /// a watcher batch does, and drops the rows of `unlisted` paths.
    /// Returns the paths that changed; the caller announces them (once,
    /// with the source's final status).
    fn index_catch_up(
        &self,
        row: &SourceRow,
        root: &Path,
        ignore_rules: &Arc<RwLock<IgnoreRules>>,
        changed: HashSet<PathBuf>,
        unlisted: &[String],
    ) -> Result<Vec<PathBuf>, String> {
        let cache = Cache::open(&self.cache_path).map_err(|e| e.to_string())?;
        let rules = ignore_rules.read().unwrap().clone();
        let dropped =
            catch_up::drop_unlisted(&cache, row.id, root, unlisted).map_err(|e| e.to_string())?;
        let mut total = scan::settle_deferred(
            changed,
            scan::DEFER_RETRY_DELAY,
            |paths, can_defer| {
                scan::apply_change_batch_deferring(
                    &cache,
                    row.id,
                    root,
                    paths,
                    &rules,
                    &crate::refactor::RealFs,
                    can_defer,
                )
            },
            |_| {},
        )
        .map_err(|e| e.to_string())?;
        total.changed_paths.extend(dropped);
        Ok(total.changed_paths)
    }

    /// Whether `name` is still a source a client should be told about:
    /// its watcher's live flag when it has one (cleared by `unregister`
    /// before it returns, so no push follows `removed`), else whether the
    /// registry still holds the row. The cache lock is taken here, so a
    /// caller must not hold it.
    fn is_live_source(&self, name: &str) -> bool {
        if let Some(running) = self.running.lock().unwrap().get(name) {
            return *running.live.lock().unwrap_or_else(|p| p.into_inner());
        }
        let cache = self.cache.lock().unwrap();
        matches!(cache.get_source(name), Ok(Some(_)))
    }

    /// Sends one `SourceChanged` for `source`, unless the source has been
    /// unregistered: the same gate the watcher's own batch goes through
    /// (`send_if_live`), for the senders that do not run on the watcher
    /// (catch-up, rescan, the fix sink, a re-index), so none of them can
    /// follow `source_removed` with a change for a source that is gone.
    fn send_source_changed(
        &self,
        source: &str,
        paths: Vec<PathBuf>,
        fixes: Vec<crate::fixes::FixNotice>,
    ) {
        if !self.is_live_source(source) {
            tracing::debug!(%source, "source_changed not sent: the source is gone");
            return;
        }
        let _ = self.events_tx.send(DaemonEvent::SourceChanged {
            source: source.to_string(),
            paths,
            fixes,
        });
    }

    /// A source whose root is missing: stored as `offline` (its rows
    /// stay), and the graph told, as the watcher does when a root goes.
    fn mark_offline(&self, row: &SourceRow) {
        if row.status == SourceStatus::Offline {
            return;
        }
        let marked = {
            let cache = self.cache.lock().unwrap();
            retry_cache_on_busy(&self.gate, || {
                cache.transition_source_status(&row.name, SourceStatus::Offline)
            })
        };
        match marked {
            Ok(()) => {
                tracing::warn!(source = %row.name, "source root is missing; marked offline");
                // The cache lock is released first: `send_source_changed`
                // takes it (through `is_live_source`) and drops the push if
                // a `source.unregister` removed the source since `start_all`
                // listed it.
                self.send_source_changed(&row.name, Vec::new(), Vec::new());
            }
            Err(e) => {
                tracing::warn!(source = %row.name, error = %e, "failed to mark source offline");
            }
        }
    }

    /// Moves a source's stored status along one valid edge, logging (not
    /// failing) when the edge is refused. Sends nothing: the boot sends
    /// one push when it is done. Returns whether the status moved.
    fn set_status(&self, row: &SourceRow, to: SourceStatus) -> bool {
        let cache = self.cache.lock().unwrap();
        match retry_cache_on_busy(&self.gate, || cache.transition_source_status(&row.name, to)) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(source = %row.name, error = %e, status = ?to, "failed to change the source's status");
                false
            }
        }
    }

    /// E11, G4: resumes, in the background, every source whose last scan
    /// started and never finished (the daemon was killed mid-scan, or a
    /// schema rebuild emptied it). Called once at startup, and it only
    /// QUEUES: each such source becomes an incremental job on the same
    /// bounded scan pool a `source.register` uses, so the call returns at
    /// once and no slow scan delays the others
    /// ([`SourceRegistry::start_all`] skips a source that is still
    /// indexing; its scan starts its watcher when it finishes).
    ///
    /// The job re-walks the source from file 0, keeps the rows of files
    /// whose size and modification time still match, writes the rest and,
    /// once the walk is over, deletes in batches the rows of files that
    /// are gone or ignored now (a `venv/` tree indexed before `venv` was a
    /// default ignore). It never clears the source in one transaction
    /// ([`scan::ScanControl::incremental`]). Its progress shows in
    /// `source.list` as `index_done`/`index_total`.
    ///
    /// A source whose root can't be listed is marked `permission_denied`
    /// and one whose root is missing goes `offline`; neither is queued, and
    /// both stay unfinished. A remote source is not queued here.
    /// `should_stop` is checked before each source, so a shutdown leaves
    /// the rest unfinished for the next start. One failed source never
    /// stops the others; each source's outcome is returned, in order.
    pub fn rescan_unfinished(&self, should_stop: impl Fn() -> bool) -> Vec<(String, ResumedScan)> {
        self.complete_promotes();
        let unfinished = {
            let cache = self.cache.lock().unwrap();
            match cache.sources_with_unfinished_scan() {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to list sources with an unfinished scan");
                    return Vec::new();
                }
            }
        };

        let mut outcomes = Vec::new();
        for row in unfinished {
            if row.is_remote() {
                continue;
            }
            if should_stop() {
                tracing::info!(
                    "stop requested; leaving the remaining unfinished scans for the next start"
                );
                break;
            }
            tracing::info!(
                source = %row.name,
                source_id = row.id,
                root = %row.path,
                "scan did not finish last time; resuming it from the top"
            );
            let resumed = self.resume_scan(&row);
            outcomes.push((row.name, resumed));
        }
        outcomes
    }

    fn resume_scan(&self, row: &SourceRow) -> ResumedScan {
        let root = PathBuf::from(&row.path);
        let probe = probe_path(&root);
        if probe.is_permission_denied() {
            tracing::warn!(
                source = %row.name,
                root = %root.display(),
                "source root can't be read (permission denied); its scan stays unfinished"
            );
            self.set_permission_denied(&row.name, true);
            return ResumedScan::PermissionDenied;
        }
        if probe != PathProbe::Ok {
            self.mark_offline(row);
            return ResumedScan::Offline;
        }
        self.set_permission_denied(&row.name, false);
        let ignore_rules = match self.load_rules(&row.name, &root) {
            Ok(rules) => Arc::new(RwLock::new(rules)),
            Err(e) => {
                tracing::warn!(source = %row.name, error = %e, "could not read the source's ignore rules; its scan stays unfinished");
                return ResumedScan::Failed(e.to_string());
            }
        };
        let job = ScanJob::resuming(&row.name, row.id, root, ignore_rules);
        {
            let cache = self.cache.lock().unwrap();
            // Still the live source under that name (a `source.unregister`
            // may have removed it since the list was read); the job is
            // entered while the cache lock is held, as `register` does.
            match cache.get_source(&row.name) {
                Ok(Some(live)) if live.id == row.id => {}
                _ => return ResumedScan::AlreadyIndexing,
            }
            let mut jobs = self.scan_jobs.lock().unwrap_or_else(|p| p.into_inner());
            if jobs.contains_key(&row.name) {
                return ResumedScan::AlreadyIndexing;
            }
            jobs.insert(row.name.clone(), Arc::clone(&job));
        }
        self.scans.submit(Arc::clone(&job));
        ResumedScan::Queued(job)
    }

    /// [`SourceRegistry::rescan_unfinished`], then waits for every queued
    /// scan and returns its stats: for the tests that read the index right
    /// after the resume. A scan that failed or was cancelled is an `Err`;
    /// a source that was not queued (offline, `permission_denied`, already
    /// indexing) is `Ok` with empty stats.
    pub fn rescan_unfinished_and_wait(
        &self,
        should_stop: impl Fn() -> bool,
    ) -> Vec<(String, Result<ScanStats, RegistryError>)> {
        self.rescan_unfinished(should_stop)
            .into_iter()
            .map(|(name, resumed)| {
                let result = match resumed {
                    ResumedScan::Queued(job) => match job.wait() {
                        JobOutcome::Done(stats) => Ok(stats),
                        JobOutcome::Failed(why) => {
                            Err(RegistryError::Io(std::io::Error::other(why)))
                        }
                        JobOutcome::Cancelled => Err(RegistryError::Io(std::io::Error::other(
                            "the scan was cancelled",
                        ))),
                    },
                    ResumedScan::Failed(why) => Err(RegistryError::Io(std::io::Error::other(why))),
                    ResumedScan::AlreadyIndexing
                    | ResumedScan::Offline
                    | ResumedScan::PermissionDenied => Ok(ScanStats::default()),
                };
                (name, result)
            })
            .collect()
    }

    /// `source.rescan` (G1): forces a full re-walk of one source,
    /// re-evaluating its `.tephraignore` fresh from disk (so an edit
    /// to it takes effect on the next rescan rather than reusing a
    /// cached file list) and clearing only that source's own rows
    /// first — never the whole cache (that's
    /// [`tephra_cache::Cache::rebuild`]'s job, gated by schema
    /// version).
    ///
    /// The clear-then-rewalk runs as **one** transaction against a
    /// dedicated connection (R2/R8: see [`scan::rescan_source`]),
    /// never holding `self.cache`'s shared mutex across the whole
    /// walk, and never leaving the source's rows cleared with nothing
    /// re-inserted if a walk entry errors out partway through.
    ///
    /// If the source's root is currently missing, this is a safe
    /// no-op that (re)confirms the `offline` status rather than
    /// erroring the whole call out or crashing — consistent with "a
    /// watched root deleted out from under a running watcher"
    /// (handled live by the watcher itself) also holding for an
    /// explicit rescan of an already-offline source.
    ///
    /// If the root exists but the OS won't list it (E13: macOS Full
    /// Disk Access not granted), the rescan changes no cached row and
    /// no stored status; the source is marked `permission_denied` (a
    /// runtime status, see [`SourceRegistry::list_with_runtime_status`])
    /// and the call returns empty stats. Once access is granted, the
    /// next rescan walks normally, lands on `active` and clears the
    /// mark, with no restart needed.
    pub fn rescan(&self, name: &str) -> Result<ScanStats, RegistryError> {
        let (source_id, root, status) = {
            let cache = self.cache.lock().unwrap();
            let row = cache
                .get_source(name)?
                .ok_or_else(|| RegistryError::NotFound(name.to_string()))?;
            if row.is_remote() {
                // Nothing on disk to walk: a remote source's rows come from
                // its listing and its first index, never from a rescan, and
                // its `path` is a marker, not a folder that could go missing.
                return Ok(ScanStats::default());
            }
            (row.id, PathBuf::from(row.path), row.status)
        };

        // E9: a rescan of a source whose initial scan is still running
        // cancels that scan and waits for its worker to stop before it
        // starts again from the first file. The cancelled scan left no
        // watcher, so this rescan starts it once it has finished.
        let restarting = self.cancel_scan(name);

        let probe = probe_path(&root);

        // E13: a root that exists but can't be listed is not empty and
        // not offline. Keep every cached row and the stored status,
        // mark it `permission_denied`, and scan nothing.
        if probe.is_permission_denied() {
            tracing::warn!(
                source = %name,
                root = %root.display(),
                "source root can't be read (permission denied); keeping its cached rows"
            );
            self.set_permission_denied(name, true);
            return Ok(ScanStats::default());
        }

        if probe != PathProbe::Ok {
            let cache = self.cache.lock().unwrap();
            if status != SourceStatus::Offline {
                retry_cache_on_busy(&self.gate, || {
                    cache.transition_source_status(name, SourceStatus::Offline)
                })?;
            }
            return Ok(ScanStats::default());
        }

        {
            let cache = self.cache.lock().unwrap();
            if status != SourceStatus::Stale {
                retry_cache_on_busy(&self.gate, || {
                    cache.transition_source_status(name, SourceStatus::Stale)
                })?;
            }
        }

        let ignore_rules = self.load_rules(name, &root)?;

        // R12: push the freshly-reloaded rules into the live
        // watcher's shared lock (if one is currently running for this
        // source) *before* the re-walk below, so a path the walk
        // un-ignores is also immediately un-ignored for every
        // watcher event and debounced batch from this point on, not
        // just for this one walk — and conversely for a path newly
        // ignored.
        if let Some(running) = self.running.lock().unwrap().get(name) {
            *running.ignore_rules.write().unwrap() = ignore_rules.clone();
        }

        let scan_cache = Cache::open(&self.cache_path)?;
        // A restarted initial scan subscribes the OS watch before the
        // walk (R13), like the scan it replaces did.
        let restart_rules = Arc::new(RwLock::new(ignore_rules.clone()));
        let restart_tap = if restarting && !self.is_watching(name) {
            match watcher::start(root.clone(), Arc::clone(&restart_rules)) {
                Ok(tap) => Some(tap),
                Err(e) => {
                    tracing::warn!(source = %name, error = %e, "could not watch a source whose scan was restarted");
                    None
                }
            }
        } else {
            None
        };
        let stats = match scan::rescan_source(&scan_cache, source_id, &root, &ignore_rules) {
            Ok(stats) => stats,
            Err(ScanError::PermissionDenied(path)) => {
                // The root listed a moment ago (the probe above) but
                // refused the walk: nothing was cleared or written
                // (the first chunk rolled back). Put the stored status
                // back to what it was, and report the denial.
                drop(scan_cache);
                tracing::warn!(
                    source = %name,
                    root = %path.display(),
                    "source root can't be read (permission denied); keeping its cached rows"
                );
                self.set_permission_denied(name, true);
                let cache = self.cache.lock().unwrap();
                if status != SourceStatus::Stale {
                    retry_cache_on_busy(&self.gate, || {
                        cache.transition_source_status(name, status)
                    })?;
                }
                return Ok(ScanStats::default());
            }
            Err(e) => return Err(e.into()),
        };
        drop(scan_cache);
        self.set_permission_denied(name, false);

        tracing::info!(
            source = %name,
            source_id,
            files_seen = stats.files_seen,
            files_ignored = stats.files_ignored,
            units_written = stats.units_written,
            links_written = stats.links_written,
            tags_written = stats.tags_written,
            blocks_written = stats.blocks_written,
            "scan_complete"
        );

        {
            let cache = self.cache.lock().unwrap();
            retry_cache_on_busy(&self.gate, || {
                cache.transition_source_status(name, SourceStatus::Active)
            })?;
            retry_cache_on_busy(&self.gate, || cache.set_last_scanned(name, now_unix()))?;
        }

        if let Some(tap) = restart_tap {
            self.start_watcher(name.to_string(), source_id, root, restart_rules, tap)?;
            // The source was announced as added when it was registered; its
            // rows have only now been completed, so say so once.
            self.send_source_changed(name, Vec::new(), Vec::new());
        }

        Ok(stats)
    }

    /// What `block.ensure_id` needs to know about the file `rel_path` of
    /// `source`, from a fresh cache connection (it never takes the shared
    /// `self.cache` lock): the source's root and state, and the cached
    /// `units` row, if there is one. `Ok(None)` when no such source is
    /// registered.
    pub fn cached_unit(
        &self,
        source: &str,
        rel_path: &str,
    ) -> Result<Option<CachedUnit>, RegistryError> {
        let cache = Cache::open_read_only(&self.cache_path)?;
        let Some(row) = cache.get_source(source)? else {
            return Ok(None);
        };
        if row.is_remote() {
            // Nothing is written into a remote file (F2): no id to ensure.
            return Ok(None);
        }
        let unit = cache.get_unit_by_rel_path(row.id, rel_path)?;
        Ok(Some(CachedUnit {
            source_id: row.id,
            root: PathBuf::from(row.path),
            status: row.status,
            permission_denied: self.is_permission_denied(source),
            unit,
        }))
    }

    /// Re-indexes the one file `abs_path` of `source` now, in one
    /// transaction (the same path the watcher's debounced batch takes), so
    /// the cache describes the file as it is on disk before the caller
    /// returns. Announces the change on the event stream, exactly as a
    /// watcher batch would, so the graph refresh and the `graph:changed`
    /// push still happen even though the caller discards the watcher's own
    /// event for this write.
    pub fn reindex_file(&self, source: &str, abs_path: &Path) -> Result<(), RegistryError> {
        let changed_paths = self.reindex_quietly(source, abs_path)?;
        if !changed_paths.is_empty() {
            self.send_source_changed(source, changed_paths, Vec::new());
        }
        Ok(())
    }

    /// [`SourceRegistry::reindex_file`] without the event: the paths
    /// that were upserted or deleted, for a caller that announces them
    /// itself.
    fn reindex_quietly(
        &self,
        source: &str,
        abs_path: &Path,
    ) -> Result<Vec<PathBuf>, RegistryError> {
        self.reindex_paths(source, &[abs_path.to_path_buf()])
    }

    /// Indexes again the files a promote or an unpromote of a remote source
    /// rewrote on disk: the notes of local sources that linked into the
    /// folder. The watcher drops the event of a write the fix engine made
    /// (it is Tephra's own), so without this their rows keep the old link
    /// spelling and the next fix does not find them. A file of a remote
    /// source is never written here (its links go out as a commit or an
    /// upload), so one is left to its poller.
    pub(crate) fn reindex_written_files(&self, written: &[crate::fixes::WrittenFile], what: &str) {
        for file in written {
            let remote = {
                let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                cache.remote_source(&file.source).ok().flatten().is_some()
            };
            if remote {
                continue;
            }
            if let Err(e) = self.reindex_with_retries(&file.source, &file.path) {
                tracing::warn!(source = %file.source, path = %file.path.display(), error = %e, "could not index a file the {what} rewrote");
            }
        }
    }

    /// [`SourceRegistry::reindex_quietly`], tried again a few times when
    /// it fails (a database held busy beyond SQLite's own timeout), so a
    /// file the fix rewrote is not left stale for one passing error.
    fn reindex_with_retries(
        &self,
        source: &str,
        abs_path: &Path,
    ) -> Result<Vec<PathBuf>, RegistryError> {
        let mut tries = 0;
        loop {
            match self.reindex_quietly(source, abs_path) {
                // The source is gone: no retry brings it back.
                Err(e @ RegistryError::NotFound(_)) => return Err(e),
                Err(_) if tries < ANNOUNCE_REINDEX_RETRIES => {
                    tries += 1;
                    std::thread::sleep(CACHE_BUSY_RETRY_BACKOFF);
                }
                other => return other,
            }
        }
    }

    /// [`SourceRegistry::reindex_with_retries`] for many files of one
    /// source in one batch.
    fn reindex_batch_with_retries(
        &self,
        source: &str,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>, RegistryError> {
        let mut tries = 0;
        loop {
            match self.reindex_paths(source, paths) {
                Err(e @ RegistryError::NotFound(_)) => return Err(e),
                Err(_) if tries < ANNOUNCE_REINDEX_RETRIES => {
                    tries += 1;
                    std::thread::sleep(CACHE_BUSY_RETRY_BACKOFF);
                }
                other => return other,
            }
        }
    }

    /// Brings the cache up to date with `paths` of `source` (files or
    /// folders, still there or gone) in one batch, as a watcher batch
    /// does, and announces nothing: the paths upserted or deleted, for a
    /// caller that announces them itself. What `link.rename_event` uses
    /// so the graph it fixes from already shows the rename.
    pub fn reindex_paths(
        &self,
        source: &str,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>, RegistryError> {
        let cache = Cache::open(&self.cache_path)?;
        let row = cache
            .get_source(source)?
            .ok_or_else(|| RegistryError::NotFound(source.to_string()))?;
        let root = PathBuf::from(&row.path);
        let ignore_rules = self.load_rules(source, &root)?;
        let changed: HashSet<PathBuf> = paths.iter().cloned().collect();
        Ok(scan::apply_change_batch(&cache, row.id, &root, &changed, &ignore_rules)?.changed_paths)
    }

    /// Drops the cached rows of the files at `rels` (source-relative,
    /// exactly as spelled) and of everything below them. For a name the
    /// disk no longer has but still answers to: on a case-insensitive
    /// disk `Plan.md` stats fine after a rename to `plan.md`, so
    /// [`SourceRegistry::reindex_paths`] would index the old spelling
    /// again instead of removing it.
    pub fn forget_spellings(&self, source: &str, rels: &[String]) -> Result<(), RegistryError> {
        let cache = Cache::open(&self.cache_path)?;
        let row = cache
            .get_source(source)?
            .ok_or_else(|| RegistryError::NotFound(source.to_string()))?;
        for rel in rels {
            if let Some(unit) = cache.get_unit_by_rel_path(row.id, rel)? {
                cache.delete_unit(unit.id)?;
            }
            cache.delete_units_under_prefix(row.id, rel)?;
        }
        Ok(())
    }
}

/// The fix engine's announcements (G17): every file it rewrote is indexed
/// again here (its watcher event is dropped as Tephra's own, so nothing
/// else would), then ONE event goes out for a batch with entries,
/// carrying every file and every entry whatever source it is in. A batch
/// with files and no entries makes one event per source.
impl crate::fixes::FixSink for SourceRegistry {
    fn announce(&self, announcement: crate::fixes::FixAnnouncement) {
        use std::collections::BTreeMap;
        let mut by_source: BTreeMap<String, (Vec<PathBuf>, Vec<crate::fixes::FixNotice>)> =
            BTreeMap::new();
        // One batch per source, as a watcher batch does: opening the
        // database, reading the ignore rules and the transaction are paid
        // once, not once per file (500 linking files made that most of a
        // second). A batch that fails (after its retries) is tried file by
        // file, so one file's failure is not every file's.
        let mut written: BTreeMap<&str, Vec<&Path>> = BTreeMap::new();
        for file in &announcement.written {
            written
                .entry(file.source.as_str())
                .or_default()
                .push(file.path.as_path());
        }
        for (source, files) in written {
            let owned: Vec<PathBuf> = files.iter().map(|p| p.to_path_buf()).collect();
            let slot = by_source.entry(source.to_string()).or_default();
            match self.reindex_batch_with_retries(source, &owned) {
                Ok(paths) => {
                    for p in paths {
                        if !slot.0.contains(&p) {
                            slot.0.push(p);
                        }
                    }
                    continue;
                }
                Err(e) => {
                    tracing::debug!(%source, error = %e, files = owned.len(), "the batch index of a fix's files failed; indexing them one by one");
                }
            }
            for file in files {
                match self.reindex_with_retries(source, file) {
                    Ok(paths) => {
                        for p in paths {
                            if !slot.0.contains(&p) {
                                slot.0.push(p);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(%source, path = %file.display(), error = %e, "could not index a file the fix rewrote");
                        // The watcher would drop this file's event as Tephra's own
                        // and the row would stay stale until the file
                        // changed again: take the record back, so the event
                        // is handled like any other change.
                        crate::dup_ids::forget_self_write(file);
                        // Still named: the file did change on disk.
                        if !slot.0.iter().any(|p| p == file) {
                            slot.0.push(file.to_path_buf());
                        }
                    }
                }
            }
        }
        // Files the caller indexed itself: named in the push, and not
        // indexed a second time. One the fix also wrote was handled above.
        for file in &announcement.indexed {
            if announcement.written.contains(file) {
                continue;
            }
            let slot = by_source.entry(file.source.clone()).or_default();
            if !slot.0.contains(&file.path) {
                slot.0.push(file.path.clone());
            }
        }
        // A moved clone row changes names with no file to name.
        for source in announcement.clones_moved {
            by_source.entry(source).or_default();
        }
        let primary = announcement.notices.first().map(|n| n.source.clone());
        for notice in announcement.notices {
            by_source
                .entry(notice.source.clone())
                .or_default()
                .1
                .push(notice);
        }
        // A fix with entries is ONE push, even when it wrote files in two
        // sources (a move across sources, G17 "one notification per fix
        // batch"): `source` is the first entry's source (the entry's own),
        // `paths` are every file written, in any source, as absolute
        // paths, and `fixes` every entry. A second event for the other
        // source would carry no `fixes`, so the forwarder would take it
        // for a watcher batch, run the pending-fix retry for it, and the
        // client would be told twice about one fix.
        if let Some(first) = primary {
            let mut paths: Vec<PathBuf> = Vec::new();
            let mut fixes: Vec<crate::fixes::FixNotice> = Vec::new();
            for (_, (p, f)) in by_source {
                for path in p {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
                fixes.extend(f);
            }
            self.send_source_changed(&first, paths, fixes);
            return;
        }
        for (source, (paths, fixes)) in by_source {
            self.send_source_changed(&source, paths, fixes);
        }
    }
}

/// [`SourceRegistry::cached_unit`]'s answer.
#[derive(Debug, Clone)]
pub struct CachedUnit {
    pub source_id: i64,
    /// The source's canonical root, as stored.
    pub root: PathBuf,
    /// The stored status (`active`, `stale` or `offline`).
    pub status: SourceStatus,
    /// The runtime overlay: the OS won't let `tephrad` list the root.
    pub permission_denied: bool,
    /// The cached row for the file; `None` for a path that is no file of
    /// this source (or was never indexed).
    pub unit: Option<tephra_cache::UnitRow>,
}

impl SourceRegistry {
    /// Refuses (`remote_source`) an action a remote source does not take
    /// yet. `what` completes "a remote source cannot ...".
    fn refuse_if_remote(&self, name: &str, what: &str) -> Result<(), RegistryError> {
        let cache = self.cache.lock().unwrap();
        if cache.get_source(name)?.is_some_and(|row| row.is_remote()) {
            return Err(RegistryError::Remote(
                crate::remote_github::RemoteAddError::Refused {
                    reason: "remote_source",
                    message: format!("\"{name}\" is a remote source and cannot {what}"),
                },
            ));
        }
        Ok(())
    }
}

/// Whether `rel` exists under the source root `root` (a held rename's
/// file, looked at again at the next start).
fn root_exists(root: &str, rel: &str) -> bool {
    Path::new(root).join(rel).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn source(name: &str, root: &str) -> Source {
        Source {
            name: name.to_string(),
            root: PathBuf::from(root),
        }
    }

    // ---- register: path validity --------------------------------------

    fn promote_fixtures() -> Vec<Source> {
        vec![
            source("vault", "/home/dan/Vault"),
            source("tephra", "/home/dan/Developer/Tephra"),
            source("inner", "/home/dan/Developer/Tephra/crates/tephrad/inner"),
        ]
    }

    /// E13: every refusal, with its stable reason, in one table.
    #[test]
    fn validate_promote_refuses_each_case_with_its_reason() {
        let existing = promote_fixtures();
        let cases: &[(&str, &str, PathProbe, &str)] = &[
            // The folder is a registered root: a vault, or a promoted source.
            ("x", "/home/dan/Vault", PathProbe::Ok, "is_a_source_root"),
            (
                "x",
                "/home/dan/Developer/Tephra",
                PathProbe::Ok,
                "is_a_source_root",
            ),
            (
                "x",
                "/home/dan/Developer/Tephra/crates/tephrad/inner",
                PathProbe::Ok,
                "is_a_source_root",
            ),
            // In no source, and above one.
            (
                "x",
                "/home/dan/Documents/Notes",
                PathProbe::Ok,
                "not_inside_a_source",
            ),
            (
                "x",
                "/home/dan/Developer",
                PathProbe::Ok,
                "not_inside_a_source",
            ),
            ("x", "/", PathProbe::Ok, "not_inside_a_source"),
            // A file, or nothing there.
            (
                "x",
                "/home/dan/Vault/a.md",
                PathProbe::NotADirectory,
                "not_a_folder",
            ),
            (
                "x",
                "/home/dan/Vault/gone",
                PathProbe::Missing,
                "not_a_folder",
            ),
            (
                "x",
                "/home/dan/Vault/locked",
                PathProbe::NotReadable,
                "not_readable",
            ),
            // Names.
            ("", "/home/dan/Vault/notes", PathProbe::Ok, "invalid_name"),
            (
                "my notes",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "my/notes",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "@notes",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "a:b",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "a]b",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            ("..", "/home/dan/Vault/notes", PathProbe::Ok, "invalid_name"),
            (
                "tab\there",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "nnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnn",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "invalid_name",
            ),
            (
                "vault",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "name_taken",
            ),
            (
                "VAULT",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "name_taken",
            ),
            (
                "Tephra",
                "/home/dan/Vault/notes",
                PathProbe::Ok,
                "name_taken",
            ),
        ];
        for (name, root, probe, reason) in cases {
            let err = validate_promote(&existing, name, Path::new(root), *probe)
                .expect_err(&format!("{name:?} at {root:?} must be refused"));
            assert_eq!(err.reason(), *reason, "{name:?} at {root:?}: {err}");
        }

        // G17: Google Drive's own folder, checked after the path and
        // before the registered roots and the name.
        let drive = "/home/dan/Vault/Library/CloudStorage/GoogleDrive-x";
        let mut with_drive = promote_fixtures();
        with_drive.push(source("drive", drive));
        let sentence = validate_register(&[], "x", Path::new(drive), PathProbe::Ok)
            .expect_err("register refuses it too")
            .to_string();
        for (name, existing) in [
            ("x", &existing),
            ("vault", &existing),
            ("has space", &existing),
            ("x", &with_drive),
        ] {
            let err = validate_promote(existing, name, Path::new(drive), PathProbe::Ok)
                .expect_err("must be refused");
            assert_eq!(err.reason(), "google_drive_folder", "{name:?}: {err}");
            assert_eq!(err.to_string(), sentence);
        }
        let gone = validate_promote(&existing, "x", Path::new(drive), PathProbe::Missing)
            .expect_err("must be refused");
        assert_eq!(gone.reason(), "not_a_folder");
    }

    // ---- rename (G13, G14) ---------------------------------------------

    fn rename_fixtures() -> Vec<Source> {
        vec![
            source("notes", "/home/dan/Vault"),
            source("tephrad", "/home/dan/Developer/Tephra/crates/tephrad"),
            // Registered before the name rules widened: never re-checked (FR14).
            source("old*name", "/home/dan/Old"),
        ]
    }

    /// G13/G14: every rule on the new name and every reason of
    /// `source.rename`, in one table: `(name, new_name, offline, reason)`.
    #[test]
    fn validate_rename_refuses_each_case_with_its_reason() {
        let existing = rename_fixtures();
        let too_long = "x".repeat(MAX_SOURCE_NAME_CHARS + 1);
        let cases: &[(&str, &str, bool, &str)] = &[
            ("tephrad", "", false, "invalid_name"),
            ("tephrad", " ", false, "invalid_name"),
            ("tephrad", "a b", false, "invalid_name"),
            ("tephrad", "a\tb", false, "invalid_name"),
            ("tephrad", "a/b", false, "invalid_name"),
            ("tephrad", "a\\b", false, "invalid_name"),
            ("tephrad", "@a", false, "invalid_name"),
            ("tephrad", "a:b", false, "invalid_name"),
            ("tephrad", "a*b", false, "invalid_name"),
            ("tephrad", "a#b", false, "invalid_name"),
            ("tephrad", "a^b", false, "invalid_name"),
            ("tephrad", "a|b", false, "invalid_name"),
            ("tephrad", "a[b]", false, "invalid_name"),
            ("tephrad", ".", false, "invalid_name"),
            ("tephrad", "..", false, "invalid_name"),
            ("tephrad", too_long.as_str(), false, "invalid_name"),
            // Taken: exactly, and without regard to case (FR14).
            ("tephrad", "notes", false, "name_taken"),
            ("tephrad", "Notes", false, "name_taken"),
            ("tephrad", "NOTES", false, "name_taken"),
            ("tephrad", "OLD*NAME", false, "invalid_name"),
            // The source to rename does not exist (the case counts).
            ("ghost", "daemon", false, "unknown_source"),
            ("Tephrad", "daemon", false, "unknown_source"),
            ("", "daemon", false, "unknown_source"),
            // Offline: its files cannot be reached.
            ("tephrad", "daemon", true, "source_offline"),
        ];
        for (name, new_name, offline, reason) in cases {
            let err = validate_rename(&existing, *offline, name, new_name)
                .expect_err(&format!("{name:?} -> {new_name:?} must be refused"));
            assert_eq!(err.reason(), *reason, "{name:?} -> {new_name:?}: {err}");
            assert!(!err.to_string().is_empty());
        }
    }

    /// The order of the checks: the source must exist before the name is
    /// looked at, and the name before the source's state.
    #[test]
    fn validate_rename_checks_in_a_fixed_order() {
        let existing = rename_fixtures();
        // Unknown source beats a bad name.
        assert_eq!(
            validate_rename(&existing, false, "ghost", "a/b")
                .unwrap_err()
                .reason(),
            "unknown_source"
        );
        // A bad name beats an offline source.
        assert_eq!(
            validate_rename(&existing, true, "tephrad", "a/b")
                .unwrap_err()
                .reason(),
            "invalid_name"
        );
        // A taken name beats an offline source.
        assert_eq!(
            validate_rename(&existing, true, "tephrad", "notes")
                .unwrap_err()
                .reason(),
            "name_taken"
        );
    }

    /// G13: valid names, the same name as a no-op (even for a name that
    /// would not pass the rules today, FR14), and a case-only change of the
    /// source's own name, which is a rename and not a clash with itself.
    #[test]
    fn validate_rename_accepts_good_names_and_treats_the_same_name_as_a_no_op() {
        let existing = rename_fixtures();
        for good in [
            "daemon",
            "démon☃",
            "d-1_x.y",
            "a",
            &"x".repeat(MAX_SOURCE_NAME_CHARS),
        ] {
            assert_eq!(
                validate_rename(&existing, false, "tephrad", good),
                Ok(RenameCheck::Rename),
                "{good:?}"
            );
        }
        assert_eq!(
            validate_rename(&existing, false, "tephrad", "tephrad"),
            Ok(RenameCheck::Unchanged)
        );
        // Whatever the rules say about the name, the same name is a no-op,
        // and an offline source still answers it without a refusal.
        assert_eq!(
            validate_rename(&existing, false, "old*name", "old*name"),
            Ok(RenameCheck::Unchanged)
        );
        assert_eq!(
            validate_rename(&existing, true, "tephrad", "tephrad"),
            Ok(RenameCheck::Unchanged)
        );
        assert_eq!(
            validate_rename(&existing, false, "tephrad", "Tephrad"),
            Ok(RenameCheck::Rename)
        );
        // The name rules apply to the new name only: a source with a legacy
        // name can be renamed to a good one.
        assert_eq!(
            validate_rename(&existing, false, "old*name", "fresh"),
            Ok(RenameCheck::Rename)
        );
    }

    /// G14: the register reasons, including `nested_source` for a root
    /// inside or above a registered one (F10).
    #[test]
    fn register_refusals_carry_their_stable_reason() {
        let existing = vec![source("vault", "/home/dan/Vault")];
        let reason = |name: &str, root: &str, probe: PathProbe| {
            validate_register(&existing, name, Path::new(root), probe)
                .expect_err("must be refused")
                .reason()
        };
        assert_eq!(
            reason("x", "/home/dan/Vault", PathProbe::Ok),
            "is_a_source_root"
        );
        assert_eq!(
            reason("x", "/home/dan/Vault/inner", PathProbe::Ok),
            "nested_source"
        );
        assert_eq!(reason("x", "/home/dan", PathProbe::Ok), "nested_source");
        assert_eq!(
            reason("vault", "/home/dan/Other", PathProbe::Ok),
            "name_taken"
        );
        assert_eq!(
            reason("x", "/home/dan/Nope", PathProbe::Missing),
            "not_a_folder"
        );
        assert_eq!(
            reason("x", "/home/dan/f.txt", PathProbe::NotADirectory),
            "not_a_folder"
        );
        let drive = "/home/dan/Library/CloudStorage/GoogleDrive-x";
        assert_eq!(reason("x", drive, PathProbe::Ok), "google_drive_folder");
        // G17: after the path check, before the name and nesting checks.
        assert_eq!(reason("x", drive, PathProbe::Missing), "not_a_folder");
        assert_eq!(reason("vault", drive, PathProbe::Ok), "google_drive_folder");
        for root in [
            "/home/dan/Vault/Library/CloudStorage/GoogleDrive-x",
            "/home/dan/Library/CloudStorage/GoogleDrive-x/My Drive/Notes",
        ] {
            assert_eq!(reason("x", root, PathProbe::Ok), "google_drive_folder");
        }
        let registered = vec![source("drive", drive)];
        let err = validate_register(&registered, "x", Path::new(drive), PathProbe::Ok)
            .expect_err("must be refused");
        assert_eq!(err.reason(), "google_drive_folder");
        assert!(
            err.to_string()
                .contains("tephractl source add drive <name> <folder>"),
            "{err}"
        );
    }

    #[test]
    fn validate_promote_allows_any_depth_and_names_the_source_that_gives_the_folder_up() {
        let existing = promote_fixtures();
        let ok = |name: &str, root: &str| {
            validate_promote(&existing, name, Path::new(root), PathProbe::Ok)
        };
        // A folder in a vault, at any depth, and a source's own top folder.
        assert_eq!(ok("notes", "/home/dan/Vault/Notes").unwrap(), "vault");
        assert_eq!(ok("deep", "/home/dan/Vault/a/b/c/d").unwrap(), "vault");
        assert_eq!(
            ok("tephrad", "/home/dan/Developer/Tephra/crates/tephrad").unwrap(),
            "tephra"
        );
        // A multi-byte folder name, and a name that is not ASCII.
        assert_eq!(ok("café", "/home/dan/Vault/café notes").unwrap(), "vault");
        // E14: a folder that holds a promoted source is allowed; the inner
        // source stays its own.
        assert_eq!(
            ok("outer", "/home/dan/Developer/Tephra/crates").unwrap(),
            "tephra"
        );
        // A folder inside the promoted source belongs to that source.
        assert_eq!(
            ok("sub", "/home/dan/Developer/Tephra/crates/tephrad/inner/src").unwrap(),
            "inner"
        );
        // A sibling whose name only starts like a root is not inside it.
        assert_eq!(
            validate_promote(
                &existing,
                "x",
                Path::new("/home/dan/Vault2/notes"),
                PathProbe::Ok
            )
            .unwrap_err()
            .reason(),
            "not_inside_a_source"
        );
    }

    #[test]
    fn a_refused_promote_carries_its_reason_and_a_plain_message() {
        let existing = promote_fixtures();
        let err = validate_promote(&existing, "x", Path::new("/home/dan/Vault"), PathProbe::Ok)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/home/dan/Vault is already the root of the source \"vault\""
        );
        let err = validate_promote(
            &existing,
            "VAULT",
            Path::new("/home/dan/Vault/n"),
            PathProbe::Ok,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the name \"VAULT\" is taken by the source \"vault\""
        );
    }

    /// F10: `register` is untouched by promoted sources: a root nested in,
    /// or above, an existing one is still refused, whatever else exists.
    #[test]
    fn register_still_refuses_nested_and_ancestor_roots_when_promoted_roots_exist() {
        let existing = promote_fixtures();
        let nested = validate_register(
            &existing,
            "n",
            Path::new("/home/dan/Developer/Tephra/docs"),
            PathProbe::Ok,
        )
        .unwrap_err();
        assert!(matches!(
            nested,
            RegisterError::Conflict {
                reason: ConflictReason::NestedInsideExisting,
                ..
            }
        ));
        let above = validate_register(
            &existing,
            "a",
            Path::new("/home/dan/Developer"),
            PathProbe::Ok,
        )
        .unwrap_err();
        assert!(matches!(
            above,
            RegisterError::Conflict {
                reason: ConflictReason::ExistingIsNestedInside,
                ..
            }
        ));
    }

    #[test]
    fn register_rejects_a_missing_path() {
        let existing: Vec<Source> = vec![];
        let result = validate_register(
            &existing,
            "notes",
            Path::new("/no/such/path"),
            PathProbe::Missing,
        );
        assert_eq!(
            result,
            Err(RegisterError::InvalidPath {
                path: PathBuf::from("/no/such/path"),
                reason: PathProbe::Missing,
            })
        );
    }

    #[test]
    fn register_rejects_a_path_that_is_not_a_directory() {
        let existing: Vec<Source> = vec![];
        let result = validate_register(
            &existing,
            "notes",
            Path::new("/some/file.txt"),
            PathProbe::NotADirectory,
        );
        assert!(matches!(
            result,
            Err(RegisterError::InvalidPath {
                reason: PathProbe::NotADirectory,
                ..
            })
        ));
    }

    #[test]
    fn register_rejects_an_unreadable_path() {
        let existing: Vec<Source> = vec![];
        let result = validate_register(
            &existing,
            "notes",
            Path::new("/no/permission"),
            PathProbe::NotReadable,
        );
        assert!(matches!(
            result,
            Err(RegisterError::InvalidPath {
                reason: PathProbe::NotReadable,
                ..
            })
        ));
    }

    #[test]
    fn register_accepts_a_valid_path_with_no_conflicts() {
        let existing = vec![source("other", "/unrelated/root")];
        let result =
            validate_register(&existing, "notes", Path::new("/vault/notes"), PathProbe::Ok);
        assert_eq!(result, Ok(()));
    }

    // ---- register: name/path conflicts --------------------------------

    #[test]
    fn register_rejects_a_duplicate_name() {
        let existing = vec![source("notes", "/vault/notes")];
        let result =
            validate_register(&existing, "notes", Path::new("/vault/other"), PathProbe::Ok);
        assert_eq!(
            result,
            Err(RegisterError::DuplicateName("notes".to_string()))
        );
    }

    #[test]
    fn register_rejects_a_duplicate_name_without_regard_to_case() {
        let existing = vec![source("big", "/vault/big")];
        for candidate in ["BIG", "Big", "bIg"] {
            let result = validate_register(
                &existing,
                candidate,
                Path::new("/vault/other"),
                PathProbe::Ok,
            );
            assert_eq!(
                result,
                Err(RegisterError::DuplicateName(candidate.to_string())),
                "{candidate}"
            );
        }
        // A different name that merely shares a prefix is still fine.
        assert_eq!(
            validate_register(
                &existing,
                "bigger",
                Path::new("/vault/other"),
                PathProbe::Ok
            ),
            Ok(())
        );
    }

    #[test]
    fn register_rejects_an_exact_duplicate_root() {
        let existing = vec![source("notes", "/vault/notes")];
        let result = validate_register(
            &existing,
            "notes2",
            Path::new("/vault/notes"),
            PathProbe::Ok,
        );
        assert_eq!(
            result,
            Err(RegisterError::Conflict {
                with: "notes".to_string(),
                reason: ConflictReason::SameRoot,
            })
        );
    }

    #[test]
    fn register_rejects_a_root_nested_inside_an_existing_source() {
        let existing = vec![source("notes", "/vault/notes")];
        let result = validate_register(
            &existing,
            "subnotes",
            Path::new("/vault/notes/sub"),
            PathProbe::Ok,
        );
        assert_eq!(
            result,
            Err(RegisterError::Conflict {
                with: "notes".to_string(),
                reason: ConflictReason::NestedInsideExisting,
            })
        );
    }

    #[test]
    fn register_rejects_a_root_that_is_an_ancestor_of_an_existing_source() {
        let existing = vec![source("subnotes", "/vault/notes/sub")];
        let result =
            validate_register(&existing, "notes", Path::new("/vault/notes"), PathProbe::Ok);
        assert_eq!(
            result,
            Err(RegisterError::Conflict {
                with: "subnotes".to_string(),
                reason: ConflictReason::ExistingIsNestedInside,
            })
        );
    }

    #[test]
    fn register_allows_sibling_directories_with_similar_names() {
        // "/vault/notes" vs "/vault/notes2": a naive string-prefix
        // check would falsely treat these as nested; `Path::starts_with`
        // is component-aware and must not.
        let existing = vec![source("notes", "/vault/notes")];
        let result = validate_register(
            &existing,
            "notes2",
            Path::new("/vault/notes2"),
            PathProbe::Ok,
        );
        assert_eq!(result, Ok(()));
    }

    // ---- E13: the Full Disk Access line on a privacy-blocked path -----

    #[test]
    fn register_error_for_a_privacy_blocked_path_carries_the_full_disk_access_line() {
        let existing: Vec<Source> = vec![];
        let err = validate_register(
            &existing,
            "notes",
            Path::new("/Users/dan/Documents/Notes"),
            PathProbe::NotReadablePrivacy,
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("NotReadable"), "{message}");
        assert!(
            message.contains(&crate::access::fix_line("/Users/dan/Documents/Notes")),
            "{message}"
        );
    }

    #[test]
    fn register_error_for_other_unreadable_paths_keeps_the_plain_message() {
        let existing: Vec<Source> = vec![];
        let err = validate_register(
            &existing,
            "notes",
            Path::new("/no/permission"),
            PathProbe::NotReadable,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "path \"/no/permission\" is invalid: NotReadable"
        );
    }

    #[test]
    fn only_the_two_unreadable_probes_count_as_permission_denied() {
        assert!(PathProbe::NotReadable.is_permission_denied());
        assert!(PathProbe::NotReadablePrivacy.is_permission_denied());
        assert!(!PathProbe::Ok.is_permission_denied());
        assert!(!PathProbe::Missing.is_permission_denied());
        assert!(!PathProbe::NotADirectory.is_permission_denied());
    }

    // ---- state transitions (reusing tephra-cache's validated edges) ---

    #[test]
    fn rescan_transition_sequence_is_active_to_stale_to_active() {
        use tephra_cache::validate_transition;
        assert_eq!(
            validate_transition(SourceStatus::Active, SourceStatus::Stale),
            Ok(())
        );
        assert_eq!(
            validate_transition(SourceStatus::Stale, SourceStatus::Active),
            Ok(())
        );
    }

    #[test]
    fn offline_remount_sequence_is_offline_to_stale_to_active_never_direct() {
        use tephra_cache::validate_transition;
        assert_eq!(
            validate_transition(SourceStatus::Offline, SourceStatus::Stale),
            Ok(())
        );
        assert!(validate_transition(SourceStatus::Offline, SourceStatus::Active).is_err());
    }

    #[test]
    fn a_running_source_going_missing_transitions_to_offline_from_either_state() {
        use tephra_cache::validate_transition;
        assert_eq!(
            validate_transition(SourceStatus::Active, SourceStatus::Offline),
            Ok(())
        );
        assert_eq!(
            validate_transition(SourceStatus::Stale, SourceStatus::Offline),
            Ok(())
        );
    }

    #[test]
    fn unregister_then_register_the_same_name_again_is_allowed() {
        // Once a name is removed from the in-memory existing-sources
        // view, registering it again must validate clean.
        let mut existing = vec![source("notes", "/vault/notes")];
        existing.retain(|s| s.name != "notes");
        let result =
            validate_register(&existing, "notes", Path::new("/vault/notes"), PathProbe::Ok);
        assert_eq!(result, Ok(()));
    }

    // ---- R1: duplicate/nested-root rejection survives non-canonical
    // spellings of an already-registered root -------------------------

    #[test]
    fn register_rejects_a_symlink_to_an_already_registered_root() {
        let dir = tempfile::tempdir().unwrap();
        let real_root = dir.path().join("real");
        std::fs::create_dir(&real_root).unwrap();
        let canonical_real_root = real_root.canonicalize().unwrap();

        let existing = vec![source("notes", canonical_real_root.to_str().unwrap())];

        let symlink_path = dir.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_root, &symlink_path).unwrap();
        #[cfg(not(unix))]
        std::os::windows::fs::symlink_dir(&real_root, &symlink_path).unwrap();

        // The caller canonicalizes the candidate the same way
        // `SourceRegistry::register` does before calling
        // `validate_register` (R1): a symlink to an already-registered
        // root canonicalizes to the identical path and so must be
        // rejected as a duplicate, not accepted as a distinct root.
        let canonical_candidate = symlink_path.canonicalize().unwrap();
        let result = validate_register(&existing, "alias", &canonical_candidate, PathProbe::Ok);
        assert_eq!(
            result,
            Err(RegisterError::Conflict {
                with: "notes".to_string(),
                reason: ConflictReason::SameRoot,
            })
        );
    }

    #[test]
    fn canonicalizing_before_validation_collapses_differently_spelled_duplicate_roots() {
        // Simulates macOS's `/var` -> `/private/var` symlink: a
        // non-canonical candidate spelling of an already-registered
        // canonical root must be caught once canonicalized, the way
        // `SourceRegistry::register` canonicalizes before validating.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir(&root).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let existing = vec![source("notes", canonical_root.to_str().unwrap())];

        // A non-canonical spelling that still resolves to the exact
        // same directory (e.g. a trailing "." component).
        let non_canonical_candidate = root.join(".");
        let canonicalized_candidate = non_canonical_candidate.canonicalize().unwrap();
        assert_eq!(canonicalized_candidate, canonical_root);

        let result = validate_register(&existing, "dup", &canonicalized_candidate, PathProbe::Ok);
        assert_eq!(
            result,
            Err(RegisterError::Conflict {
                with: "notes".to_string(),
                reason: ConflictReason::SameRoot,
            })
        );
    }

    // ---- retry_cache_on_busy (R16) -------------------------------------

    /// A `SQLITE_BUSY` [`CacheError`], the exact shape
    /// `retry_cache_on_busy` and `is_cache_busy` classify as
    /// retryable — built without any real database or lock
    /// contention, so these tests are fast and deterministic (unlike
    /// `tests/register_busy_retry.rs`'s real-lock integration test,
    /// which proves the same helper is actually wired into
    /// `register()`'s call site against a genuine busy connection).
    fn busy_error() -> CacheError {
        CacheError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_string()),
        ))
    }

    #[test]
    fn retry_cache_on_busy_succeeds_once_the_operation_stops_failing() {
        let gate = WriterGate::new();
        let mut calls = 0u32;
        let result: Result<&str, CacheError> = retry_cache_on_busy(&gate, || {
            calls += 1;
            if calls < 4 {
                Err(busy_error())
            } else {
                Ok("done")
            }
        });
        assert!(matches!(result, Ok("done")));
        assert_eq!(
            calls, 4,
            "must retry exactly as many times as needed, no more"
        );
    }

    #[test]
    fn retry_cache_on_busy_gives_up_after_the_retry_budget_is_exhausted() {
        let gate = WriterGate::new();
        let mut calls = 0u32;
        let result: Result<(), CacheError> = retry_cache_on_busy(&gate, || {
            calls += 1;
            Err(busy_error())
        });
        assert!(
            matches!(result, Err(e) if is_cache_busy(&e)),
            "must surface the busy error once retries run out, not hang forever"
        );
        assert_eq!(
            calls,
            MAX_CACHE_BUSY_RETRIES + 1,
            "one initial attempt plus exactly MAX_CACHE_BUSY_RETRIES retries"
        );
    }

    #[test]
    fn retry_cache_on_busy_does_not_retry_a_non_busy_error() {
        let gate = WriterGate::new();
        let mut calls = 0u32;
        let result: Result<(), CacheError> = retry_cache_on_busy(&gate, || {
            calls += 1;
            Err(CacheError::DuplicateSource("notes".to_string()))
        });
        assert!(matches!(result, Err(CacheError::DuplicateSource(n)) if n == "notes"));
        assert_eq!(
            calls, 1,
            "a non-busy error must be returned immediately on the first attempt"
        );
    }

    // ---- start_all: behind the writer gate ---------------------------

    /// G5: the catch-up's write is one of the gate's writes, so an RPC
    /// write that is already holding the gate is not overtaken: the
    /// catch-up waits for it, then goes ahead.
    #[test]
    fn start_all_writes_behind_the_writer_gate() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.md"), "# A\n").unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("cache.db");
        {
            let registry = SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap();
            registry.register_and_wait("notes", root.path()).unwrap();
        }
        std::fs::write(root.path().join("a.md"), "# A\n\nedited while down\n").unwrap();
        let registry = Arc::new(SourceRegistry::new(Cache::open(&cache_path).unwrap()).unwrap());

        let gate = writer_gate::for_path(&cache_path);
        let held = gate.acquire();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let (registry, done) = (registry.clone(), done.clone());
            std::thread::spawn(move || {
                let outcomes = registry.start_all(|| false);
                done.store(true, std::sync::atomic::Ordering::SeqCst);
                outcomes
            })
        };

        // A bounded negative wait: the catch-up must still be waiting.
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "the catch-up wrote while another writer held the gate"
        );
        drop(held);
        let outcomes = thread.join().unwrap();
        assert!(
            matches!(outcomes[0].1, BootOutcome::CaughtUp { paths: 1 }),
            "{outcomes:?}"
        );
        registry.unregister("notes").unwrap();
    }

    // ---- the source-list push (G16, FR12) -----------------------------

    fn change_kinds() -> Vec<(SourceChange, serde_json::Value)> {
        use serde_json::json;
        vec![
            (
                SourceChange::new(SourceChangeKind::Added, "notes"),
                json!({"kind": "added", "name": "notes"}),
            ),
            (
                SourceChange::new(SourceChangeKind::Removed, "notes"),
                json!({"kind": "removed", "name": "notes"}),
            ),
            (
                SourceChange::renamed("notes", "journal"),
                json!({"kind": "renamed", "name": "journal", "old_name": "notes"}),
            ),
            (
                SourceChange::new(SourceChangeKind::Promoted, "docs"),
                json!({"kind": "promoted", "name": "docs"}),
            ),
            (
                SourceChange::new(SourceChangeKind::Unpromoted, "docs"),
                json!({"kind": "unpromoted", "name": "docs"}),
            ),
        ]
    }

    #[test]
    fn every_kind_builds_exact_json_and_only_a_rename_has_old_name() {
        for (change, want) in change_kinds() {
            assert_eq!(change.to_json(), want, "{change:?}");
        }
    }

    #[test]
    fn every_kind_builds_one_graph_changed_payload_keeping_source_and_empty_paths() {
        use serde_json::json;
        for (change, want) in change_kinds() {
            let name = change.name.clone();
            let payload = crate::forward::payload(&DaemonEvent::SourceListChanged {
                changes: vec![change],
                fixes: Vec::new(),
            });
            assert_eq!(
                payload,
                json!({"source": name, "paths": [], "sources_changed": [want]}),
            );
        }
        // Several changes in one push keep their order.
        let payload = crate::forward::payload(&DaemonEvent::SourceListChanged {
            changes: change_kinds().into_iter().map(|(c, _)| c).collect(),
            fixes: Vec::new(),
        });
        assert_eq!(payload["sources_changed"].as_array().unwrap().len(), 5);
        assert_eq!(payload["sources_changed"][2]["old_name"], "notes");
    }

    fn registry_in(dir: &Path) -> SourceRegistry {
        SourceRegistry::new(Cache::open(dir.join("cache.db")).unwrap()).unwrap()
    }

    fn source_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            std::fs::write(dir.path().join(rel), text).unwrap();
        }
        dir
    }

    /// Every source-list event waiting on `rx`.
    fn list_events(
        rx: &mut tokio::sync::broadcast::Receiver<DaemonEvent>,
    ) -> Vec<Vec<SourceChange>> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let DaemonEvent::SourceListChanged { changes, .. } = event {
                out.push(changes);
            }
        }
        out
    }

    /// A `register` of the promote's name can land between the promote's
    /// validation and its transaction (`register` does not take the
    /// promote lock). The transaction then fails with a duplicate, and
    /// the failure path must not "finish" the promote against that other
    /// source: no scan of the folder into it, no new watcher, no push.
    #[test]
    fn a_failed_promote_leaves_an_unrelated_source_of_the_same_name_alone() {
        use crate::fixes::{FixEngine, PromoteSpec};
        use crate::refactor::fix_write::{FixWriter, ThreadSleeper};
        use crate::refactor::RealFs;

        let cache_dir = tempfile::tempdir().unwrap();
        let parent_dir = source_dir(&[("top.md", "# Top\n")]);
        std::fs::create_dir(parent_dir.path().join("proj")).unwrap();
        std::fs::write(parent_dir.path().join("proj/A.md"), "# A\n").unwrap();
        let other_dir = source_dir(&[("own.md", "# Own\n")]);

        let registry = registry_in(cache_dir.path());
        registry
            .register_and_wait("notes", parent_dir.path())
            .unwrap();
        // The unrelated source that took the name first.
        registry
            .register_and_wait("proj", other_dir.path())
            .unwrap();
        let mut rx = registry.subscribe();

        let writer = Arc::new(FixWriter::with_parts(
            Arc::new(Mutex::new(())),
            Arc::new(RealFs),
            Arc::new(ThreadSleeper),
        ));
        let engine = FixEngine::new(cache_dir.path().join("cache.db"), writer);
        let spec = PromoteSpec {
            parent: "notes".to_string(),
            name: "proj".to_string(),
            root: parent_dir.path().join("proj").canonicalize().unwrap(),
            folder: "proj".to_string(),
        };
        let parent = registry
            .cache
            .lock()
            .unwrap()
            .get_source("notes")
            .unwrap()
            .unwrap();
        let result = registry.promote_paused(&spec, &parent, &engine);
        assert!(result.is_err(), "the promote did not commit");

        let cache = registry.cache.lock().unwrap();
        let other = cache.get_source("proj").unwrap().unwrap();
        assert_eq!(
            Path::new(&other.path),
            other_dir.path().canonicalize().unwrap(),
            "the other source keeps its own root"
        );
        assert!(
            cache
                .get_unit_by_rel_path(other.id, "A.md")
                .unwrap()
                .is_none(),
            "the parent's folder was not indexed into the other source"
        );
        assert!(cache.promoted_roots().unwrap().is_empty());
        drop(cache);
        assert!(
            list_events(&mut rx).is_empty(),
            "no 'promoted' push for a promote that did not happen"
        );
    }

    #[test]
    fn register_and_unregister_each_send_exactly_one_event_naming_the_source() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n"), ("b.md", "[[a]]\n"), ("c.md", "# C\n")]);
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();

        registry.register_and_wait("notes", src.path()).unwrap();
        assert_eq!(
            list_events(&mut rx),
            vec![vec![SourceChange::new(SourceChangeKind::Added, "notes")]]
        );

        registry.unregister("notes").unwrap();
        assert_eq!(
            list_events(&mut rx),
            vec![vec![SourceChange::new(SourceChangeKind::Removed, "notes")]]
        );
    }

    #[test]
    fn the_event_comes_after_the_scan_and_the_row_so_a_requery_sees_the_change() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();

        registry.register_and_wait("notes", src.path()).unwrap();
        // The event is already waiting when `register` returns, and what
        // it announces is already true: listed, and scanned.
        assert_eq!(list_events(&mut rx).len(), 1);
        let listed = registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(registry.is_watching("notes"));
        let verify = Cache::open(cache_dir.path().join("cache.db")).unwrap();
        assert_eq!(
            verify.units_with_status_for_source("notes").unwrap().len(),
            2
        );

        registry.unregister("notes").unwrap();
        assert_eq!(list_events(&mut rx).len(), 1);
        assert!(registry.list().unwrap().is_empty());
        assert!(!registry.is_watching("notes"));
    }

    #[test]
    fn a_register_that_fails_validation_sends_no_event() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let nested = src.path().join("sub");
        std::fs::create_dir(&nested).unwrap();
        let other = source_dir(&[("o.md", "# O\n")]);
        let a_file = src.path().join("a.md");
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        let mut rx = registry.subscribe();

        // Missing path, not a folder, duplicate name, duplicate root,
        // nested root, ancestor root.
        assert!(registry
            .register_and_wait("x", "/no/such/path/for/tephra")
            .is_err());
        assert!(registry.register_and_wait("x", &a_file).is_err());
        assert!(registry.register_and_wait("notes", other.path()).is_err());
        assert!(registry.register_and_wait("again", src.path()).is_err());
        assert!(registry.register_and_wait("inner", &nested).is_err());
        let parent = src.path().parent().unwrap();
        assert!(registry.register_and_wait("outer", parent).is_err());

        assert!(list_events(&mut rx).is_empty());
        assert_eq!(registry.list().unwrap().len(), 1);
        registry.unregister("notes").unwrap();
    }

    #[test]
    fn a_register_whose_scan_fails_rolls_back_and_sends_no_added_event() {
        let cache_dir = tempfile::tempdir().unwrap();
        // A `.tephraignore` that is a folder cannot be read: the row has
        // been inserted by then, so this takes the rollback path.
        let src = source_dir(&[("a.md", "# A\n")]);
        std::fs::create_dir(src.path().join(".tephraignore")).unwrap();
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();

        assert!(registry.register_and_wait("notes", src.path()).is_err());

        assert!(list_events(&mut rx).is_empty());
        assert!(
            registry.list().unwrap().is_empty(),
            "the row was rolled back"
        );
    }

    #[test]
    fn unregistering_a_name_that_is_not_registered_is_ok_and_sends_nothing() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();

        registry.unregister("ghost").unwrap();
        assert!(list_events(&mut rx).is_empty());

        // Twice on a source that was removed: one event in all.
        registry.register_and_wait("notes", src.path()).unwrap();
        registry.unregister("notes").unwrap();
        registry.unregister("notes").unwrap();
        let events = list_events(&mut rx);
        assert_eq!(events.len(), 2, "one added and one removed: {events:?}");
        assert_eq!(events[1][0].kind, SourceChangeKind::Removed);
    }

    #[test]
    fn the_emitter_accepts_renamed_promoted_and_unpromoted_and_ignores_an_empty_list() {
        let cache_dir = tempfile::tempdir().unwrap();
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();

        registry.announce_sources_changed(Vec::new());
        assert!(list_events(&mut rx).is_empty());

        for (change, _) in change_kinds() {
            registry.announce_sources_changed(vec![change.clone()]);
            assert_eq!(list_events(&mut rx), vec![vec![change]]);
        }
    }

    #[test]
    fn announcing_with_nobody_subscribed_is_dropped_without_error() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        // No `subscribe()` anywhere: register and unregister still succeed.
        registry.register_and_wait("notes", src.path()).unwrap();
        registry.unregister("notes").unwrap();
        // A receiver that joins later hears nothing of what was dropped.
        let mut late = registry.subscribe();
        assert!(list_events(&mut late).is_empty());
    }

    #[test]
    fn a_restart_and_the_catch_up_announce_no_source_as_added() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        {
            let registry = registry_in(cache_dir.path());
            registry.register_and_wait("notes", src.path()).unwrap();
            registry.unregister("notes").unwrap();
            registry.register_and_wait("notes", src.path()).unwrap();
        }
        // The daemon restarts: a new registry over the same cache.
        let registry = registry_in(cache_dir.path());
        let mut rx = registry.subscribe();
        registry.start_all(|| false);
        assert!(list_events(&mut rx).is_empty());
        registry.unregister("notes").unwrap();
    }

    #[test]
    fn a_rescan_and_a_file_change_are_not_list_changes() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        let mut rx = registry.subscribe();

        std::fs::write(src.path().join("new.md"), "# New\n").unwrap();
        registry.rescan("notes").unwrap();

        assert!(list_events(&mut rx).is_empty());
        registry.unregister("notes").unwrap();
    }

    #[test]
    fn a_batch_still_running_when_its_source_is_unregistered_sends_nothing_after_removed() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        // What a batch captured before the unregister: the live flag.
        let live = Arc::clone(&registry.running.lock().unwrap().get("notes").unwrap().live);
        let mut rx = registry.subscribe();
        let stale = || DaemonEvent::SourceChanged {
            source: "notes".into(),
            paths: vec![src.path().join("a.md")],
            fixes: Vec::new(),
        };

        // Before: the batch's event goes out.
        send_if_live(&live, &registry.events_tx, stale());
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonEvent::SourceChanged { .. })
        ));

        registry.unregister("notes").unwrap();
        // After: `removed` is the last event for the name.
        send_if_live(&live, &registry.events_tx, stale());
        let mut seen = Vec::new();
        while let Ok(e) = rx.try_recv() {
            seen.push(e);
        }
        assert_eq!(
            seen,
            vec![DaemonEvent::SourceListChanged {
                changes: vec![SourceChange::new(SourceChangeKind::Removed, "notes")],
                fixes: Vec::new(),
            }]
        );
    }

    /// The senders that do not run on a watcher (catch-up, rescan, a
    /// re-index, the fix sink) go through the same gate as the watcher's
    /// batch: nothing follows `removed` for the name.
    #[test]
    fn the_fix_sink_sends_nothing_for_a_source_that_was_unregistered() {
        use crate::fixes::{FixAnnouncement, FixNotice, FixSink};
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        let notice = || FixNotice {
            kind: "rename".into(),
            source: "notes".into(),
            old: "a.md".into(),
            new: "b.md".into(),
            new_source: None,
            files_changed: 0,
            status: "applied".into(),
            deferred: 0,
        };
        let mut rx = registry.subscribe();

        registry.announce(FixAnnouncement {
            notices: vec![notice()],
            ..Default::default()
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonEvent::SourceChanged { .. })
        ));

        registry.unregister("notes").unwrap();
        while rx.try_recv().is_ok() {}
        registry.announce(FixAnnouncement {
            notices: vec![notice()],
            ..Default::default()
        });
        assert!(rx.try_recv().is_err(), "a push for a source that is gone");
    }

    /// T68: `mark_offline` (called by `start_all` for a missing root) goes
    /// through the live gate too. A source whose live flag is already
    /// cleared by `unregister` (its row not yet deleted) gets no push; a
    /// live one gets exactly one.
    #[test]
    fn mark_offline_sends_nothing_for_a_source_being_unregistered() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[("a.md", "# A\n")]);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        let row = || {
            registry
                .cache
                .lock()
                .unwrap()
                .get_source("notes")
                .unwrap()
                .unwrap()
        };
        let mut rx = registry.subscribe();
        while rx.try_recv().is_ok() {}

        // Live: the status moves and one SourceChanged goes out.
        registry.mark_offline(&row());
        assert_eq!(row().status, SourceStatus::Offline);
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonEvent::SourceChanged { .. })
        ));
        assert!(rx.try_recv().is_err());

        // Back to active, then `unregister` has cleared the live flag
        // but not yet deleted the row: the status still moves, no push.
        registry.set_status(&row(), SourceStatus::Active);
        let live = Arc::clone(&registry.running.lock().unwrap().get("notes").unwrap().live);
        *live.lock().unwrap() = false;
        registry.mark_offline(&row());
        assert_eq!(row().status, SourceStatus::Offline);
        assert!(
            rx.try_recv().is_err(),
            "a push for a source being unregistered"
        );
    }

    // ---- PR-3: unregister tombstones, purge, resumed scans ------------

    fn count_rows(cache_dir: &Path, table: &str) -> i64 {
        Cache::open_read_only(cache_dir.join("cache.db"))
            .unwrap()
            .table_row_count(table)
            .unwrap()
    }

    /// G3, F3: `unregister` takes the source out of every reader at once,
    /// sends ONE `removed`, and the purge worker then deletes its rows in
    /// batches of at most the configured limit: 25 units in batches of 10
    /// are three transactions (10, 10, 5), and the loop ends with the
    /// `sources` row gone. The files on disk are never touched.
    #[test]
    fn unregister_hides_the_source_at_once_and_the_purge_deletes_in_bounded_batches() {
        let cache_dir = tempfile::tempdir().unwrap();
        let owned: Vec<(String, String)> = (0..25)
            .map(|i| (format!("n{i}.md"), format!("# N{i}\n\n[[n0]] #t{i}\n")))
            .collect();
        let files: Vec<(&str, &str)> = owned
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let src = source_dir(&files);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("notes", src.path()).unwrap();
        assert_eq!(count_rows(cache_dir.path(), "units"), 25);
        assert!(count_rows(cache_dir.path(), "links") > 0);

        let batches = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&batches);
        registry.set_purge_batch_hook(Some(Arc::new(move |_id, n| {
            seen.lock().unwrap().push(n);
        })));
        registry.set_purge_limits(PurgeLimits {
            batch: 10,
            pause: Duration::from_millis(1),
        });
        let mut rx = registry.subscribe();
        while rx.try_recv().is_ok() {}

        registry.unregister("notes").unwrap();
        assert!(registry.list().unwrap().is_empty(), "hidden at once");
        assert_eq!(
            list_events(&mut rx),
            vec![vec![SourceChange::new(SourceChangeKind::Removed, "notes")]]
        );

        assert!(registry.wait_for_purges(Duration::from_secs(30)));
        assert_eq!(*batches.lock().unwrap(), vec![10, 10, 5]);
        for table in ["units", "links", "tags", "blocks", "sources"] {
            assert_eq!(count_rows(cache_dir.path(), table), 0, "{table}");
        }
        assert!(Cache::open_read_only(cache_dir.path().join("cache.db"))
            .unwrap()
            .list_tombstoned_sources()
            .unwrap()
            .is_empty());
        for (rel, text) in &files {
            assert_eq!(
                &std::fs::read_to_string(src.path().join(rel)).unwrap(),
                text
            );
        }
    }

    /// An unknown name, and a name already unregistered, are `Ok` and send
    /// nothing; a source with no unit at all is purged down to its own row.
    #[test]
    fn unregister_is_idempotent_and_an_empty_source_leaves_nothing_behind() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[]);
        let registry = registry_in(cache_dir.path());
        registry.register_and_wait("empty", src.path()).unwrap();
        assert_eq!(count_rows(cache_dir.path(), "units"), 0);
        let mut rx = registry.subscribe();
        while rx.try_recv().is_ok() {}

        registry.unregister("nobody").unwrap();
        assert!(list_events(&mut rx).is_empty());

        registry.unregister("empty").unwrap();
        assert_eq!(list_events(&mut rx).len(), 1);
        registry.unregister("empty").unwrap();
        assert!(list_events(&mut rx).is_empty(), "no second push");

        assert!(registry.wait_for_purges(Duration::from_secs(30)));
        assert_eq!(count_rows(cache_dir.path(), "sources"), 0);
        assert_eq!(registry.purges_pending(), 0);
    }

    /// E9, mid-scan race: `unregister` while a background scan is held
    /// between two chunks cancels the scan and waits for it, so nothing is
    /// written after the tombstone, and the purge leaves no row behind.
    #[test]
    fn unregister_cancels_a_scan_in_flight_and_leaves_no_orphan_row() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        for i in 0..1200 {
            std::fs::write(src.path().join(format!("f{i}.md")), format!("# F{i}\n")).unwrap();
        }
        let registry = Arc::new(registry_in(cache_dir.path()));
        let release = Arc::new(AtomicBool::new(false));
        let held = Arc::new(AtomicBool::new(false));
        {
            let release = Arc::clone(&release);
            let held = Arc::clone(&held);
            registry.set_scan_chunk_hook(Some(Arc::new(move |_name, _done| {
                held.store(true, std::sync::atomic::Ordering::SeqCst);
                let until = std::time::Instant::now() + Duration::from_secs(20);
                while !release.load(std::sync::atomic::Ordering::SeqCst)
                    && std::time::Instant::now() < until
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
            })));
        }
        registry.register("big", src.path()).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while !held.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "the scan never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(registry.is_indexing("big"));

        let remover = {
            let registry = Arc::clone(&registry);
            std::thread::spawn(move || registry.unregister("big"))
        };
        // The scan is cancelled and waited for: the call can only end once
        // the held chunk boundary is released.
        std::thread::sleep(Duration::from_millis(100));
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        remover.join().unwrap().unwrap();

        assert!(!registry.is_indexing("big"));
        assert!(registry.list().unwrap().is_empty());
        assert!(registry.wait_for_purges(Duration::from_secs(30)));
        for table in ["units", "sources", "scan_state"] {
            assert_eq!(count_rows(cache_dir.path(), table), 0, "{table}");
        }
    }

    /// G4, E11: `rescan_unfinished` queues an incremental job and returns;
    /// the job keeps the row of a file that has not changed (same row id,
    /// not written again), rewrites the changed and the new file, and
    /// deletes the row of the file that is gone, with no clear of the
    /// whole source.
    #[test]
    fn rescan_unfinished_queues_an_incremental_job_that_reuses_unchanged_rows() {
        let cache_dir = tempfile::tempdir().unwrap();
        let src = source_dir(&[
            ("keep.md", "# Keep\n"),
            ("edit.md", "# Edit\n"),
            ("gone.md", "# Gone\n"),
        ]);
        let cache_path = cache_dir.path().join("cache.db");
        let row_id = |rel: &str| -> Option<i64> {
            Cache::open_read_only(&cache_path)
                .unwrap()
                .connection()
                .query_row("SELECT id FROM units WHERE rel_path = ?1", [rel], |r| {
                    r.get(0)
                })
                .ok()
        };
        let keep_id = {
            let registry = registry_in(cache_dir.path());
            registry.register_and_wait("notes", src.path()).unwrap();
            let id = registry.list().unwrap()[0].id;
            Cache::open(&cache_path)
                .unwrap()
                .mark_scan_started(id)
                .unwrap();
            row_id("keep.md").unwrap()
        };
        std::fs::write(
            src.path().join("edit.md"),
            "# Edit, and longer than before\n",
        )
        .unwrap();
        std::fs::write(src.path().join("new.md"), "# New\n").unwrap();
        std::fs::remove_file(src.path().join("gone.md")).unwrap();

        let registry = registry_in(cache_dir.path());
        let resumed = registry.rescan_unfinished(|| false);
        assert_eq!(resumed.len(), 1);
        let ResumedScan::Queued(job) = &resumed[0].1 else {
            panic!("the unfinished source was not queued");
        };
        let JobOutcome::Done(stats) = job.wait() else {
            panic!("the resumed scan did not finish");
        };
        assert_eq!(stats.units_written, 2, "the changed file and the new one");
        assert_eq!(row_id("keep.md"), Some(keep_id), "unchanged: same row");
        assert!(row_id("edit.md").is_some() && row_id("new.md").is_some());
        assert_eq!(row_id("gone.md"), None, "pruned");
        assert!(Cache::open(&cache_path)
            .unwrap()
            .sources_with_unfinished_scan()
            .unwrap()
            .is_empty());
        assert!(!registry.is_indexing("notes"));
    }
}
