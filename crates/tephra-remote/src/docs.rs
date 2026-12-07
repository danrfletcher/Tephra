//! The two writes Tephra makes into a native Google Doc (atlas-27 PR-16),
//! through the Docs API: `documents.get` to read the structure and
//! `documents:batchUpdate` to write.
//!
//! It is its own module and its own trait on purpose, as Drive's upload
//! (`upload.rs`) and GitHub's commit (`github_commit.rs`) are: the read
//! traits stay read-only and `tests/fence_adapter_surface.rs` keeps it so.
//! The requests are built here and sent through the shared path
//! ([`Core::send_built`]), so they get the same token read, E2 latch, E1
//! gate, no-redirect rule and error mapping as every read.
//!
//! What it can produce, and nothing else (F6):
//!
//! - `GET {docs}/v1/documents/{id}`: one Doc, never exported or downloaded;
//! - `POST {docs}/v1/documents/{id}:batchUpdate`, whose body always names
//!   `writeControl.requiredRevisionId` (the revision the caller read) and
//!   whose requests are only [`DocsRequest`]s: `insertText`,
//!   `deleteContentRange`, and `updateTextStyle` that CLEARS the styles
//!   the Markdown export wraps text in (`bold`, `italic`, `strikethrough`,
//!   `baselineOffset`, `weightedFontFamily`, `link`) on a range: the marker of
//!   a block ID (S4's condition). Every
//!   range is an index range of the Doc as it was read. There is no
//!   `replaceAllText` and no way to build one: it is global (S4 measured it
//!   changing two places), so it is never sent.
//!
//! A `400` from `batchUpdate` is what Docs answers to a stale
//! `requiredRevisionId` (S4 measured `INVALID_ARGUMENT`, and nothing
//! written): it is [`DocsWriteError::Changed`].

use std::fmt;

use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde_json::{json, Value};

use crate::base_url::DRIVE_DEFAULT_BASE;
use crate::drive::DriveClient;
use crate::error::RemoteError;
use crate::{BoxFut, RemoteResult};

/// Where the real Docs API is.
pub const DOCS_DEFAULT_BASE: &str = "https://docs.googleapis.com/v1";

/// The style fields a marker's explicit clear names: S4 measured a plain
/// `insertText` after bold text inheriting the bold, so a marker is always
/// inserted together with a clear of exactly these. They are every style the
/// Markdown export wraps text in (`**`, `*`, `~~`, `` ` ``, `[..](..)`, and
/// sub/superscript): a marker left in one of them would not be at the very end
/// of its line in the export, and the parser would never see its id.
pub const CLEARED_FIELDS: &str = "bold,italic,strikethrough,baselineOffset,weightedFontFamily,link";

/// One Doc as `documents.get` gave it.
#[derive(Clone, PartialEq)]
pub struct DocumentRead {
    /// The Doc's `revisionId`: what the write names as the revision it was
    /// planned on.
    pub revision_id: String,
    /// The answer, as JSON (`body.content` is the structure).
    pub document: Value,
}

// The text of a person's Doc is not logged.
impl fmt::Debug for DocumentRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocumentRead")
            .field("revision_id", &self.revision_id)
            .finish_non_exhaustive()
    }
}

/// One request of a `batchUpdate`. Indexes are UTF-16 code units of the
/// Doc's body, as the Docs API counts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsRequest {
    /// `insertText` at `index`.
    InsertText { index: i64, text: String },
    /// `deleteContentRange` of `[start, end)`.
    DeleteContentRange { start: i64, end: i64 },
    /// `updateTextStyle` over `[start, end)` with an empty `textStyle` and
    /// `fields` [`CLEARED_FIELDS`]: the range is plain text, with none of
    /// the styles the Markdown export draws marks for.
    ClearTextStyle { start: i64, end: i64 },
}

impl DocsRequest {
    /// The name of the request, as Docs has it (what a fake server records).
    pub fn kind(&self) -> &'static str {
        match self {
            DocsRequest::InsertText { .. } => "insertText",
            DocsRequest::DeleteContentRange { .. } => "deleteContentRange",
            DocsRequest::ClearTextStyle { .. } => "updateTextStyle",
        }
    }

    /// The index the request works at: where it starts.
    pub fn at(&self) -> i64 {
        match self {
            DocsRequest::InsertText { index, .. } => *index,
            DocsRequest::DeleteContentRange { start, .. }
            | DocsRequest::ClearTextStyle { start, .. } => *start,
        }
    }

    /// The request as the API takes it.
    pub fn to_json(&self) -> Value {
        match self {
            DocsRequest::InsertText { index, text } => json!({
                "insertText": { "location": { "index": index }, "text": text }
            }),
            DocsRequest::DeleteContentRange { start, end } => json!({
                "deleteContentRange": { "range": { "startIndex": start, "endIndex": end } }
            }),
            DocsRequest::ClearTextStyle { start, end } => json!({
                "updateTextStyle": {
                    "range": { "startIndex": start, "endIndex": end },
                    "textStyle": {},
                    "fields": CLEARED_FIELDS,
                }
            }),
        }
    }
}

/// The body of a `batchUpdate`: the requests, in order, and the
/// `writeControl` that makes Docs refuse them when the Doc is no longer at
/// `required_revision_id`.
pub fn batch_body(required_revision_id: &str, requests: &[DocsRequest]) -> Value {
    json!({
        "requests": requests.iter().map(DocsRequest::to_json).collect::<Vec<_>>(),
        "writeControl": { "requiredRevisionId": required_revision_id },
    })
}

/// Why a `batchUpdate` wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsWriteError {
    /// Docs refused the write with a `400`: the Doc is not at the revision
    /// the caller read (S4: nothing is written).
    Changed,
    /// Any other failure; the shared error vocabulary (E1, E2, 404, ...).
    Remote(RemoteError),
}

impl From<RemoteError> for DocsWriteError {
    fn from(e: RemoteError) -> Self {
        DocsWriteError::Remote(e)
    }
}

impl fmt::Display for DocsWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocsWriteError::Changed => f.write_str("the Doc is not at the revision it was read at"),
            DocsWriteError::Remote(e) => e.fmt(f),
        }
    }
}

/// What Tephra asks of the Docs API: one Doc read, and one range-targeted
/// write. Its own trait, so no place that only reads is handed the means to
/// write.
pub trait DocsEditor: Send + Sync {
    /// `documents.get` of `doc_id`: its structure and its revision.
    fn get_document<'a>(&'a self, doc_id: &'a str) -> BoxFut<'a, RemoteResult<DocumentRead>>;

    /// ONE `documents:batchUpdate` of `requests`, all or nothing, carrying
    /// `required_revision_id` as `writeControl.requiredRevisionId`.
    fn batch_update<'a>(
        &'a self,
        doc_id: &'a str,
        required_revision_id: &'a str,
        requests: Vec<DocsRequest>,
    ) -> BoxFut<'a, Result<(), DocsWriteError>>;
}

/// A Doc id is letters, digits, `-` and `_`: it goes into a path.
fn check_doc_id(id: &str) -> RemoteResult<&str> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(id)
    } else {
        Err(RemoteError::InvalidInput("document id"))
    }
}

/// The Docs base for the Drive base a client was built with: the real Docs
/// API for the real Drive; for a loopback server (a test's fake) the same
/// host, under `/v1`.
fn docs_base(drive_base: &str) -> Result<String, RemoteError> {
    if drive_base == DRIVE_DEFAULT_BASE {
        return Ok(DOCS_DEFAULT_BASE.to_string());
    }
    let root = drive_base
        .strip_suffix("/drive/v3")
        .ok_or(RemoteError::InvalidInput("docs base url"))?;
    Ok(format!("{root}/v1"))
}

impl DocsEditor for DriveClient {
    fn get_document<'a>(&'a self, doc_id: &'a str) -> BoxFut<'a, RemoteResult<DocumentRead>> {
        Box::pin(async move {
            let id = check_doc_id(doc_id)?.to_string();
            let reply = self
                .core()
                .send_built(move |client, base, bearer: HeaderValue| {
                    let url = format!(
                        "{}/documents/{id}?fields=revisionId,body.content",
                        docs_base(base)?
                    );
                    Ok(client
                        .get(url)
                        .header(AUTHORIZATION, bearer)
                        .header(ACCEPT, "application/json"))
                })
                .await?;
            let document: Value = serde_json::from_slice(&reply.body)
                .map_err(|_| RemoteError::BadResponse("document"))?;
            let revision_id = document
                .get("revisionId")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .ok_or(RemoteError::BadResponse("document revision"))?
                .to_string();
            Ok(DocumentRead {
                revision_id,
                document,
            })
        })
    }

    fn batch_update<'a>(
        &'a self,
        doc_id: &'a str,
        required_revision_id: &'a str,
        requests: Vec<DocsRequest>,
    ) -> BoxFut<'a, Result<(), DocsWriteError>> {
        Box::pin(async move {
            let id = check_doc_id(doc_id)?.to_string();
            if required_revision_id.is_empty() || requests.is_empty() {
                return Err(RemoteError::InvalidInput("batch update").into());
            }
            let body = batch_body(required_revision_id, &requests).to_string();
            let sent = self
                .core()
                .send_built(move |client, base, bearer: HeaderValue| {
                    let url = format!("{}/documents/{id}:batchUpdate", docs_base(base)?);
                    Ok(client
                        .request(Method::POST, url)
                        .header(AUTHORIZATION, bearer)
                        .header(CONTENT_TYPE, "application/json")
                        .body(body))
                })
                .await;
            match sent {
                Ok(_) => Ok(()),
                // S4: a stale `requiredRevisionId` is a 400, and nothing is
                // written.
                Err(RemoteError::Unexpected { status: 400 }) => Err(DocsWriteError::Changed),
                Err(e) => Err(e.into()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_docs_base_follows_the_drive_base() {
        assert_eq!(docs_base(DRIVE_DEFAULT_BASE).unwrap(), DOCS_DEFAULT_BASE);
        assert_eq!(
            docs_base("http://127.0.0.1:9/drive/v3").unwrap(),
            "http://127.0.0.1:9/v1"
        );
        assert!(docs_base("http://127.0.0.1:9").is_err());
    }

    #[test]
    fn the_body_always_names_the_revision_and_only_the_three_kinds() {
        let body = batch_body(
            "rev-7",
            &[
                DocsRequest::InsertText {
                    index: 9,
                    text: "x".into(),
                },
                DocsRequest::DeleteContentRange { start: 4, end: 8 },
                DocsRequest::ClearTextStyle { start: 9, end: 10 },
            ],
        );
        assert_eq!(body["writeControl"]["requiredRevisionId"], "rev-7");
        let kinds: Vec<String> = body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_object().unwrap().keys().next().unwrap().clone())
            .collect();
        assert_eq!(
            kinds,
            ["insertText", "deleteContentRange", "updateTextStyle"]
        );
        assert_eq!(
            body["requests"][2]["updateTextStyle"]["fields"],
            CLEARED_FIELDS
        );
        assert_eq!(
            CLEARED_FIELDS,
            "bold,italic,strikethrough,baselineOffset,weightedFontFamily,link"
        );
        assert_eq!(
            body["requests"][2]["updateTextStyle"]["textStyle"],
            json!({})
        );
    }

    #[test]
    fn a_doc_id_cannot_leave_its_route() {
        assert!(check_doc_id("1fZ1EnLkmGwcnO-gVwrBmlele8FtT1bB05Cy7Z0YeUGE").is_ok());
        for bad in ["", "a/b", "a:batchUpdate", "a?x=1", "../x", "a b"] {
            assert!(check_doc_id(bad).is_err(), "{bad}");
        }
    }
}
