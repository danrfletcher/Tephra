//! The seam between the fix engine and GitHub (atlas-27 PR-14, G16).
//!
//! A fix whose linking file is in a GitHub source is not written by the
//! local write loop: the file is Dan's clone, and Tephra never writes his
//! working tree or commits his edits (F3). The new text goes to GitHub as
//! ONE commit for the whole rename, made by [`GithubFixPort::commit`]; the
//! clone gets it later by its own fast-forward, or not at all, as the pull
//! rules (G15) say.
//!
//! The engine owns what is recorded: the pending rows, the entry in the
//! log, how often a row has been tried. The port owns what is sent: it
//! reads the files fresh, finds the link text to change, commits, and says
//! what became of each row. Nothing here keeps the bytes of a file.

use std::collections::HashMap;

use tephra_graph::Edge;

use crate::refactor::fix_write::RewriteMode;

/// The start of the message of every commit Tephra makes (E26): the clone
/// recognises the fix commits it has not got yet by it.
pub const MESSAGE_PREFIX: &str = "Tephra: update links after rename";

/// The reason a fix for a file of a repo with a local clone closes with.
pub const SKIPPED_REASON: &str = "skipped: the local copy is the primary";

/// What a row says while its commit is being made. A row that still says it
/// at the next start belongs to a commit that may have been made before the
/// daemon stopped, so the branch is looked at before a second one is made.
pub const IN_FLIGHT: &str = "committing to GitHub";

/// What a row says once the tip the commit is built on is pinned and the
/// commit is about to be sent: [`IN_FLIGHT`] and the tip. The next start
/// looks for a commit with that parent ([`pinned_tip`]); a row that says only
/// [`IN_FLIGHT`] stopped before anything was sent.
pub fn in_flight_on(tip: &str) -> String {
    format!("{IN_FLIGHT} on {tip}")
}

/// Whether `reason` is a row's [`IN_FLIGHT`] mark, with or without a tip.
pub fn is_in_flight(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r == IN_FLIGHT || r.starts_with(&format!("{IN_FLIGHT} on ")))
}

/// The tip an [`in_flight_on`] reason pinned.
pub fn pinned_tip(reason: Option<&str>) -> Option<&str> {
    reason?
        .strip_prefix(IN_FLIGHT)?
        .strip_prefix(" on ")
        .filter(|t| !t.is_empty())
}

/// The message of the commit for the rename of `old` to `new`.
pub fn commit_message(old: &str, new: &str) -> String {
    format!("{MESSAGE_PREFIX} {old} \u{2192} {new}")
}

/// One linking file and one rename it has links for (a file that links to
/// two renamed files has two rows).
#[derive(Debug, Clone)]
pub struct GithubRow {
    /// The linking file, relative to the source's root.
    pub file_path: String,
    /// Its federated id (`@source:path`), as the edges have it.
    pub file_id: String,
    pub old_path: String,
    pub new_path: String,
    pub edges: Vec<Edge>,
    pub mode: RewriteMode,
}

/// Says a job's rows are about to be sent: the tip the commit is built on.
/// Called once, before the commit is sent, so a run that stops after it can
/// find the commit again by that parent.
pub struct PinTip<'a>(pub &'a dyn Fn(&str));

impl std::fmt::Debug for PinTip<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PinTip")
    }
}

impl Clone for PinTip<'_> {
    fn clone(&self) -> Self {
        PinTip(self.0)
    }
}

/// The rows of one entry that belong to one source: one commit.
#[derive(Debug, Clone)]
pub struct GithubJob<'a> {
    pub source: String,
    /// What the entry names (a file, or a folder).
    pub entry_old: String,
    pub entry_new: String,
    pub rows: Vec<GithubRow>,
    /// An earlier run may have made this commit and stopped before it
    /// recorded it.
    pub resumed: bool,
    /// The tip that run pinned, when it got as far as sending: the parent of
    /// the commit to look for. `None` with `resumed` set means nothing was
    /// sent, and there is nothing to find.
    pub pinned_tip: Option<String>,
    /// Called with the tip this run pins, before it sends.
    pub pin: PinTip<'a>,
}

/// What became of one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowResult {
    /// The row's file is in the commit (`links` links changed).
    Written { links: usize },
    /// Nothing to change any more: the file is gone, or its links already
    /// name the new place.
    NothingToFix(String),
    /// Not done; the row stays. `burn` is true when the try counts toward
    /// the row's rounds (GitHub refused, or the file changed); false when
    /// the cause is nobody's fault (a file Dan has not pushed, a network
    /// that is away, a rate limit).
    Wait { reason: String, burn: bool },
    /// Needs a person.
    Manual(String),
}

/// What the engine asks of GitHub.
pub trait GithubFixPort: Send + Sync {
    /// Whether `source` is a GitHub source (its files are fixed by a
    /// commit).
    fn is_github(&self, source: &str) -> bool;

    /// Whether `source` is a Google Drive source (PR-15): its text files are
    /// fixed by a new revision each, not by a commit. The same port makes
    /// them: [`GithubJob`] holds the rows of one entry, and
    /// [`GithubFixPort::commit`] answers one result per row.
    fn is_drive(&self, _source: &str) -> bool {
        false
    }

    /// Whether the files of `source` are fixed through the remote and never
    /// written on disk.
    fn is_remote(&self, source: &str) -> bool {
        self.is_github(source) || self.is_drive(source)
    }

    /// Whether the file `path` of `source` is in a repo with a local clone,
    /// which gets no commit. `Err` is a cache that could not say: the row
    /// waits.
    fn skipped(&self, _source: &str, _path: &str) -> Result<bool, String> {
        Ok(false)
    }

    /// Makes the commit for `job` (blocking). One result per row, in the
    /// order of `job.rows`.
    fn commit(&self, job: &GithubJob) -> Vec<RowResult>;
}

/// The rows a `Wait` puts in the log are told by their reason; a refusal
/// that names its cause keeps the cause in the entry.
pub fn all_wait(job: &GithubJob, reason: impl Into<String>, burn: bool) -> Vec<RowResult> {
    let reason = reason.into();
    job.rows
        .iter()
        .map(|_| RowResult::Wait {
            reason: reason.clone(),
            burn,
        })
        .collect()
}

/// Groups `rows` by the file they are for, in the order the files first
/// appear: what a commit needs, one edit per file.
pub fn by_file(rows: &[GithubRow]) -> Vec<(String, Vec<usize>)> {
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        match at.get(row.file_path.as_str()) {
            Some(&k) => out[k].1.push(i),
            None => {
                at.insert(row.file_path.as_str(), out.len());
                out.push((row.file_path.clone(), vec![i]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_is_exactly_what_the_spec_gives() {
        assert_eq!(
            commit_message("docs/setup.md", "docs/install.md"),
            "Tephra: update links after rename docs/setup.md \u{2192} docs/install.md"
        );
        assert!(commit_message("a", "b").starts_with(MESSAGE_PREFIX));
    }

    #[test]
    fn rows_of_one_file_are_one_group_in_first_seen_order() {
        let row = |file: &str, old: &str| GithubRow {
            file_path: file.to_string(),
            file_id: format!("@s:{file}"),
            old_path: old.to_string(),
            new_path: "n".to_string(),
            edges: Vec::new(),
            mode: RewriteMode::Fix {
                bare_resolves: false,
            },
        };
        let rows = vec![row("b.md", "x"), row("a.md", "x"), row("b.md", "y")];
        assert_eq!(
            by_file(&rows),
            vec![
                ("b.md".to_string(), vec![0, 2]),
                ("a.md".to_string(), vec![1])
            ]
        );
    }
}
