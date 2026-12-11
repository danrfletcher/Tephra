//! What the two writes Tephra makes into a Drive text file have in common
//! (atlas-27 PR-15): a block ID (`remote::block_id`) and a link fix
//! (`remote::drive_fix`). Both put new text on the file as ONE new revision
//! with `DriveUploader::replace_media` (the only write Tephra makes to Drive),
//! then bring the index, the item's revision and the cached copy, if there is
//! one, to that revision in one step, so the poll that follows finds nothing
//! to do and the upload watcher does not take the new copy for an edit.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use tephra_cache::{Cache, RemoteFetchRow, RemoteSourceRow};
use tephra_remote::drive::{DriveAdapter, DriveFile, UploadBody};
use tephra_remote::github::GitBlobHasher;
use tephra_remote::RemoteError;

use crate::registry::{retry_cache_on_busy, DaemonEvent, SourceRegistry};
use crate::remote::fetch::Layout;
use crate::remote::reasons::READ_ONLY;
use crate::remote::safe_path;
use crate::remote::upload::digest_file;
use crate::remote_github::RemoteHub;

/// The head of a file about to be written: the plain read, and when Drive
/// says it is not found, the same read for a file of a Shared Drive or one
/// shared with the account (a whole-Drive source holds both). A file of My
/// Drive costs the one request, as before.
pub(crate) async fn head_for_write(
    drive: &dyn DriveAdapter,
    file_id: &str,
) -> Result<DriveFile, RemoteError> {
    match drive.get_file(file_id).await {
        Err(RemoteError::NotFound) => drive.get_file_anywhere(file_id).await,
        other => other,
    }
}

/// The refusal text of a write to a file Drive says the account may only
/// view, or `None` when the write may go on. It starts with `read_only`, so
/// the RPC layer gives it as `data.reason` (see `rpc::dispatch`). Asked of
/// the head read just before a write, so no byte is sent to a file nobody
/// may change: the one request that precedes it is the read that says so.
/// Browse, search, fetch and pin never ask.
pub(crate) fn view_only_refusal(file: &DriveFile) -> Option<String> {
    file.is_view_only().then(|| {
        format!(
            "{READ_ONLY}: this account may only view this file in Google Drive, so Tephra cannot write to it: nothing was written"
        )
    })
}

/// What the new text of a file leaves on its item row.
#[derive(Clone, Copy)]
pub(crate) enum ItemStamp<'a> {
    /// GitHub: the new blob sha.
    Blob(&'a str),
    /// Drive: the new head revision, and the stamp of the refreshed copy
    /// (`None` when there is none).
    Revision {
        revision: &'a str,
        copy: Option<&'a str>,
    },
}

/// Puts `new_content` in the index as the text of `rel_path`, and the item's
/// blob or revision with it, in one transaction, then says the source
/// changed. `false` when the cache could not be written: the write to the
/// remote is made all the same, and the next poll reads the file again
/// because the item still has the old blob or revision.
pub(crate) fn record_text(
    reg: &SourceRegistry,
    cache: &Cache,
    source: &str,
    source_id: i64,
    rel_path: &str,
    new_content: &str,
    stamp: ItemStamp<'_>,
) -> bool {
    let bytes = new_content.as_bytes();
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let done = retry_cache_on_busy(&reg.gate, || {
        let tx = cache.connection().unchecked_transaction()?;
        crate::scan::write_remote_unit(cache, source_id, rel_path, bytes)
            .map_err(crate::scan::cache_error_of)?;
        match stamp {
            ItemStamp::Blob(sha) => {
                cache.set_remote_item_blob(source, rel_path, sha, size)?;
            }
            ItemStamp::Revision { revision, copy } => {
                cache.record_drive_write(source, rel_path, revision, size, copy)?;
            }
        }
        tx.commit()?;
        Ok(())
    });
    match done {
        Ok(()) => {
            let _ = reg.events_tx.send(DaemonEvent::SourceChanged {
                source: source.to_string(),
                paths: Vec::new(),
                fixes: Vec::new(),
            });
            true
        }
        Err(e) => {
            tracing::warn!(
                source,
                error = %e,
                "text was written to a remote file but the cache could not be updated; the next sync reads the file again"
            );
            false
        }
    }
}

/// Why a Drive file's cached copy is in the way of a write.
#[derive(Debug)]
pub(crate) enum CopyHold {
    /// The copy is not what Drive gave: a save of Dan's that is not sent yet.
    Unsent,
    /// The copy could not be looked at.
    Other(String),
}

/// Whether a write failed because the file moved since it was read: Drive's
/// 412 to the `If-Match` of the upload.
pub(crate) fn moved_under_write(e: &RemoteError) -> bool {
    matches!(e, RemoteError::Unexpected { status: 412 })
}

/// How many pages of revisions are read to look for the one a write made.
const MAX_REVISION_PAGES: usize = 20;

/// What a file's revision list says about a write that went through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landing {
    /// The revision the write made comes right after the one it was
    /// planned on: nothing came between.
    InOrder,
    /// Another revision came between them: the write replaced text it was
    /// not planned on, and that text is now only in Drive's version
    /// history.
    Overwrote,
    /// The list could not tell (it could not be read, or it has no such
    /// pair). Nothing is claimed.
    Unknown,
}

/// What a person is told when [`Landing::Overwrote`] is found.
pub(crate) const OVERWROTE: &str = "another edit reached the file while Tephra's was being sent, and it was replaced: it is in the file's version history in Google Drive";

/// One Drive item, with what a write to it needs.
pub(crate) struct DriveTarget<'a> {
    pub reg: &'a Arc<SourceRegistry>,
    pub hub: &'a Arc<RemoteHub>,
    pub cache: &'a Cache,
    pub source: &'a RemoteSourceRow,
    pub source_id: i64,
    pub item: &'a RemoteFetchRow,
}

impl DriveTarget<'_> {
    /// The key a write takes the file lock by: where the cached copy is, or
    /// would be.
    pub fn lock_path(&self) -> PathBuf {
        let mut path = self.hub.cache_dir(&self.source.name);
        path.extend(safe_path::safe_segments(&self.item.path));
        path
    }

    /// The path of the cached copy, when the file has one that is the bytes
    /// Drive gave. `Err` when the copy on disk is not (a save that is not
    /// sent yet).
    pub fn cached_copy(&self) -> Result<Option<PathBuf>, CopyHold> {
        let sibling = self
            .cache
            .remote_has_case_sibling(&self.item.source, &self.item.path)
            .unwrap_or(false);
        let layout = Layout::of(self.hub, self.source, self.item, sibling);
        let found = match layout.existing(false) {
            Ok(found) => found,
            Err(e) => return Err(CopyHold::Other(e.message)),
        };
        let Some(found) = found else {
            return Ok(None);
        };
        let stamp = self
            .cache
            .remote_copy_stamp(&self.item.source, &self.item.path)
            .map_err(|e| CopyHold::Other(e.to_string()))?;
        let digest = digest_file(&found.path).map_err(|e| CopyHold::Other(e.to_string()))?;
        if stamp.as_deref() != Some(digest.sha.as_str()) {
            return Err(CopyHold::Unsent);
        }
        Ok(Some(found.path))
    }

    /// Sends `bytes` as the new content of the file: ONE `replace_media`.
    /// The new head revision. `if_match` is the ETag of the file read just
    /// before (`DriveFile::etag`): it goes out as `If-Match`, so a change
    /// made while the bytes are on their way is refused with a 412, which
    /// [`moved_under_write`] names, and the file is untouched (E3).
    pub async fn send(
        &self,
        file_id: &str,
        content_type: &str,
        bytes: &[u8],
        if_match: Option<&str>,
    ) -> Result<String, RemoteError> {
        let temp = TempUpload::write(&self.hub.cache_dir(&self.source.name), bytes)
            .map_err(|_| RemoteError::InvalidInput("the text to send could not be prepared"))?;
        let sent = self
            .hub
            .drive_uploader
            .replace_media(
                file_id,
                UploadBody {
                    path: temp.path.clone(),
                    content_type: content_type.to_string(),
                    if_match: if_match.map(str::to_string),
                },
            )
            .await?;
        drop(temp);
        sent.revision()
            .map(str::to_string)
            .ok_or(RemoteError::BadResponse("the new revision"))
    }

    /// The check after the write, for a Drive that does not honour the
    /// `If-Match` of the upload (or sent no ETag to put there): the file's
    /// revision list must have `revision`, the one the write made, right
    /// after `recorded`, the one it was planned on. Reads ids only. A
    /// failure to read is [`Landing::Unknown`]: the write is done and is
    /// never undone or repeated for it.
    pub async fn landing(&self, file_id: &str, recorded: &str, revision: &str) -> Landing {
        let mut ids: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_REVISION_PAGES {
            let page = match self
                .hub
                .drive
                .file_revisions(file_id, token.as_deref())
                .await
            {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!(
                        source = %self.source.name,
                        error = %e,
                        "the revisions of a file just written could not be read, so it is not known whether another edit came between"
                    );
                    return Landing::Unknown;
                }
            };
            ids.extend(page.revisions.into_iter().map(|r| r.id));
            token = page.next_page_token;
            if token.is_none() {
                break;
            }
        }
        if token.is_some() {
            return Landing::Unknown;
        }
        let landing = match ids.iter().position(|id| id == revision) {
            Some(at) if at > 0 => {
                if ids[at - 1] == recorded {
                    Landing::InOrder
                } else {
                    Landing::Overwrote
                }
            }
            _ => Landing::Unknown,
        };
        if landing == Landing::Overwrote {
            tracing::warn!(
                source = %self.source.name,
                "another revision came between the one a write was planned on and the one it made: the other edit is in the file's version history"
            );
        }
        landing
    }

    /// Drive has `new_content` as revision `revision`: the copy is
    /// refreshed (written beside and renamed over, then stamped), the index
    /// and the item follow. A copy that cannot be rewritten is forgotten, so
    /// it is fetched again and not mistaken for an edit.
    pub fn finish(&self, copy: Option<PathBuf>, new_content: &str, revision: &str) -> bool {
        let refreshed = match &copy {
            Some(path) => match replace_copy(path, new_content.as_bytes()) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        source = %self.source.name,
                        error = %e,
                        "new text is on Drive but its cached copy could not be refreshed; the copy is dropped"
                    );
                    false
                }
            },
            None => false,
        };
        let sha = {
            let mut hasher = GitBlobHasher::new(new_content.len() as u64);
            hasher.update(new_content.as_bytes());
            hasher.finish()
        };
        let recorded = record_text(
            self.reg,
            self.cache,
            &self.source.name,
            self.source_id,
            &self.item.path,
            new_content,
            ItemStamp::Revision {
                revision,
                copy: refreshed.then_some(sha.as_str()),
            },
        );
        if copy.is_some() && !refreshed {
            if let Some(path) = &copy {
                let _ = std::fs::remove_file(path);
            }
            let _ = self
                .cache
                .forget_remote_copy(&self.item.source, &self.item.path);
            let _ = self
                .cache
                .clear_remote_copy_stamp(&self.item.source, &self.item.path);
        }
        recorded
    }
}

/// The bytes of an upload, in a file of the source's cache directory (named
/// as a fetch's temporary file, so a kill leaves one a start-up sweep
/// removes). Removed when dropped.
struct TempUpload {
    path: PathBuf,
}

impl TempUpload {
    fn write(dir: &Path, bytes: &[u8]) -> std::io::Result<TempUpload> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(safe_path::temp_name(serial()));
        std::fs::write(&path, bytes)?;
        Ok(TempUpload { path })
    }
}

impl Drop for TempUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serial() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// Replaces the file at `path` with `bytes`: written beside it and renamed
/// over it, so a reader sees the old text or the new, never part of either.
fn replace_copy(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no directory for the copy",
        )
    })?;
    let temp = dir.join(safe_path::temp_name(serial()));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}
