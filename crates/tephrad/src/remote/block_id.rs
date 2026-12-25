//! `block.ensure_id` on a file of a remote source (atlas-27 PR-15, G17): the
//! one write Tephra makes into a GitHub or Drive text or code file for a
//! block ID. Nothing else about the local engine changes: the same pure
//! planners (`plan_ensure`, `plan_code`) decide what to insert, and the same
//! refusals apply ([`crate::block_id::check_row`]).
//!
//! The write goes where the rest of Tephra's writes to a remote go, and
//! nowhere else (F2, F3):
//!
//! - **GitHub.** The file is read from the branch tip through the API, the
//!   ID is inserted, and ONE non-forced commit of that one file is made on
//!   the tracked branch ([`GithubCommitter::commit_files`], pinned to the tip
//!   the file was read at). The clone and its working tree are never written:
//!   the next sync fast-forwards the clone, which then shows `behind by 1`
//!   until it does.
//! - **Drive.** The file is read from Drive at its head revision, the ID is
//!   inserted, and the new text is sent with `DriveUploader::replace_media`
//!   as a new revision, after a last look at the head revision just before
//!   the bytes go (E3). A cached copy is rewritten (and stamped, so the
//!   upload watcher does not take it for an edit of Dan's).
//!
//! A block ID is something the user asked for now, so each call is ONE
//! attempt that says what happened: it is never queued, and a file that has
//! an edit of Dan's behind it (a queued upload, an uncommitted or unpushed
//! change in the clone, a copy that is not what Drive gave) is refused, not
//! waited for (E25). A file that changed on the remote since Tephra last
//! read it is refused as `file changed, try again` (E3): the line the caller
//! meant may not be the line it is now.
//!
//! A file of a repo with a local clone is refused as
//! `skipped_local_primary` (tephra-6), before any request and again right
//! before the commit.
//!
//! After a write the index holds the new text, and the item the new blob
//! (GitHub) or revision (Drive), in the same transaction: the answer to the
//! next call, a backlink query and a search all see the ID at once. A file
//! that was not cached stays `remote` with no bytes kept (F12).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use rand::RngCore;
use tephra_cache::{
    is_drive_item_kind, Cache, RemoteFetchRow, RemoteSourceRow, UnitRow, ITEM_KIND_GDOC,
    ITEM_STATE_DOWNLOADING, ITEM_STATE_NEEDS_ATTENTION, ITEM_STATE_NOT_PUSHED,
    ITEM_STATE_PENDING_UPLOAD,
};
use tephra_remote::github::{full_tree, GitBlobHasher, RepoRef, TreeEntryKind};
use tephra_remote::github_commit::{CommitError, CommitRequest, FileEdit};
use tephra_remote::{Conditional, RemoteError};

use crate::block_id::{
    check_row, plan_for, refused, wire_for, BlockIdError, BlockTarget, EnsureIdWire, Plan,
};
use crate::file_kind::MAX_INDEXED_BYTES;
use crate::file_lock;
use crate::registry::SourceRegistry;
use crate::remote::drive_write::{record_text, CopyHold, DriveTarget, ItemStamp, Landing};
use crate::remote::github_fix::{GithubFixer, Hold};
use crate::remote::safe_path;
use crate::remote::subfolder;
use crate::remote::write_guard::{self, AccountFile, Verdict};
use crate::remote_github::{hhmm_utc, printable, RemoteHub, DRIVE_KIND, GITHUB_KIND};

/// The refusal for a file that is not as Tephra last read it.
const STALE: &str = "file changed, try again";

/// `block.ensure_id` for `unit` when `source` is a remote source; `None` when
/// it is not (the local engine goes on). Blocks the calling thread: the RPC
/// server runs it on its blocking pool, like every other write.
pub(crate) fn ensure(
    reg: &Arc<SourceRegistry>,
    rng: &Mutex<Box<dyn RngCore + Send>>,
    unit: &str,
    source: &str,
    rel_path: &str,
    target: &BlockTarget,
) -> Option<Result<EnsureIdWire, BlockIdError>> {
    let cache = Cache::open_read_only(&reg.cache_path).ok()?;
    let row = cache.get_source(source).ok().flatten()?;
    if !row.is_remote() {
        return None;
    }
    Some(Run::begin(reg, rng, unit, source, rel_path, target).and_then(Run::go))
}

/// Refuses a file of a repo with a local clone (`skipped_local_primary`).
fn refuse_skipped(
    cache: &Cache,
    source: &RemoteSourceRow,
    rel_path: &str,
) -> Result<(), BlockIdError> {
    match crate::clones::refusal(cache, source, rel_path) {
        Ok(None) => Ok(()),
        Ok(Some(message)) => Err(refused(message)),
        Err(e) => Err(refused(e.to_string())),
    }
}

/// Where one GitHub file is: see [`Run::github_place`].
struct Place {
    repo: RepoRef,
    branch: String,
    /// The file's path in the repo's tree.
    path: String,
    /// The file as a whole-account source places it, or as a folder of a
    /// repo does (its repo is guarded the same way); `None` for a
    /// single-repo source (whose writes are not guarded: the write itself
    /// says when the token may not write, as it always did).
    account: Option<AccountFile>,
}

/// One call, with everything it looked up.
struct Run<'a> {
    reg: &'a Arc<SourceRegistry>,
    hub: Arc<RemoteHub>,
    rng: &'a Mutex<Box<dyn RngCore + Send>>,
    cache: Cache,
    unit: &'a str,
    source: RemoteSourceRow,
    source_id: i64,
    rel_path: &'a str,
    target: &'a BlockTarget,
    unit_row: UnitRow,
    item: RemoteFetchRow,
}

impl<'a> Run<'a> {
    /// The early refusals, which depend only on the cache.
    fn begin(
        reg: &'a Arc<SourceRegistry>,
        rng: &'a Mutex<Box<dyn RngCore + Send>>,
        unit: &'a str,
        source: &str,
        rel_path: &'a str,
        target: &'a BlockTarget,
    ) -> Result<Run<'a>, BlockIdError> {
        let no_such = || refused(format!("no such unit: {unit}"));
        let hub = reg
            .remote
            .get()
            .cloned()
            .ok_or_else(|| refused("remote sources are not available"))?;
        let cache = Cache::open(&reg.cache_path).map_err(|e| refused(e.to_string()))?;
        let src = cache
            .remote_source(source)
            .map_err(|e| refused(e.to_string()))?
            .ok_or_else(no_such)?;
        let source_id = cache
            .get_source(source)
            .map_err(|e| refused(e.to_string()))?
            .ok_or_else(no_such)?
            .id;
        if hub.is_removing(source) {
            return Err(refused(format!(
                "source \"{source}\" is being removed: its files cannot be written"
            )));
        }
        // Before the item lookups: a skipped repo has no items.
        refuse_skipped(&cache, &src, rel_path)?;
        let (unit_row, item) = look(&cache, &src, source, source_id, unit, rel_path, target)?;
        Ok(Run {
            reg,
            hub,
            rng,
            cache,
            unit,
            source: src,
            source_id,
            rel_path,
            target,
            unit_row,
            item,
        })
    }

    /// Reads the unit row and the item row again, and applies the refusals
    /// that depend on them. Called once this call holds the file's lock: a
    /// call that waited for another write to the same file must start from
    /// what that write left (its new blob or revision), not from the rows it
    /// read before it waited.
    fn reload(&mut self) -> Result<(), BlockIdError> {
        let (unit_row, item) = look(
            &self.cache,
            &self.source,
            &self.source.name,
            self.source_id,
            self.unit,
            self.rel_path,
            self.target,
        )?;
        self.unit_row = unit_row;
        self.item = item;
        Ok(())
    }

    fn go(self) -> Result<EnsureIdWire, BlockIdError> {
        match self.source.kind.as_str() {
            GITHUB_KIND => self.github(),
            DRIVE_KIND => self.drive(),
            other => Err(refused(format!(
                "{} is in a {other} source: Tephra cannot write there",
                self.unit
            ))),
        }
    }

    /// The plan for `content`, with the injected random source.
    fn plan(&self, content: &str) -> Result<Plan, BlockIdError> {
        let mut rng = self.rng.lock().unwrap_or_else(|p| p.into_inner());
        plan_for(
            self.unit,
            self.rel_path,
            &self.unit_row.kind,
            content,
            self.target,
            &mut **rng,
        )
    }

    /// The plan's answer, and what to write when there is something to.
    fn decide(&self, content: &str) -> Result<Decision, BlockIdError> {
        let plan = self.plan(content)?;
        if let Some(wire) = wire_for(&self.source.name, self.rel_path, &plan) {
            return Ok(Decision::Nothing(wire));
        }
        let Plan::Insert { id, new_content } = plan else {
            return Err(refused("nothing to write"));
        };
        Ok(Decision::Write { id, new_content })
    }

    /// The key a write to this file takes the file lock by: where its cached
    /// copy is, or would be.
    fn lock_path(&self) -> PathBuf {
        if self.source.kind == GITHUB_KIND {
            let mut path = self.hub.cache_dir(&self.source.name);
            path.push("clone");
            path.extend(safe_path::safe_segments(self.rel_path));
            path
        } else {
            self.target().lock_path()
        }
    }

    fn link(&self, id: &str) -> String {
        crate::block_id::link_for(&self.source.name, self.rel_path, &format!("^{id}"))
    }

    /// The Drive item this call is about.
    fn target(&self) -> DriveTarget<'_> {
        DriveTarget {
            reg: self.reg,
            hub: &self.hub,
            cache: &self.cache,
            source: &self.source,
            source_id: self.source_id,
            item: &self.item,
        }
    }

    // ---------------------------------------------------------------------
    // GitHub
    // ---------------------------------------------------------------------

    /// Where the file is in GitHub: the repo, the branch and the file's path
    /// in that repo's tree. A single-repo source has them in its row; a
    /// whole-account source finds them from the first two names of the
    /// file's path, checked against the stored list of the account's repos
    /// (PR-6), and refuses a path that is in no stored repo before any
    /// request.
    fn github_place(&self) -> Result<Place, BlockIdError> {
        if write_guard::is_whole_account(&self.source) {
            let file = write_guard::resolve(&self.cache, &self.source.name, self.rel_path)
                .map_err(|why| refused(format!("{}: {why}", self.unit)))?;
            let repo = file
                .repo_ref()
                .map_err(|why| refused(format!("{}: {why}", self.unit)))?;
            let Some(branch) = file.repo.default_branch.clone() else {
                return Err(refused(format!(
                    "{} has no commit to write on: {} has no default branch",
                    self.unit,
                    file.full_name()
                )));
            };
            return Ok(Place {
                repo,
                branch,
                path: file.path.clone(),
                account: Some(file),
            });
        }
        let (Ok(repo), Some(branch)) = (
            RepoRef::parse(&self.source.target),
            self.source.branch.clone(),
        ) else {
            return Err(refused(format!(
                "source \"{}\" names no repository or branch",
                self.source.name
            )));
        };
        // A folder of a repo (PR-10): the file is `<subpath>/<rel>` in the
        // repo's tree. A path that could leave the folder is refused before
        // it is joined, and before any request.
        let path = subfolder::repo_path(self.source.subpath.as_deref(), self.rel_path)
            .map_err(|why| refused(format!("{}: {why}", self.unit)))?;
        // The account's right to push to the repo is read live before the
        // write, as for any file of a whole-account source (E3, F6): the
        // child of a promote writes under the rule its parent had.
        let account = self.source.subpath.is_some().then(|| AccountFile {
            repo: tephra_cache::AccountRepoRow {
                owner: repo.owner().to_string(),
                repo: repo.name().to_string(),
                default_branch: Some(branch.clone()),
                head_sha: None,
                pushed_at: None,
                can_push: true,
                archived: false,
                fork: false,
            },
            path: path.clone(),
        });
        Ok(Place {
            repo,
            branch,
            path,
            account,
        })
    }

    fn github(mut self) -> Result<EnsureIdWire, BlockIdError> {
        let unit = self.unit;
        let place = self.github_place()?;
        let branch = place.branch.clone();

        // One writer per file from the first look at it to the commit.
        let _file = file_lock::lock(&self.lock_path());

        // The rows are read again now the lock is held: a write to this
        // file that was ahead of this call has moved the item to its new
        // blob, and this call plans on that one, not on the one it saw
        // before it waited.
        self.reload()?;
        let recorded = self
            .item
            .sha
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| refused(STALE))?;
        if self.item.state == ITEM_STATE_NOT_PUSHED || self.item.state == ITEM_STATE_NEEDS_ATTENTION
        {
            return Err(refused(format!(
                "{unit} has changes in the clone that are not pushed: try again when it is clean"
            )));
        }

        // Dan's own changes first (E25): nothing is read or sent while the
        // file is not clean.
        let files = [self.rel_path.to_string()];
        let fixer = GithubFixer::new(self.hub.clone());
        if let Some(hold) = fixer.clone_holds(&self.cache, &self.source.name, &branch, &files) {
            return Err(refused(match hold {
                Hold::Unsent(_) => format!(
                    "{unit} has an edit that is not sent yet: try again when it is clean"
                ),
                Hold::Unpushed(_) => format!(
                    "{unit} has changes in the clone that are not pushed: try again when it is clean"
                ),
                Hold::Unlooked => {
                    "the clone could not be looked at: try again in a moment".to_string()
                }
            }));
        }

        let made = self
            .reg
            .runtime
            .block_on(self.github_read_and_commit(&place, &recorded))?;
        match made {
            Decision::Nothing(wire) => Ok(wire),
            Decision::Write { id, new_content } => {
                let mut hasher = GitBlobHasher::new(new_content.len() as u64);
                hasher.update(new_content.as_bytes());
                let sha = hasher.finish();
                record_text(
                    self.reg,
                    &self.cache,
                    &self.source.name,
                    self.source_id,
                    self.rel_path,
                    &new_content,
                    ItemStamp::Blob(&sha),
                );
                Ok(EnsureIdWire {
                    link: self.link(&id),
                    id: Some(id),
                    created: true,
                })
            }
        }
    }

    /// Reads the file at the branch tip, plans, and commits when there is
    /// something to write. In a whole-account source the repo is read live
    /// FIRST (the write guard, once per call): a repo the account may not
    /// write to is refused as `read_only` before anything else is asked of
    /// GitHub.
    async fn github_read_and_commit(
        &self,
        place: &Place,
        recorded: &str,
    ) -> Result<Decision, BlockIdError> {
        let unit = self.unit;
        let adapter = &*self.hub.adapter;
        let (repo, branch, path) = (&place.repo, place.branch.as_str(), place.path.as_str());
        if let Some(file) = &place.account {
            match write_guard::check(adapter, file).await {
                Verdict::Allow => {}
                Verdict::ReadOnly(why) => return Err(refused(why.to_string())),
                Verdict::Failed(e) => return Err(github_failure(e)),
            }
        }
        let head = match adapter
            .poll_ref(repo, branch, None)
            .await
            .map_err(github_failure)?
        {
            Conditional::Modified(head) => head,
            Conditional::NotModified => {
                return Err(github_failure(RemoteError::BadResponse("branch tip")))
            }
        };
        let tree = full_tree(adapter, repo, &head.sha)
            .await
            .map_err(github_failure)?;
        let entry = tree
            .entries
            .iter()
            .find(|e| e.path == path)
            .ok_or_else(|| refused(format!("{STALE} ({unit} is gone from GitHub)")))?;
        if entry.kind != TreeEntryKind::Blob || !matches!(entry.mode.as_str(), "100644" | "100755")
        {
            return Err(refused(format!("{unit} is not a regular file")));
        }
        // The line the caller means is a line of the file as Tephra read
        // it: a file that is another blob now is refused (E3).
        if entry.sha != recorded {
            return Err(refused(STALE));
        }
        if entry.size.is_some_and(|s| s > MAX_INDEXED_BYTES) {
            return Err(refused(format!(
                "{unit} is over the size limit and is indexed by name only"
            )));
        }
        let bytes = adapter
            .get_blob(repo, &entry.sha)
            .await
            .map_err(github_failure)?;
        // A Git LFS pointer is a few lines of text that stand for a file
        // kept elsewhere: a block ID in it would break the pointer.
        if crate::remote_github::is_lfs_pointer(&bytes) {
            return Err(refused(format!(
                "{unit} is a Git LFS pointer, not the file itself, so no block ID can be added"
            )));
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            refused(format!(
                "{unit} is not valid UTF-8, so Tephra will not write to it"
            ))
        })?;
        let decision = self.decide(&content)?;
        let Decision::Write { id, new_content } = &decision else {
            return Ok(decision);
        };
        // A clone may have been stored while the file was read.
        refuse_skipped(&self.cache, &self.source, self.rel_path)?;
        let message = format!("Tephra: add block ID ^{id} to {}", printable(path));
        let made = self
            .hub
            .github_committer
            .commit_files(CommitRequest {
                repo: repo.clone(),
                branch: branch.to_string(),
                tip: head.sha.clone(),
                message,
                edits: vec![FileEdit {
                    path: path.to_string(),
                    mode: entry.mode.clone(),
                    content: new_content.clone(),
                }],
            })
            .await
            .map_err(|e| match e {
                CommitError::TipMoved => refused(STALE),
                CommitError::BranchProtected => refused(format!(
                    "branch protected: GitHub does not let Tephra commit to {}",
                    printable(branch)
                )),
                CommitError::NoWriteAccess => refused(format!(
                    "the token cannot write to {}: block IDs need a token with write access",
                    repo.full_name()
                )),
                CommitError::Remote(e) => github_failure(e),
            })?;
        tracing::info!(
            source = %self.source.name,
            commit = %made.sha,
            "Tephra committed a block ID to GitHub"
        );
        Ok(decision)
    }

    // ---------------------------------------------------------------------
    // Drive
    // ---------------------------------------------------------------------

    fn drive(mut self) -> Result<EnsureIdWire, BlockIdError> {
        let unit = self.unit;

        let _file = file_lock::lock(&self.lock_path());

        // The rows are read again now the lock is held (see `github`): the
        // revision this call plans on is the one a write ahead of it left.
        self.reload()?;
        let file_id = self
            .item
            .file_id
            .clone()
            .ok_or_else(|| refused(format!("{unit} has no Drive id")))?;
        let recorded = self
            .item
            .revision
            .clone()
            .filter(|r| !r.is_empty())
            .ok_or_else(|| refused(STALE))?;
        match self.item.state.as_str() {
            ITEM_STATE_PENDING_UPLOAD | ITEM_STATE_NEEDS_ATTENTION => {
                return Err(refused(format!(
                    "{unit} has an edit that is not sent yet: try again when it has been uploaded"
                )))
            }
            ITEM_STATE_DOWNLOADING => {
                return Err(refused(format!(
                    "{unit} is being downloaded: try again in a moment"
                )))
            }
            _ => {}
        }

        // A native Doc has no file: its marker goes in through the Docs API.
        if self.item.kind.as_deref() == Some(ITEM_KIND_GDOC) {
            return self.docs(&file_id, &recorded);
        }

        // The cached copy, if there is one: it must be what Drive gave (its
        // stamp), or it holds a save of Dan's that is not sent yet (E25).
        let copy = self.target().cached_copy().map_err(|hold| match hold {
            CopyHold::Unsent => refused(format!(
                "{unit} has an edit that is not sent yet: try again when it has been uploaded"
            )),
            CopyHold::Other(why) => refused(format!("{unit}: {why}")),
        })?;

        let made = self
            .reg
            .runtime
            .block_on(self.drive_read_and_send(&file_id, &recorded))?;
        let (id, new_content, revision, landing) = match made {
            DriveOutcome::Nothing(wire) => return Ok(wire),
            DriveOutcome::Sent {
                id,
                new_content,
                revision,
                landing,
            } => (id, new_content, revision, landing),
        };

        // Drive has the text: the copy, the index and the item follow.
        self.target().finish(copy, &new_content, &revision);
        if landing == Landing::Overwrote {
            // The write is done and stays: the answer says what it cost.
            return Err(refused(format!(
                "{unit}: {}",
                crate::remote::drive_write::OVERWROTE
            )));
        }
        Ok(EnsureIdWire {
            link: self.link(&id),
            id: Some(id),
            created: true,
        })
    }

    /// `block.ensure_id` on a native Doc (G17): the marker ` ^id` goes at
    /// the end of the one paragraph the line is, in ONE `batchUpdate` that
    /// names the revision it was read at. Nothing else is sent, and no file
    /// is made (F6).
    fn docs(&self, file_id: &str, recorded: &str) -> Result<EnsureIdWire, BlockIdError> {
        let made = self
            .reg
            .runtime
            .block_on(self.docs_read_and_write(file_id, recorded))?;
        match made {
            Decision::Nothing(wire) => Ok(wire),
            Decision::Write { id, .. } => Ok(EnsureIdWire {
                link: self.link(&id),
                id: Some(id),
                created: true,
            }),
        }
    }

    async fn docs_read_and_write(
        &self,
        file_id: &str,
        recorded: &str,
    ) -> Result<Decision, BlockIdError> {
        let unit = self.unit;
        let drive = &*self.hub.drive;
        let head = crate::remote::drive_write::head_for_write(drive, file_id)
            .await
            .map_err(drive_failure)?;
        if let Some(why) = crate::remote::drive_write::view_only_refusal(&head) {
            return Err(refused(why));
        }
        if head.trashed {
            return Err(refused(format!("{unit} is in the Drive trash")));
        }
        if head.revision() != Some(recorded) {
            return Err(refused(STALE));
        }
        let bytes = drive
            .export_markdown(file_id)
            .await
            .map_err(drive_failure)?;
        if bytes.len() as u64 > MAX_INDEXED_BYTES {
            return Err(refused(format!(
                "{unit} is over the size limit and is indexed by name only"
            )));
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            refused(format!(
                "{unit} is not valid UTF-8, so Tephra will not write to it"
            ))
        })?;
        let decision = self.decide(&content)?;
        let Decision::Write { id, new_content } = &decision else {
            return Ok(decision);
        };

        // Which paragraph: the one the marker went to in the export.
        let marker = format!(" ^{id}");
        let at = marker_offset(&content, new_content, &marker)
            .ok_or_else(|| refused(format!("{unit}: the block ID could not be placed")))?;
        let end_line = content[..at].matches('\n').count() + 1;
        let start_line = tephra_parser::parse_unit(std::path::Path::new(self.rel_path), &content)
            .paragraphs
            .iter()
            .find(|p| p.end_line == end_line)
            .map_or(end_line, |p| p.start_line);
        let key = crate::remote::docs_edit::block_key(&content, start_line, end_line)
            .ok_or_else(|| {
                refused(format!(
                    "{unit}: needs attention: the block is in a table, which Tephra cannot place in the Doc; nothing was written"
                ))
            })?;

        let read = self
            .hub
            .docs
            .get_document(file_id)
            .await
            .map_err(drive_failure)?;
        let map = crate::remote::docs_edit::DocMap::parse(&read.revision_id, &read.document)
            .map_err(|why| {
                refused(format!(
                    "{unit}: needs attention: the Doc's structure was not understood ({why}); nothing was written"
                ))
            })?;
        let requests =
            crate::remote::docs_edit::marker_requests(&map, &key, &marker).map_err(|r| {
                refused(format!(
                    "{unit}: needs attention: {}; nothing was written",
                    r.reason()
                ))
            })?;

        // The check right before the write (E19): the Doc is still the
        // revision the paragraph was found in. Docs checks it again itself.
        let again = self
            .hub
            .docs
            .get_document(file_id)
            .await
            .map_err(drive_failure)?;
        if again.revision_id != read.revision_id || self.hub.is_removing(&self.source.name) {
            return Err(refused(format!(
                "{STALE}: {unit} changed before the block ID was written; nothing was written"
            )));
        }
        self.hub
            .docs
            .batch_update(file_id, &read.revision_id, requests)
            .await
            .map_err(|e| match e {
                tephra_remote::docs::DocsWriteError::Changed => refused(format!(
                    "{STALE}: {unit} changed while the block ID was written; nothing was written"
                )),
                tephra_remote::docs::DocsWriteError::Remote(e) => drive_failure(e),
            })?;
        tracing::info!(
            source = %self.source.name,
            "Tephra put a block ID into a Google Doc"
        );
        crate::remote::docs_fix::refresh_index(&self.target(), file_id, recorded).await;
        Ok(decision)
    }

    /// Reads the file from Drive, plans, and sends the new text when there
    /// is something to write.
    async fn drive_read_and_send(
        &self,
        file_id: &str,
        recorded: &str,
    ) -> Result<DriveOutcome, BlockIdError> {
        let unit = self.unit;
        let drive = &*self.hub.drive;
        let head = crate::remote::drive_write::head_for_write(drive, file_id)
            .await
            .map_err(drive_failure)?;
        if let Some(why) = crate::remote::drive_write::view_only_refusal(&head) {
            return Err(refused(why));
        }
        if head.trashed {
            return Err(refused(format!("{unit} is in the Drive trash")));
        }
        if head.revision() != Some(recorded) {
            return Err(refused(STALE));
        }
        if head.size.is_some_and(|s| s > MAX_INDEXED_BYTES) {
            return Err(refused(format!(
                "{unit} is over the size limit and is indexed by name only"
            )));
        }
        let bytes = drive.download(file_id).await.map_err(drive_failure)?;
        let content = String::from_utf8(bytes).map_err(|_| {
            refused(format!(
                "{unit} is not valid UTF-8, so Tephra will not write to it"
            ))
        })?;
        let (id, new_content) = match self.decide(&content)? {
            Decision::Nothing(wire) => return Ok(DriveOutcome::Nothing(wire)),
            Decision::Write { id, new_content } => (id, new_content),
        };

        // The check right before the bytes go (E3): Drive's head is still
        // the revision the text was read at.
        let before_send = crate::remote::drive_write::head_for_write(drive, file_id)
            .await
            .map_err(drive_failure)?;
        if before_send.trashed || before_send.revision() != Some(recorded) {
            return Err(refused(STALE));
        }
        if self.hub.is_removing(&self.source.name) {
            return Err(refused(format!(
                "source \"{}\" is being removed: its files cannot be written",
                self.source.name
            )));
        }

        let revision = self
            .target()
            .send(
                file_id,
                &head.mime_type,
                new_content.as_bytes(),
                before_send.etag.as_deref(),
            )
            .await
            .map_err(|e| match e {
                // The file moved while the text was on its way (E3): Drive
                // refused the write and nothing changed.
                e if crate::remote::drive_write::moved_under_write(&e) => refused(STALE),
                RemoteError::BadResponse(_) => refused(
                    "Drive's answer named no revision: check the file in Drive before trying again",
                ),
                e => drive_failure(e),
            })?;
        tracing::info!(
            source = %self.source.name,
            "Tephra put a block ID on a Drive file as a new revision"
        );
        // For a Drive that does not honour the `If-Match` above: a revision
        // that came between is found now, and is told.
        let landing = self.target().landing(file_id, recorded, &revision).await;
        Ok(DriveOutcome::Sent {
            id,
            new_content,
            revision,
            landing,
        })
    }
}

/// The unit row and the item row of `rel_path`, with the refusals that
/// depend only on them (a native Google file, a row `check_row` refuses).
fn look(
    cache: &Cache,
    src: &RemoteSourceRow,
    source: &str,
    source_id: i64,
    unit: &str,
    rel_path: &str,
    target: &BlockTarget,
) -> Result<(UnitRow, RemoteFetchRow), BlockIdError> {
    let no_such = || refused(format!("no such unit: {unit}"));
    let unit_row = cache
        .get_unit_by_rel_path(source_id, rel_path)
        .map_err(|e| refused(e.to_string()))?
        .ok_or_else(no_such)?;
    let item = cache
        .remote_fetch_row(source, rel_path)
        .map_err(|e| refused(e.to_string()))?
        .ok_or_else(no_such)?;
    if src.kind == DRIVE_KIND {
        match item.kind.as_deref().unwrap_or("") {
            // A Google Doc is read through its Markdown export and written
            // through the Docs API (PR-16).
            ITEM_KIND_GDOC => {}
            // The other native kinds have no text to write into.
            k if is_drive_item_kind(k) => {
                return Err(refused(format!(
                    "{unit} is a Google document, not a file: Tephra does not write into it, so no block ID can be added"
                )))
            }
            _ => {}
        }
    }
    check_row(unit, rel_path, target, &unit_row)?;
    Ok((unit_row, item))
}

/// Where `marker` went in `new` to make it from `old`: a byte offset of
/// `old` that is the end of a line.
fn marker_offset(old: &str, new: &str, marker: &str) -> Option<usize> {
    if new.len() != old.len() + marker.len() {
        return None;
    }
    let common = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    (common.saturating_sub(marker.len())..=common)
        .rev()
        .filter(|at| old.is_char_boundary(*at))
        .filter(|at| {
            old[*at..].is_empty() || old[*at..].starts_with('\n') || old[*at..].starts_with('\r')
        })
        .find(|at| format!("{}{marker}{}", &old[..*at], &old[*at..]) == new)
}

/// What the plan came to.
enum Decision {
    /// Nothing to write: the answer.
    Nothing(EnsureIdWire),
    Write {
        id: String,
        new_content: String,
    },
}

enum DriveOutcome {
    Nothing(EnsureIdWire),
    Sent {
        id: String,
        new_content: String,
        revision: String,
        landing: Landing,
    },
}

/// What a failed GitHub call means to the caller, in words. No token is in
/// any of these texts.
fn github_failure(e: RemoteError) -> BlockIdError {
    failure("GitHub", crate::remote::poll::REASON_TOKEN, e)
}

fn drive_failure(e: RemoteError) -> BlockIdError {
    failure("Google Drive", crate::remote_drive::REASON_TOKEN, e)
}

fn failure(who: &str, token_reason: &str, e: RemoteError) -> BlockIdError {
    refused(match e {
        RemoteError::RateLimited { retry_at } => {
            let secs = retry_at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            format!(
                "rate limited by {who} until {}: try again then",
                hhmm_utc(secs)
            )
        }
        RemoteError::AuthRejected => token_reason.to_string(),
        // The word `offline` is the reason, the same one `unit.fetch` gives
        // for a source that cannot be reached (G6); a 5xx puts a source
        // offline too (the sync poll does the same).
        RemoteError::Unreachable(_) | RemoteError::Server { .. } => {
            format!(
                "offline: cannot reach {who} ({e}): nothing was written, try again when it is back"
            )
        }
        RemoteError::NotFound => format!("{STALE} ({who} no longer has the file)"),
        RemoteError::PermissionDenied => {
            format!("{who} does not let this token write the file: nothing was written")
        }
        other => format!("{who} refused: {other}"),
    })
}
