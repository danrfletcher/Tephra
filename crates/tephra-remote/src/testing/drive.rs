//! The fake Google Drive server: the routes [`crate::drive::DriveClient`]
//! uses, over an in-memory Drive. Routes live under `/drive/v3`, so the
//! base URL the adapter gets ends the way the real one does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, patch};
use axum::Router;
use serde_json::{json, Value};

use super::docs::FakeDoc;
use super::{etagged, json_response, serve, with_header, Common, Flavor, Served};
use crate::clock::{Clock, SystemClock};
use crate::drive::{FOLDER_MIME, GOOGLE_DOC_MIME};

/// How the fake rate-limits, in Google's styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveLimit {
    /// 429, with `Retry-After` when `retry_after`.
    Status429 { retry_after: bool },
    /// 403 with this `error.errors[].reason` (`rateLimitExceeded`,
    /// `userRateLimitExceeded`, `sharingRateLimitExceeded`), with
    /// `Retry-After` when `retry_after`.
    Reason403 {
        reason: &'static str,
        retry_after: bool,
    },
}

fn google_error(status: u16, reason: &str, message: &str) -> Response {
    json_response(
        status,
        &json!({
            "error": {
                "code": status,
                "message": message,
                "errors": [{ "domain": "global", "reason": reason, "message": message }],
            }
        }),
    )
}

fn error_body(status: u16) -> Response {
    match status {
        401 => google_error(401, "authError", "Invalid Credentials"),
        403 => google_error(403, "insufficientPermissions", "Insufficient Permission"),
        404 => google_error(404, "notFound", "File not found"),
        429 => google_error(429, "rateLimitExceeded", "Rate Limit Exceeded"),
        s => google_error(s, "backendError", "Backend Error"),
    }
}

fn limited(style: &DriveLimit, secs: u64, _now: u64) -> Response {
    let (response, retry_after) = match style {
        DriveLimit::Status429 { retry_after } => (
            google_error(429, "rateLimitExceeded", "Rate Limit Exceeded"),
            *retry_after,
        ),
        DriveLimit::Reason403 {
            reason,
            retry_after,
        } => (
            google_error(403, reason, "Rate Limit Exceeded"),
            *retry_after,
        ),
    };
    if retry_after {
        with_header(response, "retry-after", &secs.to_string())
    } else {
        response
    }
}

type DocEdit = Box<dyn FnOnce(&mut FakeDoc) + Send>;

/// The id Drive gives the root of My Drive, which `files/root` resolves to.
pub const MY_DRIVE_ROOT_ID: &str = "my-drive-root";

#[derive(Clone)]
struct Entry {
    id: String,
    name: String,
    mime: String,
    parents: Vec<String>,
    content: Vec<u8>,
    revision: u64,
    /// RFC 3339, as Drive sends it. Later insertions get later times
    /// unless a test sets one.
    created: String,
    trashed: bool,
    drive_id: Option<String>,
    /// Pretend the file has this size whatever its bytes are (a file past
    /// the index cap, without holding 20 MB in memory).
    claimed_size: Option<u64>,
    /// The account may only view the file (`capabilities.canEdit` false).
    view_only: bool,
    /// A native Doc's structure (`FakeDrive::add_google_doc`): what the Docs
    /// routes read and write, and what `content` (its Markdown export) is
    /// rendered from.
    doc: Option<FakeDoc>,
}

impl Entry {
    fn native(&self) -> bool {
        self.mime.starts_with("application/vnd.google-apps.")
    }

    /// What Drive reports as `md5Checksum`: the real MD5 of the bytes.
    fn md5(&self) -> String {
        let mut h = crate::drive::Md5Hasher::new();
        h.update(&self.content);
        h.finish()
    }

    fn metadata(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "mimeType": self.mime,
            "parents": self.parents,
            "createdTime": self.created,
            "trashed": self.trashed,
            "version": self.revision.to_string(),
            "capabilities": { "canEdit": !self.view_only },
        });
        if let Some(drive) = &self.drive_id {
            v["driveId"] = json!(drive);
        }
        if !self.native() {
            v["headRevisionId"] = json!(format!("rev-{}-{}", self.id, self.revision));
            v["md5Checksum"] = json!(self.md5());
            v["size"] = json!(self
                .claimed_size
                .unwrap_or(self.content.len() as u64)
                .to_string());
        }
        v
    }
}

/// Where the fake holds a media upload (see [`FakeDrive::hold_uploads`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadHold {
    /// Before the bytes are applied: a daemon killed now has changed
    /// nothing on Drive.
    BeforeApply,
    /// After the bytes are applied and the new revision exists, before the
    /// answer is sent: a daemon killed now never hears it landed.
    AfterApply,
}

/// Holds the content reads (`alt=media` and export) of the fake once a
/// budget is spent, until [`FakeDrive::release_content`]: a test looks at
/// a source part-way through its first index.
struct Gate {
    /// Reads still let through; `None` lets every read through.
    budget: Mutex<Option<usize>>,
    /// The same for the listing pages (`files.list`); `None` lets every
    /// page through.
    listing_budget: Mutex<Option<usize>>,
    released: tokio::sync::Notify,
    /// `(reads still to fail, status)`: the next content reads are answered
    /// with `status` (in Google's error format) instead of the file.
    failing: Mutex<Option<(u32, u16)>>,
    /// Where media uploads wait, until [`FakeDrive::release_uploads`].
    upload_hold: Mutex<Option<UploadHold>>,
    upload_changed: tokio::sync::Notify,
    /// `(uploads still to fail, status)`: the next media uploads are
    /// answered with `status` and change nothing.
    upload_failing: Mutex<Option<(u32, u16)>>,
    /// How many uploads are waiting at the hold right now.
    uploads_waiting: std::sync::atomic::AtomicUsize,
    /// Set: an upload's `If-Match` is not looked at, as on a Drive that
    /// does not honour it.
    ignore_if_match: std::sync::atomic::AtomicBool,
}

impl Gate {
    /// Waits while the hold is `at`.
    async fn hold_upload(&self, at: UploadHold) {
        use std::sync::atomic::Ordering;
        // Counted while waiting, and not any more once the wait ends or the
        // request is dropped (a daemon killed in the middle of the call).
        struct Waiting<'a>(&'a Gate, bool);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.uploads_waiting.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        let mut waiting = Waiting(self, false);
        loop {
            let notified = self.upload_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let held = *self.upload_hold.lock().unwrap_or_else(|e| e.into_inner()) == Some(at);
            if !held {
                return;
            }
            if !waiting.1 {
                waiting.1 = true;
                self.uploads_waiting.fetch_add(1, Ordering::SeqCst);
            }
            notified.await;
        }
    }

    /// The error answer a failing content read gets, once per read.
    fn failure(&self) -> Option<Response> {
        let mut failing = self.failing.lock().unwrap_or_else(|e| e.into_inner());
        let (left, status) = (*failing)?;
        *failing = (left > 1).then_some((left.saturating_sub(1), status));
        Some(error_body(status))
    }

    /// The error answer a failing upload gets, once per upload.
    fn upload_failure(&self) -> Option<Response> {
        let mut failing = self
            .upload_failing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (left, status) = (*failing)?;
        *failing = (left > 1).then_some((left.saturating_sub(1), status));
        Some(error_body(status))
    }

    async fn pass(&self) {
        self.pass_budget(&self.budget).await
    }

    /// [`Gate::pass`] for one listing page.
    async fn pass_listing(&self) {
        self.pass_budget(&self.listing_budget).await
    }

    async fn pass_budget(&self, spent: &Mutex<Option<usize>>) {
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            // Registered before the budget is looked at, so a release in
            // between is not missed.
            notified.as_mut().enable();
            {
                let mut budget = spent.lock().unwrap_or_else(|e| e.into_inner());
                match budget.as_mut() {
                    None => return,
                    Some(n) if *n > 0 => {
                        *n -= 1;
                        return;
                    }
                    Some(_) => {}
                }
            }
            notified.await;
        }
    }
}

struct ChangeRecord {
    seq: u64,
    file_id: String,
    removed: bool,
}

/// One Shared Drive of the fake (`FakeDrive::add_shared_drive`).
#[derive(Clone)]
struct SharedDriveEntry {
    id: String,
    name: String,
    /// RFC 3339.
    created: String,
}

struct State_ {
    files: BTreeMap<String, Entry>,
    /// The Shared Drives the user is a member of, in the order added.
    shared_drives: Vec<SharedDriveEntry>,
    /// Ids of the files and folders shared directly with the user, in the
    /// order they were shared.
    shared_with_me: Vec<String>,
    changes: Vec<ChangeRecord>,
    seq: u64,
    page_size: Option<usize>,
    user_name: String,
    permission_id: String,
    /// Change page tokens below this are answered 400 (Drive forgets old
    /// ones).
    reject_tokens_below: u64,
    /// `(pages still answered, status)`: the changes page after that many
    /// is answered with `status` once.
    fail_changes_page: Option<(u32, u16)>,
    created_counter: u64,
    /// Media uploads applied, by file id.
    uploads: BTreeMap<String, u64>,
    /// Every request of every `batchUpdate` the Docs route took (applied or
    /// refused), as `(doc id, request)`.
    doc_requests: Vec<(String, Value)>,
    /// The `batchUpdate`s applied, by Doc id.
    doc_batches: BTreeMap<String, u64>,
    /// `(reads still to come, edit)`: the edit is made by somebody else right
    /// after the read that brings the count to zero has been answered from
    /// the Doc as it was.
    after_doc_read: Vec<(u32, DocEdit)>,
    /// Set: the next `batchUpdate` is applied and its reply is lost (the
    /// caller gets a 500), as when the connection drops after Docs took it.
    lose_batch_reply: bool,
}

type Shared = (Arc<Mutex<State_>>, Arc<Gate>);

impl State_ {
    fn record(&mut self, id: &str, removed: bool) {
        self.seq += 1;
        let seq = self.seq;
        self.changes.push(ChangeRecord {
            seq,
            file_id: id.to_string(),
            removed,
        });
    }
}

/// The fake Drive. Dropping it closes the port.
pub struct FakeDrive {
    base_url: String,
    state: Arc<Mutex<State_>>,
    gate: Arc<Gate>,
    common: Arc<Common<DriveLimit>>,
    _served: Served,
}

impl FakeDrive {
    /// Starts on `127.0.0.1:0` with the wall clock.
    pub async fn start() -> FakeDrive {
        Self::start_with_clock(Arc::new(SystemClock)).await
    }

    /// Starts with `clock` as the time source for rate-limit windows.
    pub async fn start_with_clock(clock: Arc<dyn Clock>) -> FakeDrive {
        let state = Arc::new(Mutex::new(State_ {
            files: BTreeMap::new(),
            shared_drives: Vec::new(),
            shared_with_me: Vec::new(),
            changes: Vec::new(),
            seq: 100,
            page_size: None,
            user_name: "Fake User".to_string(),
            permission_id: "perm-1".to_string(),
            reject_tokens_below: 0,
            fail_changes_page: None,
            created_counter: 0,
            uploads: BTreeMap::new(),
            doc_requests: Vec::new(),
            doc_batches: BTreeMap::new(),
            after_doc_read: Vec::new(),
            lose_batch_reply: false,
        }));
        let gate = Arc::new(Gate {
            budget: Mutex::new(None),
            listing_budget: Mutex::new(None),
            released: tokio::sync::Notify::new(),
            failing: Mutex::new(None),
            upload_hold: Mutex::new(None),
            upload_changed: tokio::sync::Notify::new(),
            upload_failing: Mutex::new(None),
            uploads_waiting: std::sync::atomic::AtomicUsize::new(0),
            ignore_if_match: std::sync::atomic::AtomicBool::new(false),
        });
        let common = Arc::new(Common::new(
            clock,
            Flavor {
                unauthorized: || error_body(401),
                error: error_body,
                limited,
            },
        ));
        let router = Router::new()
            .route("/v1/documents/{rest}", get(document).post(batch_update))
            .route("/drive/v3/about", get(about))
            .route("/drive/v3/files", get(list_files))
            .route("/drive/v3/drives", get(list_shared_drives))
            .route("/drive/v3/files/{id}", get(file))
            .route(
                "/upload/drive/v3/files/{id}",
                patch(upload).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
            )
            .route("/drive/v3/files/{id}/export", get(export))
            .route("/drive/v3/files/{id}/revisions", get(revisions))
            .route("/drive/v3/changes/startPageToken", get(start_token))
            .route("/drive/v3/changes", get(list_changes))
            .with_state((state.clone(), gate.clone()));
        let served = serve(router, common.clone()).await;
        FakeDrive {
            base_url: format!("http://{}/drive/v3", served.addr),
            state,
            gate,
            common,
            _served: served,
        }
    }

    super::scripting_methods!(DriveLimit);

    fn state(&self) -> MutexGuard<'_, State_> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The display name `GET /about` answers with.
    pub fn set_user_name(&self, name: &str) {
        self.state().user_name = name.to_string();
    }

    /// The permission id `GET /about` answers with: the signed-in Google
    /// account, as a whole-Drive source names it (default `perm-1`).
    pub fn set_permission_id(&self, id: &str) {
        self.state().permission_id = id.to_string();
    }

    /// At most this many items per page, whatever the request asks for
    /// (children and changes both).
    pub fn set_page_size(&self, n: usize) {
        self.state().page_size = Some(n.max(1));
    }

    /// Adds a folder (`parent` `None` puts it in `root`).
    pub fn add_folder(&self, id: &str, name: &str, parent: Option<&str>) {
        self.insert(id, name, FOLDER_MIME, parent, Vec::new());
    }

    /// Adds a binary or text file.
    pub fn add_file(&self, id: &str, name: &str, mime: &str, parent: Option<&str>, bytes: &[u8]) {
        self.insert(id, name, mime, parent, bytes.to_vec());
    }

    /// Adds a native Google Doc; `markdown` is what its export returns.
    pub fn add_doc(&self, id: &str, name: &str, parent: Option<&str>, markdown: &str) {
        self.insert(
            id,
            name,
            GOOGLE_DOC_MIME,
            parent,
            markdown.as_bytes().to_vec(),
        );
    }

    /// Adds a native Google file of another kind (`mime` is
    /// `application/vnd.google-apps.spreadsheet`, `.presentation`, `.form`,
    /// `.drawing` or `.shortcut`). It has no content and no export.
    pub fn add_native(&self, id: &str, name: &str, mime: &str, parent: Option<&str>) {
        self.insert(id, name, mime, parent, Vec::new());
    }

    fn insert(&self, id: &str, name: &str, mime: &str, parent: Option<&str>, content: Vec<u8>) {
        let mut state = self.state();
        state.created_counter += 1;
        let created = created_time(state.created_counter);
        // A file put in a Shared Drive is in that drive.
        let drive_id = parent
            .and_then(|p| state.files.get(p))
            .and_then(|p| p.drive_id.clone());
        state.files.insert(
            id.to_string(),
            Entry {
                id: id.to_string(),
                name: name.to_string(),
                mime: mime.to_string(),
                parents: vec![parent.unwrap_or("root").to_string()],
                content,
                revision: 1,
                created,
                trashed: false,
                drive_id,
                claimed_size: None,
                view_only: false,
                doc: None,
            },
        );
        state.record(id, false);
    }

    /// Adds a native Google Doc with this structure. Its Markdown export is
    /// rendered from it, and the Docs routes (`documents.get` and
    /// `documents:batchUpdate`) serve it.
    pub fn add_google_doc(&self, id: &str, name: &str, parent: Option<&str>, doc: FakeDoc) {
        self.insert(
            id,
            name,
            GOOGLE_DOC_MIME,
            parent,
            doc.markdown().into_bytes(),
        );
        self.state().files.get_mut(id).expect("just added").doc = Some(doc);
    }

    /// Somebody else edits the Doc: `change` runs on it, the Doc takes a new
    /// revision, the Drive file a new version and a change, and the export
    /// follows.
    pub fn edit_doc(&self, id: &str, change: impl FnOnce(&mut FakeDoc)) {
        let mut state = self.state();
        let e = state.files.get_mut(id).expect("file was added");
        let doc = e.doc.as_mut().expect("a structured Doc");
        change(doc);
        doc.revision += 1;
        e.content = doc.markdown().into_bytes();
        e.revision += 1;
        state.record(id, false);
    }

    /// The Doc as the fake holds it now.
    pub fn doc(&self, id: &str) -> FakeDoc {
        self.state().files[id]
            .doc
            .clone()
            .expect("a structured Doc")
    }

    /// The `revisionId` the Docs API reports for the Doc now.
    pub fn doc_revision_id(&self, id: &str) -> String {
        self.doc(id).revision_id(id)
    }

    /// How many `batchUpdate`s the Doc has taken.
    pub fn doc_batches(&self, id: &str) -> u64 {
        self.state().doc_batches.get(id).copied().unwrap_or(0)
    }

    /// Somebody else edits the Doc right after the `n`th `documents.get`
    /// from now (1 is the next one) has been answered: the reader has the
    /// Doc as it was. Like [`FakeDrive::edit_doc`], the Doc takes a new
    /// revision and Drive a new version.
    pub fn edit_doc_after_read(&self, n: u32, change: impl FnOnce(&mut FakeDoc) + Send + 'static) {
        self.state().after_doc_read.push((n, Box::new(change)));
    }

    /// The next `batchUpdate` is applied and then answered with a 500: the
    /// write happened and the caller never learns it did.
    pub fn lose_next_batch_reply(&self) {
        self.state().lose_batch_reply = true;
    }

    /// The Docs API's structure of the Doc is replaced, with nothing else
    /// changed: the export, the revisions and the change feed stay as they
    /// were. A test of a Doc whose structure does not match what the index
    /// holds of it.
    pub fn replace_doc_structure(&self, id: &str, doc: FakeDoc) {
        let mut state = self.state();
        let e = state.files.get_mut(id).expect("file was added");
        let revision = e.doc.as_ref().expect("a structured Doc").revision;
        e.doc = Some(FakeDoc { revision, ..doc });
    }

    /// Every request of every `batchUpdate` taken, in order, as `(doc id,
    /// request)`: what a test reads to see which kinds were ever sent.
    pub fn doc_requests(&self) -> Vec<(String, Value)> {
        self.state().doc_requests.clone()
    }

    /// New content, a new head revision and a change.
    pub fn update_file(&self, id: &str, bytes: &[u8]) {
        let mut state = self.state();
        let e = state.files.get_mut(id).expect("file was added");
        e.content = bytes.to_vec();
        e.revision += 1;
        state.record(id, false);
    }

    /// A new name for the same file id, and a change.
    pub fn rename_file(&self, id: &str, name: &str) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").name = name.to_string();
        state.record(id, false);
    }

    /// Moves a file (or folder) to another parent, and a change.
    pub fn move_file(&self, id: &str, parent: &str) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").parents = vec![parent.to_string()];
        state.record(id, false);
    }

    /// Gives a file a second parent (a file with several parents lists
    /// under each; the first one is the file's own), and a change.
    pub fn add_parent(&self, id: &str, parent: &str) {
        let mut state = self.state();
        state
            .files
            .get_mut(id)
            .expect("file was added")
            .parents
            .push(parent.to_string());
        state.record(id, false);
    }

    /// Hides the parents of a file: Drive tells a person only the parents
    /// they can see, so a folder somebody shared from their own My Drive
    /// comes back with none. A change is recorded.
    pub fn hide_parents(&self, id: &str) {
        let mut state = self.state();
        state
            .files
            .get_mut(id)
            .expect("file was added")
            .parents
            .clear();
        state.record(id, false);
    }

    /// Puts a file in the bin: it stays, with `trashed` true, and a change.
    pub fn trash_file(&self, id: &str) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").trashed = true;
        state.record(id, false);
    }

    /// Removes a file and records a `removed` change.
    pub fn remove_file(&self, id: &str) {
        let mut state = self.state();
        state.files.remove(id);
        state.record(id, true);
    }

    /// Says the file is in a Shared Drive (its `driveId`). No change is
    /// recorded: the file was always there.
    pub fn set_drive_id(&self, id: &str, drive_id: &str) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").drive_id = Some(drive_id.to_string());
    }

    /// Adds a Shared Drive the user is a member of, and its root folder: the
    /// folder has the drive's id and no parent. A file or folder put in the
    /// drive (`add_folder(id, name, Some(drive_id))`, or in any folder of it)
    /// is in that drive: it has the drive's `driveId`. Later drives get later
    /// created times unless a test sets one
    /// ([`FakeDrive::set_shared_drive_created`]).
    pub fn add_shared_drive(&self, id: &str, name: &str) {
        let mut state = self.state();
        state.created_counter += 1;
        let created = created_time(state.created_counter);
        state.shared_drives.push(SharedDriveEntry {
            id: id.to_string(),
            name: name.to_string(),
            created: created.clone(),
        });
        state.files.insert(
            id.to_string(),
            Entry {
                id: id.to_string(),
                name: name.to_string(),
                mime: FOLDER_MIME.to_string(),
                parents: Vec::new(),
                content: Vec::new(),
                revision: 1,
                created,
                trashed: false,
                drive_id: Some(id.to_string()),
                claimed_size: None,
                view_only: false,
                doc: None,
            },
        );
    }

    /// A Shared Drive the user has just become a member of: its created
    /// time is the fake's CLOCK now, not the next counter value, so a test
    /// on a fake clock puts it before or after a re-list by moving the clock.
    pub fn add_shared_drive_now(&self, id: &str, name: &str) {
        self.add_shared_drive(id, name);
        let now = self
            .common
            .clock
            .now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.set_shared_drive_created(id, &rfc3339(now));
        let mut state = self.state();
        state.files.get_mut(id).expect("just added").created = rfc3339(now);
    }

    /// The user leaves a Shared Drive (or loses it): the drive and every
    /// file in it are gone for them, and the feed says each was removed, as
    /// Drive does when access is lost.
    pub fn remove_shared_drive(&self, id: &str) {
        let mut state = self.state();
        state.shared_drives.retain(|d| d.id != id);
        let gone: Vec<String> = state
            .files
            .values()
            .filter(|e| e.drive_id.as_deref() == Some(id))
            .map(|e| e.id.clone())
            .collect();
        for file in gone {
            state.files.remove(&file);
            state.shared_with_me.retain(|f| *f != file);
            state.record(&file, true);
        }
    }

    /// The share of a file or folder is revoked: it leaves the "shared with
    /// me" list, it and everything below it are gone for the user, and the
    /// feed says each was removed (a lost right of access is a `removed`
    /// change).
    pub fn revoke_share(&self, id: &str) {
        let mut state = self.state();
        state.shared_with_me.retain(|f| f != id);
        let mut gone = vec![id.to_string()];
        let mut at = 0;
        while at < gone.len() {
            let parent = gone[at].clone();
            let below: Vec<String> = state
                .files
                .values()
                .filter(|e| e.parents.contains(&parent) && !gone.contains(&e.id))
                .map(|e| e.id.clone())
                .collect();
            gone.extend(below);
            at += 1;
        }
        for file in gone {
            if state.files.remove(&file).is_some() {
                state.record(&file, true);
            }
        }
    }

    /// A file with several parents from the start: it lists under each, the
    /// first parent is its own.
    pub fn add_file_with_parents(
        &self,
        id: &str,
        name: &str,
        mime: &str,
        parents: &[&str],
        bytes: &[u8],
    ) {
        let first = parents.first().copied();
        self.add_file(id, name, mime, first, bytes);
        for parent in parents.iter().skip(1) {
            self.add_parent(id, parent);
        }
    }

    /// The account may only view the file: `capabilities.canEdit` is false
    /// on every read of it, and an upload to it is refused with a 403.
    pub fn set_view_only(&self, id: &str, view_only: bool) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").view_only = view_only;
        state.record(id, false);
    }

    /// Sets the created time (RFC 3339) of a Shared Drive, to order drives
    /// that share a name.
    pub fn set_shared_drive_created(&self, id: &str, created: &str) {
        let mut state = self.state();
        let drive = state
            .shared_drives
            .iter_mut()
            .find(|d| d.id == id)
            .expect("shared drive was added");
        drive.created = created.to_string();
    }

    /// Somebody shares the file or folder with the user directly: it is in
    /// the "shared with me" list from now on.
    pub fn share_with_me(&self, id: &str) {
        let mut state = self.state();
        assert!(state.files.contains_key(id), "file was added");
        if !state.shared_with_me.iter().any(|f| f == id) {
            state.shared_with_me.push(id.to_string());
        }
    }

    /// Sets the created time (RFC 3339) of a file, to order duplicates.
    pub fn set_created_time(&self, id: &str, created: &str) {
        let mut state = self.state();
        state.files.get_mut(id).expect("file was added").created = created.to_string();
    }

    /// The listing says the file is this big (a file past the index cap,
    /// without its bytes in memory). A read of it still returns what it
    /// holds.
    pub fn claim_size(&self, id: &str, size: u64) {
        let mut state = self.state();
        state
            .files
            .get_mut(id)
            .expect("file was added")
            .claimed_size = Some(size);
    }

    /// Drive forgets every change page token older than now: a poll that
    /// sends one gets a 400, as when a stored token has expired. A token
    /// from `changes/startPageToken` taken now still works.
    pub fn forget_old_tokens(&self) {
        let mut state = self.state();
        state.reject_tokens_below = state.seq;
    }

    /// Answers `pages` more changes pages, then fails the next one once
    /// with `status`: a failure in the middle of a long feed.
    pub fn fail_changes_after(&self, pages: u32, status: u16) {
        self.state().fail_changes_page = Some((pages, status));
    }

    /// Lets `n` more content reads through (`alt=media` or export) and
    /// holds every one after them until [`FakeDrive::release_content`].
    /// Listings and the changes feed are never held.
    pub fn hold_content_after(&self, n: usize) {
        *self.gate.budget.lock().unwrap_or_else(|e| e.into_inner()) = Some(n);
    }

    /// Lets `n` more listing pages (`files.list`) through and holds every
    /// one after them until [`FakeDrive::release_listing`]: a test looks at
    /// a source part-way through its listing. Content reads and the
    /// changes feed are not held.
    pub fn hold_listing_after(&self, n: usize) {
        *self
            .gate
            .listing_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(n);
    }

    /// Lets the held listing pages, and every later one, through.
    pub fn release_listing(&self) {
        *self
            .gate
            .listing_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.gate.released.notify_waiters();
    }

    /// Answers the next `n` content reads (`alt=media` or export) with
    /// `status`; listings and the feed are not touched.
    pub fn fail_content_reads(&self, n: u32, status: u16) {
        *self.gate.failing.lock().unwrap_or_else(|e| e.into_inner()) =
            (n > 0).then_some((n, status));
    }

    /// Answers the next `n` media uploads with `status` (in Google's error
    /// format); nothing is applied, and the metadata reads are not touched.
    pub fn fail_uploads(&self, n: u32, status: u16) {
        *self
            .gate
            .upload_failing
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (n > 0).then_some((n, status));
    }

    /// Lets the held content reads, and every later one, through.
    pub fn release_content(&self) {
        *self.gate.budget.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.gate.released.notify_waiters();
    }

    /// Holds every media upload (`PATCH /upload/drive/v3/files/{id}`) at
    /// `at` until [`FakeDrive::release_uploads`]: a test looks at, or kills
    /// the daemon in, the middle of an upload.
    pub fn hold_uploads(&self, at: UploadHold) {
        *self
            .gate
            .upload_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(at);
        self.gate.upload_changed.notify_waiters();
    }

    /// Makes the fake behave as a Drive that does not honour `If-Match` on
    /// an upload: the header is read and ignored, so only a check made
    /// after the write can tell that the file moved under it.
    pub fn ignore_if_match(&self) {
        self.gate
            .ignore_if_match
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Lets the held uploads go, and holds no more.
    pub fn release_uploads(&self) {
        *self
            .gate
            .upload_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.gate.upload_changed.notify_waiters();
    }

    /// How many uploads wait at the hold now.
    pub fn uploads_held(&self) -> usize {
        self.gate
            .uploads_waiting
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many media uploads the fake has applied to a file (each made a
    /// new revision).
    pub fn upload_count(&self, id: &str) -> u64 {
        self.state().uploads.get(id).copied().unwrap_or(0)
    }

    /// The bytes the fake holds for a file.
    pub fn content(&self, id: &str) -> Vec<u8> {
        self.state().files[id].content.clone()
    }

    /// The head revision id the fake reports for a file.
    pub fn head_revision(&self, id: &str) -> String {
        format!("rev-{id}-{}", self.state().files[id].revision)
    }
}

/// A created time that rises with `n` (a fixed day, `n` seconds in).
/// `secs` since the epoch as RFC 3339 (UTC), as Drive writes `createdTime`.
fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Civil date from a day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rest / 3600,
        (rest / 60) % 60,
        rest % 60
    )
}

fn created_time(n: u64) -> String {
    format!(
        "2026-01-01T{:02}:{:02}:{:02}.000Z",
        (n / 3600) % 24,
        (n / 60) % 60,
        n % 60
    )
}

fn not_found() -> Response {
    error_body(404)
}

fn lock(shared: &Shared) -> MutexGuard<'_, State_> {
    shared.0.lock().unwrap_or_else(|e| e.into_inner())
}

async fn about(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    let (name, permission_id) = {
        let state = lock(&shared);
        (state.user_name.clone(), state.permission_id.clone())
    };
    let body = json!({
        "user": { "displayName": name, "emailAddress": "fake@example.test", "permissionId": permission_id }
    });
    etagged(&headers, "application/json", body.to_string().into_bytes())
}

/// The id inside `'ID' in parents and trashed = false`.
fn parent_from_query(q: &str) -> Option<String> {
    let start = q.find('\'')? + 1;
    let end = start + q[start..].find('\'')?;
    Some(q[start..end].to_string())
}

/// Whether the request says it wants items of Shared Drives too, as Drive
/// requires before it shows one (`supportsAllDrives=true`).
fn supports_all_drives(query: &BTreeMap<String, String>) -> bool {
    query.get("supportsAllDrives").map(String::as_str) == Some("true")
}

/// One page of `entries` as `files.list` answers it: `pageSize` and the
/// fake's own page size, and a `page-N` token.
fn files_page(
    state: &State_,
    query: &BTreeMap<String, String>,
    entries: &[&Entry],
) -> Result<Value, Box<Response>> {
    let requested = query
        .get("pageSize")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(100);
    let size = state
        .page_size
        .map_or(requested, |p| p.min(requested))
        .max(1);
    let offset = match query.get("pageToken") {
        None => 0,
        Some(t) => match t
            .strip_prefix("page-")
            .and_then(|n| n.parse::<usize>().ok())
        {
            Some(n) => n,
            None => return Err(Box::new(google_error(400, "invalid", "Invalid Value"))),
        },
    };
    let page: Vec<Value> = entries
        .iter()
        .skip(offset)
        .take(size)
        .map(|e| e.metadata())
        .collect();
    let mut body = json!({ "files": page });
    if offset + size < entries.len() {
        body["nextPageToken"] = json!(format!("page-{}", offset + size));
    }
    Ok(body)
}

async fn list_files(
    State(shared): State<Shared>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    shared.1.pass_listing().await;
    let q = query.get("q").map(String::as_str).unwrap_or_default();
    let state = lock(&shared);
    let all_drives = supports_all_drives(&query);
    let entries: Vec<&Entry> = if q.contains("sharedWithMe = true") {
        // What was shared with the user directly, not in the trash.
        state
            .shared_with_me
            .iter()
            .filter_map(|id| state.files.get(id))
            .filter(|e| !e.trashed && (all_drives || e.drive_id.is_none()))
            .collect()
    } else {
        let Some(parent) = parent_from_query(q) else {
            return google_error(400, "invalidQuery", "Invalid Value");
        };
        // `corpora=drive` names the drive the listing is limited to.
        let corpus_drive = match (
            query.get("corpora").map(String::as_str),
            query.get("driveId"),
        ) {
            (Some("drive"), Some(id)) => Some(id.clone()),
            (Some("drive"), None) => {
                return google_error(400, "invalid", "driveId must be given with corpora=drive")
            }
            _ => None,
        };
        state
            .files
            .values()
            .filter(|e| e.parents.contains(&parent) && !e.trashed)
            // A file of a Shared Drive is not shown unless the request says
            // it supports them.
            .filter(|e| all_drives || e.drive_id.is_none())
            .filter(|e| {
                corpus_drive
                    .as_ref()
                    .is_none_or(|d| e.drive_id.as_ref() == Some(d))
            })
            .collect()
    };
    match files_page(&state, &query, &entries) {
        Ok(body) => etagged(&headers, "application/json", body.to_string().into_bytes()),
        Err(refusal) => *refusal,
    }
}

/// `GET /drive/v3/drives`: the Shared Drives the user is a member of (id,
/// name, created time), paged like the file lists.
async fn list_shared_drives(
    State(shared): State<Shared>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    shared.1.pass_listing().await;
    let state = lock(&shared);
    let requested = query
        .get("pageSize")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(10)
        .min(100);
    let size = state
        .page_size
        .map_or(requested, |p| p.min(requested))
        .max(1);
    let offset = match query.get("pageToken") {
        None => 0,
        Some(t) => match t
            .strip_prefix("page-")
            .and_then(|n| n.parse::<usize>().ok())
        {
            Some(n) => n,
            None => return google_error(400, "invalid", "Invalid Value"),
        },
    };
    let page: Vec<Value> = state
        .shared_drives
        .iter()
        .skip(offset)
        .take(size)
        .map(|d| json!({ "id": d.id, "name": d.name, "createdTime": d.created }))
        .collect();
    let mut body = json!({ "drives": page });
    if offset + size < state.shared_drives.len() {
        body["nextPageToken"] = json!(format!("page-{}", offset + size));
    }
    etagged(&headers, "application/json", body.to_string().into_bytes())
}

async fn file(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if query.get("alt").map(String::as_str) == Some("media") {
        shared.1.pass().await;
        if let Some(failed) = shared.1.failure() {
            return failed;
        }
    }
    // The root of My Drive, by its alias and by its own id: a folder with no
    // parents and no `driveId`, like a folder shared from somebody's My Drive.
    if (id == "root" || id == MY_DRIVE_ROOT_ID)
        && query.get("alt").map(String::as_str) != Some("media")
    {
        let root = json!({
            "id": MY_DRIVE_ROOT_ID,
            "name": "My Drive",
            "mimeType": FOLDER_MIME,
            "createdTime": "2020-01-01T00:00:00.000Z",
            "trashed": false,
            "version": "1",
        });
        return etagged(&headers, "application/json", root.to_string().into_bytes());
    }
    let state = lock(&shared);
    let Some(e) = state
        .files
        .get(&id)
        .filter(|e| e.drive_id.is_none() || supports_all_drives(&query))
    else {
        return not_found();
    };
    if query.get("alt").map(String::as_str) == Some("media") {
        if e.native() || e.mime == FOLDER_MIME {
            return google_error(
                403,
                "fileNotDownloadable",
                "Only files with binary content can be downloaded. Use Export with Docs Editors files.",
            );
        }
        return etagged(&headers, "application/octet-stream", e.content.clone());
    }
    etagged(
        &headers,
        "application/json",
        e.metadata().to_string().into_bytes(),
    )
}

/// `GET /drive/v3/files/{id}/revisions`: the revision ids of a binary file,
/// oldest first, paged by `pageSize` (and the fake's own page size).
async fn revisions(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let state = lock(&shared);
    let Some(e) = state.files.get(&id) else {
        return not_found();
    };
    if e.native() || e.mime == FOLDER_MIME {
        return google_error(
            403,
            "fileNotRevisable",
            "Revisions are not kept for this file.",
        );
    }
    let all: Vec<Value> = (1..=e.revision)
        .map(|n| json!({ "id": format!("rev-{id}-{n}") }))
        .collect();
    let requested = query
        .get("pageSize")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(200);
    let size = state
        .page_size
        .map_or(requested, |p| p.min(requested))
        .max(1);
    let offset = match query.get("pageToken") {
        None => 0,
        Some(t) => match t
            .strip_prefix("page-")
            .and_then(|n| n.parse::<usize>().ok())
        {
            Some(n) => n,
            None => return google_error(400, "invalid", "Invalid Value"),
        },
    };
    let page: Vec<Value> = all.iter().skip(offset).take(size).cloned().collect();
    let mut body = json!({ "revisions": page });
    if offset + size < all.len() {
        body["nextPageToken"] = json!(format!("page-{}", offset + size));
    }
    etagged(&headers, "application/json", body.to_string().into_bytes())
}

/// `PATCH /upload/drive/v3/files/{id}?uploadType=media`: the new content of
/// a file that exists. Applied whole, a new head revision, a change.
async fn upload(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if query.get("uploadType").map(String::as_str) != Some("media") {
        return google_error(400, "badRequest", "Only uploadType=media is served");
    }
    shared.1.hold_upload(UploadHold::BeforeApply).await;
    if let Some(failed) = shared.1.upload_failure() {
        return failed;
    }
    let metadata = {
        let mut state = lock(&shared);
        let Some(e) = state.files.get_mut(&id) else {
            return not_found();
        };
        if e.view_only {
            return google_error(
                403,
                "insufficientFilePermissions",
                "The user does not have sufficient permissions for this file.",
            );
        }
        if e.native() || e.mime == FOLDER_MIME {
            return google_error(
                403,
                "fileNotWritable",
                "This file's content cannot be replaced.",
            );
        }
        // `If-Match`: the write goes through only when the file still has
        // the metadata ETag the caller read (checked here, after the hold,
        // so a change made while the upload waits is caught).
        let honoured = !shared
            .1
            .ignore_if_match
            .load(std::sync::atomic::Ordering::SeqCst);
        if let Some(wanted) = headers
            .get(axum::http::header::IF_MATCH)
            .and_then(|v| v.to_str().ok())
            .filter(|_| honoured)
        {
            let tag = format!(
                "\"{}\"",
                super::fake_sha(&[e.metadata().to_string().as_bytes()])
            );
            let ok = wanted
                .split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == tag || t == "*");
            if !ok {
                return google_error(
                    412,
                    "conditionNotMet",
                    "Precondition Failed: the file changed.",
                );
            }
        }
        e.content = body.to_vec();
        e.revision += 1;
        let metadata = e.metadata();
        state.record(&id, false);
        *state.uploads.entry(id.clone()).or_default() += 1;
        metadata
    };
    shared.1.hold_upload(UploadHold::AfterApply).await;
    json_response(200, &metadata)
}

async fn export(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    shared.1.pass().await;
    if let Some(failed) = shared.1.failure() {
        return failed;
    }
    let state = lock(&shared);
    // A file of a Shared Drive is not found without `supportsAllDrives`.
    let Some(e) = state
        .files
        .get(&id)
        .filter(|e| e.drive_id.is_none() || supports_all_drives(&query))
    else {
        return not_found();
    };
    if !e.native() || e.mime == FOLDER_MIME {
        return google_error(
            403,
            "exportNotSupported",
            "Export only supports Docs Editors files.",
        );
    }
    if query.get("mimeType").map(String::as_str) != Some("text/markdown") {
        return google_error(400, "badRequest", "Unsupported export format");
    }
    etagged(&headers, "text/markdown", e.content.clone())
}

async fn start_token(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    let seq = lock(&shared).seq;
    let body = json!({ "startPageToken": seq.to_string() });
    etagged(&headers, "application/json", body.to_string().into_bytes())
}

async fn list_changes(
    State(shared): State<Shared>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(since) = query.get("pageToken").and_then(|t| t.parse::<u64>().ok()) else {
        return google_error(400, "invalid", "Invalid Value");
    };
    let mut state = lock(&shared);
    if let Some((left, status)) = state.fail_changes_page {
        if left == 0 {
            state.fail_changes_page = None;
            return error_body(status);
        }
        state.fail_changes_page = Some((left - 1, status));
    }
    if since < state.reject_tokens_below {
        return google_error(400, "invalid", "Invalid Value");
    }
    let requested = query
        .get("pageSize")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(100);
    let size = state
        .page_size
        .map_or(requested, |p| p.min(requested))
        .max(1);
    // The feed shows a change to a file of a Shared Drive only to a request
    // that asks for them (`supportsAllDrives` and `includeItemsFromAllDrives`).
    let all_drives = supports_all_drives(&query)
        && query.get("includeItemsFromAllDrives").map(String::as_str) == Some("true");
    let pending: Vec<&ChangeRecord> = state
        .changes
        .iter()
        .filter(|c| c.seq > since)
        .filter(|c| {
            all_drives
                || state
                    .files
                    .get(&c.file_id)
                    .is_none_or(|e| e.drive_id.is_none())
        })
        .collect();
    let page: Vec<&&ChangeRecord> = pending.iter().take(size).collect();
    let changes: Vec<Value> = page
        .iter()
        .map(|c| {
            let mut v = json!({
                "fileId": c.file_id,
                "removed": c.removed,
                "time": "2026-11-20T00:00:00.000Z",
            });
            if !c.removed {
                if let Some(e) = state.files.get(&c.file_id) {
                    v["file"] = e.metadata();
                }
            }
            v
        })
        .collect();
    let mut body = json!({ "changes": changes });
    if pending.len() > size {
        let last = page.last().map_or(since, |c| c.seq);
        body["nextPageToken"] = json!(last.to_string());
    } else {
        body["newStartPageToken"] = json!(state.seq.to_string());
    }
    etagged(&headers, "application/json", body.to_string().into_bytes())
}

/// `GET /v1/documents/{id}`: `documents.get`, the Doc's structure.
async fn document(State(shared): State<Shared>, Path(rest): Path<String>) -> Response {
    let mut state = lock(&shared);
    let Some(doc) = state.files.get(&rest).and_then(|e| e.doc.as_ref()) else {
        return not_found();
    };
    let answer = json_response(200, &doc.to_json(&rest));
    let mut due = Vec::new();
    for (left, edit) in std::mem::take(&mut state.after_doc_read) {
        if left <= 1 {
            due.push(edit);
        } else {
            state.after_doc_read.push((left - 1, edit));
        }
    }
    for edit in due {
        let e = state.files.get_mut(&rest).expect("checked above");
        let doc = e.doc.as_mut().expect("checked above");
        edit(doc);
        doc.revision += 1;
        e.content = doc.markdown().into_bytes();
        e.revision += 1;
        state.record(&rest, false);
    }
    answer
}

/// `POST /v1/documents/{id}:batchUpdate`: the requests, in order, all or
/// nothing, taken only when `writeControl.requiredRevisionId` is the Doc's
/// revision (a stale one is Docs' `400 INVALID_ARGUMENT`, nothing written).
async fn batch_update(
    State(shared): State<Shared>,
    Path(rest): Path<String>,
    body: Bytes,
) -> Response {
    let Some(id) = rest.strip_suffix(":batchUpdate") else {
        return not_found();
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return google_error(400, "badRequest", "Invalid JSON payload");
    };
    let requests = body["requests"].as_array().cloned().unwrap_or_default();
    let mut state = lock(&shared);
    if !state.files.get(id).is_some_and(|e| e.doc.is_some()) {
        return not_found();
    }
    for request in &requests {
        state.doc_requests.push((id.to_string(), request.clone()));
    }
    let invalid = |message: &str| {
        json_response(
            400,
            &json!({ "error": { "code": 400, "message": message, "status": "INVALID_ARGUMENT" } }),
        )
    };
    let e = state.files.get_mut(id).expect("checked above");
    let doc = e.doc.as_mut().expect("checked above");
    match body["writeControl"]["requiredRevisionId"].as_str() {
        Some(wanted) if wanted == doc.revision_id(id) => {}
        Some(_) => return invalid("The required revision ID does not match the document's."),
        // Tephra names it on every write; a body that does not is refused,
        // so a test cannot pass with one that forgot.
        None => return invalid("writeControl.requiredRevisionId is missing"),
    }
    let mut next = doc.clone();
    for request in &requests {
        if let Err(why) = next.apply(request) {
            return invalid(&why);
        }
    }
    next.revision += 1;
    e.content = next.markdown().into_bytes();
    e.revision += 1;
    *doc = next;
    state.record(id, false);
    *state.doc_batches.entry(id.to_string()).or_default() += 1;
    if std::mem::take(&mut state.lose_batch_reply) {
        return google_error(500, "backendError", "Backend Error");
    }
    json_response(200, &json!({ "documentId": id, "replies": [] }))
}
