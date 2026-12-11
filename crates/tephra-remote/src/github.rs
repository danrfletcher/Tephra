//! GitHub, read side: the [`GithubAdapter`] trait and [`GithubClient`],
//! its HTTP implementation.
//!
//! The trait names one repo per call, with ONE exception:
//! [`GithubAdapter::list_account_repos`] pages the repos the signed-in
//! account can reach (`GET /user/repos`, nothing else: no organisation,
//! search, star or installation route). There is no method that writes: the
//! adapter answers "what is in this repo at this ref" and, for that one
//! call, "which repos are there".
//! Every call reads the token from the credential store (see
//! [`crate::transport`] for the order of a call and the failure mapping).

use std::fmt;
use std::sync::Arc;

use reqwest::header::ETAG;
use serde::Deserialize;

use crate::base_url::{BaseUrlError, GITHUB_DEFAULT_BASE};
use crate::clock::Clock;
use crate::credentials::{CredentialStore, Provider};
use crate::error::{Conditional, RemoteError};
use crate::rate_limit::Api;
use crate::transport::{encode_path, AdapterOptions, BodyStream, Core, Request};
use crate::{BoxFut, RemoteResult};

/// One repository, `owner/name`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoRef {
    owner: String,
    name: String,
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl RepoRef {
    /// `owner` and `name` must each be 1 to 100 of letters, digits, `-`,
    /// `_` and `.`, and not `.` or `..`: nothing that could change the
    /// request path.
    pub fn new(owner: &str, name: &str) -> RemoteResult<RepoRef> {
        if valid_segment(owner) && valid_segment(name) {
            Ok(RepoRef {
                owner: owner.to_string(),
                name: name.to_string(),
            })
        } else {
            Err(RemoteError::InvalidInput("repository name"))
        }
    }

    /// Parses `owner/name`.
    pub fn parse(text: &str) -> RemoteResult<RepoRef> {
        match text.split_once('/') {
            Some((owner, name)) => RepoRef::new(owner, name),
            None => Err(RemoteError::InvalidInput("repository name")),
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub(crate) fn path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Who the token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GithubUser {
    pub login: String,
    pub id: u64,
}

/// A repo that exists and is readable with the token.
///
/// `can_push` and `archived` are what GitHub says NOW about the token's
/// right to write to the repo (ticket tephra-3, the write guard of PR-6).
/// They default to the safe side when the answer omits them: no
/// `permissions` object means no push right (`can_push` is `false`), so a
/// guard that reads this never lets a write through on a missing field. An
/// answer with no `archived` field is a repo that is not archived.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "RepoInfoWire")]
pub struct RepoInfo {
    pub id: u64,
    pub full_name: String,
    pub default_branch: String,
    pub private: bool,
    /// `permissions.push`; `false` when the answer has no `permissions`.
    pub can_push: bool,
    /// The repo is archived (read-only on GitHub); `false` when absent.
    pub archived: bool,
}

#[derive(Deserialize)]
struct RepoInfoWire {
    id: u64,
    full_name: String,
    default_branch: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    permissions: Option<PermissionsWire>,
}

impl From<RepoInfoWire> for RepoInfo {
    fn from(w: RepoInfoWire) -> Self {
        RepoInfo {
            id: w.id,
            full_name: w.full_name,
            default_branch: w.default_branch,
            private: w.private,
            can_push: w.permissions.is_some_and(|p| p.push),
            archived: w.archived,
        }
    }
}

/// How many repos one page of [`GithubAdapter::list_account_repos`] holds
/// (GitHub's largest).
pub const ACCOUNT_REPOS_PER_PAGE: u32 = 100;

/// One repo of the account list (`GET /user/repos`): what the listing of a
/// whole-account source needs to choose, read and record it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRepo {
    /// `owner/name`.
    pub full_name: String,
    /// The owner's login (the account, an organisation, or the person whose
    /// repo the account collaborates on).
    pub owner: String,
    /// The owner is an organisation (`owner.type` is `Organization`).
    pub owner_is_org: bool,
    pub default_branch: String,
    pub fork: bool,
    pub archived: bool,
    pub private: bool,
    /// `permissions.push`: the token's user may push to it.
    pub can_push: bool,
    /// GitHub's own timestamp text; `None` for a repo never pushed to.
    pub pushed_at: Option<String>,
}

/// One page of the account list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountReposPage {
    pub repos: Vec<AccountRepo>,
    /// The page to ask for next; `None` after the last one.
    pub next_page: Option<u32>,
}

/// Page 1 of the account list with the ETag GitHub gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountListHead {
    pub page: AccountReposPage,
    pub etag: Option<String>,
}

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeEntryKind {
    /// A file.
    Blob,
    /// A directory.
    Tree,
    /// A submodule (a commit in another repo). Listed by name only.
    Commit,
}

/// One entry of a recursive tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub mode: String,
    pub kind: TreeEntryKind,
    pub sha: String,
    /// Blobs only.
    pub size: Option<u64>,
}

/// A repo's whole tree at one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub sha: String,
    pub entries: Vec<TreeEntry>,
    /// GitHub cut the listing (too many entries); the caller must not take
    /// it as complete.
    pub truncated: bool,
}

/// The commit a ref points at, and the ETag to poll it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefHead {
    pub sha: String,
    pub etag: Option<String>,
}

/// Read-side GitHub access for one repo per call. Each method sends the
/// stored token; see [`GithubClient`] for the failure mapping.
pub trait GithubAdapter: Send + Sync {
    /// Who the token is. A 401 is `AuthRejected`.
    fn whoami(&self) -> BoxFut<'_, RemoteResult<GithubUser>>;

    /// Whether the stored token is accepted: `Ok(())`, or the error
    /// (`AuthRejected` for a missing or rejected token).
    fn check_token(&self) -> BoxFut<'_, RemoteResult<()>> {
        Box::pin(async move { self.whoami().await.map(|_| ()) })
    }

    /// The repo, with its default branch. `NotFound` when it does not
    /// exist or the token cannot see it.
    fn get_repo<'a>(&'a self, repo: &'a RepoRef) -> BoxFut<'a, RemoteResult<RepoInfo>>;

    /// Every entry of the repo's tree at `git_ref` (a branch, tag or
    /// commit). One request: no blob is read.
    fn list_tree<'a>(
        &'a self,
        repo: &'a RepoRef,
        git_ref: &'a str,
    ) -> BoxFut<'a, RemoteResult<Tree>>;

    /// The direct entries of one tree (`tree_sha`, or a ref), not the
    /// whole subtree: one request. What finishes a recursive listing
    /// GitHub cut short (`Tree::truncated`), see [`full_tree`].
    fn list_tree_level<'a>(
        &'a self,
        repo: &'a RepoRef,
        tree_sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<Tree>>;

    /// One page (1-based) of the repos the token's user can reach: owned,
    /// organisation, collaborator and fork. The only call that is not about
    /// one named repo. A GET of `/user/repos` and nothing else.
    fn list_account_repos(&self, page: u32) -> BoxFut<'_, RemoteResult<AccountReposPage>>;

    /// Page 1 of the account list, conditional on `etag` (the one of an
    /// earlier read): `NotModified` when GitHub answers 304, else the page
    /// and its new ETag. The same GET of `/user/repos` as
    /// [`GithubAdapter::list_account_repos`], newest push first, plus an
    /// `If-None-Match` header. What a poll of a whole-account source asks
    /// every minute.
    fn poll_account_list<'a>(
        &'a self,
        etag: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<Conditional<AccountListHead>>>;

    /// The bytes of the blob with this sha.
    fn get_blob<'a>(&'a self, repo: &'a RepoRef, sha: &'a str)
        -> BoxFut<'a, RemoteResult<Vec<u8>>>;

    /// The bytes of the blob with this sha, as a body read piece by piece:
    /// a file of any size is written to disk without being held whole.
    /// The same request, and the same failures, as [`GithubAdapter::get_blob`].
    fn stream_blob<'a>(
        &'a self,
        repo: &'a RepoRef,
        sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<BodyStream>> {
        Box::pin(async move { Ok(BodyStream::from_bytes(self.get_blob(repo, sha).await?)) })
    }

    /// The bytes of the file at `path` on `git_ref`.
    fn get_file<'a>(
        &'a self,
        repo: &'a RepoRef,
        path: &'a str,
        git_ref: &'a str,
    ) -> BoxFut<'a, RemoteResult<Vec<u8>>>;

    /// The repo's whole tree at the commit `sha`, as one gzip-compressed tar
    /// body read piece by piece (`GET /repos/{owner}/{repo}/tarball/{sha}`).
    /// `sha` is a commit sha, never a branch name or `HEAD`: the bytes are
    /// the commit that was listed, whatever the branch has become. The
    /// request follows ONE redirect, to the download host and without the
    /// token (see [`crate::tarball`] for the reader). The only method that
    /// reads a whole repo in one call.
    fn stream_tarball<'a>(
        &'a self,
        repo: &'a RepoRef,
        sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<BodyStream>>;

    /// The commit `git_ref` points at, as a conditional request: with the
    /// `etag` of an earlier answer, an unchanged ref is `NotModified`.
    fn poll_ref<'a>(
        &'a self,
        repo: &'a RepoRef,
        git_ref: &'a str,
        etag: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<Conditional<RefHead>>>;
}

/// The sha git gives a file's bytes: SHA-1 over `blob <len>\0` and the bytes.
/// What a tree entry's `sha` is for a regular file, so a file on disk can be
/// compared with the remote's own value without asking the remote.
pub fn git_blob_sha(bytes: &[u8]) -> String {
    let mut hasher = GitBlobHasher::new(bytes.len() as u64);
    hasher.update(bytes);
    hasher.finish()
}

/// [`git_blob_sha`] for bytes that arrive in pieces: the total length is
/// needed first (git hashes it ahead of the bytes), so a file is hashed
/// without being held in memory.
pub struct GitBlobHasher(sha1::Sha1);

impl GitBlobHasher {
    pub fn new(len: u64) -> Self {
        use sha1::Digest;
        let mut hasher = sha1::Sha1::new();
        hasher.update(format!("blob {len}\0").as_bytes());
        GitBlobHasher(hasher)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        use sha1::Digest;
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        use sha1::Digest;
        self.0
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// The real GitHub adapter. Never sleeps, never opens a listener, and
/// follows a redirect in one place only: the tarball of a repo, once, to
/// the download host and without the token.
pub struct GithubClient {
    core: Core,
}

impl fmt::Debug for GithubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubClient")
            .field("base_url", &self.core.base())
            .finish_non_exhaustive()
    }
}

const RAW: &str = "application/vnd.github.raw+json";
pub(crate) const JSON: &str = "application/vnd.github+json";
pub(crate) const SHA_ONLY: &str = "application/vnd.github.sha";

impl GithubClient {
    /// `base_url` is the `github_api_url` config value: `None` is
    /// `https://api.github.com`; anything else must have a loopback host.
    /// The token comes from `store` (provider `Github`) on every call.
    pub fn new(
        base_url: Option<&str>,
        store: Arc<dyn CredentialStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BaseUrlError> {
        Self::with_options(base_url, store, clock, AdapterOptions::default())
    }

    pub fn with_options(
        base_url: Option<&str>,
        store: Arc<dyn CredentialStore>,
        clock: Arc<dyn Clock>,
        options: AdapterOptions,
    ) -> Result<Self, BaseUrlError> {
        Ok(GithubClient {
            core: Core::new(
                Api::Github,
                Provider::Github,
                base_url,
                GITHUB_DEFAULT_BASE,
                store,
                clock,
                options,
            )?,
        })
    }

    /// The shared request path, for the commit module (PR-14).
    pub(crate) fn core(&self) -> &Core {
        &self.core
    }

    /// The base URL in use, normalised.
    pub fn base_url(&self) -> &str {
        self.core.base()
    }

    async fn json<T: for<'de> Deserialize<'de>>(
        &self,
        path: String,
        what: &'static str,
    ) -> RemoteResult<T> {
        let reply = self
            .core
            .get(Request {
                path,
                accept: Some(JSON),
                ..Request::default()
            })
            .await?;
        serde_json::from_slice(&reply.body).map_err(|_| RemoteError::BadResponse(what))
    }
}

/// A ref or a path with `/` kept and each segment encoded.
pub(crate) fn ref_path(git_ref: &str) -> RemoteResult<String> {
    encode_path(git_ref).map_err(|_| RemoteError::InvalidInput("ref"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_sha_is_what_git_hash_object_prints() {
        // `printf '' | git hash-object --stdin` and `printf 'hello\n' | ...`.
        assert_eq!(
            git_blob_sha(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            git_blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn a_blob_sha_in_pieces_is_the_same_sha() {
        let mut h = GitBlobHasher::new(6);
        h.update(b"hel");
        h.update(b"lo\n");
        assert_eq!(h.finish(), git_blob_sha(b"hello\n"));
    }
}

#[derive(Deserialize)]
struct TreeWire {
    sha: String,
    #[serde(default)]
    tree: Vec<TreeEntryWire>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct TreeEntryWire {
    path: String,
    #[serde(default)]
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct AccountRepoWire {
    full_name: String,
    owner: AccountOwnerWire,
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    permissions: Option<PermissionsWire>,
    #[serde(default)]
    pushed_at: Option<String>,
}

#[derive(Deserialize)]
struct AccountOwnerWire {
    login: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct PermissionsWire {
    #[serde(default)]
    push: bool,
}

/// The request for one page of the account list. Always a GET of
/// `/user/repos`, newest push first, with the ETag of an earlier read when
/// one is given.
fn account_list_request(page: u32, etag: Option<&str>) -> Request {
    Request {
        path: "/user/repos".to_string(),
        query: vec![
            ("per_page", ACCOUNT_REPOS_PER_PAGE.to_string()),
            ("page", page.to_string()),
            ("sort", "pushed".to_string()),
        ],
        accept: Some(JSON),
        if_none_match: etag.map(str::to_string),
    }
}

/// One page of the account list, from the reply to the read of `page`.
fn account_page(
    headers: &reqwest::header::HeaderMap,
    body: &[u8],
    page: u32,
) -> RemoteResult<AccountReposPage> {
    let wire: Vec<AccountRepoWire> =
        serde_json::from_slice(body).map_err(|_| RemoteError::BadResponse("repository list"))?;
    // GitHub names the next page in the `Link` header. A reply without one
    // is a single page, or a server that does not page: then a full page
    // means there may be one more.
    let next_page = match headers.get(reqwest::header::LINK) {
        Some(link) => link.to_str().ok().and_then(next_page_of_link),
        None => (wire.len() as u32 >= ACCOUNT_REPOS_PER_PAGE).then_some(page + 1),
    };
    let repos = wire
        .into_iter()
        .map(|w| AccountRepo {
            full_name: w.full_name,
            owner: w.owner.login,
            owner_is_org: w.owner.kind == "Organization",
            default_branch: w.default_branch,
            fork: w.fork,
            archived: w.archived,
            private: w.private,
            can_push: w.permissions.is_some_and(|p| p.push),
            pushed_at: w.pushed_at,
        })
        .collect();
    Ok(AccountReposPage { repos, next_page })
}

/// The `page` number of the `rel="next"` entry of a `Link` header. Only the
/// number is taken: the URL itself is never followed, so a header cannot
/// send a request (and the token) anywhere.
pub(crate) fn next_page_of_link(link: &str) -> Option<u32> {
    link.split(',')
        .map(str::trim)
        .filter(|part| {
            part.split(';')
                .skip(1)
                .any(|p| p.trim().replace(' ', "") == "rel=\"next\"")
        })
        .find_map(|part| {
            let url = part.split(';').next()?.trim();
            let url = url.strip_prefix('<')?.strip_suffix('>')?;
            let query = url.split_once('?')?.1;
            query
                .split('&')
                .find_map(|kv| kv.strip_prefix("page="))
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| *n >= 1)
        })
}

pub(crate) fn is_hex_sha(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl GithubClient {
    /// `/git/trees/<git_ref>`, whole (`recursive`) or one level.
    async fn tree(&self, repo: &RepoRef, git_ref: &str, recursive: bool) -> RemoteResult<Tree> {
        let path = format!("{}/git/trees/{}", repo.path(), ref_path(git_ref)?);
        let reply = self
            .core
            .get(Request {
                path,
                query: if recursive {
                    vec![("recursive", "1".to_string())]
                } else {
                    Vec::new()
                },
                accept: Some(JSON),
                ..Request::default()
            })
            .await?;
        let wire: TreeWire =
            serde_json::from_slice(&reply.body).map_err(|_| RemoteError::BadResponse("tree"))?;
        let entries = wire
            .tree
            .into_iter()
            .map(|e| {
                let kind = match e.kind.as_str() {
                    "blob" => TreeEntryKind::Blob,
                    "tree" => TreeEntryKind::Tree,
                    "commit" => TreeEntryKind::Commit,
                    _ => return Err(RemoteError::BadResponse("tree entry type")),
                };
                Ok(TreeEntry {
                    path: e.path,
                    mode: e.mode,
                    kind,
                    sha: e.sha,
                    size: e.size,
                })
            })
            .collect::<RemoteResult<Vec<_>>>()?;
        Ok(Tree {
            sha: wire.sha,
            entries,
            truncated: wire.truncated,
        })
    }
}

/// The error text of a tree GitHub cut short that cannot be finished (even
/// one directory's own listing is cut): see [`complete_tree`].
pub const TREE_TOO_LARGE: &str = "tree too large to list completely";

/// The whole tree of `git_ref` with no entry lost, even when GitHub cuts
/// the recursive listing short (`truncated`): the cut listing is dropped
/// and the tree is walked one level at a time, each directory by its own
/// sha, recursively again below a directory whose own listing is cut. Each
/// path is listed once. The result is never `truncated`. A repo with no
/// commit answers `Unexpected { status: 409 }`, which is passed on.
pub async fn full_tree(
    adapter: &dyn GithubAdapter,
    repo: &RepoRef,
    git_ref: &str,
) -> RemoteResult<Tree> {
    walk_tree(adapter, repo, git_ref, false).await
}

/// [`full_tree`], except that a directory whose own one-level listing GitHub
/// cuts short is an error (`BadResponse(`[`TREE_TOO_LARGE`]`)`) instead of a
/// listing with entries missing: a caller that must not store a part of a
/// tree as the whole (the listing of a whole-account source) uses this.
pub async fn complete_tree(
    adapter: &dyn GithubAdapter,
    repo: &RepoRef,
    git_ref: &str,
) -> RemoteResult<Tree> {
    walk_tree(adapter, repo, git_ref, true).await
}

async fn walk_tree(
    adapter: &dyn GithubAdapter,
    repo: &RepoRef,
    git_ref: &str,
    strict: bool,
) -> RemoteResult<Tree> {
    let first = adapter.list_tree(repo, git_ref).await?;
    if !first.truncated {
        return Ok(first);
    }
    let root = adapter.list_tree_level(repo, git_ref).await?;
    if strict && root.truncated {
        return Err(RemoteError::BadResponse(TREE_TOO_LARGE));
    }
    let mut entries: std::collections::BTreeMap<String, TreeEntry> =
        std::collections::BTreeMap::new();
    // (directory path, directory tree sha), still to list.
    let mut pending: Vec<(String, String)> = Vec::new();
    for e in root.entries {
        if e.kind == TreeEntryKind::Tree {
            pending.push((e.path.clone(), e.sha.clone()));
        }
        entries.insert(e.path.clone(), e);
    }
    while let Some((dir, sha)) = pending.pop() {
        let sub = adapter.list_tree(repo, &sha).await?;
        let (listing, cut) = if sub.truncated {
            let level = adapter.list_tree_level(repo, &sha).await?;
            if strict && level.truncated {
                return Err(RemoteError::BadResponse(TREE_TOO_LARGE));
            }
            (level, true)
        } else {
            (sub, false)
        };
        for e in listing.entries {
            let path = format!("{dir}/{}", e.path);
            if cut && e.kind == TreeEntryKind::Tree {
                pending.push((path.clone(), e.sha.clone()));
            }
            entries.insert(path.clone(), TreeEntry { path, ..e });
        }
    }
    Ok(Tree {
        sha: root.sha,
        entries: entries.into_values().collect(),
        truncated: false,
    })
}

impl GithubAdapter for GithubClient {
    fn whoami(&self) -> BoxFut<'_, RemoteResult<GithubUser>> {
        Box::pin(self.json("/user".to_string(), "user"))
    }

    fn list_account_repos(&self, page: u32) -> BoxFut<'_, RemoteResult<AccountReposPage>> {
        Box::pin(async move {
            if page == 0 {
                return Err(RemoteError::InvalidInput("page"));
            }
            let reply = self.core.get(account_list_request(page, None)).await?;
            account_page(&reply.headers, &reply.body, page)
        })
    }

    fn poll_account_list<'a>(
        &'a self,
        etag: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<Conditional<AccountListHead>>> {
        Box::pin(async move {
            let reply = self.core.get(account_list_request(1, etag)).await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            let page = account_page(&reply.headers, &reply.body, 1)?;
            let etag = reply
                .headers
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(Conditional::Modified(AccountListHead { page, etag }))
        })
    }

    fn get_repo<'a>(&'a self, repo: &'a RepoRef) -> BoxFut<'a, RemoteResult<RepoInfo>> {
        Box::pin(self.json(repo.path(), "repository"))
    }

    fn list_tree<'a>(
        &'a self,
        repo: &'a RepoRef,
        git_ref: &'a str,
    ) -> BoxFut<'a, RemoteResult<Tree>> {
        Box::pin(self.tree(repo, git_ref, true))
    }

    fn list_tree_level<'a>(
        &'a self,
        repo: &'a RepoRef,
        tree_sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<Tree>> {
        Box::pin(self.tree(repo, tree_sha, false))
    }

    fn get_blob<'a>(
        &'a self,
        repo: &'a RepoRef,
        sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<Vec<u8>>> {
        Box::pin(async move {
            if !is_hex_sha(sha) {
                return Err(RemoteError::InvalidInput("blob sha"));
            }
            let reply = self
                .core
                .get(Request {
                    path: format!("{}/git/blobs/{sha}", repo.path()),
                    accept: Some(RAW),
                    ..Request::default()
                })
                .await?;
            Ok(reply.body)
        })
    }

    fn stream_blob<'a>(
        &'a self,
        repo: &'a RepoRef,
        sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<BodyStream>> {
        Box::pin(async move {
            if !is_hex_sha(sha) {
                return Err(RemoteError::InvalidInput("blob sha"));
            }
            self.core
                .stream(Request {
                    path: format!("{}/git/blobs/{sha}", repo.path()),
                    accept: Some(RAW),
                    ..Request::default()
                })
                .await
        })
    }

    fn get_file<'a>(
        &'a self,
        repo: &'a RepoRef,
        path: &'a str,
        git_ref: &'a str,
    ) -> BoxFut<'a, RemoteResult<Vec<u8>>> {
        Box::pin(async move {
            if git_ref.is_empty() || git_ref.chars().any(|c| c.is_control()) {
                return Err(RemoteError::InvalidInput("ref"));
            }
            let reply = self
                .core
                .get(Request {
                    path: format!("{}/contents/{}", repo.path(), encode_path(path)?),
                    query: vec![("ref", git_ref.to_string())],
                    accept: Some(RAW),
                    ..Request::default()
                })
                .await?;
            Ok(reply.body)
        })
    }

    fn stream_tarball<'a>(
        &'a self,
        repo: &'a RepoRef,
        sha: &'a str,
    ) -> BoxFut<'a, RemoteResult<BodyStream>> {
        Box::pin(async move {
            // A full commit sha only: a branch name or `HEAD` would let the
            // bytes be another commit than the one listed.
            if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(RemoteError::InvalidInput("commit sha"));
            }
            self.core
                .stream_via_redirect(Request {
                    path: format!("{}/tarball/{sha}", repo.path()),
                    accept: Some(JSON),
                    ..Request::default()
                })
                .await
        })
    }

    fn poll_ref<'a>(
        &'a self,
        repo: &'a RepoRef,
        git_ref: &'a str,
        etag: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<Conditional<RefHead>>> {
        Box::pin(async move {
            let reply = self
                .core
                .get(Request {
                    path: format!("{}/commits/{}", repo.path(), ref_path(git_ref)?),
                    accept: Some(SHA_ONLY),
                    if_none_match: etag.map(str::to_string),
                    ..Request::default()
                })
                .await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            let sha = String::from_utf8(reply.body)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| is_hex_sha(s))
                .ok_or(RemoteError::BadResponse("commit sha"))?;
            let etag = reply
                .headers
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(Conditional::Modified(RefHead { sha, etag }))
        })
    }
}
