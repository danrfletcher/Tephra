//! Local clones of GitHub repos inside local sources. Only the origin
//! reader exists so far: [`read_origin`] says which GitHub repo a folder
//! is a clone of, from git's own files. Nothing in the daemon calls it yet.

mod origin;

pub use origin::{read_origin, GithubOrigin, OriginUnreadable};
