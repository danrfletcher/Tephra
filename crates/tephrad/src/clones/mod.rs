//! Local clones of GitHub repos inside local sources: [`read_origin`] says
//! which GitHub repo a folder is a clone of, from git's own files; the
//! checker keeps the stored clones right; and a repo with one is skipped by
//! whole-account GitHub sources.

mod checker;
mod moved;
mod origin;
mod skip;

pub(crate) use checker::{CloneChecker, RepoKey};
pub use checker::{CloneLookHook, DEFAULT_CLONE_TICK};
pub(crate) use moved::{follow_moved_clone, path_before_clone_moved, Checked, Hop};
pub use origin::{read_origin, GithubOrigin, OriginUnreadable};
pub use skip::SkippedRepoWire;
pub(crate) use skip::{is_suspended, mark_offline, refusal, skipped_repo, unread_row};
