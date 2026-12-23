//! The fix of the links to a file that was renamed on GitHub (atlas-27
//! PR-14, G16): how a rename is told from a tree diff, and the one commit
//! that makes the links of a rename name the new place.
//!
//! Two parts:
//!
//! - [`detect`]: pure. The poller hands it the files a sync removed and the
//!   files it added, each with its blob sha. A rename is a delete and an add
//!   of ONE blob in the same sync, with nothing else sharing that blob. A
//!   pair that is not that clear is never fixed ([`Detected::uncertain`]).
//! - [`GithubFixer`]: the engine's port ([`GithubFixPort`]). It reads the
//!   linking files fresh through the API (the bytes are dropped again, F12),
//!   changes only the link text, and makes ONE commit on the tracked branch
//!   through [`tephra_remote::github_commit`]: never forced, never any other
//!   branch, never a file but the linking ones (F2). It never touches the
//!   clone but to look at it (E25: a linking file Dan has changed makes the
//!   whole commit wait), so Dan's working tree and commits are his (F3). A
//!   repo with a local clone gets no commit at all (tephra-6): its rows
//!   close as nothing to fix.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use tephra_cache::{Cache, CacheError, STATUS_AUTH_REQUIRED, STATUS_OFFLINE, STATUS_SYNCING};
use tephra_remote::github::{full_tree, RepoRef, TreeEntryKind};
use tephra_remote::github_commit::{CommitError, CommitRequest, FileEdit, GithubCommitter};
use tephra_remote::health::{health_for_error, SourceHealth};
use tephra_remote::{Conditional, RemoteError};

use crate::file_kind::MAX_INDEXED_BYTES;
use crate::fixes::remote::{
    all_wait, by_file, commit_message, GithubFixPort, GithubJob, GithubRow, PinTip, RowResult,
    SKIPPED_REASON,
};
use crate::refactor::apply_changes_to_content;
use crate::registry::{retry_cache_on_busy, DaemonEvent, SourceRegistry};
use crate::remote::clone_state::{safe_branch, snapshot, Git};
use crate::remote::clone_sync::is_git_clone;
use crate::remote::poll::{offline_reason, POLL_INTERVAL};
use crate::remote::subfolder;
use crate::remote::write_guard::{self, AccountFile, Verdict};
use crate::remote_github::{hhmm_utc, printable, RemoteHub, GITHUB_KIND};

/// The mode of a file a commit may change the text of.
const REGULAR_MODES: [&str; 2] = ["100644", "100755"];

/// Whether the byte at `at` is on a line of a quote: its first character that
/// is not a space or a tab is `>`. (A quote's lazy continuation line, which
/// has no `>`, is not told from a paragraph.) Pure.
pub fn in_blockquote(text: &str, at: usize) -> bool {
    let start = text
        .get(..at)
        .map_or(0, |before| before.rfind('\n').map_or(0, |n| n + 1));
    text[start..]
        .trim_start_matches([' ', '\t'])
        .starts_with('>')
}

// ---------------------------------------------------------------------------
// Telling a rename from a tree diff.
// ---------------------------------------------------------------------------

/// A folder whose files moved together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMove {
    pub old_dir: String,
    pub new_dir: String,
    /// `(old path, new path)` of every file that moved.
    pub moves: Vec<(String, String)>,
}

/// What one sync's removed and added files say.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Detected {
    /// Files that were renamed (or moved alone): `(old, new)`.
    pub files: Vec<(String, String)>,
    /// Folders that were renamed (or moved): every file in one fix.
    pub folders: Vec<FolderMove>,
    /// Removed files that have a partner by blob but not one that is certain
    /// (the blob is in two places): never fixed.
    pub uncertain: Vec<String>,
}

/// Pairs `removed` with `added` (both `(path, blob sha)`). Pure.
///
/// A pair is certain when exactly one removed and exactly one added file have
/// that blob. Of the certain pairs, those that kept their file name and
/// changed the folder, with two or more going from the same folder to the
/// same folder, are one folder rename; every other is a file rename.
pub fn detect(removed: &[(String, String)], added: &[(String, String)]) -> Detected {
    let mut out = Detected::default();
    let mut gone: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut came: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (path, sha) in removed.iter().filter(|(_, sha)| !sha.is_empty()) {
        gone.entry(sha).or_default().push(path);
    }
    for (path, sha) in added.iter().filter(|(_, sha)| !sha.is_empty()) {
        came.entry(sha).or_default().push(path);
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (sha, olds) in &gone {
        let Some(news) = came.get(sha) else { continue };
        if olds.len() == 1 && news.len() == 1 {
            pairs.push((olds[0].to_string(), news[0].to_string()));
        } else {
            out.uncertain.extend(olds.iter().map(|p| p.to_string()));
        }
    }
    pairs.sort();
    out.uncertain.sort();

    // Folders: the same file name under another folder, grouped by the two
    // folders.
    let mut folders: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    let mut rest: Vec<(String, String)> = Vec::new();
    for (old, new) in pairs {
        match folder_pair(&old, &new) {
            Some(key) => folders.entry(key).or_default().push((old, new)),
            None => rest.push((old, new)),
        }
    }
    for ((old_dir, new_dir), moves) in folders {
        if moves.len() >= 2 {
            out.folders.push(FolderMove {
                old_dir,
                new_dir,
                moves,
            });
        } else {
            rest.extend(moves);
        }
    }
    rest.sort();
    out.files = rest;
    out
}

/// The two folders of a move that kept the file's own path below them:
/// `a/x/b.md` to `c/x/b.md` is `("a", "c")`. `None` when the file name
/// changed, or either folder would be the repository root.
fn folder_pair(old: &str, new: &str) -> Option<(String, String)> {
    let o: Vec<&str> = old.split('/').collect();
    let n: Vec<&str> = new.split('/').collect();
    let same = o
        .iter()
        .rev()
        .zip(n.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if same == 0 || same >= o.len() || same >= n.len() {
        return None;
    }
    Some((o[..o.len() - same].join("/"), n[..n.len() - same].join("/")))
}

// ---------------------------------------------------------------------------
// The commit.
// ---------------------------------------------------------------------------

/// The port the fix engine commits through.
pub struct GithubFixer {
    pub(crate) hub: Arc<RemoteHub>,
}

/// What holds a write to a GitHub file back: a change of Dan's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Hold {
    /// The file has an edit that is not sent yet.
    Unsent(String),
    /// The file has changes in the clone that are not pushed.
    Unpushed(String),
    /// The clone could not be looked at.
    Unlooked,
}

/// Why a commit could not be made.
enum Failed {
    Commit(CommitError),
}

impl From<RemoteError> for Failed {
    fn from(e: RemoteError) -> Self {
        Failed::Commit(CommitError::Remote(e))
    }
}

impl From<CommitError> for Failed {
    fn from(e: CommitError) -> Self {
        Failed::Commit(e)
    }
}

impl GithubFixer {
    pub fn new(hub: Arc<RemoteHub>) -> Self {
        GithubFixer { hub }
    }

    /// The reason a linking file holds the whole commit back, if one does
    /// (E25): the clone has a change of Dan's in it (an edit, or a commit he
    /// has not pushed), or the file has an edit waiting to go. `Err` is a
    /// clone that could not be looked at: the commit waits for it too.
    fn held_by_the_clone(
        &self,
        cache: &Cache,
        source: &str,
        branch: &str,
        files: &[String],
    ) -> Option<String> {
        self.clone_holds(cache, source, branch, files)
            .map(|hold| match hold {
                Hold::Unsent(f) => format!(
                    "waiting: {} has an edit that is not sent yet; the fix is made when it is clean",
                    printable(&f)
                ),
                Hold::Unpushed(f) => format!(
                    "waiting: {} has changes in the clone that are not pushed; the fix is made when it is clean",
                    printable(&f)
                ),
                Hold::Unlooked => {
                    "waiting: the clone could not be looked at; the fix is made when it can"
                        .to_string()
                }
            })
    }

    /// What holds a write to `files` back (E25), if anything. Shared by the
    /// link fix, which waits, and `block.ensure_id`, which says so and stops.
    pub(crate) fn clone_holds(
        &self,
        cache: &Cache,
        source: &str,
        branch: &str,
        files: &[String],
    ) -> Option<Hold> {
        for path in files {
            if cache.has_queued_upload(source, path).unwrap_or(false) {
                return Some(Hold::Unsent(path.clone()));
            }
        }
        // A folder of a repo has no clone slot (E8): nothing of it is looked
        // at with git, whatever is in its directory.
        if cache
            .remote_source(source)
            .ok()
            .flatten()
            .is_some_and(|row| row.subpath.is_some())
        {
            return None;
        }
        let root = self.hub.cache_dir(source).join("clone");
        if !is_git_clone(&root) || !safe_branch(branch) {
            return None;
        }
        // One pass over the clone at a time: the look is not made while a
        // fast-forward is under way.
        let lock = self.hub.clone_lock(source);
        let _held = lock.lock().unwrap_or_else(|p| p.into_inner());
        let git = Git::new(self.hub.git_program.clone(), root);
        match snapshot(&git, branch) {
            Ok(Some(snap)) => files
                .iter()
                .find(|f| snap.local.contains(*f))
                .map(|f| Hold::Unpushed(f.clone())),
            // Never fetched: nothing of Dan's to be in the way.
            Ok(None) => None,
            Err(_) => Some(Hold::Unlooked),
        }
    }

    /// Whether the commit an earlier run stopped on is on the branch: the
    /// commit with this message whose parent is the tip that run pinned (an
    /// older one with the same message, from the same rename made before, is
    /// not it). A run that stopped before it pinned a tip sent nothing.
    async fn already_made(
        &self,
        job: &GithubJob<'_>,
        repo: &RepoRef,
        branch: &str,
        message: &str,
    ) -> Result<bool, Failed> {
        let (true, Some(pinned)) = (job.resumed, job.pinned_tip.as_deref()) else {
            return Ok(false);
        };
        let found = self
            .hub
            .github_committer
            .find_commit(repo, branch, message, pinned)
            .await?;
        Ok(found.is_some())
    }

    /// Reads the linking files at the branch's tip, changes the link text
    /// and commits. `Ok` holds one result per row; nothing is created when a
    /// row has to wait.
    async fn read_and_commit(
        &self,
        job: &GithubJob<'_>,
        repo: &RepoRef,
        branch: &str,
        message: &str,
    ) -> Result<Vec<RowResult>, Failed> {
        let adapter = &*self.hub.adapter;
        let committer: &dyn GithubCommitter = &*self.hub.github_committer;
        let head = match adapter.poll_ref(repo, branch, None).await? {
            Conditional::Modified(head) => head,
            Conditional::NotModified => {
                return Err(RemoteError::BadResponse("branch tip").into());
            }
        };

        let tree = full_tree(adapter, repo, &head.sha).await?;
        let entries: HashMap<&str, &tephra_remote::github::TreeEntry> =
            tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();

        let mut results: Vec<Option<RowResult>> = vec![None; job.rows.len()];
        let mut edits: Vec<FileEdit> = Vec::new();
        for (path, rows) in by_file(&job.rows) {
            let nothing = |why: &str| RowResult::NothingToFix(why.to_string());
            let Some(entry) = entries.get(path.as_str()) else {
                for i in rows {
                    results[i] = Some(nothing("the file is gone on GitHub"));
                }
                continue;
            };
            if entry.kind != TreeEntryKind::Blob || !REGULAR_MODES.contains(&entry.mode.as_str()) {
                for i in rows {
                    results[i] = Some(nothing(
                        "it is not a regular file, so it has no links to rewrite",
                    ));
                }
                continue;
            }
            if entry.size.is_some_and(|s| s > MAX_INDEXED_BYTES) {
                for i in rows {
                    results[i] = Some(RowResult::Manual(
                        "the file is too large for its links to be rewritten".to_string(),
                    ));
                }
                continue;
            }
            // Read now, from GitHub: the bytes live in this block only.
            let bytes = adapter.get_blob(repo, &entry.sha).await?;
            let Ok(mut text) = String::from_utf8(bytes) else {
                for i in rows {
                    results[i] = Some(RowResult::Manual(
                        "the file is not UTF-8 text, so its links are not rewritten".to_string(),
                    ));
                }
                continue;
            };
            let mut wrote = false;
            for i in rows {
                let row = &job.rows[i];
                let contents = HashMap::from([(row.file_id.clone(), text.clone())]);
                let all = row
                    .mode
                    .changes(&row.edges, &contents, &row.old_path, &row.new_path);
                // A link in a quote is left as it is (the spec: code and
                // quotes untouched); the parser already keeps the links in
                // code fences and inline code out of `edges`.
                let found = all.len();
                let changes: Vec<crate::refactor::LinkChange> = all
                    .into_iter()
                    .filter(|c| !in_blockquote(&text, c.byte_start))
                    .collect();
                if changes.is_empty() {
                    results[i] = Some(nothing(if found > 0 {
                        "its links are in quotes, which are not rewritten"
                    } else {
                        "the file has no link left to rewrite"
                    }));
                    continue;
                }
                let refs: Vec<&crate::refactor::LinkChange> = changes.iter().collect();
                match apply_changes_to_content(&text, &refs) {
                    Ok(next) => {
                        text = next;
                        wrote = true;
                        results[i] = Some(RowResult::Written {
                            links: changes.len(),
                        });
                    }
                    Err(_) => {
                        results[i] = Some(RowResult::Wait {
                            reason: "changed on GitHub: the links are not where they were"
                                .to_string(),
                            burn: true,
                        });
                    }
                }
            }
            if wrote {
                edits.push(FileEdit {
                    path: path.clone(),
                    mode: entry.mode.clone(),
                    content: text,
                });
            }
        }
        let mut results: Vec<RowResult> = results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| RowResult::NothingToFix("no change".to_string())))
            .collect();

        // A clone may have been stored while the files were read.
        let Some(reg) = self.registry() else {
            return Ok(all_wait(job, "the daemon is stopping", false));
        };
        let skipped = Cache::open(&reg.cache_path)
            .and_then(|cache| cache.is_skipped(repo.owner(), repo.name()));
        if let Some(closed) = skip_answer(skipped, job) {
            return Ok(closed);
        }

        // No partial commit: one file that has to wait holds all of them.
        let held = results.iter().find_map(|r| match r {
            RowResult::Wait { reason, burn } => Some((reason.clone(), *burn)),
            _ => None,
        });
        if let Some((reason, burn)) = held {
            for r in results.iter_mut() {
                if matches!(r, RowResult::Written { .. }) {
                    *r = RowResult::Wait {
                        reason: reason.clone(),
                        burn,
                    };
                }
            }
            return Ok(results);
        }
        if edits.is_empty() {
            return Ok(results);
        }
        // Said on the rows before anything is sent (R3).
        (job.pin.0)(&head.sha);
        let made = committer
            .commit_files(CommitRequest {
                repo: repo.clone(),
                branch: branch.to_string(),
                tip: head.sha.clone(),
                message: message.to_string(),
                edits,
            })
            .await?;
        tracing::info!(
            source = %job.source,
            commit = %made.sha,
            "Tephra committed a link fix to GitHub"
        );
        Ok(results)
    }

    /// What a failure means for the rows, and for the source's status.
    fn failure(
        &self,
        job: &GithubJob,
        repo: &RepoRef,
        branch: &str,
        e: &CommitError,
    ) -> Vec<RowResult> {
        let wait = |reason: String, burn: bool| all_wait(job, reason, burn);
        match e {
            CommitError::TipMoved => wait(
                format!(
                    "changed on GitHub: {} moved while the fix was made",
                    printable(branch)
                ),
                true,
            ),
            CommitError::BranchProtected => wait(
                format!(
                    "branch protected: GitHub does not let Tephra commit to {}",
                    printable(branch)
                ),
                true,
            ),
            CommitError::NoWriteAccess => wait(
                format!(
                    "the token cannot write to {}: the fix needs a token with write access",
                    repo.full_name()
                ),
                true,
            ),
            CommitError::Remote(error) => {
                let (status, why) = match (health_for_error(error), error) {
                    (Some(SourceHealth::Syncing { retry_at }), _) => {
                        let secs = retry_at
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs());
                        (
                            Some(STATUS_SYNCING),
                            format!(
                                "rate limited by GitHub; polling resumes at {}",
                                hhmm_utc(secs)
                            ),
                        )
                    }
                    (Some(SourceHealth::AuthRequired), _) => (
                        Some(STATUS_AUTH_REQUIRED),
                        crate::remote::poll::REASON_TOKEN.to_string(),
                    ),
                    (None, RemoteError::Server { status }) => {
                        // The next sync is the next poll, one interval from
                        // now: the time is told as a rate limit's is (E1).
                        let next = self.hub.clock.now() + POLL_INTERVAL;
                        let secs = next.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                        (
                            Some(STATUS_SYNCING),
                            format!(
                                "GitHub answered {status} while a link fix was made; trying again at {} (the next sync)",
                                hhmm_utc(secs)
                            ),
                        )
                    }
                    (None, RemoteError::Unreachable(_)) => {
                        (Some(STATUS_OFFLINE), offline_reason(error))
                    }
                    (None, other) => (None, format!("GitHub refused the fix: {other}")),
                };
                if let Some(status) = status {
                    self.set_status(&job.source, status, &why);
                    // The cause is the source's, not the fix's: the rows do
                    // not use up a round.
                    return wait(why, false);
                }
                wait(why, true)
            }
        }
    }

    pub(crate) fn set_status(&self, source: &str, status: &'static str, reason: &str) {
        let Some(reg) = self.hub.registry.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(cache) = Cache::open(&reg.cache_path) else {
            return;
        };
        let wrote = retry_cache_on_busy(&reg.gate, || {
            cache.set_remote_status(source, status, Some(reason), None)
        });
        if wrote.is_ok() {
            let _ = reg.events_tx.send(DaemonEvent::SourceChanged {
                source: source.to_string(),
                paths: Vec::new(),
                fixes: Vec::new(),
            });
        }
    }

    pub(crate) fn registry(&self) -> Option<Arc<SourceRegistry>> {
        self.hub.registry.get().and_then(|w| w.upgrade())
    }
}

/// The results of a job whose repo gets no commit because it has a local
/// clone, or because the cache cannot say. `None`: go on.
fn skip_results(cache: &Cache, repo: &RepoRef, job: &GithubJob) -> Option<Vec<RowResult>> {
    skip_answer(cache.is_skipped(repo.owner(), repo.name()), job)
}

fn skip_answer(skipped: Result<bool, CacheError>, job: &GithubJob) -> Option<Vec<RowResult>> {
    match skipped {
        Ok(false) => None,
        Ok(true) => Some(
            job.rows
                .iter()
                .map(|_| RowResult::NothingToFix(SKIPPED_REASON.to_string()))
                .collect(),
        ),
        Err(_) => Some(all_wait(job, "the cache could not be read", false)),
    }
}

/// The tips a whole-account job pinned, one per repo, as the rows say them
/// (`owner/repo@tip,owner/repo@tip`). A job of one repo pins one tip; a job
/// across repos makes one commit per repo, and a restart must find each by
/// its own parent.
fn parse_pins(pinned: Option<&str>) -> BTreeMap<String, String> {
    pinned
        .into_iter()
        .flat_map(|p| p.split(','))
        .filter_map(|one| one.split_once('@'))
        .filter(|(repo, tip)| !repo.is_empty() && !tip.is_empty())
        .map(|(repo, tip)| (repo.to_string(), tip.to_string()))
        .collect()
}

fn join_pins(pins: &BTreeMap<String, String>) -> String {
    pins.iter()
        .map(|(repo, tip)| format!("{repo}@{tip}"))
        .collect::<Vec<_>>()
        .join(",")
}

impl GithubFixer {
    /// The commit of a job whose linking files are in a whole-account
    /// source (PR-6, G4, E3): the files are grouped by the repo their paths
    /// name, and each repo gets ONE commit of its own files only, with the
    /// one message every commit of this rename has. A repo with no linking
    /// file gets no commit and no request. A repo the account may not write
    /// to (the guard reads it live, once) leaves its rows waiting as
    /// `read_only` without a request of any other kind, and does not hold
    /// the other repos back. Results are one per row, in the order of
    /// `job.rows`.
    fn commit_account(
        &self,
        reg: &Arc<SourceRegistry>,
        cache: &Cache,
        job: &GithubJob,
    ) -> Vec<RowResult> {
        let Ok(stored) = cache.remote_account_repos(&job.source) else {
            return all_wait(job, "the cache could not be read", false);
        };
        let message = commit_message(&job.entry_old, &job.entry_new);
        let mut results: Vec<Option<RowResult>> = vec![None; job.rows.len()];

        // The repo of every row, from its path. A file in no stored repo
        // (the repo left the account since the rename) is refused here,
        // before any request.
        let mut repos: BTreeMap<String, (AccountFile, Vec<usize>, Vec<GithubRow>)> =
            BTreeMap::new();
        for (i, row) in job.rows.iter().enumerate() {
            match write_guard::split(&stored, &row.file_path) {
                Ok(file) => {
                    let mut in_repo = row.clone();
                    in_repo.file_path = file.path.clone();
                    let entry = repos
                        .entry(file.full_name())
                        .or_insert_with(|| (file, Vec::new(), Vec::new()));
                    entry.1.push(i);
                    entry.2.push(in_repo);
                }
                Err(why) => {
                    results[i] = Some(RowResult::NothingToFix(format!(
                        "{}: {why}",
                        printable(&row.file_path)
                    )));
                }
            }
        }

        let pins = Mutex::new(parse_pins(job.pinned_tip.as_deref()));
        for (full, (file, at, rows)) in repos {
            let pin = |tip: &str| {
                let joined = {
                    let mut p = pins.lock().unwrap_or_else(|e| e.into_inner());
                    p.insert(full.clone(), tip.to_string());
                    join_pins(&p)
                };
                (job.pin.0)(&joined);
            };
            let sub = GithubJob {
                source: job.source.clone(),
                entry_old: job.entry_old.clone(),
                entry_new: job.entry_new.clone(),
                rows,
                resumed: job.resumed,
                pinned_tip: pins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&full)
                    .cloned(),
                pin: PinTip(&pin),
            };
            let files: Vec<String> = at.iter().map(|&i| job.rows[i].file_path.clone()).collect();
            let done = self.commit_repo(reg, cache, &sub, &file, &files, &message);
            for (i, result) in at.into_iter().zip(done) {
                results[i] = Some(result);
            }
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| RowResult::NothingToFix("no change".to_string())))
            .collect()
    }

    /// One repo's share of [`GithubFixer::commit_account`]. `files` are the
    /// linking files as the source names them (the clone and the queue of
    /// edits are looked at by those names); `job.rows` have their path in
    /// the repo.
    fn commit_repo(
        &self,
        reg: &Arc<SourceRegistry>,
        cache: &Cache,
        job: &GithubJob,
        file: &AccountFile,
        files: &[String],
        message: &str,
    ) -> Vec<RowResult> {
        let (Ok(repo), Some(branch)) = (file.repo_ref(), file.repo.default_branch.clone()) else {
            return all_wait(
                job,
                format!("{} has no default branch to commit to", file.full_name()),
                false,
            );
        };
        // Stopped between the commit and the record of it: found by its
        // parent, as for a single repo (no request unless a run was cut).
        match reg
            .runtime
            .block_on(self.already_made(job, &repo, &branch, message))
        {
            Ok(true) => {
                return job
                    .rows
                    .iter()
                    .map(|row| RowResult::Written {
                        links: row.edges.len(),
                    })
                    .collect()
            }
            Ok(false) => {}
            Err(Failed::Commit(e)) => return self.failure(job, &repo, &branch, &e),
        }
        // Before any request of the write and before the clone is looked at.
        if let Some(closed) = skip_results(cache, &repo, job) {
            return closed;
        }
        // May the account write here NOW? One live read, before any
        // request of the write itself (F6).
        match reg
            .runtime
            .block_on(write_guard::check(&*self.hub.adapter, file))
        {
            Verdict::Allow => {}
            Verdict::ReadOnly(why) => return all_wait(job, why.to_string(), false),
            Verdict::Failed(e) => {
                return self.failure(job, &repo, &branch, &CommitError::Remote(e));
            }
        }
        if let Some(why) = self.held_by_the_clone(cache, &job.source, &branch, files) {
            return all_wait(job, why, false);
        }
        match reg
            .runtime
            .block_on(self.read_and_commit(job, &repo, &branch, message))
        {
            Ok(results) => results,
            Err(Failed::Commit(e)) => self.failure(job, &repo, &branch, &e),
        }
    }
}

impl GithubFixPort for GithubFixer {
    fn is_github(&self, source: &str) -> bool {
        let Some(reg) = self.registry() else {
            return false;
        };
        Cache::open(&reg.cache_path)
            .ok()
            .and_then(|cache| cache.remote_source(source).ok().flatten())
            .is_some_and(|row| row.kind == GITHUB_KIND)
    }

    fn is_drive(&self, source: &str) -> bool {
        let Some(reg) = self.registry() else {
            return false;
        };
        Cache::open(&reg.cache_path)
            .ok()
            .and_then(|cache| cache.remote_source(source).ok().flatten())
            .is_some_and(|row| row.kind == crate::remote_github::DRIVE_KIND)
    }

    fn skipped(&self, source: &str, path: &str) -> Result<bool, String> {
        let reg = self.registry().ok_or("the daemon is stopping")?;
        let skipped = || -> Result<bool, CacheError> {
            let cache = Cache::open(&reg.cache_path)?;
            Ok(match cache.remote_source(source)? {
                Some(row) => crate::clones::refusal(&cache, &row, path)?.is_some(),
                None => false,
            })
        };
        skipped().map_err(|e| e.to_string())
    }

    fn commit(&self, job: &GithubJob) -> Vec<RowResult> {
        if self.is_drive(&job.source) {
            return self.drive_commit(job);
        }
        let Some(reg) = self.registry() else {
            return all_wait(job, "the daemon is stopping", false);
        };
        let Ok(cache) = Cache::open(&reg.cache_path) else {
            return all_wait(job, "the cache could not be opened", false);
        };
        let row = match cache.remote_source(&job.source) {
            Ok(Some(row)) if row.kind == GITHUB_KIND => row,
            Ok(_) => {
                return job
                    .rows
                    .iter()
                    .map(|_| RowResult::NothingToFix("the source is no longer registered".into()))
                    .collect()
            }
            Err(_) => return all_wait(job, "the cache could not be read", false),
        };
        if self.hub.is_removing(&job.source) {
            return all_wait(job, "the source is being removed", false);
        }
        if write_guard::is_whole_account(&row) {
            return self.commit_account(&reg, &cache, job);
        }
        let (Ok(repo), Some(branch)) = (RepoRef::parse(&row.target), row.branch.clone()) else {
            return all_wait(job, "the source names no repository or branch", false);
        };

        // A repo promoted out of a whole-account source is written to under
        // the rule it had there (PR-9): ONE live read says whether the
        // account may push to it, before anything is read or sent. A repo
        // it may not write to leaves the rows waiting as `read_only`. A repo
        // with a local clone is not asked about: its rows close further on.
        if let (Ok(Some(_)), Some((owner, name)), Ok(false)) = (
            cache.remote_promoted_root(&job.source),
            row.target.split_once('/'),
            cache.is_skipped(repo.owner(), repo.name()),
        ) {
            let file = AccountFile {
                repo: tephra_cache::AccountRepoRow {
                    owner: owner.to_string(),
                    repo: name.to_string(),
                    default_branch: Some(branch.clone()),
                    head_sha: None,
                    pushed_at: None,
                    can_push: true,
                    archived: false,
                    fork: false,
                },
                path: String::new(),
            };
            match reg
                .runtime
                .block_on(write_guard::check(&*self.hub.adapter, &file))
            {
                Verdict::Allow => {}
                Verdict::ReadOnly(why) => return all_wait(job, why.to_string(), false),
                Verdict::Failed(e) => {
                    return self.failure(job, &repo, &branch, &CommitError::Remote(e));
                }
            }
        }

        // A folder of a repo (PR-10): its files are written at
        // `<subpath>/<path>`. A path that could leave the folder is refused
        // BEFORE it is joined, and its row has nothing to fix.
        if let Some(sub) = row.subpath.as_deref() {
            return self.commit_in_folder(&reg, &cache, job, &repo, &branch, sub);
        }
        self.commit_one_repo(&reg, &cache, job, &repo, &branch)
    }
}

impl GithubFixer {
    /// The rows of a source that is a folder of its repo: each file's path
    /// is joined to the subpath for the tree and the commit, and the rows
    /// answer in the order they came in. The linking files' names in the
    /// source (the clone's, the queue of edits') stay relative.
    fn commit_in_folder(
        &self,
        reg: &Arc<SourceRegistry>,
        cache: &Cache,
        job: &GithubJob,
        repo: &RepoRef,
        branch: &str,
        subpath: &str,
    ) -> Vec<RowResult> {
        let mut results: Vec<Option<RowResult>> = vec![None; job.rows.len()];
        let mut at: Vec<usize> = Vec::new();
        let mut rows: Vec<GithubRow> = Vec::new();
        for (i, row) in job.rows.iter().enumerate() {
            match subfolder::join(subpath, &row.file_path) {
                Ok(joined) => {
                    let mut in_repo = row.clone();
                    in_repo.file_path = joined;
                    at.push(i);
                    rows.push(in_repo);
                }
                Err(why) => {
                    results[i] = Some(RowResult::NothingToFix(format!(
                        "{}: {why}",
                        printable(&row.file_path)
                    )));
                }
            }
        }
        if !rows.is_empty() {
            let sub = GithubJob {
                source: job.source.clone(),
                entry_old: job.entry_old.clone(),
                entry_new: job.entry_new.clone(),
                rows,
                resumed: job.resumed,
                pinned_tip: job.pinned_tip.clone(),
                pin: job.pin.clone(),
            };
            let done = self.commit_one_repo_as(reg, cache, &sub, repo, branch, job);
            for (i, result) in at.into_iter().zip(done) {
                results[i] = Some(result);
            }
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| RowResult::NothingToFix("no change".to_string())))
            .collect()
    }

    /// The commit of a single-repo source's rows (and of a promoted repo's).
    fn commit_one_repo(
        &self,
        reg: &Arc<SourceRegistry>,
        cache: &Cache,
        job: &GithubJob,
        repo: &RepoRef,
        branch: &str,
    ) -> Vec<RowResult> {
        self.commit_one_repo_as(reg, cache, job, repo, branch, job)
    }

    /// `job`'s rows are the ones sent (their paths in the repo's tree);
    /// `named` has the same rows under the source's own names, which the
    /// clone and the queue of unsent edits know them by.
    fn commit_one_repo_as(
        &self,
        reg: &Arc<SourceRegistry>,
        cache: &Cache,
        job: &GithubJob,
        repo: &RepoRef,
        branch: &str,
        named: &GithubJob,
    ) -> Vec<RowResult> {
        // Stopped between the commit and the record of it: it is there, and
        // is not made twice. Looked for before anything else, so that a row
        // that waits for the clone does not lose what it knows of it.
        let message = commit_message(&job.entry_old, &job.entry_new);
        match reg
            .runtime
            .block_on(self.already_made(job, repo, branch, &message))
        {
            Ok(true) => {
                return job
                    .rows
                    .iter()
                    .map(|row| RowResult::Written {
                        links: row.edges.len(),
                    })
                    .collect()
            }
            Ok(false) => {}
            Err(Failed::Commit(e)) => return self.failure(job, repo, branch, &e),
        }

        // A repo with a local clone: nothing is read or sent.
        if let Some(closed) = skip_results(cache, repo, job) {
            return closed;
        }

        // Dan's own changes first (E25): nothing is sent while a
        // linking file of this rename is not clean, and nothing is read.
        let files: Vec<String> = by_file(&named.rows).into_iter().map(|(f, _)| f).collect();
        if let Some(why) = self.held_by_the_clone(cache, &job.source, branch, &files) {
            return all_wait(job, why, false);
        }

        let ran = reg
            .runtime
            .block_on(self.read_and_commit(job, repo, branch, &message));
        match ran {
            Ok(results) => results,
            Err(Failed::Commit(e)) => self.failure(job, repo, branch, &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(p, s)| (p.to_string(), s.to_string()))
            .collect()
    }

    #[test]
    fn one_blob_gone_and_one_added_is_a_rename() {
        let d = detect(
            &pair(&[("docs/setup.md", "aaa")]),
            &pair(&[("docs/install.md", "aaa")]),
        );
        assert_eq!(
            d.files,
            vec![("docs/setup.md".to_string(), "docs/install.md".to_string())]
        );
        assert!(d.folders.is_empty() && d.uncertain.is_empty());
    }

    #[test]
    fn a_blob_in_two_places_is_never_a_pair() {
        // Two files with the same text went away and one came: which one it
        // is, nobody can say.
        let d = detect(
            &pair(&[("a.md", "s"), ("b.md", "s")]),
            &pair(&[("c.md", "s")]),
        );
        assert!(d.files.is_empty() && d.folders.is_empty());
        assert_eq!(d.uncertain, vec!["a.md".to_string(), "b.md".to_string()]);
        // One gone, two came (a rename and a copy).
        let d = detect(
            &pair(&[("a.md", "s")]),
            &pair(&[("b.md", "s"), ("c.md", "s")]),
        );
        assert!(d.files.is_empty());
        assert_eq!(d.uncertain, vec!["a.md".to_string()]);
    }

    #[test]
    fn a_removed_file_with_no_partner_and_an_added_one_are_no_rename() {
        let d = detect(&pair(&[("a.md", "x")]), &pair(&[("b.md", "y")]));
        assert_eq!(d, Detected::default());
        // An edit with a rename is not told from a delete and an add.
        let d = detect(&[], &pair(&[("b.md", "y")]));
        assert_eq!(d, Detected::default());
    }

    #[test]
    fn files_that_kept_their_names_and_changed_folder_together_are_one_folder() {
        let d = detect(
            &pair(&[("docs/a.md", "1"), ("docs/sub/b.md", "2"), ("keep.md", "9")]),
            &pair(&[("guides/a.md", "1"), ("guides/sub/b.md", "2")]),
        );
        assert!(d.files.is_empty());
        assert_eq!(
            d.folders,
            vec![FolderMove {
                old_dir: "docs".to_string(),
                new_dir: "guides".to_string(),
                moves: pair(&[
                    ("docs/a.md", "guides/a.md"),
                    ("docs/sub/b.md", "guides/sub/b.md")
                ]),
            }]
        );
    }

    #[test]
    fn one_file_moved_to_another_folder_is_a_file_rename_and_a_root_is_no_folder() {
        let d = detect(&pair(&[("a/x.md", "1")]), &pair(&[("b/x.md", "1")]));
        assert_eq!(d.files, pair(&[("a/x.md", "b/x.md")]));
        assert!(d.folders.is_empty());
        let d = detect(
            &pair(&[("x.md", "1"), ("y.md", "2")]),
            &pair(&[("d/x.md", "1"), ("d/y.md", "2")]),
        );
        assert!(
            d.folders.is_empty(),
            "the repository root is no folder to rename"
        );
        assert_eq!(d.files.len(), 2);
    }

    #[test]
    fn a_line_that_starts_with_a_quote_mark_is_a_quote() {
        let text = "plain [[a]]\n> quoted [[b]]\r\n \t> [[c]]\n>> deep [[d]]\nafter > not [[e]]\n";
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(!in_blockquote(text, at("[[a]]")));
        assert!(in_blockquote(text, at("[[b]]")));
        assert!(in_blockquote(text, at("[[c]]")));
        assert!(in_blockquote(text, at("[[d]]")));
        assert!(
            !in_blockquote(text, at("[[e]]")),
            "a > inside a line is no quote"
        );
        // The first line, and a span past the end, do not panic.
        assert!(!in_blockquote(text, 0));
        assert!(!in_blockquote("", 5));
    }

    #[test]
    fn two_renames_come_in_a_fixed_order() {
        let d = detect(
            &pair(&[("z.md", "1"), ("a.md", "2")]),
            &pair(&[("zz.md", "1"), ("aa.md", "2")]),
        );
        assert_eq!(d.files, pair(&[("a.md", "aa.md"), ("z.md", "zz.md")]));
    }
}
