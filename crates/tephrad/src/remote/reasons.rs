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
pub const SHARED_DRIVE: &str = "shared_drive";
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
    SHARED_DRIVE,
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
];
