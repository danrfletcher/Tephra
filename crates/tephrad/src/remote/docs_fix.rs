//! The fix of the links to a file that was renamed, in a native Google Doc
//! (atlas-27 PR-16, G16, GP11). The Doc is the one place a link is written
//! into without a file: Tephra reads its structure (`documents.get`), finds
//! the one paragraph each link is in, and changes the characters of the link
//! in ONE `documents:batchUpdate` of range edits, highest index first, that
//! names the revision it was read at. Docs is never downloaded and never
//! edited globally (F6).
//!
//! The rest is the Drive text-file fix's ([`super::drive_fix`]): what cannot
//! be done now WAITS and is tried again after a fresh read (E15), and a
//! refusal of Docs' own (a revision that moved, rate limits, a rejected
//! token) is told the same way on the source.
//!
//! - **No unique match, a style boundary, a revision that moved** (E19):
//!   nothing is written; the row stays pending with the reason, each try
//!   counts toward the row's rounds, and the next sync reads the Doc again.
//! - **A link that cannot be placed** (a footnote, the target of a Markdown
//!   link): never guessed. Every link that can be placed is fixed in the same
//!   batch; the row then says what was left, and needs a person.
//! - **A link in code or a quote** is never touched.

use tephra_remote::docs::{DocsWriteError, DocumentRead};
use tephra_remote::RemoteError;

use crate::fixes::remote::{GithubJob, RowResult};
use crate::remote::docs_edit::{
    is_footnote_line, line_key, link_requests, plan_edits, DocMap, Refusal, Want,
};
use crate::remote::drive_fix::{wait, Tried};
use crate::remote::drive_write::{record_text, DriveTarget, ItemStamp};
use crate::remote::github_fix::{in_blockquote, GithubFixer};
use crate::remote_github::printable;

/// What one row came to, before the write.
#[derive(Default)]
struct RowPlan {
    /// Links that go in the batch.
    placed: usize,
    /// Links in code or a quote, which are left alone.
    left_alone: usize,
    /// Links that cannot be placed, with why.
    unplaceable: Vec<&'static str>,
    /// Links the row had at all.
    found: usize,
}

/// The byte offset where line `line` (1-based) of `text` starts.
fn line_start(text: &str, line: usize) -> Option<usize> {
    let mut at = 0;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 == line {
            return Some(at);
        }
        at += l.len();
    }
    None
}

/// The text of line `line` (1-based).
fn line_of(text: &str, line: usize) -> &str {
    text.split('\n')
        .nth(line.saturating_sub(1))
        .unwrap_or_default()
}

impl GithubFixer {
    /// The links of the rows of one native Doc. `Err` is a result for every
    /// row.
    pub(crate) fn docs_file(
        &self,
        target: &DriveTarget<'_>,
        job: &GithubJob,
        rows: &[usize],
    ) -> Result<Tried, RowResult> {
        let item = target.item;
        let path = printable(&item.path);
        let Some(file_id) = item.file_id.clone() else {
            return Err(RowResult::NothingToFix("the Doc has no Drive id".into()));
        };
        let Some(recorded) = item.revision.clone().filter(|r| !r.is_empty()) else {
            return Err(wait(
                "the Doc has not been read yet: the next sync reads it",
                false,
            ));
        };
        let Some(reg) = self.registry() else {
            return Err(wait("the daemon is stopping", false));
        };
        let drive = &*self.hub.drive;

        // The Doc is where the index read it (E3, E15).
        let head = match reg
            .runtime
            .block_on(crate::remote::drive_write::head_for_write(drive, &file_id))
        {
            Ok(head) => head,
            Err(RemoteError::NotFound) => {
                return Err(RowResult::NothingToFix("the Doc is gone on Drive".into()))
            }
            Err(e) => return Ok(Tried::Failed(e)),
        };
        if let Some(why) = crate::remote::drive_write::view_only_refusal(&head) {
            return Err(wait(why, false));
        }
        if head.trashed {
            return Err(RowResult::NothingToFix(
                "the Doc is in the Drive trash".into(),
            ));
        }
        if head.revision() != Some(recorded.as_str()) {
            return Err(wait(
                format!("changed on Drive: {path} has a newer revision; the next sync reads it"),
                true,
            ));
        }
        let export = match reg.runtime.block_on(drive.export_markdown(&file_id)) {
            Ok(bytes) => bytes,
            Err(RemoteError::NotFound) => {
                return Err(RowResult::NothingToFix("the Doc is gone on Drive".into()))
            }
            Err(e) => return Ok(Tried::Failed(e)),
        };
        let Ok(text) = String::from_utf8(export) else {
            return Err(RowResult::Manual(
                "the Doc's text is not UTF-8, so its links are not rewritten".to_string(),
            ));
        };

        // What the index says: where each link is, as lines of the export.
        let mut plans: Vec<RowPlan> = Vec::with_capacity(rows.len());
        let mut wants: Vec<Want> = Vec::new();
        for &i in rows {
            let row = &job.rows[i];
            let contents = std::collections::HashMap::from([(row.file_id.clone(), text.clone())]);
            let mut plan = RowPlan::default();
            for c in row
                .mode
                .changes(&row.edges, &contents, &row.old_path, &row.new_path)
            {
                plan.found += 1;
                if in_blockquote(&text, c.byte_start) {
                    plan.left_alone += 1;
                    continue;
                }
                let line = line_of(&text, c.line);
                if is_footnote_line(line) {
                    plan.unplaceable.push("in a footnote");
                    continue;
                }
                if !c.before.starts_with("[[") {
                    plan.unplaceable.push("the target of a Markdown link");
                    continue;
                }
                let col = c
                    .byte_start
                    .saturating_sub(line_start(&text, c.line).unwrap_or(0));
                let Some(key) = line_key(&text, c.line, col) else {
                    plan.unplaceable
                        .push("in a table row the structure cannot place");
                    continue;
                };
                plan.placed += 1;
                match wants
                    .iter_mut()
                    .find(|w| w.key == key && w.before == c.before)
                {
                    Some(w) if w.after == c.after => w.expected += 1,
                    Some(_) => {
                        return Err(wait(
                            format!(
                                "needs attention: {path}: no unique match: one link text has two new texts; nothing was written"
                            ),
                            true,
                        ))
                    }
                    None => wants.push(Want {
                        key,
                        before: c.before.clone(),
                        after: c.after.clone(),
                        expected: 1,
                    }),
                }
            }
            plans.push(plan);
        }

        let results = |wrote: bool, why: Option<(String, bool)>| -> Vec<RowResult> {
            plans
                .iter()
                .map(|p| {
                    if !p.unplaceable.is_empty() {
                        let mut reasons = p.unplaceable.clone();
                        reasons.sort_unstable();
                        reasons.dedup();
                        let left = p.unplaceable.len();
                        let done = if wrote { p.placed } else { 0 };
                        return RowResult::Manual(format!(
                            "{path}: {done} link(s) fixed, {left} left as they are, not placed in the Doc ({}); change them in Google Docs",
                            reasons.join(", ")
                        ));
                    }
                    if p.placed == 0 {
                        return RowResult::NothingToFix(
                            if p.found > 0 {
                                "its links are in quotes, which are not rewritten"
                            } else {
                                "the Doc has no link left to rewrite"
                            }
                            .to_string(),
                        );
                    }
                    match (&why, wrote) {
                        (Some((reason, burn)), _) => wait(reason.clone(), *burn),
                        (None, _) => RowResult::Written { links: p.placed },
                    }
                })
                .collect()
        };
        if wants.is_empty() {
            return Ok(Tried::Rows(results(false, None)));
        }

        // The Doc's structure, read now, and where each link is in it.
        let refused = |r: Refusal| {
            Ok(Tried::Rows(results(
                false,
                Some((
                    format!(
                        "needs attention: {path}: {}; nothing was written",
                        r.reason()
                    ),
                    true,
                )),
            )))
        };
        let read = match reg.runtime.block_on(self.hub.docs.get_document(&file_id)) {
            Ok(read) => read,
            Err(RemoteError::NotFound) => {
                return Err(RowResult::NothingToFix("the Doc is gone on Drive".into()))
            }
            Err(e) => return Ok(Tried::Failed(e)),
        };
        let map = match DocMap::parse(&read.revision_id, &read.document) {
            Ok(map) => map,
            Err(why) => {
                return Err(wait(
                    format!("needs attention: {path}: the Doc's structure was not understood ({why}); nothing was written"),
                    true,
                ))
            }
        };
        let edits = match plan_edits(&map, &wants) {
            Ok(edits) => edits,
            Err(r) => return refused(r),
        };
        let requests = link_requests(&edits);
        if requests.is_empty() {
            // The links already say what they should.
            return Ok(Tried::Rows(vec![
                RowResult::NothingToFix(
                    "the Doc's links already name the new place".to_string()
                );
                rows.len()
            ]));
        }

        // The check right before the write (E19): the Doc is still the
        // revision the plan was made on. Docs checks it again itself.
        let again: Result<DocumentRead, RemoteError> =
            reg.runtime.block_on(self.hub.docs.get_document(&file_id));
        match again {
            Ok(again) if again.revision_id == read.revision_id => {}
            Ok(_) => {
                return Ok(Tried::Rows(results(
                    false,
                    Some((
                        format!("needs attention: changed on Drive: {path} moved before the fix was made; nothing was written"),
                        true,
                    )),
                )))
            }
            Err(RemoteError::NotFound) => {
                return Err(RowResult::NothingToFix("the Doc is gone on Drive".into()))
            }
            Err(e) => return Ok(Tried::Failed(e)),
        }
        if self.hub.is_removing(&item.source) {
            return Err(wait("the source is being removed", false));
        }
        let sent = reg.runtime.block_on(self.hub.docs.batch_update(
            &file_id,
            &read.revision_id,
            requests,
        ));
        match sent {
            Ok(()) => {}
            Err(DocsWriteError::Changed) => {
                return Ok(Tried::Rows(results(
                    false,
                    Some((
                        format!("needs attention: changed on Drive: {path} moved while the fix was made; nothing was written"),
                        true,
                    )),
                )))
            }
            Err(DocsWriteError::Remote(RemoteError::NotFound)) => {
                return Err(RowResult::NothingToFix("the Doc is gone on Drive".into()))
            }
            Err(DocsWriteError::Remote(e)) => return Ok(Tried::Failed(e)),
        }
        tracing::info!(
            source = %item.source,
            "Tephra put a link fix into a Google Doc"
        );
        reg.runtime
            .block_on(refresh_index(target, &file_id, &recorded));
        Ok(Tried::Rows(results(true, None)))
    }
}

/// The Doc was written: the index is brought to the text and revision Drive
/// has now, so the sync that follows finds nothing to do and the next write
/// plans on what is there. Reads only. When Drive's revision moves while it
/// is read (another edit), nothing is recorded and the sync reads the Doc.
/// No file is made and the item's state is not changed (F6).
pub(crate) async fn refresh_index(target: &DriveTarget<'_>, file_id: &str, recorded: &str) -> bool {
    let drive = &*target.hub.drive;
    let Ok(first) = drive.get_file(file_id).await else {
        return false;
    };
    let Ok(bytes) = drive.export_markdown(file_id).await else {
        return false;
    };
    let Ok(second) = drive.get_file(file_id).await else {
        return false;
    };
    let (Some(a), Some(b)) = (first.revision(), second.revision()) else {
        return false;
    };
    if a != b || a == recorded {
        return false;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };
    record_text(
        target.reg,
        target.cache,
        &target.source.name,
        target.source_id,
        &target.item.path,
        &text,
        ItemStamp::Revision {
            revision: a,
            copy: None,
        },
    )
}
