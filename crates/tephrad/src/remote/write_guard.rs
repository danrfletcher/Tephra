//! Where a file of a whole-account GitHub source lives, and whether Tephra
//! may write to it (ticket tephra-3, PR-6; G4, E3, F3, F6).
//!
//! A whole-account source has the target `@account`, so the repo of a file
//! cannot come from the source row. Every per-file read and write finds it
//! in the file's own path instead: the first two segments are
//! `<owner>/<repo>`, and the rest is the path in that repo's tree. The pair
//! is checked against `remote_account_repos` ([`resolve`]): a path whose
//! first two segments name no stored repo (a bare owner, a file at the owner
//! level, a repo the account lost, a name that only looks like one: `..`,
//! `%2e`, unicode, spaces) is refused before any request is made. A name is
//! matched without regard to letter case and ALWAYS resolves to the stored
//! repo, so one repo is never two; the stored spelling is what the API is
//! asked for. The cache directory a fetched file lands in is made from the
//! whole path through `safe_path`, so a name can never leave the cache root.
//!
//! # The guard
//!
//! Before ANY write into a whole-account repo (`block.ensure_id`, a link-fix
//! commit) the repo is read live: [`check`] makes the one `GET
//! /repos/{owner}/{repo}` that tells the token's right to push and whether
//! the repo is archived. What the listing stored is never trusted for a
//! write: a repo whose stored `can_push` says writable may have lost the
//! right, and one that says read-only may have been granted it since the
//! last poll. The verdict is
//!
//! - [`Verdict::Allow`]: the repo is writable now;
//! - [`Verdict::ReadOnly`]: no push right, or archived. The write is refused
//!   as `read_only`, naming the repo, and nothing is sent: no blob, tree,
//!   commit or ref request follows (F6). It is NOT `permission_denied`,
//!   which keeps its meaning (the token cannot READ it);
//! - [`Verdict::Failed`]: the live read itself failed (403, 404, a rate
//!   limit, offline, the token rejected). The error is the remote error of
//!   that cause, unchanged, and nothing is written: a failed read is never
//!   taken for "read-only", nor for "writable".
//!
//! Reading is never gated: browse, search, fetch and pin work on a repo with
//! no push right and on an archived one.
//!
//! A single-repo GitHub source and a Drive source never meet this module
//! ([`is_whole_account`] is false for them): their paths and requests are
//! what they were.

use std::fmt;

use tephra_cache::{AccountRepoRow, Cache, CacheError, RemoteSourceRow};
use tephra_remote::github::{GithubAdapter, RepoInfo, RepoRef};
use tephra_remote::RemoteError;

use crate::remote::reasons::READ_ONLY;
use crate::remote_github::{GITHUB_KIND, WHOLE_ACCOUNT_TARGET};

/// Whether `source` is a whole-account GitHub source: its files are
/// `<owner>/<repo>/<path>` and its repo is found from the path.
pub(crate) fn is_whole_account(source: &RemoteSourceRow) -> bool {
    source.kind == GITHUB_KIND && source.target == WHOLE_ACCOUNT_TARGET
}

// ---------------------------------------------------------------------------
// Which repo a path is in.
// ---------------------------------------------------------------------------

/// A file of a whole-account source, placed in its repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountFile {
    /// The stored row of the repo (its spelling is the one the API is
    /// asked for).
    pub repo: AccountRepoRow,
    /// The file's path in the repo's tree (never empty).
    pub path: String,
}

impl AccountFile {
    /// `owner/repo`, as stored.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.repo.owner, self.repo.repo)
    }

    /// The repo, for the adapter.
    pub fn repo_ref(&self) -> Result<RepoRef, PathRefusal> {
        RepoRef::parse(&self.full_name()).map_err(|_| PathRefusal::BadName(self.full_name()))
    }
}

/// Why a path of a whole-account source names no repo and file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathRefusal {
    /// Fewer than two names, or an empty one among them: a bare owner, or a
    /// file at the owner level.
    NoRepo,
    /// `<owner>/<repo>` and nothing below it: a repo, not a file.
    NoFile,
    /// Two names that are no repo of the account (never listed, or removed
    /// since).
    UnknownRepo { owner: String, repo: String },
    /// The stored names cannot be put in a request.
    BadName(String),
    /// The stored list could not be read.
    Cache(String),
}

impl fmt::Display for PathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathRefusal::NoRepo => f.write_str(
                "the path names no repo of the account: a file of a whole-account source is <owner>/<repo>/<path>",
            ),
            PathRefusal::NoFile => f.write_str("the path names a repo, not a file in it"),
            PathRefusal::UnknownRepo { owner, repo } => write!(
                f,
                "{owner}/{repo} is not a repo of this account (it was never listed, or it has left the list)"
            ),
            PathRefusal::BadName(n) => write!(f, "{n} is not a repo name GitHub accepts"),
            PathRefusal::Cache(e) => write!(f, "the list of repos could not be read: {e}"),
        }
    }
}

impl From<CacheError> for PathRefusal {
    fn from(e: CacheError) -> Self {
        PathRefusal::Cache(e.to_string())
    }
}

/// Places `path` (`<owner>/<repo>/<path in repo>`) among `rows`. Pure.
///
/// An exact spelling wins; otherwise names are matched without regard to
/// letter case (GitHub's are). Two rows that differ only by case are never
/// stored (one owner, one repo), but if they were, the path is refused
/// rather than guessed at.
pub(crate) fn split(rows: &[AccountRepoRow], path: &str) -> Result<AccountFile, PathRefusal> {
    let mut parts = path.splitn(3, '/');
    let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
        return Err(PathRefusal::NoRepo);
    };
    if owner.is_empty() || repo.is_empty() {
        return Err(PathRefusal::NoRepo);
    }
    let rest = parts.next().unwrap_or("");
    if rest.is_empty() {
        return Err(PathRefusal::NoFile);
    }
    let same = |r: &&AccountRepoRow| {
        r.owner.eq_ignore_ascii_case(owner) && r.repo.eq_ignore_ascii_case(repo)
    };
    let exact = rows.iter().find(|r| r.owner == owner && r.repo == repo);
    let found = match exact {
        Some(r) => r,
        None => {
            let mut like = rows.iter().filter(same);
            match (like.next(), like.next()) {
                (Some(r), None) => r,
                _ => {
                    return Err(PathRefusal::UnknownRepo {
                        owner: owner.to_string(),
                        repo: repo.to_string(),
                    })
                }
            }
        }
    };
    Ok(AccountFile {
        repo: found.clone(),
        path: rest.to_string(),
    })
}

/// [`split`] against the stored list of `source`.
pub(crate) fn resolve(cache: &Cache, source: &str, path: &str) -> Result<AccountFile, PathRefusal> {
    // The names are looked at before the table is read: a path that cannot
    // name a repo costs no query.
    let mut parts = path.splitn(3, '/');
    if parts.next().is_none_or(str::is_empty) || parts.next().is_none_or(str::is_empty) {
        return Err(PathRefusal::NoRepo);
    }
    split(&cache.remote_account_repos(source)?, path)
}

// ---------------------------------------------------------------------------
// May Tephra write there?
// ---------------------------------------------------------------------------

/// Why a repo may not be written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// The token's user has no push right.
    NoPush,
    /// The repo is archived: GitHub keeps it read-only.
    Archived,
}

/// A repo GitHub says the token may not write to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadOnly {
    /// `owner/repo`.
    pub repo: String,
    pub why: Why,
}

impl fmt::Display for ReadOnly {
    /// Starts with the reason code (`read_only`) and names the repo.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.why {
            Why::Archived => write!(
                f,
                "{READ_ONLY}: {} is archived on GitHub, so Tephra cannot write to it: nothing was written",
                self.repo
            ),
            Why::NoPush => write!(
                f,
                "{READ_ONLY}: this account has no push right to {}, so Tephra cannot write to it: nothing was written",
                self.repo
            ),
        }
    }
}

/// What the guard decided.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Verdict {
    Allow,
    ReadOnly(ReadOnly),
    /// The live read failed: the remote error of that cause.
    Failed(RemoteError),
}

/// The decision, and whether the live answer disagreed with the stored
/// flags (worth a line in the log: the next poll corrects the row).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Judgement {
    pub verdict: Verdict,
    pub stored_was_stale: bool,
}

/// The pure decision. `stored` is the repo's row as the last poll left it;
/// `live` what GitHub answered just now. Only `live` decides: the stored
/// flags are compared to it, never used in its place.
pub(crate) fn judge(
    repo: &str,
    stored: &AccountRepoRow,
    live: Result<RepoInfo, RemoteError>,
) -> Judgement {
    let info = match live {
        Ok(info) => info,
        Err(e) => {
            return Judgement {
                verdict: Verdict::Failed(e),
                stored_was_stale: false,
            }
        }
    };
    let writable = info.can_push && !info.archived;
    let stored_writable = stored.can_push && !stored.archived;
    let verdict = if writable {
        Verdict::Allow
    } else {
        Verdict::ReadOnly(ReadOnly {
            repo: repo.to_string(),
            why: if info.archived {
                Why::Archived
            } else {
                Why::NoPush
            },
        })
    };
    Judgement {
        verdict,
        stored_was_stale: writable != stored_writable,
    }
}

/// The guard: ONE live read of `file`'s repo, then the decision. Called once
/// per repo per write call, before anything is read for the write and before
/// any write request.
pub(crate) async fn check(adapter: &dyn GithubAdapter, file: &AccountFile) -> Verdict {
    let repo = match file.repo_ref() {
        Ok(r) => r,
        Err(_) => return Verdict::Failed(RemoteError::InvalidInput("repo name")),
    };
    let full = file.full_name();
    let judged = judge(&full, &file.repo, adapter.get_repo(&repo).await);
    if judged.stored_was_stale {
        tracing::info!(
            repo = %full,
            "a repo's push right or archived flag is not what the last listing stored; GitHub's answer decides"
        );
    }
    judged.verdict
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn row(owner: &str, repo: &str, can_push: bool, archived: bool) -> AccountRepoRow {
        AccountRepoRow {
            owner: owner.to_string(),
            repo: repo.to_string(),
            default_branch: Some("main".to_string()),
            head_sha: Some("a".repeat(40)),
            pushed_at: None,
            can_push,
            archived,
            fork: false,
        }
    }

    fn info(can_push: bool, archived: bool) -> RepoInfo {
        RepoInfo {
            id: 1,
            full_name: "o/r".to_string(),
            default_branch: "main".to_string(),
            private: false,
            can_push,
            archived,
        }
    }

    fn rows() -> Vec<AccountRepoRow> {
        vec![
            row("danrfletcher", "alpha", true, false),
            row("danrfletcher", "My Repo.v2", true, false),
            row("northcoders", "course", true, false),
        ]
    }

    // ---- which repo ------------------------------------------------------

    #[test]
    fn a_path_is_placed_in_the_repo_its_first_two_names_give() {
        let f = split(&rows(), "northcoders/course/docs/a.md").unwrap();
        assert_eq!(f.full_name(), "northcoders/course");
        assert_eq!(f.path, "docs/a.md");
        let f = split(&rows(), "danrfletcher/alpha/README.md").unwrap();
        assert_eq!(
            (f.full_name().as_str(), f.path.as_str()),
            ("danrfletcher/alpha", "README.md")
        );
    }

    #[test]
    fn the_stored_spelling_answers_to_any_letter_case() {
        let f = split(&rows(), "DanRFletcher/ALPHA/README.md").unwrap();
        assert_eq!(
            f.full_name(),
            "danrfletcher/alpha",
            "one repo, spelled as stored"
        );
        assert_eq!(f.path, "README.md");
    }

    #[test]
    fn a_name_with_spaces_and_dots_is_a_repo_when_stored_and_refused_when_not() {
        assert!(split(&rows(), "danrfletcher/My Repo.v2/x.md").is_ok());
        for bad in [
            "danrfletcher/My Repo.v3/x.md",
            "danrfletcher/../x.md",
            "../alpha/x.md",
            "danrfletcher/%61lpha/x.md",
            "danrfletcher/alph\u{e4}/x.md",
            "danrfletcher/alpha /x.md",
            "./alpha/x.md",
        ] {
            assert!(
                matches!(split(&rows(), bad), Err(PathRefusal::UnknownRepo { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_bare_owner_an_owner_level_file_and_a_bare_repo_are_refused() {
        assert_eq!(split(&rows(), "danrfletcher"), Err(PathRefusal::NoRepo));
        assert_eq!(split(&rows(), ""), Err(PathRefusal::NoRepo));
        assert_eq!(split(&rows(), "/alpha/x.md"), Err(PathRefusal::NoRepo));
        assert_eq!(
            split(&rows(), "danrfletcher//x.md"),
            Err(PathRefusal::NoRepo)
        );
        // `README.md` at the owner level is `<owner>/<name>` with nothing
        // below it: no repo of that name, and no file either way.
        assert!(split(&rows(), "danrfletcher/README.md").is_err());
        assert_eq!(
            split(&rows(), "danrfletcher/alpha"),
            Err(PathRefusal::NoFile)
        );
        assert_eq!(
            split(&rows(), "danrfletcher/alpha/"),
            Err(PathRefusal::NoFile)
        );
    }

    #[test]
    fn a_repo_that_left_the_list_is_unknown() {
        let mut left = rows();
        left.retain(|r| r.repo != "course");
        assert_eq!(
            split(&left, "northcoders/course/a.md"),
            Err(PathRefusal::UnknownRepo {
                owner: "northcoders".to_string(),
                repo: "course".to_string()
            })
        );
    }

    #[test]
    fn two_rows_that_differ_only_by_case_are_never_guessed_between() {
        let two = vec![row("o", "Repo", true, false), row("o", "repo", true, false)];
        assert_eq!(split(&two, "o/repo/x").unwrap().repo.repo, "repo");
        assert_eq!(split(&two, "o/Repo/x").unwrap().repo.repo, "Repo");
        assert!(matches!(
            split(&two, "o/REPO/x"),
            Err(PathRefusal::UnknownRepo { .. })
        ));
    }

    // ---- may it be written ------------------------------------------------

    fn kind(j: &Judgement) -> &'static str {
        match &j.verdict {
            Verdict::Allow => "allow",
            Verdict::ReadOnly(r) => match r.why {
                Why::NoPush => "read_only:no_push",
                Why::Archived => "read_only:archived",
            },
            Verdict::Failed(_) => "failed",
        }
    }

    #[test]
    fn the_live_answer_decides_whatever_the_stored_flags_say() {
        // (stored can_push, stored archived, live can_push, live archived,
        //  verdict, stored was stale)
        let table = [
            (true, false, true, false, "allow", false),
            (true, false, false, false, "read_only:no_push", true),
            (true, false, true, true, "read_only:archived", true),
            (true, false, false, true, "read_only:archived", true),
            (false, false, true, false, "allow", true),
            (false, false, false, false, "read_only:no_push", false),
            (false, true, true, false, "allow", true),
            (false, true, false, true, "read_only:archived", false),
            (true, true, true, false, "allow", true),
        ];
        for (sp, sa, lp, la, want, stale) in table {
            let got = judge("o/r", &row("o", "r", sp, sa), Ok(info(lp, la)));
            assert_eq!(kind(&got), want, "stored {sp}/{sa}, live {lp}/{la}");
            assert_eq!(
                got.stored_was_stale, stale,
                "stored {sp}/{sa}, live {lp}/{la}"
            );
        }
    }

    #[test]
    fn a_failed_live_read_is_its_own_error_whatever_the_stored_flags_say() {
        let errors = [
            RemoteError::PermissionDenied,
            RemoteError::NotFound,
            RemoteError::AuthRejected,
            RemoteError::Server { status: 502 },
            RemoteError::RateLimited {
                retry_at: SystemTime::UNIX_EPOCH + Duration::from_secs(99),
            },
            RemoteError::Moved {
                location: "https://x".to_string(),
            },
        ];
        for stored_can_push in [true, false] {
            for e in &errors {
                let got = judge(
                    "o/r",
                    &row("o", "r", stored_can_push, false),
                    Err(e.clone()),
                );
                assert_eq!(got.verdict, Verdict::Failed(e.clone()));
                assert!(!got.stored_was_stale);
            }
        }
    }

    #[test]
    fn the_refusal_starts_with_the_reason_and_names_the_repo() {
        for why in [Why::NoPush, Why::Archived] {
            let text = ReadOnly {
                repo: "northcoders/course".to_string(),
                why,
            }
            .to_string();
            assert!(text.starts_with("read_only: "), "{text}");
            assert!(text.contains("northcoders/course"), "{text}");
            assert!(!text.contains("permission_denied"), "{text}");
        }
    }

    #[test]
    fn a_missing_permissions_field_reads_as_no_push_right() {
        let info: RepoInfo =
            serde_json::from_str(r#"{"id":1,"full_name":"o/r","default_branch":"main"}"#).unwrap();
        assert!(!info.can_push && !info.archived);
        let got = judge("o/r", &row("o", "r", true, false), Ok(info));
        assert_eq!(kind(&got), "read_only:no_push");
    }
}
