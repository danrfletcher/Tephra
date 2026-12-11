//! The fake GitHub server: the REST routes [`crate::github::GithubClient`]
//! uses, over an in-memory set of repos.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::{Json, Path, Query, State};
use axum::http::{header, HeaderMap};
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::Router;
use serde_json::json;

use super::{etagged, fake_sha, json_response, serve, with_header, Common, Flavor, Served};
use crate::clock::{Clock, SystemClock};

/// How the fake rate-limits, in GitHub's styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubLimit {
    /// 403 with `Retry-After`.
    RetryAfter403,
    /// 429 with `Retry-After`.
    RetryAfter429,
    /// 403 with `x-ratelimit-remaining: 0` and `x-ratelimit-reset`.
    Reset403,
    /// 403 whose body names a secondary rate limit, with no rate headers.
    Secondary403,
}

const SECONDARY_TEXT: &str =
    "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.";

fn error_body(status: u16) -> Response {
    let message = match status {
        401 => "Bad credentials",
        403 => "Resource not accessible by integration",
        404 => "Not Found",
        429 => "Too Many Requests",
        500..=599 => "Server Error",
        _ => "Error",
    };
    json_response(status, &json!({ "message": message }))
}

fn limited(style: &GithubLimit, secs: u64, now: u64) -> Response {
    match style {
        GithubLimit::RetryAfter403 => with_header(
            json_response(403, &json!({ "message": SECONDARY_TEXT })),
            "retry-after",
            &secs.to_string(),
        ),
        GithubLimit::RetryAfter429 => with_header(
            json_response(429, &json!({ "message": "Too Many Requests" })),
            "retry-after",
            &secs.to_string(),
        ),
        GithubLimit::Reset403 => {
            let r = json_response(403, &json!({ "message": "API rate limit exceeded" }));
            let r = with_header(r, "x-ratelimit-limit", "60");
            let r = with_header(r, "x-ratelimit-remaining", "0");
            with_header(r, "x-ratelimit-reset", &(now + secs).to_string())
        }
        GithubLimit::Secondary403 => json_response(403, &json!({ "message": SECONDARY_TEXT })),
    }
}

enum TreeNode {
    Blob {
        mode: String,
        sha: String,
        size: usize,
    },
    Dir {
        sha: String,
    },
    Commit {
        sha: String,
    },
}

struct Branch {
    files: BTreeMap<String, Vec<u8>>,
    /// A git file mode other than `100644` (a symlink is `120000`, an
    /// executable `100755`), by path.
    modes: BTreeMap<String, String>,
    /// Submodule entries (mode `160000`, type `commit`): path to the
    /// commit sha in the other repo. Nothing is ever served for them.
    submodules: BTreeMap<String, String>,
    /// Counts commits, so every change gives a new head sha.
    commits: u64,
    /// Every commit the branch has had, oldest first (what the commit
    /// routes of PR-14 answer from).
    log: Vec<LogRec>,
    /// Set: a ref update of this branch is refused the way branch
    /// protection refuses it.
    protection: Option<Protection>,
    /// Pushes made by someone else just before the next ref update of this
    /// branch is looked at: a branch tip that moved under a fix.
    before_ref_update: Vec<(String, Vec<u8>)>,
}

/// One commit of a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCommit {
    pub sha: String,
    pub parent: Option<String>,
    pub message: String,
    pub tree: String,
    /// The paths the commit changed.
    pub changed: Vec<String>,
}

type LogRec = FakeCommit;

/// How the fake refuses a ref update of a protected branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// 422 `Protected branch update failed`.
    Unprocessable422,
    /// 403 with no rate-limit headers.
    Forbidden403,
}

/// Objects created by the write routes and not yet part of a branch.
#[derive(Default)]
struct Created {
    /// `(repo, blob sha)` to bytes.
    blobs: BTreeMap<(String, String), Vec<u8>>,
    /// `(repo, tree sha)` to the tree it makes.
    trees: BTreeMap<(String, String), TreeObj>,
    /// `(repo, commit sha)` to the commit.
    commits: BTreeMap<(String, String), CommitObj>,
}

struct TreeObj {
    files: BTreeMap<String, Vec<u8>>,
    modes: BTreeMap<String, String>,
    submodules: BTreeMap<String, String>,
    changed: Vec<String>,
}

struct CommitObj {
    tree: TreeObj,
    message: String,
    parent: String,
    commits_after: u64,
}

struct Repo {
    id: u64,
    default_branch: String,
    branches: BTreeMap<String, Branch>,
    /// The token cannot see it: every route is a 404.
    hidden: bool,
    /// Every route is a 301 to this location.
    moved_to: Option<String>,
    /// A repo with no commit: GitHub answers 409 to the tree and commit
    /// routes, though the repo itself exists.
    empty: bool,
    /// Shown by the account list as a fork.
    fork: bool,
    /// Shown by the account list as archived.
    archived: bool,
    /// `permissions.push` in the account list.
    can_push: bool,
    /// `pushed_at` in the account list.
    pushed_at: Option<String>,
    /// Every route of the repo answers this status (a 403 is the SAML kind,
    /// a 451 the blocked kind), though the account list still names it.
    fail: Option<u16>,
    /// A recursive tree of this repo longer than this is cut and says
    /// `truncated` (the fake-wide limit applies when this is `None`).
    tree_limit: Option<usize>,
    /// Every tree listing of this repo, one level or recursive, is cut and
    /// says `truncated`: a tree that cannot be completed.
    unlistable: bool,
}

struct State_ {
    login: String,
    next_id: u64,
    repos: BTreeMap<String, Repo>,
    /// A recursive tree longer than this is cut and says `truncated`.
    tree_limit: Option<usize>,
    created: Created,
    /// Owners the account list shows as organisations (any other owner is a
    /// user).
    org_owners: BTreeSet<String>,
    /// How long a tree read takes before it answers.
    tree_delay: std::time::Duration,
    /// Tree reads being answered now, and the most there ever were.
    trees_in_flight: usize,
    max_trees_in_flight: usize,
}

impl Branch {
    fn new(commits: u64) -> Branch {
        let mut b = Branch {
            files: BTreeMap::new(),
            modes: BTreeMap::new(),
            submodules: BTreeMap::new(),
            commits,
            log: Vec::new(),
            protection: None,
            before_ref_update: Vec::new(),
        };
        b.record("initial", Vec::new());
        b
    }

    /// Notes the commit the branch is at now.
    fn record(&mut self, message: &str, changed: Vec<String>) {
        let parent = self.log.last().map(|r| r.sha.clone());
        let rec = LogRec {
            sha: self.head_sha(),
            parent,
            message: message.to_string(),
            tree: self.tree_sha(),
            changed,
        };
        self.log.push(rec);
    }

    /// Every entry below `dir` (`""` is the root): `(path from the root,
    /// is a directory, mode, sha, size)`, directories included, in path
    /// order.
    fn entries_under(&self, dir: &str) -> Vec<(String, TreeNode)> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut dirs = BTreeSet::new();
        let mut out: Vec<(String, TreeNode)> = Vec::new();
        for (path, bytes) in &self.files {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let mut at = 0;
            while let Some(i) = rest[at..].find('/') {
                dirs.insert(format!("{prefix}{}", &rest[..at + i]));
                at += i + 1;
            }
            let mode = self
                .modes
                .get(path)
                .cloned()
                .unwrap_or_else(|| "100644".to_string());
            out.push((
                path.clone(),
                TreeNode::Blob {
                    mode,
                    sha: crate::github::git_blob_sha(bytes),
                    size: bytes.len(),
                },
            ));
        }
        for (path, sha) in &self.submodules {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let mut at = 0;
            while let Some(i) = rest[at..].find('/') {
                dirs.insert(format!("{prefix}{}", &rest[..at + i]));
                at += i + 1;
            }
            out.push((path.clone(), TreeNode::Commit { sha: sha.clone() }));
        }
        for d in dirs {
            let sha = self.dir_sha(&d);
            out.push((d, TreeNode::Dir { sha }));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The sha of the directory `dir` (`""` is the root tree), over
    /// everything below it.
    fn dir_sha(&self, dir: &str) -> String {
        if dir.is_empty() {
            return self.tree_sha();
        }
        let mut parts: Vec<Vec<u8>> = vec![b"tree".to_vec(), dir.as_bytes().to_vec()];
        let prefix = format!("{dir}/");
        for (path, bytes) in &self.files {
            if path.starts_with(&prefix) {
                parts.push(path.as_bytes().to_vec());
                parts.push(crate::github::git_blob_sha(bytes).into_bytes());
            }
        }
        for (path, sha) in &self.submodules {
            if path.starts_with(&prefix) {
                parts.push(path.as_bytes().to_vec());
                parts.push(sha.as_bytes().to_vec());
            }
        }
        let refs: Vec<&[u8]> = parts.iter().map(|p| p.as_slice()).collect();
        fake_sha(&refs)
    }

    fn tree_sha(&self) -> String {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        for (path, bytes) in &self.files {
            parts.push(path.as_bytes().to_vec());
            parts.push(crate::github::git_blob_sha(bytes).into_bytes());
            if let Some(mode) = self.modes.get(path) {
                parts.push(mode.as_bytes().to_vec());
            }
        }
        for (path, sha) in &self.submodules {
            parts.push(path.as_bytes().to_vec());
            parts.push(sha.as_bytes().to_vec());
        }
        let refs: Vec<&[u8]> = parts.iter().map(|p| p.as_slice()).collect();
        fake_sha(&refs)
    }

    fn head_sha(&self) -> String {
        fake_sha(&[
            b"commit",
            self.tree_sha().as_bytes(),
            self.commits.to_string().as_bytes(),
        ])
    }
}

/// The fake GitHub. Dropping it closes the port.
pub struct FakeGithub {
    base_url: String,
    state: Arc<Mutex<State_>>,
    common: Arc<Common<GithubLimit>>,
    _served: Served,
}

type Shared = (Arc<Mutex<State_>>,);

impl FakeGithub {
    /// Starts on `127.0.0.1:0` with the wall clock.
    pub async fn start() -> FakeGithub {
        Self::start_with_clock(Arc::new(SystemClock)).await
    }

    /// Starts with `clock` as the time source for rate-limit windows.
    pub async fn start_with_clock(clock: Arc<dyn Clock>) -> FakeGithub {
        let state = Arc::new(Mutex::new(State_ {
            login: "fake-user".to_string(),
            next_id: 1000,
            repos: BTreeMap::new(),
            tree_limit: None,
            created: Created::default(),
            org_owners: BTreeSet::new(),
            tree_delay: std::time::Duration::ZERO,
            trees_in_flight: 0,
            max_trees_in_flight: 0,
        }));
        let common = Arc::new(Common::new(
            clock,
            Flavor {
                unauthorized: || error_body(401),
                error: error_body,
                limited,
            },
        ));
        let router = Router::new()
            .route("/user", get(user))
            .route("/user/repos", get(user_repos))
            .route("/repos/{owner}/{repo}", get(repo_info))
            .route("/repos/{owner}/{repo}/git/trees/{*git_ref}", get(tree))
            .route("/repos/{owner}/{repo}/git/blobs/{sha}", get(blob))
            .route("/repos/{owner}/{repo}/contents/{*path}", get(contents))
            .route("/repos/{owner}/{repo}/commits/{*git_ref}", get(commit))
            .route("/repos/{owner}/{repo}/commits", get(commit_list))
            .route("/repos/{owner}/{repo}/git/commits/{sha}", get(git_commit))
            .route("/repos/{owner}/{repo}/git/blobs", post(create_blob))
            .route("/repos/{owner}/{repo}/git/trees", post(create_tree))
            .route("/repos/{owner}/{repo}/git/commits", post(create_commit))
            .route(
                "/repos/{owner}/{repo}/git/refs/{*git_ref}",
                patch(update_ref),
            )
            .with_state((state.clone(),));
        let served = serve(router, common.clone()).await;
        FakeGithub {
            base_url: format!("http://{}", served.addr),
            state,
            common,
            _served: served,
        }
    }

    super::scripting_methods!(GithubLimit);

    fn state(&self) -> MutexGuard<'_, State_> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The login `GET /user` answers with.
    pub fn set_login(&self, login: &str) {
        self.state().login = login.to_string();
    }

    /// Adds an empty repo `owner/name` with this default branch.
    pub fn add_repo(&self, full_name: &str, default_branch: &str) {
        let mut state = self.state();
        let id = state.next_id;
        state.next_id += 1;
        let mut branches = BTreeMap::new();
        branches.insert(default_branch.to_string(), Branch::new(1));
        state.repos.insert(
            full_name.to_string(),
            Repo {
                id,
                default_branch: default_branch.to_string(),
                branches,
                hidden: false,
                moved_to: None,
                empty: false,
                fork: false,
                archived: false,
                can_push: true,
                pushed_at: Some("2026-01-01T00:00:00Z".to_string()),
                fail: None,
                tree_limit: None,
                unlistable: false,
            },
        );
    }

    fn repo_mut<T>(&self, full_name: &str, f: impl FnOnce(&mut Repo) -> T) -> T {
        let mut state = self.state();
        f(state.repos.get_mut(full_name).expect("repo was added"))
    }

    /// The account list shows the repo as a fork (`fork: true`).
    pub fn set_fork(&self, full_name: &str, fork: bool) {
        self.repo_mut(full_name, |r| r.fork = fork);
    }

    /// The account list shows the repo as archived.
    pub fn set_archived(&self, full_name: &str, archived: bool) {
        self.repo_mut(full_name, |r| r.archived = archived);
    }

    /// `permissions.push` of the repo in the account list.
    pub fn set_can_push(&self, full_name: &str, can_push: bool) {
        self.repo_mut(full_name, |r| r.can_push = can_push);
    }

    /// `pushed_at` of the repo in the account list.
    pub fn set_pushed_at(&self, full_name: &str, pushed_at: Option<&str>) {
        self.repo_mut(full_name, |r| r.pushed_at = pushed_at.map(str::to_string));
    }

    /// The account list shows repos of `owner` as owned by an organisation
    /// (`owner.type` is `Organization`); every other owner is a `User`.
    pub fn set_org_owner(&self, owner: &str, is_org: bool) {
        let mut state = self.state();
        if is_org {
            state.org_owners.insert(owner.to_string());
        } else {
            state.org_owners.remove(owner);
        }
    }

    /// Every route of the repo answers `status` (`None` lifts it) while the
    /// account list still names it: a 403 is the one an organisation's SAML
    /// enforcement gives, a 451 the one a blocked repository gives.
    pub fn fail_repo(&self, full_name: &str, status: Option<u16>) {
        self.repo_mut(full_name, |r| r.fail = status);
    }

    /// Cuts every recursive tree of this repo longer than `limit` entries
    /// (see [`FakeGithub::set_tree_limit`], which is for every repo).
    pub fn set_repo_tree_limit(&self, full_name: &str, limit: Option<usize>) {
        self.repo_mut(full_name, |r| r.tree_limit = limit);
    }

    /// Every tree listing of the repo, one directory or the whole, is cut
    /// short and says `truncated`: a tree that can never be completed.
    pub fn set_repo_unlistable(&self, full_name: &str, unlistable: bool) {
        self.repo_mut(full_name, |r| r.unlistable = unlistable);
    }

    /// How long every tree read takes to answer (for a test of how many are
    /// in flight at once).
    pub fn set_tree_delay(&self, delay: std::time::Duration) {
        self.state().tree_delay = delay;
    }

    /// The most tree reads that were being answered at one moment.
    pub fn max_trees_in_flight(&self) -> usize {
        self.state().max_trees_in_flight
    }

    /// The repos the account list names, in the order it names them.
    pub fn account_repo_names(&self) -> Vec<String> {
        let state = self.state();
        listed_names(&state)
    }

    /// An account like Dan's: signed in as `danrfletcher`, 209 repos
    /// reachable. Owned: 160 (20 forks, one archived `archived-old`, one
    /// empty `empty-repo`), organisation `northcoders` 30, organisation
    /// `nueral-dev` 18, and one collaborator repo `friend/shared-notes`
    /// (a user's, not an organisation's). Each repo has a `README.md`
    /// (the empty one has nothing).
    pub fn seed_whole_account(&self) {
        self.set_login("danrfletcher");
        self.set_org_owner("northcoders", true);
        self.set_org_owner("nueral-dev", true);
        let add = |full: &str| {
            self.add_repo(full, "main");
            self.put_file(full, "main", "README.md", format!("# {full}\n").as_bytes());
        };
        for i in 0..158 {
            add(&format!("danrfletcher/repo-{i:03}"));
        }
        add("danrfletcher/archived-old");
        self.set_archived("danrfletcher/archived-old", true);
        self.set_can_push("danrfletcher/archived-old", false);
        self.add_repo("danrfletcher/empty-repo", "main");
        self.set_empty("danrfletcher/empty-repo", true);
        for i in 0..30 {
            add(&format!("northcoders/course-{i:02}"));
        }
        for i in 0..18 {
            add(&format!("nueral-dev/service-{i:02}"));
        }
        add("friend/shared-notes");
        for i in 0..20 {
            self.set_fork(&format!("danrfletcher/repo-{i:03}"), true);
        }
    }

    /// Makes the repo one with no commit at all: the tree and commit
    /// routes answer 409 ("Git Repository is empty."), as GitHub does.
    pub fn set_empty(&self, full_name: &str, empty: bool) {
        self.state()
            .repos
            .get_mut(full_name)
            .expect("repo was added")
            .empty = empty;
    }

    /// Cuts every recursive tree longer than `limit` entries and marks
    /// it `truncated: true`, as GitHub does for a very large repo. A
    /// non-recursive tree (one directory) is never cut.
    pub fn set_tree_limit(&self, limit: Option<usize>) {
        self.state().tree_limit = limit;
    }

    /// Writes a symlink (mode `120000`; the blob is the target path).
    /// Returns the new head sha.
    pub fn put_symlink(&self, full_name: &str, branch: &str, path: &str, target: &str) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo
            .branches
            .entry(branch.to_string())
            .or_insert_with(|| Branch::new(0));
        b.files.insert(path.to_string(), target.as_bytes().to_vec());
        b.modes.insert(path.to_string(), "120000".to_string());
        b.commits += 1;
        b.record("update", vec![path.to_string()]);
        b.head_sha()
    }

    /// Writes an executable file (mode `100755`). Returns the new head sha.
    pub fn put_executable(
        &self,
        full_name: &str,
        branch: &str,
        path: &str,
        bytes: &[u8],
    ) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo
            .branches
            .entry(branch.to_string())
            .or_insert_with(|| Branch::new(0));
        b.files.insert(path.to_string(), bytes.to_vec());
        b.modes.insert(path.to_string(), "100755".to_string());
        b.commits += 1;
        b.record("update", vec![path.to_string()]);
        b.head_sha()
    }

    /// Writes a submodule entry (mode `160000`, type `commit`). Returns
    /// the new head sha.
    pub fn put_submodule(
        &self,
        full_name: &str,
        branch: &str,
        path: &str,
        commit_sha: &str,
    ) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo
            .branches
            .entry(branch.to_string())
            .or_insert_with(|| Branch::new(0));
        b.submodules
            .insert(path.to_string(), commit_sha.to_string());
        b.commits += 1;
        b.record("update", vec![path.to_string()]);
        b.head_sha()
    }

    /// Writes a file on a branch (creating the branch if need be) as a
    /// new commit; returns the new head sha.
    pub fn put_file(&self, full_name: &str, branch: &str, path: &str, bytes: &[u8]) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo
            .branches
            .entry(branch.to_string())
            .or_insert_with(|| Branch::new(0));
        b.files.insert(path.to_string(), bytes.to_vec());
        b.modes.remove(path);
        b.commits += 1;
        b.record("update", vec![path.to_string()]);
        b.head_sha()
    }

    /// Writes many files as ONE commit (creating the branch if need be);
    /// returns the new head sha. `put_file` hashes the whole tree for its
    /// return value, so building a repo of thousands of files with it is
    /// quadratic: use this for a big fixture.
    pub fn put_files<'a>(
        &self,
        full_name: &str,
        branch: &str,
        files: impl IntoIterator<Item = (String, &'a [u8])>,
    ) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo
            .branches
            .entry(branch.to_string())
            .or_insert_with(|| Branch::new(0));
        let mut changed = Vec::new();
        for (path, bytes) in files {
            b.modes.remove(&path);
            changed.push(path.clone());
            b.files.insert(path, bytes.to_vec());
        }
        b.commits += 1;
        b.record("update", changed);
        b.head_sha()
    }

    /// Renames files in ONE commit, as a push of a `git mv` is: each
    /// `(old, new)` path is removed and added with the same bytes (and mode).
    /// Returns the new head sha.
    pub fn rename_files(&self, full_name: &str, branch: &str, pairs: &[(&str, &str)]) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo.branches.get_mut(branch).expect("branch exists");
        let mut changed = Vec::new();
        for (old, new) in pairs {
            let bytes = b.files.remove(*old).expect("the old path exists");
            b.files.insert((*new).to_string(), bytes);
            if let Some(mode) = b.modes.remove(*old) {
                b.modes.insert((*new).to_string(), mode);
            }
            changed.push((*old).to_string());
            changed.push((*new).to_string());
        }
        b.commits += 1;
        b.record("update", changed);
        b.head_sha()
    }

    /// Removes a file from a branch as a new commit; returns the head sha.
    pub fn remove_file(&self, full_name: &str, branch: &str, path: &str) -> String {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        let b = repo.branches.get_mut(branch).expect("branch exists");
        b.files.remove(path);
        b.commits += 1;
        b.record("update", vec![path.to_string()]);
        b.head_sha()
    }

    /// Makes ref updates of `branch` fail the way branch protection does
    /// (`None` lifts it). Everything else about the branch is unchanged.
    pub fn protect_branch(&self, full_name: &str, branch: &str, how: Option<Protection>) {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        repo.branches
            .get_mut(branch)
            .expect("branch exists")
            .protection = how;
    }

    /// Someone else pushes `path` just before the next ref update of
    /// `branch` is looked at: the tip moves under whoever was about to
    /// update it.
    pub fn push_before_next_ref_update(
        &self,
        full_name: &str,
        branch: &str,
        path: &str,
        bytes: &[u8],
    ) {
        let mut state = self.state();
        let repo = state.repos.get_mut(full_name).expect("repo was added");
        repo.branches
            .get_mut(branch)
            .expect("branch exists")
            .before_ref_update
            .push((path.to_string(), bytes.to_vec()));
    }

    /// Every commit of a branch, oldest first (the first is the empty
    /// start of the fake).
    pub fn commits(&self, full_name: &str, branch: &str) -> Vec<FakeCommit> {
        self.state().repos[full_name].branches[branch].log.clone()
    }

    /// The bytes of a file at the tip of a branch.
    pub fn file(&self, full_name: &str, branch: &str, path: &str) -> Option<Vec<u8>> {
        self.state().repos[full_name].branches[branch]
            .files
            .get(path)
            .cloned()
    }

    /// The git mode of every file at the tip of a branch (`100644` unless
    /// the file is an executable or a symlink), by path.
    pub fn modes(
        &self,
        full_name: &str,
        branch: &str,
    ) -> std::collections::BTreeMap<String, String> {
        let state = self.state();
        let b = &state.repos[full_name].branches[branch];
        b.files
            .keys()
            .map(|p| {
                (
                    p.clone(),
                    b.modes
                        .get(p)
                        .cloned()
                        .unwrap_or_else(|| "100644".to_string()),
                )
            })
            .collect()
    }

    /// Every file path at the tip of a branch, in order.
    pub fn paths(&self, full_name: &str, branch: &str) -> Vec<String> {
        self.state().repos[full_name].branches[branch]
            .files
            .keys()
            .cloned()
            .collect()
    }

    /// The head sha of a branch.
    pub fn head_sha(&self, full_name: &str, branch: &str) -> String {
        let state = self.state();
        state.repos[full_name].branches[branch].head_sha()
    }

    /// The blob sha of this content: what `git hash-object` prints, and what the
    /// fake gives the file in its trees.
    pub fn blob_sha(bytes: &[u8]) -> String {
        crate::github::git_blob_sha(bytes)
    }

    /// A repo the token cannot see: GitHub answers 404 for a private repo
    /// without access, exactly as for one that does not exist.
    pub fn set_hidden(&self, full_name: &str, hidden: bool) {
        self.state()
            .repos
            .get_mut(full_name)
            .expect("repo was added")
            .hidden = hidden;
    }

    /// Every route of this repo answers 301 with this `Location`.
    pub fn move_repo(&self, full_name: &str, location: &str) {
        self.state()
            .repos
            .get_mut(full_name)
            .expect("repo was added")
            .moved_to = Some(location.to_string());
    }

    /// Forgets a scripted move.
    pub fn clear_move(&self, full_name: &str) {
        self.state()
            .repos
            .get_mut(full_name)
            .expect("repo was added")
            .moved_to = None;
    }
}

/// A response that ends a handler early; boxed because a `Response` is
/// large for an `Err`.
type Early = Box<Response>;

fn not_found() -> Early {
    Box::new(error_body(404))
}

/// Finds the repo, or the 404 / 301 a caller should get instead.
fn with_repo<T>(
    shared: &Shared,
    owner: &str,
    repo: &str,
    f: impl FnOnce(&Repo) -> Result<T, Early>,
) -> Result<T, Early> {
    let state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
    let Some(r) = state.repos.get(&format!("{owner}/{repo}")) else {
        return Err(not_found());
    };
    if let Some(location) = &r.moved_to {
        let mut response = json_response(301, &json!({ "message": "Moved Permanently" }));
        response = with_header(response, "location", location);
        return Err(Box::new(response));
    }
    if r.hidden {
        return Err(not_found());
    }
    if let Some(status) = r.fail {
        return Err(Box::new(repo_failure(status)));
    }
    f(r)
}

/// What a repo scripted to fail answers.
fn repo_failure(status: u16) -> Response {
    let message = match status {
        403 => {
            "Resource protected by organization SAML enforcement. You must grant your \
                Personal Access token access to this organization."
        }
        451 => "Repository access blocked",
        _ => return error_body(status),
    };
    json_response(status, &json!({ "message": message }))
}

fn resolve<'a>(repo: &'a Repo, git_ref: &str) -> Option<&'a Branch> {
    if git_ref == "HEAD" {
        return repo.branches.get(&repo.default_branch);
    }
    if let Some(b) = repo.branches.get(git_ref) {
        return Some(b);
    }
    repo.branches.values().find(|b| b.head_sha() == git_ref)
}

fn unwrap(result: Result<Response, Early>) -> Response {
    match result {
        Ok(r) => r,
        Err(r) => *r,
    }
}

async fn user(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    let login = shared
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .login
        .clone();
    let body = json!({ "login": login, "id": 1 }).to_string().into_bytes();
    etagged(&headers, "application/json", body)
}

/// The names the account list shows, in order: every repo the token can
/// see (a hidden one is not named), by full name.
fn listed_names(state: &State_) -> Vec<String> {
    state
        .repos
        .iter()
        .filter(|(_, r)| !r.hidden)
        .map(|(name, _)| name.clone())
        .collect()
}

/// `GET /user/repos`: the repos the token's user can reach, `per_page` (at
/// most 100, 30 when not given) to a `page`.
async fn user_repos(
    State(shared): State<Shared>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let per_page = query
        .get("per_page")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(30)
        .clamp(1, 100);
    let page = query
        .get("page")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
    let body: Vec<serde_json::Value> = listed_names(&state)
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .map(|full| {
            let r = &state.repos[&full];
            let (owner, name) = full.split_once('/').unwrap_or((&full, ""));
            let kind = if state.org_owners.contains(owner) {
                "Organization"
            } else {
                "User"
            };
            json!({
                "id": r.id,
                "name": name,
                "full_name": full,
                "owner": { "login": owner, "type": kind },
                "private": false,
                "fork": r.fork,
                "archived": r.archived,
                "default_branch": r.default_branch,
                "pushed_at": r.pushed_at,
                "permissions": { "admin": false, "push": r.can_push, "pull": true },
            })
        })
        .collect();
    drop(state);
    etagged(
        &headers,
        "application/json",
        serde_json::Value::Array(body).to_string().into_bytes(),
    )
}

async fn repo_info(
    State(shared): State<Shared>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        let body = json!({
            "id": r.id,
            "full_name": format!("{owner}/{repo}"),
            "default_branch": r.default_branch,
            "private": r.hidden,
        });
        Ok(etagged(
            &headers,
            "application/json",
            body.to_string().into_bytes(),
        ))
    }))
}

/// The branch and directory a `/git/trees/{ref}` names: a branch, `HEAD`
/// or a head sha is that branch's root; a directory's tree sha is that
/// directory of the branch that has it.
fn resolve_tree<'a>(repo: &'a Repo, git_ref: &str) -> Option<(&'a Branch, String)> {
    if let Some(b) = resolve(repo, git_ref) {
        return Some((b, String::new()));
    }
    for b in repo.branches.values() {
        if b.tree_sha() == git_ref {
            return Some((b, String::new()));
        }
        for (path, node) in b.entries_under("") {
            if let TreeNode::Dir { sha } = node {
                if sha == git_ref {
                    return Some((b, path));
                }
            }
        }
    }
    None
}

async fn tree(
    State(shared): State<Shared>,
    Path((owner, repo, git_ref)): Path<(String, String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let (global_limit, delay) = {
        let mut state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        state.trees_in_flight += 1;
        state.max_trees_in_flight = state.max_trees_in_flight.max(state.trees_in_flight);
        (state.tree_limit, state.tree_delay)
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let recursive = query.contains_key("recursive");
    let answer = unwrap(with_repo(&shared, &owner, &repo, |r| {
        let limit = r.tree_limit.or(global_limit);
        if r.empty {
            return Err(Box::new(json_response(
                409,
                &json!({ "message": "Git Repository is empty." }),
            )));
        }
        let Some((branch, dir)) = resolve_tree(r, &git_ref) else {
            return Err(not_found());
        };
        let strip = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut entries = Vec::new();
        for (path, node) in branch.entries_under(&dir) {
            let rel = path.strip_prefix(&strip).unwrap_or(&path).to_string();
            if !recursive && rel.contains('/') {
                continue;
            }
            entries.push(match node {
                TreeNode::Blob { mode, sha, size } => {
                    json!({ "path": rel, "mode": mode, "type": "blob", "sha": sha, "size": size })
                }
                TreeNode::Dir { sha } => {
                    json!({ "path": rel, "mode": "040000", "type": "tree", "sha": sha })
                }
                TreeNode::Commit { sha } => {
                    json!({ "path": rel, "mode": "160000", "type": "commit", "sha": sha })
                }
            });
        }
        entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        let mut truncated = false;
        if let Some(limit) = limit.filter(|_| recursive) {
            if entries.len() > limit {
                entries.truncate(limit);
                truncated = true;
            }
        }
        if r.unlistable && entries.len() > 1 {
            entries.truncate(1);
            truncated = true;
        }
        let sha = if dir.is_empty() {
            branch.tree_sha()
        } else {
            branch.dir_sha(&dir)
        };
        let body = json!({ "sha": sha, "tree": entries, "truncated": truncated });
        Ok(etagged(
            &headers,
            "application/json",
            body.to_string().into_bytes(),
        ))
    }));
    shared
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trees_in_flight -= 1;
    answer
}

async fn blob(
    State(shared): State<Shared>,
    Path((owner, repo, sha)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        let found = r
            .branches
            .values()
            .flat_map(|b| b.files.values())
            .find(|bytes| crate::github::git_blob_sha(bytes) == sha);
        match found {
            Some(bytes) => Ok(etagged(&headers, "application/octet-stream", bytes.clone())),
            None => Err(not_found()),
        }
    }))
}

async fn contents(
    State(shared): State<Shared>,
    Path((owner, repo, path)): Path<(String, String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        let git_ref = query.get("ref").map(String::as_str).unwrap_or("HEAD");
        let Some(branch) = resolve(r, git_ref) else {
            return Err(not_found());
        };
        match branch.files.get(&path) {
            Some(bytes) => Ok(etagged(
                &headers,
                "application/vnd.github.raw+json",
                bytes.clone(),
            )),
            None => Err(not_found()),
        }
    }))
}

async fn commit(
    State(shared): State<Shared>,
    Path((owner, repo, git_ref)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        if r.empty {
            return Err(Box::new(json_response(
                409,
                &json!({ "message": "Git Repository is empty." }),
            )));
        }
        let Some(branch) = resolve(r, &git_ref) else {
            return Err(not_found());
        };
        let accepts_sha = headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("vnd.github.sha"));
        let sha = branch.head_sha();
        if accepts_sha {
            Ok(etagged(&headers, "text/plain", sha.into_bytes()))
        } else {
            let body = json!({ "sha": sha });
            Ok(etagged(
                &headers,
                "application/json",
                body.to_string().into_bytes(),
            ))
        }
    }))
}

// ---------------------------------------------------------------------------
// The write routes (atlas-27 PR-14): the git-data API a link fix commits
// through. Blob, tree and commit objects are created and wait in
// `State_::created`; only a ref update that is a fast forward makes one the
// tip of a branch.
// ---------------------------------------------------------------------------

fn unprocessable(message: &str) -> Early {
    Box::new(json_response(422, &json!({ "message": message })))
}

/// Finds the repo for a write, with the same 404 / 301 as the reads.
fn with_repo_mut<T>(
    shared: &Shared,
    owner: &str,
    repo: &str,
    f: impl FnOnce(&mut State_, &str) -> Result<T, Early>,
) -> Result<T, Early> {
    let mut state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
    let full = format!("{owner}/{repo}");
    let Some(r) = state.repos.get(&full) else {
        return Err(not_found());
    };
    if let Some(location) = &r.moved_to {
        let response = json_response(301, &json!({ "message": "Moved Permanently" }));
        return Err(Box::new(with_header(response, "location", location)));
    }
    if r.hidden {
        return Err(not_found());
    }
    f(&mut state, &full)
}

async fn create_blob(
    State(shared): State<Shared>,
    Path((owner, repo)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    unwrap(with_repo_mut(&shared, &owner, &repo, |state, full| {
        let content = body["content"].as_str().unwrap_or_default();
        if body["encoding"].as_str().unwrap_or("utf-8") != "utf-8" {
            return Err(unprocessable("the fake takes utf-8 blobs only"));
        }
        let bytes = content.as_bytes().to_vec();
        let sha = crate::github::git_blob_sha(&bytes);
        state
            .created
            .blobs
            .insert((full.to_string(), sha.clone()), bytes);
        Ok(json_response(201, &json!({ "sha": sha })))
    }))
}

async fn create_tree(
    State(shared): State<Shared>,
    Path((owner, repo)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    unwrap(with_repo_mut(&shared, &owner, &repo, |state, full| {
        let base = body["base_tree"].as_str().unwrap_or_default().to_string();
        let r = &state.repos[full];
        let Some((branch, dir)) = resolve_tree(r, &base) else {
            return Err(unprocessable("base_tree does not exist"));
        };
        if !dir.is_empty() {
            return Err(unprocessable("base_tree is not a root tree"));
        }
        let mut obj = TreeObj {
            files: branch.files.clone(),
            modes: branch.modes.clone(),
            submodules: branch.submodules.clone(),
            changed: Vec::new(),
        };
        for entry in body["tree"].as_array().cloned().unwrap_or_default() {
            let path = entry["path"].as_str().unwrap_or_default().to_string();
            let sha = entry["sha"].as_str().unwrap_or_default().to_string();
            let mode = entry["mode"].as_str().unwrap_or("100644").to_string();
            let Some(bytes) = state.created.blobs.get(&(full.to_string(), sha)) else {
                return Err(unprocessable("tree.sha does not exist"));
            };
            obj.files.insert(path.clone(), bytes.clone());
            if mode == "100644" {
                obj.modes.remove(&path);
            } else {
                obj.modes.insert(path.clone(), mode);
            }
            obj.changed.push(path);
        }
        let probe = Branch {
            files: obj.files.clone(),
            modes: obj.modes.clone(),
            submodules: obj.submodules.clone(),
            commits: 0,
            log: Vec::new(),
            protection: None,
            before_ref_update: Vec::new(),
        };
        let sha = probe.tree_sha();
        state
            .created
            .trees
            .insert((full.to_string(), sha.clone()), obj);
        Ok(json_response(201, &json!({ "sha": sha, "tree": [] })))
    }))
}

async fn create_commit(
    State(shared): State<Shared>,
    Path((owner, repo)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    unwrap(with_repo_mut(&shared, &owner, &repo, |state, full| {
        let message = body["message"].as_str().unwrap_or_default().to_string();
        let tree_sha = body["tree"].as_str().unwrap_or_default().to_string();
        let parents: Vec<String> = body["parents"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let [parent] = parents.as_slice() else {
            return Err(unprocessable("the fake takes one parent"));
        };
        let Some(tree) = state
            .created
            .trees
            .remove(&(full.to_string(), tree_sha.clone()))
        else {
            return Err(unprocessable("tree does not exist"));
        };
        let Some(parent_branch) = state.repos[full]
            .branches
            .values()
            .find(|b| b.head_sha() == *parent)
        else {
            return Err(unprocessable("parent does not exist"));
        };
        let commits_after = parent_branch.commits + 1;
        let sha = fake_sha(&[
            b"commit",
            tree_sha.as_bytes(),
            commits_after.to_string().as_bytes(),
        ]);
        state.created.commits.insert(
            (full.to_string(), sha.clone()),
            CommitObj {
                tree,
                message: message.clone(),
                parent: parent.clone(),
                commits_after,
            },
        );
        Ok(json_response(
            201,
            &json!({
                "sha": sha,
                "message": message,
                "tree": { "sha": tree_sha },
                "parents": [{ "sha": parent }],
            }),
        ))
    }))
}

async fn update_ref(
    State(shared): State<Shared>,
    Path((owner, repo, git_ref)): Path<(String, String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    unwrap(with_repo_mut(&shared, &owner, &repo, |state, full| {
        let Some(name) = git_ref.strip_prefix("heads/") else {
            return Err(unprocessable("the fake updates branches only"));
        };
        let sha = body["sha"].as_str().unwrap_or_default().to_string();
        let force = body["force"].as_bool().unwrap_or(false);
        // Pushes someone else made meanwhile.
        {
            let Some(branch) = state
                .repos
                .get_mut(full)
                .and_then(|r| r.branches.get_mut(name))
            else {
                return Err(not_found());
            };
            for (path, bytes) in std::mem::take(&mut branch.before_ref_update) {
                branch.files.insert(path.clone(), bytes);
                branch.modes.remove(&path);
                branch.commits += 1;
                branch.record("update", vec![path]);
            }
            match branch.protection {
                Some(Protection::Unprocessable422) => {
                    return Err(unprocessable(&format!(
                        "Protected branch update failed for refs/heads/{name}."
                    )));
                }
                Some(Protection::Forbidden403) => return Err(Box::new(error_body(403))),
                None => {}
            }
        }
        let Some(obj) = state.created.commits.get(&(full.to_string(), sha.clone())) else {
            return Err(unprocessable("Object does not exist"));
        };
        let branch = state
            .repos
            .get_mut(full)
            .and_then(|r| r.branches.get_mut(name))
            .expect("checked above");
        if !force && branch.head_sha() != obj.parent {
            return Err(unprocessable("Update is not a fast forward"));
        }
        branch.files = obj.tree.files.clone();
        branch.modes = obj.tree.modes.clone();
        branch.submodules = obj.tree.submodules.clone();
        branch.commits = obj.commits_after;
        let message = obj.message.clone();
        let changed = obj.tree.changed.clone();
        let tip = branch.head_sha();
        branch.record(&message, changed);
        debug_assert_eq!(tip, sha, "the fake's commit sha is the branch's head sha");
        Ok(json_response(
            200,
            &json!({ "ref": format!("refs/heads/{name}"), "object": { "sha": tip } }),
        ))
    }))
}

async fn git_commit(
    State(shared): State<Shared>,
    Path((owner, repo, sha)): Path<(String, String, String)>,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        let found = r
            .branches
            .values()
            .flat_map(|b| b.log.iter())
            .find(|c| c.sha == sha);
        let Some(c) = found else {
            return Err(not_found());
        };
        let parents: Vec<_> = c.parent.iter().map(|p| json!({ "sha": p })).collect();
        Ok(json_response(
            200,
            &json!({
                "sha": c.sha,
                "message": c.message,
                "tree": { "sha": c.tree },
                "parents": parents,
            }),
        ))
    }))
}

async fn commit_list(
    State(shared): State<Shared>,
    Path((owner, repo)): Path<(String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    unwrap(with_repo(&shared, &owner, &repo, |r| {
        let name = query
            .get("sha")
            .map(String::as_str)
            .unwrap_or(r.default_branch.as_str());
        let Some(branch) = resolve(r, name) else {
            return Err(not_found());
        };
        let per_page: usize = query
            .get("per_page")
            .and_then(|n| n.parse().ok())
            .unwrap_or(30);
        // The empty start is not a commit GitHub would list.
        let list: Vec<_> = branch
            .log
            .iter()
            .rev()
            .filter(|c| c.parent.is_some())
            .take(per_page)
            .map(|c| {
                let parents: Vec<_> = c.parent.iter().map(|p| json!({ "sha": p })).collect();
                json!({
                    "sha": c.sha,
                    "commit": { "message": c.message },
                    "parents": parents,
                })
            })
            .collect();
        Ok(json_response(200, &json!(list)))
    }))
}
