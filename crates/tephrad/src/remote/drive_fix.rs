//! The fix of the links to a file that was renamed in Google Drive (atlas-27
//! PR-15, G16): each text file that links to it gets its new link text as ONE
//! new revision of its own (`DriveUploader::replace_media`, Drive's only
//! write), checked against Drive's head revision right before the bytes go.
//!
//! This is the half of the fix engine's remote port that is for Drive
//! ([`GithubFixer::commit`](crate::fixes::GithubFixPort::commit) calls it
//! for a Drive source). A fix is automatic, so it is not one attempt, as a
//! block ID is: what cannot be done now WAITS (E15, E25) and the next sync
//! tries it again, reading the file afresh:
//!
//! - a file with an edit that is not sent yet (`pending_upload`, a queued
//!   upload, a cached copy that is not what Drive gave) waits until it is
//!   clean, and then gets its own revision check (E25);
//! - a file that is not at the revision the index read, or that moves under
//!   the upload, waits for the sync that reads the new one (E3, E15);
//! - a network failure, a rate limit or a sign-in that was rejected waits,
//!   and says so on the source.
//!
//! A stop in the middle of an upload leaves the row pending. The next try
//! reads the head again: a head that is the revision this run made is not
//! the revision the index read, so nothing is sent twice; the sync that
//! follows reads the new text, and the row finds no link left to rewrite.

use std::time::UNIX_EPOCH;

use tephra_cache::{
    is_drive_item_kind, ITEM_KIND_GDOC, ITEM_STATE_NEEDS_ATTENTION, ITEM_STATE_PENDING_UPLOAD,
    STATUS_AUTH_REQUIRED, STATUS_OFFLINE, STATUS_SYNCING,
};
use tephra_remote::health::{health_for_error, SourceHealth};
use tephra_remote::RemoteError;

use crate::file_kind::MAX_INDEXED_BYTES;
use crate::file_lock;
use crate::fixes::remote::{all_wait, by_file, GithubJob, RowResult};
use crate::refactor::apply_changes_to_content;
use crate::remote::drive_write::{CopyHold, DriveTarget, Landing, OVERWROTE};
use crate::remote::github_fix::{in_blockquote, GithubFixer};
use crate::remote_github::{hhmm_utc, printable, DRIVE_KIND};

pub(crate) fn wait(reason: impl Into<String>, burn: bool) -> RowResult {
    RowResult::Wait {
        reason: reason.into(),
        burn,
    }
}

/// What one file's try came to.
pub(crate) enum Tried {
    /// One result for each row of the file.
    Rows(Vec<RowResult>),
    /// The remote failed the call: the rows wait, and the source says why.
    Failed(RemoteError),
}

impl GithubFixer {
    /// The new revisions for the files of `job`, one each. One result per
    /// row, in the order of `job.rows`. Blocking.
    pub(crate) fn drive_commit(&self, job: &GithubJob) -> Vec<RowResult> {
        let Some(reg) = self.registry() else {
            return all_wait(job, "the daemon is stopping", false);
        };
        let Ok(cache) = tephra_cache::Cache::open(&reg.cache_path) else {
            return all_wait(job, "the cache could not be opened", false);
        };
        let source = match cache.remote_source(&job.source) {
            Ok(Some(row)) if row.kind == DRIVE_KIND => row,
            Ok(_) => {
                return job
                    .rows
                    .iter()
                    .map(|_| RowResult::NothingToFix("the source is no longer registered".into()))
                    .collect()
            }
            Err(_) => return all_wait(job, "the cache could not be read", false),
        };
        let Ok(Some(source_id)) = cache.get_source(&job.source).map(|r| r.map(|r| r.id)) else {
            return all_wait(job, "the cache could not be read", false);
        };
        if self.hub.is_removing(&job.source) {
            return all_wait(job, "the source is being removed", false);
        }

        let mut results: Vec<Option<RowResult>> = vec![None; job.rows.len()];
        for (path, rows) in by_file(&job.rows) {
            let read = || match cache.remote_fetch_row(&job.source, &path) {
                Ok(Some(item)) => Ok(item),
                Ok(None) => Err(RowResult::NothingToFix("the file is gone".to_string())),
                Err(_) => Err(wait("the cache could not be read", false)),
            };
            let item = match read() {
                Ok(item) => item,
                Err(result) => {
                    for i in rows {
                        results[i] = Some(result.clone());
                    }
                    continue;
                }
            };
            // One writer per file, from the first look at it to the upload.
            // The lock is taken by the file's path, which is all the first
            // look is for.
            let _file = file_lock::lock(
                &DriveTarget {
                    reg: &reg,
                    hub: &self.hub,
                    cache: &cache,
                    source: &source,
                    source_id,
                    item: &item,
                }
                .lock_path(),
            );
            // The row is read again now the lock is held (the same as
            // `block.ensure_id` does): a write to this file that was ahead
            // of this one (a block ID) has left a new revision, and the
            // fix must start from it. Starting from the row read before the
            // wait, it would find Tephra's own revision "newer" than the
            // index's, use up a round, and wait for a sync that has nothing
            // new to read.
            let item = match read() {
                Ok(item) => item,
                Err(result) => {
                    for i in rows {
                        results[i] = Some(result.clone());
                    }
                    continue;
                }
            };
            let target = DriveTarget {
                reg: &reg,
                hub: &self.hub,
                cache: &cache,
                source: &source,
                source_id,
                item: &item,
            };
            let tried = match self.drive_file(&target, job, &rows) {
                Ok(tried) => tried,
                Err(rows_result) => Tried::Rows(vec![rows_result; rows.len()]),
            };
            match tried {
                Tried::Rows(rs) => {
                    for (i, r) in rows.iter().zip(rs) {
                        results[*i] = Some(r);
                    }
                }
                Tried::Failed(e) => {
                    let why = self.drive_failure_reason(&job.source, &e);
                    for i in rows {
                        results[i] = Some(wait(why.0.clone(), why.1));
                    }
                }
            }
        }
        // No partial fix: nothing here spans files, so each keeps its own.
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| RowResult::NothingToFix("no change".to_string())))
            .collect()
    }

    /// One file. `Err` is a result for all its rows.
    fn drive_file(
        &self,
        target: &DriveTarget<'_>,
        job: &GithubJob,
        rows: &[usize],
    ) -> Result<Tried, RowResult> {
        let item = target.item;
        let path = printable(&item.path);
        // A native Doc is written through the Docs API, in place (PR-16).
        if item.kind.as_deref() == Some(ITEM_KIND_GDOC) {
            return self.docs_file(target, job, rows);
        }
        if is_drive_item_kind(item.kind.as_deref().unwrap_or("")) {
            return Err(RowResult::Manual(
                "a Google document that is not a Doc: its links are not rewritten".to_string(),
            ));
        }
        let Some(file_id) = item.file_id.clone() else {
            return Err(RowResult::NothingToFix("the file has no Drive id".into()));
        };
        let Some(recorded) = item.revision.clone().filter(|r| !r.is_empty()) else {
            return Err(wait(
                "the file has not been read yet: the next sync reads it",
                false,
            ));
        };

        // Dan's own changes first (E25): nothing is read or sent while the
        // file is not clean.
        let unsent = |why: &str| {
            wait(
                format!("waiting: {path} {why}; the fix is made when it is clean"),
                false,
            )
        };
        if matches!(
            item.state.as_str(),
            ITEM_STATE_PENDING_UPLOAD | ITEM_STATE_NEEDS_ATTENTION
        ) || target
            .cache
            .has_queued_upload(&item.source, &item.path)
            .unwrap_or(false)
        {
            return Err(unsent("has an edit that is not sent yet"));
        }
        let copy = match target.cached_copy() {
            Ok(copy) => copy,
            Err(CopyHold::Unsent) => return Err(unsent("has an edit that is not sent yet")),
            Err(CopyHold::Other(why)) => {
                return Err(wait(format!("waiting: {path}: {why}"), false));
            }
        };

        // The text, read now from Drive: the bytes live in this block only
        // (F12).
        let ran = self.registry().map(|reg| {
            reg.runtime.block_on(async {
                let drive = &*self.hub.drive;
                let head = crate::remote::drive_write::head_for_write(drive, &file_id).await?;
                Ok((head, ()))
            })
        });
        let head = match ran {
            Some(Ok((head, ()))) => head,
            Some(Err(RemoteError::NotFound)) => {
                return Err(RowResult::NothingToFix("the file is gone on Drive".into()))
            }
            Some(Err(e)) => return Ok(Tried::Failed(e)),
            None => return Err(wait("the daemon is stopping", false)),
        };
        // A file the account may only view is not written to: the row waits,
        // as a repo with no push right does, and nothing is sent.
        if let Some(why) = crate::remote::drive_write::view_only_refusal(&head) {
            return Err(wait(why, false));
        }
        if head.trashed {
            return Err(RowResult::NothingToFix(
                "the file is in the Drive trash".into(),
            ));
        }
        // The links this fix rewrites are where the index read them: a head
        // that is another revision is read by the next sync, and the row is
        // tried again then (E15).
        if head.revision() != Some(recorded.as_str()) {
            return Err(wait(
                format!("changed on Drive: {path} has a newer revision; the next sync reads it"),
                true,
            ));
        }
        if head.size.is_some_and(|s| s > MAX_INDEXED_BYTES) {
            return Err(RowResult::Manual(
                "the file is too large for its links to be rewritten".to_string(),
            ));
        }
        let Some(reg) = self.registry() else {
            return Err(wait("the daemon is stopping", false));
        };
        let bytes = match reg.runtime.block_on(self.hub.drive.download(&file_id)) {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Tried::Failed(e)),
        };
        let Ok(mut text) = String::from_utf8(bytes) else {
            return Err(RowResult::Manual(
                "the file is not UTF-8 text, so its links are not rewritten".to_string(),
            ));
        };

        let mut out: Vec<RowResult> = Vec::with_capacity(rows.len());
        let mut wrote = false;
        for &i in rows {
            let row = &job.rows[i];
            let contents = std::collections::HashMap::from([(row.file_id.clone(), text.clone())]);
            let all = row
                .mode
                .changes(&row.edges, &contents, &row.old_path, &row.new_path);
            // A link in a quote is left as it is.
            let found = all.len();
            let changes: Vec<crate::refactor::LinkChange> = all
                .into_iter()
                .filter(|c| !in_blockquote(&text, c.byte_start))
                .collect();
            if changes.is_empty() {
                out.push(RowResult::NothingToFix(
                    if found > 0 {
                        "its links are in quotes, which are not rewritten"
                    } else {
                        "the file has no link left to rewrite"
                    }
                    .to_string(),
                ));
                continue;
            }
            let refs: Vec<&crate::refactor::LinkChange> = changes.iter().collect();
            match apply_changes_to_content(&text, &refs) {
                Ok(next) => {
                    text = next;
                    wrote = true;
                    out.push(RowResult::Written {
                        links: changes.len(),
                    });
                }
                Err(_) => out.push(wait(
                    "changed on Drive: the links are not where they were",
                    true,
                )),
            }
        }
        if !wrote {
            return Ok(Tried::Rows(out));
        }
        // One of the rows that has to wait holds the file's revision back:
        // no half of a fix.
        if let Some((reason, burn)) = out.iter().find_map(|r| match r {
            RowResult::Wait { reason, burn } => Some((reason.clone(), *burn)),
            _ => None,
        }) {
            for r in out.iter_mut() {
                if matches!(r, RowResult::Written { .. }) {
                    *r = wait(reason.clone(), burn);
                }
            }
            return Ok(Tried::Rows(out));
        }

        // The check right before the bytes go (E3).
        let sent: Result<Option<(String, Landing)>, RemoteError> = reg.runtime.block_on(async {
            let again =
                crate::remote::drive_write::head_for_write(&*self.hub.drive, &file_id).await?;
            if again.trashed || again.revision() != Some(recorded.as_str()) {
                return Ok(None);
            }
            if self.hub.is_removing(&item.source) {
                return Ok(None);
            }
            match target
                .send(
                    &file_id,
                    &head.mime_type,
                    text.as_bytes(),
                    again.etag.as_deref(),
                )
                .await
            {
                Ok(revision) => {
                    // For a Drive that does not honour the `If-Match`: a
                    // revision that came between is found now.
                    let landing = target.landing(&file_id, &recorded, &revision).await;
                    Ok(Some((revision, landing)))
                }
                // Moved while the text was on its way: Drive refused it and
                // nothing changed (E3).
                Err(e) if crate::remote::drive_write::moved_under_write(&e) => Ok(None),
                Err(e) => Err(e),
            }
        });
        let (revision, landing) = match sent {
            Ok(Some(sent)) => sent,
            Ok(None) => {
                return Ok(Tried::Rows(vec![
                    wait(
                        format!("changed on Drive: {path} moved while the fix was made"),
                        true,
                    );
                    rows.len()
                ]))
            }
            Err(e) => return Ok(Tried::Failed(e)),
        };
        tracing::info!(
            source = %item.source,
            "Tephra put a link fix on a Drive file as a new revision"
        );
        target.finish(copy, &text, &revision);
        if landing == Landing::Overwrote {
            // The fix is in Drive and stays; what it replaced needs a person.
            for r in out.iter_mut() {
                if matches!(r, RowResult::Written { .. }) {
                    *r = RowResult::Manual(format!("{path}: {OVERWROTE}"));
                }
            }
        }
        Ok(Tried::Rows(out))
    }

    /// What a failed Drive call means for the rows, and for the source's
    /// status. The reason, and whether the try counts toward the row's
    /// rounds.
    fn drive_failure_reason(&self, source: &str, error: &RemoteError) -> (String, bool) {
        let (status, why) = match (health_for_error(error), error) {
            (Some(SourceHealth::Syncing { retry_at }), _) => {
                let secs = retry_at
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                (
                    Some(STATUS_SYNCING),
                    format!(
                        "rate limited by Google Drive; polling resumes at {}",
                        hhmm_utc(secs)
                    ),
                )
            }
            (Some(SourceHealth::AuthRequired), _) => (
                Some(STATUS_AUTH_REQUIRED),
                crate::remote_drive::REASON_TOKEN.to_string(),
            ),
            (None, RemoteError::Unreachable(_) | RemoteError::Server { .. }) => (
                Some(STATUS_OFFLINE),
                crate::remote_drive::offline_reason(error),
            ),
            (None, other) => (None, format!("Google Drive refused the fix: {other}")),
        };
        if let Some(status) = status {
            self.set_status(source, status, &why);
            // The cause is the source's, not the fix's: the rows do not use
            // up a round.
            return (why, false);
        }
        (why, true)
    }
}
