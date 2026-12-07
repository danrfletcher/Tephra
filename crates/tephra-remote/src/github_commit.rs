//! The one write Tephra makes to GitHub (atlas-27 PR-14): ONE commit on the
//! tracked branch of one repo that changes the text of files that already
//! exist, through the git-data API.
//!
//! It is its own module and its own trait on purpose, as Drive's upload is
//! (`upload.rs`): [`crate::github::GithubAdapter`] stays read-only and
//! `tests/fence_adapter_surface.rs` keeps it so, and a place that only reads
//! cannot be handed the means to write. The requests are built here and sent
//! through the shared path ([`Core::send_built`]), so they get the same token
//! read, E2 latch, E1 gate, no-redirect rule and error mapping as every read.
//!
//! What a commit is, in order, and what each step pins:
//!
//! 1. the branch's tip is read and must be the commit the caller read the
//!    files at ([`CommitRequest::tip`]); another tip is
//!    [`CommitError::TipMoved`] before anything is created;
//! 2. one blob per changed file, then ONE tree built on the tip's own tree
//!    (`base_tree`: every file not named is the tip's file, untouched), then
//!    ONE commit whose only parent is the tip;
//! 3. the branch is moved to that commit with `force: false`. GitHub refuses
//!    a move that is not a fast forward, so a push that landed between step 1
//!    and here fails the update instead of being overwritten.
//!
//! It can only produce those requests: nothing here deletes, renames or
//! moves a file, changes a file's mode, creates a branch or a tag, forces a
//! ref, or names a ref other than the branch it was given. A failure at any
//! step leaves the branch where it was (the objects made before it are
//! unreachable, and GitHub drops them).

use std::fmt;

use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde::Deserialize;

use crate::error::RemoteError;
use crate::github::{git_blob_sha, is_hex_sha, ref_path, GithubClient, RepoRef, JSON, SHA_ONLY};
use crate::transport::{encode_path, Request};
use crate::{BoxFut, RemoteResult};

/// How many of a branch's latest commits [`GithubCommitter::find_commit`]
/// looks through.
pub const FIND_WINDOW: usize = 30;

/// One file's new text.
#[derive(Clone, PartialEq, Eq)]
pub struct FileEdit {
    /// The path in the repo, as the tree has it.
    pub path: String,
    /// The mode the tree has for it now (`100644` or `100755`): a commit
    /// never changes a file's mode.
    pub mode: String,
    /// The whole new text.
    pub content: String,
}

// The text of a person's files is not logged: only where it goes.
impl fmt::Debug for FileEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileEdit")
            .field("path", &self.path)
            .field("mode", &self.mode)
            .field("bytes", &self.content.len())
            .finish()
    }
}

/// What to commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRequest {
    pub repo: RepoRef,
    /// The tracked branch: the only ref this ever updates.
    pub branch: String,
    /// The commit the files were read at: the commit's only parent, and what
    /// the branch must still be at.
    pub tip: String,
    pub message: String,
    pub edits: Vec<FileEdit>,
}

/// The commit that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    pub sha: String,
}

/// Why a commit was not made. In every case the branch is as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// The branch is no longer at the commit the files were read at: a push
    /// landed since. Nothing was created, or the move of the ref was refused
    /// as not a fast forward.
    TipMoved,
    /// GitHub refused to move the branch though it is where it was: branch
    /// protection (a required review or check, or no pushes to it).
    BranchProtected,
    /// The token may read the repo but not write to it.
    NoWriteAccess,
    /// Anything else the shared path reports: rate limited (E1), token
    /// rejected (E2), unreachable, a server error, ...
    Remote(RemoteError),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::TipMoved => f.write_str("the branch has moved on GitHub"),
            CommitError::BranchProtected => f.write_str("the branch is protected"),
            CommitError::NoWriteAccess => f.write_str("the token cannot write to the repository"),
            CommitError::Remote(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CommitError {}

impl From<RemoteError> for CommitError {
    fn from(e: RemoteError) -> Self {
        CommitError::Remote(e)
    }
}

/// The only way Tephra writes to GitHub: new text for files that exist, as
/// one commit on one branch. Kept apart from the read traits.
pub trait GithubCommitter: Send + Sync {
    /// Makes the commit described by `request` (see the module doc for the
    /// steps and what each pins).
    fn commit_files(&self, request: CommitRequest) -> BoxFut<'_, Result<Committed, CommitError>>;

    /// The newest of the branch's last [`FIND_WINDOW`] commits that has
    /// exactly `message` and `parent` as its one parent, if any: how a commit
    /// made by an earlier run that stopped before it recorded the result is
    /// found again and not made twice. `parent` is the tip that run pinned
    /// ([`CommitRequest::tip`]): an older commit with the same message (the
    /// same rename made, undone and made again) has another parent and is no
    /// match. One read.
    fn find_commit<'a>(
        &'a self,
        repo: &'a RepoRef,
        branch: &'a str,
        message: &'a str,
        parent: &'a str,
    ) -> BoxFut<'a, RemoteResult<Option<String>>>;
}

/// `Ok` when the edit names a plain file at a path that stays inside the
/// repo's tree and keeps a regular file's mode.
pub fn check_edit(edit: &FileEdit) -> RemoteResult<()> {
    encode_path(&edit.path).map_err(|_| RemoteError::InvalidInput("path"))?;
    if edit.path.starts_with('/') || edit.path.contains('\\') {
        return Err(RemoteError::InvalidInput("path"));
    }
    if edit.mode != "100644" && edit.mode != "100755" {
        return Err(RemoteError::InvalidInput("file mode"));
    }
    Ok(())
}

/// The body of the tree request: the changed files only, on top of
/// `base_tree`. Pure.
pub fn tree_body(base_tree: &str, entries: &[(&FileEdit, String)]) -> serde_json::Value {
    serde_json::json!({
        "base_tree": base_tree,
        "tree": entries
            .iter()
            .map(|(edit, sha)| serde_json::json!({
                "path": edit.path,
                "mode": edit.mode,
                "type": "blob",
                "sha": sha,
            }))
            .collect::<Vec<_>>(),
    })
}

/// The body of the commit request: one parent. Pure.
pub fn commit_body(message: &str, tree: &str, parent: &str) -> serde_json::Value {
    serde_json::json!({ "message": message, "tree": tree, "parents": [parent] })
}

/// The body of the ref update: never forced. Pure.
pub fn ref_body(commit: &str) -> serde_json::Value {
    serde_json::json!({ "sha": commit, "force": false })
}

#[derive(Deserialize)]
struct ShaWire {
    sha: String,
}

#[derive(Deserialize)]
struct CommitWire {
    tree: ShaWire,
}

#[derive(Deserialize)]
struct ListedWire {
    sha: String,
    commit: ListedCommit,
    #[serde(default)]
    parents: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct ListedCommit {
    message: String,
}

impl GithubClient {
    /// One write request (`POST` or `PATCH`) with a JSON body, sent through
    /// the shared path.
    async fn send_json(
        &self,
        method: Method,
        path: String,
        body: &serde_json::Value,
    ) -> RemoteResult<Vec<u8>> {
        let bytes = serde_json::to_vec(body).map_err(|_| RemoteError::InvalidInput("body"))?;
        let reply = self
            .core()
            .send_built(move |client, base, bearer: HeaderValue| {
                Ok(client
                    .request(method, format!("{base}{path}"))
                    .header(AUTHORIZATION, bearer)
                    .header(ACCEPT, JSON)
                    .header(CONTENT_TYPE, "application/json")
                    .header("x-github-api-version", "2022-11-28")
                    .body(bytes))
            })
            .await?;
        Ok(reply.body)
    }

    async fn branch_tip(&self, repo: &RepoRef, branch: &str) -> RemoteResult<String> {
        let reply = self
            .core()
            .get(Request {
                path: format!("{}/commits/{}", repo.path(), ref_path(branch)?),
                accept: Some(SHA_ONLY),
                ..Request::default()
            })
            .await?;
        String::from_utf8(reply.body)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| is_hex_sha(s))
            .ok_or(RemoteError::BadResponse("commit sha"))
    }

    async fn commit_files_inner(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        if !is_hex_sha(&req.tip) {
            return Err(RemoteError::InvalidInput("commit sha").into());
        }
        if req.edits.is_empty() || req.message.is_empty() {
            return Err(RemoteError::InvalidInput("commit").into());
        }
        for edit in &req.edits {
            check_edit(edit)?;
        }
        let repo = &req.repo;
        // Step 1: the branch is where the files were read.
        if self.branch_tip(repo, &req.branch).await? != req.tip {
            return Err(CommitError::TipMoved);
        }
        let write = |e: RemoteError| match e {
            RemoteError::PermissionDenied => CommitError::NoWriteAccess,
            other => CommitError::Remote(other),
        };
        let base: CommitWire = {
            let reply = self
                .core()
                .get(Request {
                    path: format!("{}/git/commits/{}", repo.path(), req.tip),
                    accept: Some(JSON),
                    ..Request::default()
                })
                .await?;
            serde_json::from_slice(&reply.body).map_err(|_| RemoteError::BadResponse("commit"))?
        };

        // Step 2: blobs, one tree on the tip's tree, one commit on the tip.
        let mut entries: Vec<(&FileEdit, String)> = Vec::new();
        for edit in &req.edits {
            let body = serde_json::json!({ "content": edit.content, "encoding": "utf-8" });
            let reply = self
                .send_json(Method::POST, format!("{}/git/blobs", repo.path()), &body)
                .await
                .map_err(write)?;
            let made: ShaWire =
                serde_json::from_slice(&reply).map_err(|_| RemoteError::BadResponse("blob"))?;
            if made.sha != git_blob_sha(edit.content.as_bytes()) {
                return Err(RemoteError::BadResponse("blob sha").into());
            }
            entries.push((edit, made.sha));
        }
        let tree: ShaWire = {
            let body = tree_body(&base.tree.sha, &entries);
            let reply = self
                .send_json(Method::POST, format!("{}/git/trees", repo.path()), &body)
                .await
                .map_err(write)?;
            serde_json::from_slice(&reply).map_err(|_| RemoteError::BadResponse("tree"))?
        };
        let commit: ShaWire = {
            let body = commit_body(&req.message, &tree.sha, &req.tip);
            let reply = self
                .send_json(Method::POST, format!("{}/git/commits", repo.path()), &body)
                .await
                .map_err(write)?;
            serde_json::from_slice(&reply).map_err(|_| RemoteError::BadResponse("commit"))?
        };
        if !is_hex_sha(&commit.sha) {
            return Err(RemoteError::BadResponse("commit sha").into());
        }

        // Step 3: the branch moves to it, never forced.
        let path = format!("{}/git/refs/heads/{}", repo.path(), ref_path(&req.branch)?);
        match self
            .send_json(Method::PATCH, path, &ref_body(&commit.sha))
            .await
        {
            Ok(_) => Ok(Committed { sha: commit.sha }),
            // GitHub refused the move. Whether the branch moved or is
            // protected is told by looking at the branch again.
            Err(
                RemoteError::PermissionDenied
                | RemoteError::Unexpected {
                    status: 409 | 422, ..
                },
            ) => match self.branch_tip(repo, &req.branch).await {
                Ok(now) if now != req.tip => Err(CommitError::TipMoved),
                Ok(_) => Err(CommitError::BranchProtected),
                Err(e) => Err(CommitError::Remote(e)),
            },
            Err(e) => Err(CommitError::Remote(e)),
        }
    }
}

impl GithubCommitter for GithubClient {
    fn commit_files(&self, request: CommitRequest) -> BoxFut<'_, Result<Committed, CommitError>> {
        Box::pin(self.commit_files_inner(request))
    }

    fn find_commit<'a>(
        &'a self,
        repo: &'a RepoRef,
        branch: &'a str,
        message: &'a str,
        parent: &'a str,
    ) -> BoxFut<'a, RemoteResult<Option<String>>> {
        Box::pin(async move {
            let reply = self
                .core()
                .get(Request {
                    path: format!("{}/commits", repo.path()),
                    query: vec![
                        ("sha", branch.to_string()),
                        ("per_page", FIND_WINDOW.to_string()),
                    ],
                    accept: Some(JSON),
                    ..Request::default()
                })
                .await?;
            let listed: Vec<ListedWire> = serde_json::from_slice(&reply.body)
                .map_err(|_| RemoteError::BadResponse("commit list"))?;
            Ok(listed
                .into_iter()
                .find(|c| {
                    c.commit.message == message
                        && c.parents.len() == 1
                        && c.parents[0].get("sha").and_then(|s| s.as_str()) == Some(parent)
                })
                .map(|c| c.sha))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(path: &str, mode: &str) -> FileEdit {
        FileEdit {
            path: path.to_string(),
            mode: mode.to_string(),
            content: "text".to_string(),
        }
    }

    #[test]
    fn an_edit_names_a_plain_file_of_a_regular_mode() {
        assert!(check_edit(&edit("README.md", "100644")).is_ok());
        assert!(check_edit(&edit("docs/a b.md", "100755")).is_ok());
        for bad in [
            "", "/abs.md", "a//b.md", "../x.md", "a/./b.md", "a\\b.md", "a\nb.md",
        ] {
            assert!(check_edit(&edit(bad, "100644")).is_err(), "{bad:?}");
        }
        // A symlink, a submodule and a directory are never rewritten.
        for mode in ["120000", "160000", "040000"] {
            assert!(check_edit(&edit("README.md", mode)).is_err(), "{mode}");
        }
    }

    #[test]
    fn the_tree_holds_the_changed_files_only_on_the_tips_own_tree() {
        let a = edit("README.md", "100644");
        let b = edit("docs/b.md", "100755");
        let body = tree_body("treesha", &[(&a, "s1".into()), (&b, "s2".into())]);
        assert_eq!(body["base_tree"], "treesha");
        let tree = body["tree"].as_array().unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0]["path"], "README.md");
        assert_eq!(tree[1]["mode"], "100755");
        assert_eq!(tree[1]["sha"], "s2");
        assert!(tree.iter().all(|e| e["type"] == "blob"));
    }

    #[test]
    fn the_commit_has_one_parent_and_the_ref_move_is_never_forced() {
        let body = commit_body("msg", "t", "p");
        assert_eq!(body["parents"], serde_json::json!(["p"]));
        assert_eq!(
            ref_body("c"),
            serde_json::json!({ "sha": "c", "force": false })
        );
    }

    #[test]
    fn the_text_of_a_file_is_not_in_its_debug_output() {
        let shown = format!("{:?}", edit("README.md", "100644"));
        assert!(
            shown.contains("README.md") && !shown.contains("text"),
            "{shown}"
        );
    }
}
