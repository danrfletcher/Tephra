//! Local clones of GitHub repos inside local sources: [`read_origin`] says
//! which GitHub repo a folder is a clone of, from git's own files; the
//! checker keeps the stored clones right; and a repo with one is skipped by
//! whole-account GitHub sources.

mod checker;
mod origin;
mod skip;

pub(crate) use checker::CloneChecker;
pub use checker::{CloneLookHook, DEFAULT_CLONE_TICK};
pub use origin::{read_origin, GithubOrigin, OriginUnreadable};
pub(crate) use skip::{refusal, unread_row};
