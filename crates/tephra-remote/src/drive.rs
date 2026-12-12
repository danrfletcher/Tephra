//! Google Drive: the read-side [`DriveAdapter`] trait, the one-method
//! [`DriveUploader`] trait, and [`DriveClient`], their HTTP implementation.
//!
//! [`DriveAdapter`] lists the children of one named folder, follows the
//! changes feed, and has two calls that list what an account can reach:
//! the Shared Drives (`GET /drives`) and what is shared with it (one
//! `files.list` query). Every one is a GET of metadata; none reads content
//! and none writes. The only write Tephra makes to
//! Drive is [`DriveUploader::replace_media`]: new content for a file that
//! exists, which Drive records as a new revision. Nothing here deletes,
//! trashes, moves or renames a file, or creates one. The secret read from the
//! credential store for provider `Google` is sent as the bearer token as
//! it is; turning a stored refresh token into an access token belongs to
//! the sign-in work (PR-4), not here.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer};

use crate::base_url::{BaseUrlError, DRIVE_DEFAULT_BASE};
use crate::clock::Clock;
use crate::credentials::{CredentialStore, Provider};
use crate::error::RemoteError;
use crate::rate_limit::Api;
use crate::transport::{AdapterOptions, BodyStream, Core, Request};
pub use crate::upload::UploadBody;
use crate::{BoxFut, RemoteResult};

/// The `mimeType` of a native Google Doc.
pub const GOOGLE_DOC_MIME: &str = "application/vnd.google-apps.document";
/// The `mimeType` of a Drive folder.
pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// What a native Doc is exported as.
pub const MARKDOWN_MIME: &str = "text/markdown";

/// What a listing of one My Drive folder and the changes feed ask of every
/// file. No Shared Drive field is asked for here: those two never reach into
/// a Shared Drive (F7, F5).
const FILE_FIELDS: &str =
    "id,name,mimeType,parents,headRevisionId,md5Checksum,version,createdTime,trashed,size";

/// [`FILE_FIELDS`] and the Shared Drive the file is in: what the listings
/// that reach beyond My Drive ask of every file.
const WIDE_FILE_FIELDS: &str =
    "id,name,mimeType,parents,headRevisionId,md5Checksum,version,createdTime,trashed,size,driveId";

/// What the one read of a folder the person picked asks for: every field.
/// The answer says whether the folder is in a Shared Drive (it then has a
/// `driveId`), so the daemon can refuse it with a reason. No request names
/// a Shared Drive or asks to look into one (F7).
const PICKED_FOLDER_FIELDS: &str = "*";

/// Who the token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveUser {
    #[serde(default)]
    pub display_name: String,
    pub email_address: Option<String>,
    pub permission_id: Option<String>,
}

fn size_from_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    // Drive sends `size` as a decimal string.
    let text: Option<String> = Option::deserialize(d)?;
    match text {
        None => Ok(None),
        Some(t) => t.parse::<u64>().map(Some).map_err(serde::de::Error::custom),
    }
}

/// One file or folder.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    #[serde(default)]
    pub parents: Vec<String>,
    /// Absent for native Google files and folders.
    pub head_revision_id: Option<String>,
    /// Absent for native Google files and folders.
    pub md5_checksum: Option<String>,
    /// Drive's version number of the file (it rises with every change,
    /// native files included), as the decimal string Drive sends.
    pub version: Option<String>,
    /// RFC 3339.
    pub created_time: Option<String>,
    #[serde(default)]
    pub trashed: bool,
    /// Set for a file in a Shared Drive. The read of a picked folder and the
    /// listings that reach beyond My Drive ask for it; the listing of one
    /// My Drive folder and the changes feed do not.
    pub drive_id: Option<String>,
    #[serde(default, deserialize_with = "size_from_text")]
    pub size: Option<u64>,
    /// The ETag header of the answer that gave this file (a single-file
    /// read only): what an upload sends as `If-Match`. Never in the JSON.
    #[serde(skip)]
    pub etag: Option<String>,
    /// What the account may do with the file. Only a single-file read
    /// (`get_file`, `get_file_anywhere`: every field) carries it; a listing
    /// and the changes feed do not ask for it.
    #[serde(default)]
    pub capabilities: Option<FileCapabilities>,
}

/// The part of Drive's `capabilities` Tephra reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileCapabilities {
    /// `false` for a file the account may only view or comment on.
    pub can_edit: Option<bool>,
}

impl DriveFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    /// Drive says the account may NOT edit the file. A file whose answer
    /// carried no capabilities is not taken for view-only.
    pub fn is_view_only(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|c| c.can_edit == Some(false))
    }

    pub fn is_native_doc(&self) -> bool {
        self.mime_type == GOOGLE_DOC_MIME
    }

    /// What changes when the content changes: the head revision id (binary
    /// files), else the checksum, else the version number (native files).
    pub fn revision(&self) -> Option<&str> {
        self.head_revision_id
            .as_deref()
            .or(self.md5_checksum.as_deref())
            .or(self.version.as_deref())
    }
}

/// The MD5 of a file's bytes, as the lowercase hex Drive reports in
/// `md5Checksum`. Fed in pieces, so a file of any size is hashed without
/// being held whole.
pub struct Md5Hasher(md5::Md5);

impl Default for Md5Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Md5Hasher {
    pub fn new() -> Self {
        use md5::Digest;
        Md5Hasher(md5::Md5::new())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        use md5::Digest;
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        use md5::Digest;
        self.0
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// One page of a folder's children.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePage {
    #[serde(default)]
    pub files: Vec<DriveFile>,
    /// Pass it back to get the next page; `None` on the last one.
    pub next_page_token: Option<String>,
}

/// One Shared Drive the account is a member of.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedDrive {
    /// The drive's id: also the id of its root folder.
    pub id: String,
    pub name: String,
    /// RFC 3339.
    pub created_time: Option<String>,
}

/// One page of the Shared Drives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedDrivePage {
    #[serde(default)]
    pub drives: Vec<SharedDrive>,
    /// Pass it back to get the next page; `None` on the last one.
    pub next_page_token: Option<String>,
}

/// One revision of a file's content history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DriveRevision {
    /// The id a file's `headRevisionId` takes while this is the head.
    pub id: String,
}

/// One page of a file's revisions, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionPage {
    #[serde(default)]
    pub revisions: Vec<DriveRevision>,
    /// Pass it back to get the next page; `None` on the last one.
    pub next_page_token: Option<String>,
}

/// One entry of the changes feed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub file_id: String,
    #[serde(default)]
    pub removed: bool,
    pub time: Option<String>,
    /// The file as it is now; absent when `removed`.
    pub file: Option<DriveFile>,
}

/// One page of the changes feed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangesPage {
    #[serde(default)]
    pub changes: Vec<Change>,
    /// More pages: pass this to the next call.
    pub next_page_token: Option<String>,
    /// The last page: store this and use it for the next poll.
    pub new_start_page_token: Option<String>,
}

#[derive(Deserialize)]
struct AboutWire {
    user: DriveUser,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartTokenWire {
    start_page_token: String,
}

/// Read-side Drive access, one folder per call, and the two calls that list
/// what an account reaches outside My Drive (`list_shared_drives`,
/// `list_shared_with_me`).
pub trait DriveAdapter: Send + Sync {
    /// Who the token is. A 401 is `AuthRejected`.
    fn whoami(&self) -> BoxFut<'_, RemoteResult<DriveUser>>;

    /// Metadata of one file or folder.
    fn get_file<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<DriveFile>>;

    /// One page of the direct children of `folder_id`. Metadata only: no
    /// file content is read.
    fn list_children<'a>(
        &'a self,
        folder_id: &'a str,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>>;

    /// [`DriveAdapter::get_file`] for a file that may be in a Shared Drive
    /// (`supportsAllDrives=true`). Drive answers 404 for such a file
    /// without it, so a caller asks this one only after the plain read said
    /// the file is not found.
    fn get_file_anywhere<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<DriveFile>>;

    /// One page of the direct children of `folder_id`, a folder that may be
    /// in a Shared Drive or shared with the account: the files come with
    /// their `driveId`. `drive_id` is the Shared Drive the folder is in (its
    /// id is the drive's root folder id), `None` for a folder that is not in
    /// one. Metadata only.
    fn list_children_anywhere<'a>(
        &'a self,
        folder_id: &'a str,
        drive_id: Option<&'a str>,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>>;

    /// One page of the Shared Drives the account is a member of (`GET
    /// /drives`: id, name, created time). Follow `next_page_token` to the
    /// end.
    fn list_shared_drives<'a>(
        &'a self,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<SharedDrivePage>>;

    /// One page of what others have shared directly with the account and
    /// that is not in the trash: the top of each shared tree, folders and
    /// files, metadata only. Follow `next_page_token` to the end.
    fn list_shared_with_me<'a>(
        &'a self,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>>;

    /// One page of a binary file's revision ids, oldest first (ids only:
    /// no content is read). What a write is checked against afterwards: the
    /// revision it made must come straight after the one it was planned on.
    fn file_revisions<'a>(
        &'a self,
        file_id: &'a str,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<RevisionPage>>;

    /// The bytes of a binary or text file. A file of a Shared Drive is not
    /// found without `supportsAllDrives`, so a not-found answer is asked
    /// once more the wide way (a file of My Drive costs the one request).
    fn download<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<Vec<u8>>>;

    /// The bytes of a binary or text file as a body read piece by piece:
    /// a file of any size is written to disk without being held whole.
    /// The same request, and the same failures, as [`DriveAdapter::download`].
    fn stream_download<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<BodyStream>> {
        Box::pin(async move { Ok(BodyStream::from_bytes(self.download(file_id).await?)) })
    }

    /// A native Google Doc exported as `text/markdown` (a not-found answer is
    /// asked once more with `supportsAllDrives`, as for
    /// [`DriveAdapter::download`]).
    fn export_markdown<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<Vec<u8>>>;

    /// The token to start following the changes feed from now.
    fn start_page_token(&self) -> BoxFut<'_, RemoteResult<String>>;

    /// [`DriveAdapter::start_page_token`] for a feed that covers the Shared
    /// Drives too (`supportsAllDrives=true`): what a whole-Drive source
    /// starts from.
    fn start_page_token_anywhere(&self) -> BoxFut<'_, RemoteResult<String>>;

    /// The changes since `page_token`: follow `next_page_token` until
    /// `new_start_page_token` appears.
    fn list_changes<'a>(&'a self, page_token: &'a str) -> BoxFut<'a, RemoteResult<ChangesPage>>;

    /// [`DriveAdapter::list_changes`] for the feed that covers the Shared
    /// Drives too (`includeItemsFromAllDrives` and `supportsAllDrives`), with
    /// each file's `driveId`: what a source whose folder is in a Shared
    /// Drive follows. The token comes from
    /// [`DriveAdapter::start_page_token_anywhere`].
    fn list_changes_anywhere<'a>(
        &'a self,
        page_token: &'a str,
    ) -> BoxFut<'a, RemoteResult<ChangesPage>>;
}

/// The one write Tephra makes to Drive (PR-11): the bytes of a file of the
/// content cache become the new content of a Drive file that exists. It is
/// its own trait, so [`DriveAdapter`] stays read-only and a place that only
/// reads cannot be handed the means to write.
pub trait DriveUploader: Send + Sync {
    /// Sends `body` as the new content of `file_id` (one `PATCH` to the
    /// upload route, `uploadType=media`) and returns the file as it is
    /// after: its new head revision. The caller has just checked the head
    /// revision; `body.if_match`, when set, goes out as `If-Match` so a
    /// server that honours it refuses (412) a change made in between. The bytes are read from `body.path` as they are sent.
    fn replace_media<'a>(
        &'a self,
        file_id: &'a str,
        body: UploadBody,
    ) -> BoxFut<'a, RemoteResult<DriveFile>>;
}

/// The real Drive adapter. Never sleeps, never follows a redirect, never
/// opens a listener.
pub struct DriveClient {
    core: Core,
}

impl fmt::Debug for DriveClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveClient")
            .field("base_url", &self.core.base())
            .finish_non_exhaustive()
    }
}

/// A Drive id is letters, digits, `-` and `_`: it goes into a path and
/// into a query expression, so nothing else is let through.
fn check_id(id: &str) -> RemoteResult<&str> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(id)
    } else {
        Err(RemoteError::InvalidInput("file id"))
    }
}

fn check_token_text(token: &str) -> RemoteResult<()> {
    if token.is_empty() || token.len() > 2048 || token.chars().any(|c| c.is_control()) {
        Err(RemoteError::InvalidInput("page token"))
    } else {
        Ok(())
    }
}

/// The media read of file `id`; `wide` adds `supportsAllDrives` (a file of
/// a Shared Drive is not found without it).
fn media_request(id: &str, wide: bool) -> Request {
    let mut query = vec![("alt", "media".to_string())];
    if wide {
        query.push(("supportsAllDrives", "true".to_string()));
    }
    Request {
        path: format!("/files/{id}"),
        query,
        ..Request::default()
    }
}

/// The `text/markdown` export of file `id`; `wide` as for [`media_request`].
fn export_request(id: &str, wide: bool) -> Request {
    let mut query = vec![("mimeType", MARKDOWN_MIME.to_string())];
    if wide {
        query.push(("supportsAllDrives", "true".to_string()));
    }
    Request {
        path: format!("/files/{id}/export"),
        query,
        ..Request::default()
    }
}

impl DriveClient {
    /// One page of the changes feed. `wide` asks for the feed that covers the
    /// Shared Drives too, with each file's `driveId`.
    async fn changes(&self, page_token: &str, wide: bool) -> RemoteResult<ChangesPage> {
        check_token_text(page_token)?;
        let fields = if wide { WIDE_FILE_FIELDS } else { FILE_FIELDS };
        let mut query = vec![
            ("pageToken", page_token.to_string()),
            ("pageSize", "100".to_string()),
            (
                "fields",
                format!(
                    "nextPageToken,newStartPageToken,changes(fileId,removed,time,file({fields}))"
                ),
            ),
        ];
        if wide {
            query.push(("supportsAllDrives", "true".to_string()));
            query.push(("includeItemsFromAllDrives", "true".to_string()));
        }
        self.json(
            Request {
                path: "/changes".to_string(),
                query,
                ..Request::default()
            },
            "changes",
        )
        .await
    }

    /// The shared path every call of this client goes through.
    pub(crate) fn core(&self) -> &Core {
        &self.core
    }

    /// `base_url` is the `drive_api_url` config value: `None` is
    /// `https://www.googleapis.com/drive/v3`; anything else must have a
    /// loopback host. The token comes from `store` (provider `Google`) on
    /// every call.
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
        Ok(DriveClient {
            core: Core::new(
                Api::Drive,
                Provider::Google,
                base_url,
                DRIVE_DEFAULT_BASE,
                store,
                clock,
                options,
            )?,
        })
    }

    /// The base URL in use, normalised.
    pub fn base_url(&self) -> &str {
        self.core.base()
    }

    async fn json<T: for<'de> Deserialize<'de>>(
        &self,
        request: Request,
        what: &'static str,
    ) -> RemoteResult<T> {
        let reply = self.core.get(request).await?;
        serde_json::from_slice(&reply.body).map_err(|_| RemoteError::BadResponse(what))
    }
}

impl DriveUploader for DriveClient {
    fn replace_media<'a>(
        &'a self,
        file_id: &'a str,
        body: UploadBody,
    ) -> BoxFut<'a, RemoteResult<DriveFile>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let reply = crate::upload::send_media(&self.core, id, FILE_FIELDS, body).await?;
            serde_json::from_slice(&reply).map_err(|_| RemoteError::BadResponse("upload"))
        })
    }
}

impl DriveAdapter for DriveClient {
    fn whoami(&self) -> BoxFut<'_, RemoteResult<DriveUser>> {
        Box::pin(async move {
            let about: AboutWire = self
                .json(
                    Request {
                        path: "/about".to_string(),
                        query: vec![(
                            "fields",
                            "user(displayName,emailAddress,permissionId)".to_string(),
                        )],
                        ..Request::default()
                    },
                    "about",
                )
                .await?;
            Ok(about.user)
        })
    }

    fn get_file<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<DriveFile>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let reply = self
                .core
                .get(Request {
                    path: format!("/files/{id}"),
                    query: vec![("fields", PICKED_FOLDER_FIELDS.to_string())],
                    ..Request::default()
                })
                .await?;
            let mut file: DriveFile = serde_json::from_slice(&reply.body)
                .map_err(|_| RemoteError::BadResponse("file"))?;
            file.etag = reply
                .headers
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(file)
        })
    }

    fn get_file_anywhere<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<DriveFile>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let reply = self
                .core
                .get(Request {
                    path: format!("/files/{id}"),
                    query: vec![
                        ("fields", PICKED_FOLDER_FIELDS.to_string()),
                        ("supportsAllDrives", "true".to_string()),
                    ],
                    ..Request::default()
                })
                .await?;
            let mut file: DriveFile = serde_json::from_slice(&reply.body)
                .map_err(|_| RemoteError::BadResponse("file"))?;
            file.etag = reply
                .headers
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(file)
        })
    }

    fn list_children_anywhere<'a>(
        &'a self,
        folder_id: &'a str,
        drive_id: Option<&'a str>,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>> {
        Box::pin(async move {
            let id = check_id(folder_id)?;
            let mut query = vec![
                ("q", format!("'{id}' in parents and trashed = false")),
                ("fields", format!("nextPageToken,files({WIDE_FILE_FIELDS})")),
                ("pageSize", "100".to_string()),
                ("supportsAllDrives", "true".to_string()),
                ("includeItemsFromAllDrives", "true".to_string()),
            ];
            if let Some(drive) = drive_id {
                query.push(("corpora", "drive".to_string()));
                query.push(("driveId", check_id(drive)?.to_string()));
            }
            if let Some(token) = page_token {
                check_token_text(token)?;
                query.push(("pageToken", token.to_string()));
            }
            self.json(
                Request {
                    path: "/files".to_string(),
                    query,
                    ..Request::default()
                },
                "file list",
            )
            .await
        })
    }

    fn list_shared_drives<'a>(
        &'a self,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<SharedDrivePage>> {
        Box::pin(async move {
            let mut query = vec![
                (
                    "fields",
                    "nextPageToken,drives(id,name,createdTime)".to_string(),
                ),
                ("pageSize", "100".to_string()),
            ];
            if let Some(token) = page_token {
                check_token_text(token)?;
                query.push(("pageToken", token.to_string()));
            }
            self.json(
                Request {
                    path: "/drives".to_string(),
                    query,
                    ..Request::default()
                },
                "shared drive list",
            )
            .await
        })
    }

    fn list_shared_with_me<'a>(
        &'a self,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>> {
        Box::pin(async move {
            let mut query = vec![
                ("q", "sharedWithMe = true and trashed = false".to_string()),
                ("fields", format!("nextPageToken,files({WIDE_FILE_FIELDS})")),
                ("pageSize", "100".to_string()),
                ("supportsAllDrives", "true".to_string()),
                ("includeItemsFromAllDrives", "true".to_string()),
            ];
            if let Some(token) = page_token {
                check_token_text(token)?;
                query.push(("pageToken", token.to_string()));
            }
            self.json(
                Request {
                    path: "/files".to_string(),
                    query,
                    ..Request::default()
                },
                "file list",
            )
            .await
        })
    }

    fn list_children<'a>(
        &'a self,
        folder_id: &'a str,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<FilePage>> {
        Box::pin(async move {
            let id = check_id(folder_id)?;
            let mut query = vec![
                ("q", format!("'{id}' in parents and trashed = false")),
                ("fields", format!("nextPageToken,files({FILE_FIELDS})")),
                ("pageSize", "100".to_string()),
            ];
            if let Some(token) = page_token {
                check_token_text(token)?;
                query.push(("pageToken", token.to_string()));
            }
            self.json(
                Request {
                    path: "/files".to_string(),
                    query,
                    ..Request::default()
                },
                "file list",
            )
            .await
        })
    }

    fn file_revisions<'a>(
        &'a self,
        file_id: &'a str,
        page_token: Option<&'a str>,
    ) -> BoxFut<'a, RemoteResult<RevisionPage>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let mut query = vec![
                ("fields", "nextPageToken,revisions(id)".to_string()),
                ("pageSize", "1000".to_string()),
            ];
            if let Some(token) = page_token {
                check_token_text(token)?;
                query.push(("pageToken", token.to_string()));
            }
            self.json(
                Request {
                    path: format!("/files/{id}/revisions"),
                    query,
                    ..Request::default()
                },
                "revision list",
            )
            .await
        })
    }

    fn download<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<Vec<u8>>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let reply = match self.core.get(media_request(id, false)).await {
                Err(RemoteError::NotFound) => self.core.get(media_request(id, true)).await?,
                other => other?,
            };
            Ok(reply.body)
        })
    }

    fn stream_download<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<BodyStream>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            match self.core.stream(media_request(id, false)).await {
                Err(RemoteError::NotFound) => self.core.stream(media_request(id, true)).await,
                other => other,
            }
        })
    }

    fn export_markdown<'a>(&'a self, file_id: &'a str) -> BoxFut<'a, RemoteResult<Vec<u8>>> {
        Box::pin(async move {
            let id = check_id(file_id)?;
            let reply = match self.core.get(export_request(id, false)).await {
                Err(RemoteError::NotFound) => self.core.get(export_request(id, true)).await?,
                other => other?,
            };
            Ok(reply.body)
        })
    }

    fn start_page_token(&self) -> BoxFut<'_, RemoteResult<String>> {
        Box::pin(async move {
            let wire: StartTokenWire = self
                .json(
                    Request {
                        path: "/changes/startPageToken".to_string(),
                        ..Request::default()
                    },
                    "start page token",
                )
                .await?;
            Ok(wire.start_page_token)
        })
    }

    fn start_page_token_anywhere(&self) -> BoxFut<'_, RemoteResult<String>> {
        Box::pin(async move {
            let wire: StartTokenWire = self
                .json(
                    Request {
                        path: "/changes/startPageToken".to_string(),
                        query: vec![("supportsAllDrives", "true".to_string())],
                        ..Request::default()
                    },
                    "start page token",
                )
                .await?;
            Ok(wire.start_page_token)
        })
    }

    fn list_changes<'a>(&'a self, page_token: &'a str) -> BoxFut<'a, RemoteResult<ChangesPage>> {
        Box::pin(async move { self.changes(page_token, false).await })
    }

    fn list_changes_anywhere<'a>(
        &'a self,
        page_token: &'a str,
    ) -> BoxFut<'a, RemoteResult<ChangesPage>> {
        Box::pin(async move { self.changes(page_token, true).await })
    }
}
