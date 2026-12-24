//! The `data.reason` words a refused `source.add_github` or
//! `source.add_drive` can carry, in one place.
//!
//! [`ALL`] is the list the "Adding a source" refusal paragraph of
//! `docs/ARCHITECTURE.md` names: the fourteen reasons the add calls answer
//! today, then [`READ_ONLY`] and [`ALREADY_COVERED`], which the
//! whole-account sources (ticket tephra-3) answer: a second whole-account
//! GitHub add for one login returns [`ALREADY_COVERED`]; `block.ensure_id`
//! and a link fix on a repo the account may not write to answer
//! [`READ_ONLY`] (`remote/write_guard.rs`). `tests/remote_reason_codes.rs` checks every string against the
//! refusal the real code path gives, and `tests/remote_rpc_reference.rs`
//! checks that the paragraph names every one.
//!
//! The code paths that already refuse keep their own literals
//! (`remote_github.rs`, `remote_drive.rs`, `remote/fetch.rs`): this module
//! names the words, it does not replace them. `permission_denied` keeps its
//! meaning there (the token cannot read it); a write the account may not
//! make is [`READ_ONLY`], and a second whole-account source for one
//! account is [`ALREADY_COVERED`] (a name that is in use is `name_taken`).

pub const AUTH_REQUIRED: &str = "auth_required";
pub const PERMISSION_DENIED: &str = "permission_denied";
pub const NOT_FOUND: &str = "not_found";
pub const UNKNOWN_BRANCH: &str = "unknown_branch";
pub const REPO_MOVED: &str = "repo_moved";
pub const NOT_A_FOLDER: &str = "not_a_folder";
pub const INVALID_FOLDER: &str = "invalid_folder";
pub const AMBIGUOUS_FOLDER: &str = "ambiguous_folder";
pub const WHOLE_DRIVE: &str = "whole_drive";
pub const RATE_LIMITED: &str = "rate_limited";
pub const INVALID_NAME: &str = "invalid_name";
pub const NAME_TAKEN: &str = "name_taken";
pub const PICK_ONE_REPO: &str = "pick_one_repo";
/// A write to a repo or file the account may only read.
pub const READ_ONLY: &str = "read_only";
/// A whole-account source for this account already exists.
pub const ALREADY_COVERED: &str = "already_covered";

/// Every reason, in the order the "Adding a source" paragraph lists them.
pub const ALL: [&str; 16] = [
    AUTH_REQUIRED,
    PERMISSION_DENIED,
    NOT_FOUND,
    UNKNOWN_BRANCH,
    REPO_MOVED,
    NOT_A_FOLDER,
    INVALID_FOLDER,
    AMBIGUOUS_FOLDER,
    WHOLE_DRIVE,
    RATE_LIMITED,
    INVALID_NAME,
    NAME_TAKEN,
    PICK_ONE_REPO,
    READ_ONLY,
    ALREADY_COVERED,
    SKIPPED_LOCAL_PRIMARY,
];

// ---------------------------------------------------------------------------
// A repo with a local clone (ticket tephra-6, PR-5)
// ---------------------------------------------------------------------------

/// `block.ensure_id`, `unit.fetch` and `unit.pin` on a repo that has a local
/// clone, a `source.add_github` of one that a whole-account source covers,
/// and `source.promote` or `source.unpromote` of one: the clone is the copy
/// to use.
pub const SKIPPED_LOCAL_PRIMARY: &str = "skipped_local_primary";

/// The message of a [`SKIPPED_LOCAL_PRIMARY`] refusal: it starts with the
/// reason and names the primary's local file or folder, as
/// `@<source>:<rel>` and as the absolute path.
pub fn skipped_local_primary(repo: &str, source: &str, rel: &str, absolute: &str) -> String {
    format!(
        "{SKIPPED_LOCAL_PRIMARY}: {repo} has a local clone, which is the primary copy: \
         use @{source}:{rel} ({absolute})"
    )
}

// ---------------------------------------------------------------------------
// `source.promote` of a repo or a Drive folder (ticket tephra-3, PR-9)
// ---------------------------------------------------------------------------

/// The text names an owner and no repo (`danrfletcher`, not
/// `danrfletcher/Tephra`).
pub const BARE_OWNER: &str = "bare_owner";
/// The text is `My Drive`: the whole of it is not one folder.
pub const MY_DRIVE_ROOT: &str = "my_drive_root";
/// The text is `Shared Drives`: the list of drives is not one folder.
pub const SHARED_DRIVES_ROOT: &str = "shared_drives_root";
/// The text is `Shared with me`: the list of what others shared is not one
/// folder.
pub const SHARED_WITH_ME_ROOT: &str = "shared_with_me_root";
/// The source the root is in is still reading its first index, or GitHub's
/// copy of a repo just released from its local clone is still being read
/// again.
pub const PARENT_INDEXING: &str = "parent_indexing";
/// The source the root is in is offline.
pub const SOURCE_OFFLINE: &str = "source_offline";
/// The root holds edits that are queued for upload: they would be left
/// behind.
pub const QUEUED_UPLOADS: &str = "queued_uploads";
/// The repo or folder is a source of its own already (or is inside one).
pub const ALREADY_PROMOTED: &str = "already_promoted";
/// The folder holds a promoted source (E4): promote that one's parent only
/// after folding it back.
pub const COVERS_PROMOTED: &str = "covers_promoted";
/// The source named is no whole-account GitHub source and no whole-Drive
/// source.
pub const NOT_WHOLE_ACCOUNT: &str = "not_whole_account";

/// Every reason `source.promote` of a repo or folder answers, in the order
/// the "Promoting a repo or a Drive folder" paragraph of
/// `docs/ARCHITECTURE.md` lists them. `tests/remote_promote_refusals.rs`
/// checks each against the refusal the real code path gives and that the
/// paragraph names it.
pub const PROMOTE_ALL: [&str; 17] = [
    BARE_OWNER,
    MY_DRIVE_ROOT,
    SHARED_DRIVES_ROOT,
    SHARED_WITH_ME_ROOT,
    NOT_A_FOLDER,
    PARENT_INDEXING,
    SOURCE_OFFLINE,
    QUEUED_UPLOADS,
    INVALID_NAME,
    NAME_TAKEN,
    ALREADY_PROMOTED,
    COVERS_PROMOTED,
    NOT_WHOLE_ACCOUNT,
    INVALID_FOLDER,
    NOT_FOUND,
    READ_ONLY,
    SKIPPED_LOCAL_PRIMARY,
];

/// The repo or folder holds sources promoted out of it: they are folded
/// back first (`source.unpromote`, PR-11).
pub const HAS_PROMOTED_CHILDREN: &str = "has_promoted_children";

/// Every reason `source.unpromote` of a repo or a Drive folder answers
/// beyond the ones every source call has (`unknown_source`), in the order
/// the "Folding a repo or a Drive folder back" paragraph of
/// `docs/ARCHITECTURE.md` lists them. `not_promoted` is the existing word for
/// a source that has no parent (the parent was removed, or it was never
/// promoted).
pub const UNPROMOTE_ALL: [&str; 6] = [
    "not_promoted",
    SOURCE_OFFLINE,
    PARENT_INDEXING,
    QUEUED_UPLOADS,
    HAS_PROMOTED_CHILDREN,
    SKIPPED_LOCAL_PRIMARY,
];
