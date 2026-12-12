//! Google Drive remote sources (PR-10): `source.add_drive`, the first index
//! and the pure rules the changes-feed poller shares with them
//! (`remote/poll/drive.rs`).
//!
//! A Drive source is ONE picked folder (a path below My Drive, a folder id
//! or a folder URL, in My Drive, in a Shared Drive or shared with the
//! account), or the WHOLE Drive when no folder is given (see
//! [`SourceRegistry::register_whole_drive`]). The add of a folder runs in two
//! steps, like a GitHub source:
//!
//! 1. Inside the call: the checks that touch no network (name, folder
//!    text), the credential, who the token is, the folder, the changes-feed
//!    start token, and then the whole tree below the folder (metadata
//!    only). The start token is STORED, with the new source, before the
//!    first listing page is asked for, so an edit made while the tree is
//!    listed or indexed is in the feed from there on, even if the daemon
//!    stops part-way. When the listing is done every file is stored in state
//!    `remote` and the call returns within seconds. A refusal at any point
//!    takes the half-made source away again, changes nothing else and
//!    announces nothing. A start-up that finds a source cut off while it was
//!    listed lists it again from scratch with a fresh token.
//! 2. In the background: each text file is read ONCE (a Markdown, text,
//!    code or document file by media download, a native Google Doc through
//!    the `text/markdown` export), parsed by the same code a local file goes
//!    through, and the bytes are dropped. Sheets, Slides, Forms, Drawings,
//!    shortcuts, other Google files, binaries and files over
//!    [`MAX_INDEXED_BYTES`] are listed by name only and never read (F5).
//!
//! Every path is tied to the Drive file id: a rename is the same file with a
//! new path, and two files that would share a path (the same name, or names
//! that differ only by case, in one folder) get `name (2)` for the later one
//! (by created time, then id) and keep it (E9). A name is mapped to a safe
//! path segment ([`safe_segment`]), so `/`, `..`, control characters and
//! over-long names never leave the source root (E10).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, UNIX_EPOCH};

use tephra_cache::{
    encode_cursor, NewRemoteItem, NewRemoteSource, RemoteItemRow, RemoteSourceOptions,
    RemoteSourceRow, ITEM_KIND_GDOC, ITEM_KIND_GDRAWING, ITEM_KIND_GFORM, ITEM_KIND_GSHEET,
    ITEM_KIND_GSHORTCUT, ITEM_KIND_GSLIDES, STATUS_ACTIVE, STATUS_AUTH_REQUIRED, STATUS_INDEXING,
    STATUS_OFFLINE, STATUS_SYNCING,
};
use tephra_remote::credentials::{credential_state, CredentialState, Provider};
use tephra_remote::drive::{DriveAdapter, DriveFile, SharedDrive, GOOGLE_DOC_MIME};
use tephra_remote::{RemoteError, UnreachableCause};

use crate::file_kind::{kind_from_name, MAX_INDEXED_BYTES};
use crate::registry::{
    check_source_name, retry_cache_on_busy, RegistryError, SourceChange, SourceChangeKind,
    SourceRegistry,
};
use crate::remote::safe_path::safe_segment;
use crate::remote_github::{hhmm_utc, now_secs, printable, refused, IndexJob, DRIVE_KIND};

const SHEET_MIME: &str = "application/vnd.google-apps.spreadsheet";
const SLIDES_MIME: &str = "application/vnd.google-apps.presentation";
const FORM_MIME: &str = "application/vnd.google-apps.form";
const DRAWING_MIME: &str = "application/vnd.google-apps.drawing";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

/// Consecutive files whose read failed with a server error before the pass
/// stops and the source is `offline` (one bad file never stops the rest).
const CONSECUTIVE_FAILS: u32 = 3;

/// Tries one file's read gets for a connection that dropped.
const READ_TRIES: u32 = 3;

/// The longest the indexer sleeps at a time while a rate limit holds.
const RATE_LIMIT_SLICE: Duration = Duration::from_secs(1);

/// The reason of a file whose read was refused (the token may not read it).
pub(crate) const REASON_PERMISSION_DENIED: &str = "permission_denied";
/// The reason of a file Drive no longer has.
pub(crate) const REASON_NOT_FOUND: &str = "not_found";
/// The reason of a file whose bytes turned out over the index cap.
pub(crate) const REASON_TOO_LARGE: &str = "too_large";

// ---------------------------------------------------------------------------
// The listing, as items.
// ---------------------------------------------------------------------------

/// One file of a Drive folder tree, as the index lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriveItem {
    pub path: String,
    pub kind: &'static str,
    pub size: Option<i64>,
    pub file_id: String,
    pub revision: Option<String>,
}

impl DriveItem {
    pub(crate) fn as_new(&self) -> NewRemoteItem<'_> {
        NewRemoteItem {
            path: &self.path,
            kind: self.kind,
            sha: "",
            size: self.size,
            file_id: Some(&self.file_id),
            revision: self.revision.as_deref(),
        }
    }
}

/// A file of the tree and the folder it is in: `dir` is the path of that
/// folder below the source root, safe segments each ending in `/` (empty at
/// the root).
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    pub file: DriveFile,
    pub dir: String,
}

/// The kind a listing gives `file` and the file name its path is made from.
/// A native Doc is read as Markdown, so its path ends in `.md`; every other
/// Google file keeps its name and is never read.
fn kind_and_name(file: &DriveFile) -> (&'static str, String) {
    match file.mime_type.as_str() {
        GOOGLE_DOC_MIME => {
            let name = if file.name.to_lowercase().ends_with(".md") {
                file.name.clone()
            } else {
                format!("{}.md", file.name)
            };
            (ITEM_KIND_GDOC, name)
        }
        SHEET_MIME => (ITEM_KIND_GSHEET, file.name.clone()),
        SLIDES_MIME => (ITEM_KIND_GSLIDES, file.name.clone()),
        FORM_MIME => (ITEM_KIND_GFORM, file.name.clone()),
        DRAWING_MIME => (ITEM_KIND_GDRAWING, file.name.clone()),
        SHORTCUT_MIME => (ITEM_KIND_GSHORTCUT, file.name.clone()),
        other if other.starts_with(GOOGLE_APPS_PREFIX) => ("binary", file.name.clone()),
        _ => (kind_from_name(&file.name).as_str(), file.name.clone()),
    }
}

/// Splits a file name into the part before its extension and the extension
/// with its dot (empty when there is none).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at)
            if at > 0
                && at + 1 < name.len()
                && name.len() - at <= 9
                && name[at + 1..].chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            name.split_at(at)
        }
        _ => (name, ""),
    }
}

/// `Plan.md` as the `n`th file of that name: `Plan (2).md` (the suffix goes
/// before the extension). `n` of 1 is the name itself.
fn with_suffix(name: &str, n: u32) -> String {
    if n <= 1 {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    format!("{stem} ({n}){ext}")
}

/// The safe path of the `n`th file called `name` in `dir`.
fn candidate(dir: &str, name: &str, n: u32) -> String {
    format!("{dir}{}", safe_segment(&with_suffix(name, n)))
}

/// Whether `path` (what the file had) is still the path of a file called
/// `name` in `dir`: the plain name, or `name (k)` for a `k` of 2 or more.
fn still_its_path(path: &str, dir: &str, name: &str) -> bool {
    let Some(last) = path.strip_prefix(dir) else {
        return false;
    };
    if last.contains('/') {
        return false;
    }
    if path == candidate(dir, name, 1) {
        return true;
    }
    // `... (k)` before the extension.
    let (stem, _) = split_ext(last);
    let Some(open) = stem.rfind(" (") else {
        return false;
    };
    let Some(number) = stem[open + 2..].strip_suffix(')') else {
        return false;
    };
    match number.parse::<u32>() {
        Ok(k) if k >= 2 => path == candidate(dir, name, k),
        _ => false,
    }
}

/// The path of each file of `listed`, in the order given.
///
/// A file that already had a path keeps it while that path is still its
/// name (or its name with the `(k)` it was given), so a path is stable:
/// across a restart, a re-list, and the deletion of the file that came
/// first. The rest are given the plain name, or `name (2)`, `name (3)`...,
/// in the order of their created time and then their id, skipping every path
/// in use. Paths are compared without regard to case, so two names that
/// differ only by case do not share one. `occupied` holds the (lowercase)
/// paths of files that are not in `listed` and keep theirs.
pub(crate) fn assign_paths(
    listed: &[Listed],
    existing: &HashMap<String, String>,
    occupied: &HashSet<String>,
) -> Vec<String> {
    let mut taken: HashSet<String> = occupied.clone();
    let mut paths: Vec<Option<String>> = vec![None; listed.len()];
    let names: Vec<String> = listed.iter().map(|l| kind_and_name(&l.file).1).collect();

    // First, the files that keep the path they had.
    for (i, l) in listed.iter().enumerate() {
        let Some(had) = existing.get(&l.file.id) else {
            continue;
        };
        if still_its_path(had, &l.dir, &names[i]) && taken.insert(had.to_lowercase()) {
            paths[i] = Some(had.clone());
        }
    }
    // Then the others, earliest created first.
    let mut rest: Vec<usize> = (0..listed.len()).filter(|i| paths[*i].is_none()).collect();
    rest.sort_by(|a, b| {
        let key = |i: &usize| {
            (
                listed[*i].file.created_time.clone().unwrap_or_default(),
                listed[*i].file.id.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    for i in rest {
        let mut n = 1;
        loop {
            let path = candidate(&listed[i].dir, &names[i], n);
            if taken.insert(path.to_lowercase()) {
                paths[i] = Some(path);
                break;
            }
            n += 1;
        }
    }
    paths.into_iter().map(|p| p.unwrap_or_default()).collect()
}

/// The items of `listed` at the paths `paths` (see [`assign_paths`]).
pub(crate) fn build_items(listed: &[Listed], paths: Vec<String>) -> Vec<DriveItem> {
    listed
        .iter()
        .zip(paths)
        .map(|(l, path)| {
            let (kind, _) = kind_and_name(&l.file);
            DriveItem {
                path,
                kind,
                size: l.file.size.map(|s| s as i64),
                file_id: l.file.id.clone(),
                revision: l.file.revision().map(str::to_string),
            }
        })
        .collect()
}

/// The folder-and-file paths already in use, lowercase, except those of the
/// files in `except` (by Drive file id).
pub(crate) fn occupied_paths(rows: &[RemoteItemRow], except: &HashSet<&str>) -> HashSet<String> {
    rows.iter()
        .filter(|r| !r.file_id.as_deref().is_some_and(|id| except.contains(id)))
        .map(|r| r.path.to_lowercase())
        .collect()
}

/// The path each file id has in `rows`.
pub(crate) fn paths_by_file_id(rows: &[RemoteItemRow]) -> HashMap<String, String> {
    rows.iter()
        .filter_map(|r| r.file_id.clone().map(|id| (id, r.path.clone())))
        .collect()
}

/// Every file below the folder `root`, metadata only: no content is read.
/// Folders are walked breadth first, each once (a cycle ends); a shortcut is
/// listed as itself and never followed; a trashed file is not listed. A file
/// with several parents is listed once, in the first of its `parents` that
/// is inside the tree (so the changes feed, which reads `parents` the same
/// way, agrees with it). Folders are not items.
///
/// `drive` is the Shared Drive `root` is in, `None` for a folder that is not
/// in one (see [`shared_drive_of`]). A My Drive folder is walked with the
/// plain listing calls, with no `supportsAllDrives` and no `driveId` (F5); a
/// folder of a Shared Drive with the wide ones, as it was listed when it was
/// added (Drive lists nothing of a Shared Drive to the plain call).
pub(crate) async fn list_tree(
    adapter: &dyn DriveAdapter,
    drive: Option<&str>,
    root: &str,
) -> Result<Tree, RemoteError> {
    let reach = match drive {
        Some(_) => Reach::Anywhere(drive),
        None => Reach::Plain,
    };
    walk_tree(adapter, reach, root, &mut Seen::default()).await
}

/// The Shared Drive the folder of a Drive source is in: the drive id kept
/// in its `branch` (a Drive source has no branch otherwise), `None` for a
/// folder of My Drive or one shared with the account from somebody's My
/// Drive, and for a whole-Drive source. Such a source is followed with the
/// wide calls (`supportsAllDrives`, `includeItemsFromAllDrives`, `driveId`).
pub(crate) fn shared_drive_of(source: &RemoteSourceRow) -> Option<&str> {
    if source.kind == DRIVE_KIND {
        source.branch.as_deref()
    } else {
        None
    }
}

/// Which listing calls a walk makes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Reach<'a> {
    /// My Drive, or a folder somebody shared from their My Drive: the plain
    /// `files.list` call.
    Plain,
    /// A folder that may be in a Shared Drive (`drive_id` is that drive) or
    /// shared with the account: `driveId` and `supportsAllDrives`.
    Anywhere(Option<&'a str>),
}

/// The folders and files the walks of one listing have met, so a folder or
/// file reachable from two roots is listed once, by the first walk that
/// reaches it.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    folders: HashSet<String>,
    files: HashSet<String>,
}

/// [`list_tree`] with the calls `reach` says and the folders and files
/// already in `seen` left to the walk that found them. Paths are below
/// `root`.
pub(crate) async fn walk_tree(
    adapter: &dyn DriveAdapter,
    reach: Reach<'_>,
    root: &str,
    seen: &mut Seen,
) -> Result<Tree, RemoteError> {
    // Folder id -> its path below the root (safe segments, each ending `/`).
    let mut dirs: HashMap<String, String> = HashMap::new();
    dirs.insert(root.to_string(), String::new());
    seen.folders.insert(root.to_string());
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(root.to_string());
    // Every file seen, in the order met, with the folder it was met in.
    let mut seen_files: Vec<(DriveFile, String)> = Vec::new();
    while let Some(folder) = queue.pop_front() {
        let dir = dirs.get(&folder).cloned().unwrap_or_default();
        let mut page_token: Option<String> = None;
        loop {
            let page = match reach {
                Reach::Plain => {
                    adapter
                        .list_children(&folder, page_token.as_deref())
                        .await?
                }
                Reach::Anywhere(drive) => {
                    adapter
                        .list_children_anywhere(&folder, drive, page_token.as_deref())
                        .await?
                }
            };
            for child in page.files {
                if child.trashed {
                    continue;
                }
                if child.is_folder() {
                    if seen.folders.insert(child.id.clone()) {
                        dirs.insert(
                            child.id.clone(),
                            format!("{dir}{}/", safe_segment(&child.name)),
                        );
                        queue.push_back(child.id);
                    }
                } else if seen.files.insert(child.id.clone()) {
                    seen_files.push((child, folder.clone()));
                }
            }
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
    }
    let files = seen_files
        .into_iter()
        .map(|(file, met_in)| {
            let home = file
                .parents
                .iter()
                .find(|p| dirs.contains_key(*p))
                .cloned()
                .unwrap_or(met_in);
            let dir = dirs.get(&home).cloned().unwrap_or_default();
            Listed { file, dir }
        })
        .collect();
    Ok(Tree {
        files,
        folders: dirs,
    })
}

/// What [`list_tree`] found.
pub(crate) struct Tree {
    pub files: Vec<Listed>,
    /// Every folder of the tree (the root too, as ""), by id: its path
    /// below the root, safe segments each ending in `/`.
    pub folders: HashMap<String, String>,
}

// ---------------------------------------------------------------------------
// The folder the person picked.
// ---------------------------------------------------------------------------

/// What `source add drive` was given as the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FolderSpec {
    /// A folder id (from an id or a URL).
    Id(String),
    /// A path below My Drive.
    Path(Vec<String>),
    /// One word: a folder id, or the name of a folder in My Drive.
    Bare(String),
}

fn is_id_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 256
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The folder id in a Drive URL, if it has one:
/// `https://drive.google.com/drive/folders/<id>` (with or without
/// `/u/<n>/` and a query) or `https://drive.google.com/open?id=<id>`.
fn id_from_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, tail) = rest.split_once('/').unwrap_or((rest, ""));
    if host != "drive.google.com" && host != "docs.google.com" {
        return None;
    }
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, q),
        None => (tail, ""),
    };
    let path = path.split('#').next().unwrap_or("");
    let query = query.split('#').next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').collect();
    if let Some(at) = segments.iter().position(|s| *s == "folders") {
        if let Some(id) = segments.get(at + 1).filter(|id| is_id_text(id)) {
            return Some((*id).to_string());
        }
    }
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, v)| *k == "id" && is_id_text(v))
        .map(|(_, v)| v.to_string())
}

/// The folder spec of `text`, or why it is refused. Touches no network.
pub(crate) fn parse_folder(text: &str) -> Result<FolderSpec, RegistryError> {
    let trimmed = text.trim();
    // `root` is Drive's own name for the root of My Drive.
    if trimmed.is_empty() || trimmed == "root" || trimmed.chars().all(|c| c == '/') {
        return Err(refused(
            "whole_drive",
            "that names the whole Drive: to add it, omit the folder",
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(refused(
            "invalid_folder",
            "the folder text has a control character in it",
        ));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return match id_from_url(trimmed) {
            Some(id) => Ok(FolderSpec::Id(id)),
            None => Err(refused(
                "invalid_folder",
                format!(
                    "\"{}\" is not the URL of a Drive folder (expected \
                     https://drive.google.com/drive/folders/<id>)",
                    printable(trimmed)
                ),
            )),
        };
    }
    if trimmed.contains('/') {
        let mut segments = Vec::new();
        for part in trimmed.trim_matches('/').split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(refused(
                    "invalid_folder",
                    format!(
                        "\"{}\" is not a folder path (an empty, \".\" or \"..\" part)",
                        printable(trimmed)
                    ),
                ));
            }
            segments.push(part.to_string());
        }
        return Ok(FolderSpec::Path(segments));
    }
    if trimmed == "." || trimmed == ".." {
        return Err(refused(
            "invalid_folder",
            "\".\" and \"..\" are not folders",
        ));
    }
    Ok(FolderSpec::Bare(trimmed.to_string()))
}

/// The two switches of a whole-Drive `source.add_drive`, on unless the
/// caller turned them off. `include_shared_drives: false` leaves out the
/// Shared Drives; `include_shared_with_me: false` leaves out what is shared
/// with the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveScope {
    pub include_shared_drives: bool,
    pub include_shared_with_me: bool,
}

impl Default for DriveScope {
    fn default() -> Self {
        DriveScope {
            include_shared_drives: true,
            include_shared_with_me: true,
        }
    }
}

/// The target of a whole-Drive source in `remote_sources.target` (no folder
/// id can look like it). Nothing may treat it as a folder id: no request
/// carries it.
pub const WHOLE_DRIVE_TARGET: &str = "@drive";

/// What `source.add_drive` answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DriveAddWire {
    pub name: String,
    pub kind: &'static str,
    /// The folder's id: what the source is tied to.
    pub folder: String,
    pub folder_name: String,
    /// Files in the listing.
    pub files: usize,
    pub status: String,
    pub index_done: usize,
    pub index_total: usize,
    /// The single-folder sources a whole-Drive add took in as promoted
    /// children (PR-12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopted: Option<Vec<crate::remote::adopt::AdoptedWire>>,
    /// The single sources in scope that stayed standalone, each with why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_adopted: Option<Vec<crate::remote::adopt::NotAdoptedWire>>,
    /// What the promote did, when the add was a covered one (PR-12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promoted: Option<crate::rpc::backend::RemotePromoteWire>,
}

/// The refusal for an adapter error met while checking the credential, the
/// folder or the listing. None of the messages holds a token.
pub(crate) fn refuse_drive(e: RemoteError) -> RegistryError {
    match e {
        RemoteError::AuthRejected => refused(
            "auth_required",
            "Google rejected the token (it may be revoked or expired): run `tephractl auth google` \
             and try again",
        ),
        RemoteError::PermissionDenied => refused(
            "permission_denied",
            "the token is not allowed to read that folder",
        ),
        RemoteError::NotFound => refused(
            "not_found",
            "no such folder in your Drive, in a Shared Drive you are in, or shared with you",
        ),
        RemoteError::InvalidInput(_) => refused("invalid_folder", "that is not a Drive folder id"),
        RemoteError::RateLimited { retry_at } => {
            let secs = retry_at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            refused(
                "rate_limited",
                format!(
                    "Google Drive is rate limiting this token: try again after {}",
                    hhmm_utc(secs)
                ),
            )
        }
        other => RegistryError::Remote(crate::remote_github::RemoteAddError::Failed(format!(
            "could not reach Google Drive: {other}"
        ))),
    }
}

/// A file by id. A file of a Shared Drive is not found without
/// `supportsAllDrives`, so a not-found answer to the plain read is asked
/// again the wide way: a My Drive folder costs the one plain request, as it
/// always did (F5).
pub(crate) async fn get_folder(
    adapter: &dyn DriveAdapter,
    id: &str,
) -> Result<DriveFile, RemoteError> {
    match adapter.get_file(id).await {
        Err(RemoteError::NotFound) => adapter.get_file_anywhere(id).await,
        other => other,
    }
}

/// The folder `spec` names, checked: a folder (not a file) in My Drive, in a
/// Shared Drive or shared with the account, that is not in the trash and is
/// not My Drive's own root.
async fn resolve_folder(
    adapter: &dyn DriveAdapter,
    spec: &FolderSpec,
) -> Result<DriveFile, RegistryError> {
    let file = match spec {
        FolderSpec::Id(id) => get_folder(adapter, id).await.map_err(refuse_drive)?,
        FolderSpec::Bare(word) => {
            // As before: the word as a My Drive id (the plain request), then
            // as a folder name. Only a word that is neither is asked once
            // more the wide way, for a folder of a Shared Drive: a My Drive
            // folder never costs that request (F5).
            let by_id = if is_id_text(word) {
                match adapter.get_file(word).await {
                    Ok(file) => Some(file),
                    Err(RemoteError::NotFound | RemoteError::InvalidInput(_)) => None,
                    Err(e) => return Err(refuse_drive(e)),
                }
            } else {
                None
            };
            match by_id {
                Some(file) => file,
                None => match walk_path(adapter, std::slice::from_ref(word)).await {
                    Ok(file) => file,
                    Err(RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                        reason: "not_found",
                        message,
                    })) if is_id_text(word) => match adapter.get_file_anywhere(word).await {
                        Ok(file) => file,
                        Err(RemoteError::NotFound | RemoteError::InvalidInput(_)) => {
                            return Err(refused("not_found", message))
                        }
                        Err(e) => return Err(refuse_drive(e)),
                    },
                    Err(e) => return Err(e),
                },
            }
        }
        FolderSpec::Path(segments) => walk_path(adapter, segments).await?,
    };
    if !file.is_folder() {
        return Err(refused(
            "not_a_folder",
            format!("\"{}\" is a file, not a folder", printable(&file.name)),
        ));
    }
    if file.trashed {
        return Err(refused(
            "not_found",
            format!("the folder \"{}\" is in the trash", printable(&file.name)),
        ));
    }
    // Drive tells a person only the parents they can see, so a folder that
    // has none is the root of My Drive OR a folder somebody shared from their
    // own My Drive. The root of a Shared Drive has none either (it has a
    // `driveId`) and is a folder that can be added. Only the root of My
    // Drive is the whole Drive, and it is told apart by its id.
    if file.parents.is_empty() && file.drive_id.is_none() {
        let root = adapter.get_file("root").await.map_err(refuse_drive)?;
        if root.id == file.id {
            return Err(refused(
                "whole_drive",
                "that is the root of My Drive: to add the whole Drive, omit the folder",
            ));
        }
    }
    Ok(file)
}

/// The folder at `segments` below My Drive. A name that two folders share is
/// refused, so the source is never one the person did not mean.
pub(crate) async fn walk_path(
    adapter: &dyn DriveAdapter,
    segments: &[String],
) -> Result<DriveFile, RegistryError> {
    let mut parent = "root".to_string();
    let mut found: Option<DriveFile> = None;
    for segment in segments {
        let mut matches: Vec<DriveFile> = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let page = adapter
                .list_children(&parent, page_token.as_deref())
                .await
                .map_err(refuse_drive)?;
            matches.extend(
                page.files
                    .into_iter()
                    .filter(|f| f.is_folder() && !f.trashed && f.name == *segment),
            );
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
        match matches.len() {
            0 => {
                return Err(refused(
                    "not_found",
                    format!(
                        "no folder named \"{}\" in {}",
                        printable(segment),
                        if found.is_none() {
                            "My Drive".to_string()
                        } else {
                            format!("\"{}\"", printable(&parent))
                        }
                    ),
                ))
            }
            1 => {
                let folder = matches.remove(0);
                parent = folder.id.clone();
                found = Some(folder);
            }
            _ => {
                return Err(refused(
                    "ambiguous_folder",
                    format!(
                        "more than one folder is named \"{}\": give its id or URL instead",
                        printable(segment)
                    ),
                ))
            }
        }
    }
    found.ok_or_else(|| {
        refused(
            "whole_drive",
            "that names the whole Drive: to add it, omit the folder",
        )
    })
}

impl SourceRegistry {
    /// Takes away the half-added source of a Drive add that is refused
    /// after its feed position was stored (see [`SourceRegistry::register_drive`]).
    /// Nothing was announced for it. A failure here is logged: start-up
    /// lists such a source again from scratch.
    fn abandon_drive_source(&self, name: &str) {
        let cache = self.cache.lock().unwrap();
        if let Err(e) = retry_cache_on_busy(&self.gate, || cache.abandon_remote_source(name)) {
            tracing::warn!(source = %name, error = %e, "could not take away a refused Drive source");
        }
    }

    /// `source.add_drive`: registers ONE picked folder and takes its listing
    /// (see the module doc), or with `folder_text` left out (`None`) the whole
    /// Drive ([`SourceRegistry::register_whole_drive`]; `scope` holds its two
    /// switches). A switch turned off belongs to the whole-Drive form only;
    /// [`crate::rpc::dispatch`] refuses it with a folder before this is
    /// reached. Blocking: call it from a blocking thread.
    pub fn register_drive(
        &self,
        name: &str,
        folder_text: Option<&str>,
        scope: DriveScope,
    ) -> Result<DriveAddWire, RegistryError> {
        // 1. What needs no network.
        check_source_name(name).map_err(|why| {
            refused(
                "invalid_name",
                format!("\"{}\" is not a usable source name: {why}", printable(name)),
            )
        })?;
        let Some(folder_text) = folder_text else {
            return self.register_whole_drive(name, scope);
        };
        let spec = parse_folder(folder_text)?;
        self.ensure_name_free(name)?;
        // PR-12: a folder a whole-Drive source holds is promoted out of it
        // under this name; with none stored this is a no-op.
        if let Some(done) = self.covered_drive_add(name, &spec)? {
            return Ok(done);
        }
        let Some(hub) = self.remote.get().cloned() else {
            return Err(refused(
                "auth_required",
                "this daemon has no credential store, so no Drive source can be added",
            ));
        };
        match credential_state(&*hub.store, Provider::Google) {
            CredentialState::SignedIn => {}
            CredentialState::SignedOut => {
                return Err(refused(
                    "auth_required",
                    "no Google sign-in is stored: run `tephractl auth google` first",
                ))
            }
            CredentialState::AuthRequired(reason) => {
                return Err(refused(
                    "auth_required",
                    format!("the Google sign-in cannot be read: {reason}"),
                ))
            }
        }

        // 2. Who the token is, the folder, then the start token.
        let adapter = hub.drive.clone();
        let (user, folder, token) = self.runtime.block_on(async {
            let user = adapter.whoami().await.map_err(refuse_drive)?;
            let folder = resolve_folder(&*adapter, &spec).await?;
            // A folder of a Shared Drive is followed in the feed that
            // covers the Shared Drives; any other folder in the plain one.
            let token = if folder.drive_id.is_some() {
                adapter.start_page_token_anywhere().await
            } else {
                adapter.start_page_token().await
            }
            .map_err(refuse_drive)?;
            Ok::<_, RegistryError>((user, folder, token))
        })?;
        // Who the token is, kept with the source (as a whole-Drive source
        // keeps it) so a whole-Drive source added later adopts it only for
        // the same Google account (F9).
        let account = user.permission_id.or(user.email_address);

        // 3. The start token is STORED before the first listing page is
        // asked for: what changes while the tree is listed and indexed is
        // in the feed from this token on, even if the daemon stops
        // part-way. The source exists from here (`syncing`, listing the
        // folder); a refusal below takes it away again, so a refused add
        // still leaves nothing behind and announces nothing.
        let now = now_secs(&*hub.clock);
        let cursor = encode_cursor(&token, None);
        {
            let cache = self.cache.lock().unwrap();
            let new = NewRemoteSource {
                name,
                kind: DRIVE_KIND,
                target: &folder.id,
                // The Shared Drive the folder is in (see `shared_drive_of`).
                branch: folder.drive_id.as_deref(),
                cursor: &cursor,
                now,
            };
            retry_cache_on_busy(&self.gate, || {
                cache.begin_remote_source_for(&new, account.as_deref())
            })?;
        }
        let reach = match folder.drive_id.as_deref() {
            Some(drive) => Reach::Anywhere(Some(drive)),
            None => Reach::Plain,
        };
        let listed = self
            .runtime
            .block_on(walk_tree(
                &*adapter,
                reach,
                &folder.id,
                &mut Seen::default(),
            ))
            .map_err(refuse_drive);
        let tree = match listed {
            Ok(tree) => tree.files,
            Err(refusal) => {
                self.abandon_drive_source(name);
                return Err(refusal);
            }
        };

        // 4. The listing, as rows.
        let paths = assign_paths(&tree, &HashMap::new(), &HashSet::new());
        let listed = build_items(&tree, paths);
        drop(tree);
        let items: Vec<NewRemoteItem<'_>> = listed.iter().map(DriveItem::as_new).collect();
        let files = items.len();
        {
            let cache = self.cache.lock().unwrap();
            let filled = retry_cache_on_busy(&self.gate, || {
                cache.fill_remote_source(name, &items, MAX_INDEXED_BYTES)
            });
            if let Err(e) = filled {
                drop(cache);
                self.abandon_drive_source(name);
                return Err(e.into());
            }
        }
        tracing::info!(source = %name, files, "drive source added");

        // 5. Tell the clients, then read the text in the background.
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Added, name)]);
        self.spawn_remote_index(name);
        self.spawn_remote_poll(name);
        let progress = {
            let cache = self.cache.lock().unwrap();
            cache.remote_index_progress(name, MAX_INDEXED_BYTES)?
        };
        Ok(DriveAddWire {
            name: name.to_string(),
            kind: DRIVE_KIND,
            folder: folder.id,
            folder_name: folder.name,
            files,
            status: STATUS_INDEXING.to_string(),
            index_done: progress.done,
            index_total: progress.total,
            adopted: None,
            not_adopted: None,
            promoted: None,
        })
    }
}

// ---------------------------------------------------------------------------
// The whole Drive.
// ---------------------------------------------------------------------------

/// The paths of the three roots of a whole-Drive source. Every item is under
/// exactly one of them, whatever the switches.
pub(crate) const MY_DRIVE_PREFIX: &str = "My Drive/";
pub(crate) const SHARED_DRIVES_PREFIX: &str = "Shared Drives/";
pub(crate) const SHARED_WITH_ME_PREFIX: &str = "Shared with me/";

/// One entry of a root whose names must not clash: a Shared Drive of
/// `Shared Drives/`, or a folder or file of `Shared with me/`.
#[derive(Debug, Clone)]
pub(crate) struct TopEntry {
    pub id: String,
    /// The name its path is made from (for a file, [`kind_and_name`]).
    pub name: String,
    /// RFC 3339; empty when unknown.
    pub created: String,
    /// A folder or a Shared Drive: a `(2)` goes after the whole name. A file
    /// takes it before its extension, like `Plan (2).md`.
    pub folder: bool,
}

/// The one safe path segment of each of `entries`, in the order given.
/// Names are compared without regard to case. The later of two that clash
/// (by created time, then id) gets ` (2)`, then ` (3)`..., skipping every
/// segment in use (E7): `Shared Drives/Team (2)/`.
#[cfg(test)]
pub(crate) fn top_segments(entries: &[TopEntry]) -> Vec<String> {
    top_segments_keeping(entries, &HashMap::new())
}

/// Whether `segment` is a segment `entry` could have had: its plain name or
/// `name (k)` for a `k` of 2 or more.
fn names_segment(entry: &TopEntry, segment: &str) -> bool {
    (1..=99).any(|n| {
        let name = if entry.folder {
            if n <= 1 {
                entry.name.clone()
            } else {
                format!("{} ({n})", entry.name)
            }
        } else {
            with_suffix(&entry.name, n)
        };
        safe_segment(&name).to_lowercase() == segment.to_lowercase()
    })
}

/// Whether `segment` is a segment the folder called `name` could have.
pub(crate) fn top_segment_names(name: &str, segment: &str, folder: bool) -> bool {
    names_segment(
        &TopEntry {
            id: String::new(),
            name: name.to_string(),
            created: String::new(),
            folder,
        },
        segment,
    )
}

/// [`top_segments`] where an entry that already had a segment (`keep`, by
/// id) keeps it while that is still a segment of its name and nobody else
/// holds it: a `name (2)` stays when the earlier `name` is gone (E7).
pub(crate) fn top_segments_keeping(
    entries: &[TopEntry],
    keep: &HashMap<String, String>,
) -> Vec<String> {
    let mut taken: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = vec![String::new(); entries.len()];
    // First, the entries that keep what they had.
    let mut keepers: Vec<usize> = (0..entries.len())
        .filter(|i| {
            keep.get(&entries[*i].id)
                .is_some_and(|s| names_segment(&entries[*i], s))
        })
        .collect();
    keepers.sort_by(|a, b| {
        let key = |i: &usize| (entries[*i].created.clone(), entries[*i].id.clone());
        key(a).cmp(&key(b))
    });
    for i in keepers {
        let had = &keep[&entries[i].id];
        if taken.insert(had.to_lowercase()) {
            out[i] = had.clone();
        }
    }
    let mut order: Vec<usize> = (0..entries.len()).filter(|i| out[*i].is_empty()).collect();
    order.sort_by(|a, b| {
        let key = |i: &usize| (entries[*i].created.clone(), entries[*i].id.clone());
        key(a).cmp(&key(b))
    });
    for i in order {
        let entry = &entries[i];
        let mut n = 1;
        loop {
            let name = if entry.folder {
                if n <= 1 {
                    entry.name.clone()
                } else {
                    format!("{} ({n})", entry.name)
                }
            } else {
                with_suffix(&entry.name, n)
            };
            let segment = safe_segment(&name);
            if taken.insert(segment.to_lowercase()) {
                out[i] = segment;
                break;
            }
            n += 1;
        }
    }
    out
}

/// One of the roots a whole-Drive source is listed, and re-listed, by.
/// The order is the order of precedence: a file reachable from two roots is
/// in the first (E13).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum RootKey {
    /// `My Drive/`.
    My,
    /// `Shared Drives/<drive>/`, by the Shared Drive's id.
    Drive(String),
    /// `Shared with me/`: every top item of it is one root.
    Shared,
}

/// What the three roots of a whole Drive hold.
#[derive(Debug, Default)]
pub(crate) struct WholeListing {
    /// Every file, once, with the folder it is in (`dir` starts with one of
    /// the three prefixes).
    pub files: Vec<Listed>,
    /// The path of a file that is itself an entry of `Shared with me/`: its
    /// name was made unique among that root's entries, not among a folder's.
    pub fixed: HashMap<String, String>,
    /// Every folder of each root listed, by id: its path from the source's
    /// root (starting with the root's prefix).
    pub folders: BTreeMap<RootKey, HashMap<String, String>>,
    /// The segment of each Shared Drive of `Shared Drives/`, by drive id.
    pub drives: HashMap<String, String>,
    /// The segment of each top item of `Shared with me/`, by id.
    pub tops: HashMap<String, String>,
}

/// One root, listed.
#[derive(Debug, Default)]
pub(crate) struct RootListing {
    pub files: Vec<Listed>,
    pub folders: HashMap<String, String>,
    pub fixed: HashMap<String, String>,
    /// The segment of each top item (`Shared with me/` only).
    pub tops: HashMap<String, String>,
}

/// `created` of a file, as the sort key of its place in a root.
fn created_of(file: &DriveFile) -> String {
    file.created_time.clone().unwrap_or_default()
}

/// Puts `prefix` before the folder path of each file of `tree`.
fn under(prefix: &str, tree: Tree) -> impl Iterator<Item = Listed> + '_ {
    tree.files.into_iter().map(move |l| Listed {
        dir: format!("{prefix}{}", l.dir),
        file: l.file,
    })
}

/// A tree's folders with the root's prefix before each path.
fn prefixed(prefix: &str, folders: &HashMap<String, String>) -> HashMap<String, String> {
    folders
        .iter()
        .map(|(id, dir)| (id.clone(), format!("{prefix}{dir}")))
        .collect()
}

impl Seen {
    /// Files and folders that a root of a higher precedence already holds:
    /// a walk leaves them to it.
    pub(crate) fn claim(
        &mut self,
        files: impl IntoIterator<Item = String>,
        folders: impl IntoIterator<Item = String>,
    ) {
        self.files.extend(files);
        self.folders.extend(folders);
    }
}

/// The path prefix of the Shared Drive whose segment is `segment`.
pub(crate) fn shared_drive_prefix(segment: &str) -> String {
    format!("{SHARED_DRIVES_PREFIX}{segment}/")
}

/// `My Drive/`, listed: the plain calls, no `supportsAllDrives` (F5).
pub(crate) async fn list_my_drive(
    adapter: &dyn DriveAdapter,
    seen: &mut Seen,
) -> Result<RootListing, RemoteError> {
    let tree = walk_tree(adapter, Reach::Plain, "root", seen).await?;
    let folders = prefixed(MY_DRIVE_PREFIX, &tree.folders);
    Ok(RootListing {
        files: under(MY_DRIVE_PREFIX, tree).collect(),
        folders,
        ..RootListing::default()
    })
}

/// Every Shared Drive of the account, every page, the earlier created first.
pub(crate) async fn list_shared_drive_list(
    adapter: &dyn DriveAdapter,
) -> Result<Vec<SharedDrive>, RemoteError> {
    let mut drives = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let mut page_token: Option<String> = None;
    loop {
        let page = adapter.list_shared_drives(page_token.as_deref()).await?;
        drives.extend(page.drives.into_iter().filter(|d| ids.insert(d.id.clone())));
        match page.next_page_token {
            Some(next) => page_token = Some(next),
            None => break,
        }
    }
    drives.sort_by(|a, b| {
        (a.created_time.clone().unwrap_or_default(), a.id.clone())
            .cmp(&(b.created_time.clone().unwrap_or_default(), b.id.clone()))
    });
    Ok(drives)
}

/// The segment of each of `drives` under `Shared Drives/`, in order (a
/// drive that had one in `keep`, by id, keeps it).
pub(crate) fn shared_drive_segments(
    drives: &[SharedDrive],
    keep: &HashMap<String, String>,
) -> Vec<String> {
    let entries: Vec<TopEntry> = drives
        .iter()
        .map(|d| TopEntry {
            id: d.id.clone(),
            name: d.name.clone(),
            created: d.created_time.clone().unwrap_or_default(),
            folder: true,
        })
        .collect();
    top_segments_keeping(&entries, keep)
}

/// One Shared Drive, listed under `Shared Drives/<segment>/`: the wide calls.
pub(crate) async fn list_one_shared_drive(
    adapter: &dyn DriveAdapter,
    drive_id: &str,
    segment: &str,
    seen: &mut Seen,
) -> Result<RootListing, RemoteError> {
    let prefix = shared_drive_prefix(segment);
    let tree = walk_tree(adapter, Reach::Anywhere(Some(drive_id)), drive_id, seen).await?;
    let folders = prefixed(&prefix, &tree.folders);
    Ok(RootListing {
        files: under(&prefix, tree).collect(),
        folders,
        ..RootListing::default()
    })
}

/// `Shared with me/`, listed: every top item of it, every page. Folders are
/// walked first, each unless another root already has it, so a file shared
/// both directly and through its folder is under the folder; then the files
/// no walk reached. A top item that had a segment keeps it: from `keep` (what
/// this run remembers, by id) or else from `stored` (what the index's rows
/// say: a file that is itself a top item by its own id, a folder by the
/// segment most of its files are under).
pub(crate) async fn list_shared_with_me_root(
    adapter: &dyn DriveAdapter,
    seen: &mut Seen,
    keep: &HashMap<String, String>,
    stored: &StoredSegments,
) -> Result<RootListing, RemoteError> {
    let mut listing = RootListing::default();
    let mut tops: Vec<DriveFile> = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let mut page_token: Option<String> = None;
    loop {
        let page = adapter.list_shared_with_me(page_token.as_deref()).await?;
        tops.extend(
            page.files
                .into_iter()
                .filter(|f| !f.trashed && ids.insert(f.id.clone())),
        );
        match page.next_page_token {
            Some(next) => page_token = Some(next),
            None => break,
        }
    }
    tops.sort_by(|a, b| (created_of(a), &a.id).cmp(&(created_of(b), &b.id)));
    let mut folders: Vec<(DriveFile, Tree)> = Vec::new();
    for top in tops.iter().filter(|t| t.is_folder()) {
        if seen.folders.contains(&top.id) {
            continue;
        }
        let reach = Reach::Anywhere(top.drive_id.as_deref());
        let tree = walk_tree(adapter, reach, &top.id, seen).await?;
        folders.push((top.clone(), tree));
    }
    let mut single: Vec<DriveFile> = Vec::new();
    for top in tops.iter().filter(|t| !t.is_folder()) {
        if seen.files.insert(top.id.clone()) {
            single.push(top.clone());
        }
    }
    let entries: Vec<TopEntry> = folders
        .iter()
        .map(|(f, _)| TopEntry {
            id: f.id.clone(),
            name: f.name.clone(),
            created: created_of(f),
            folder: true,
        })
        .chain(single.iter().map(|f| TopEntry {
            id: f.id.clone(),
            name: kind_and_name(f).1,
            created: created_of(f),
            folder: false,
        }))
        .collect();
    let mut kept: HashMap<String, String> = HashMap::new();
    for (top, tree) in &folders {
        if let Some(segment) = stored.folder_segment(tree.files.iter().map(|l| l.file.id.as_str()))
        {
            kept.insert(top.id.clone(), segment);
        }
    }
    for file in &single {
        if let Some(segment) = stored.single.get(&file.id) {
            kept.insert(file.id.clone(), segment.clone());
        }
    }
    kept.extend(keep.iter().map(|(id, s)| (id.clone(), s.clone())));
    let segments = top_segments_keeping(&entries, &kept);
    let mut segments_iter = segments.into_iter();
    for (top, tree) in folders {
        let segment = segments_iter.next().unwrap_or_default();
        let prefix = format!("{SHARED_WITH_ME_PREFIX}{segment}/");
        listing.folders.extend(prefixed(&prefix, &tree.folders));
        listing.tops.insert(top.id.clone(), segment);
        listing.files.extend(under(&prefix, tree));
    }
    for file in single {
        let segment = segments_iter.next().unwrap_or_default();
        listing.tops.insert(file.id.clone(), segment.clone());
        listing
            .fixed
            .insert(file.id.clone(), format!("{SHARED_WITH_ME_PREFIX}{segment}"));
        listing.files.push(Listed {
            file,
            dir: SHARED_WITH_ME_PREFIX.to_string(),
        });
    }
    Ok(listing)
}

/// Lists the whole Drive of the account, metadata only: My Drive, then (if
/// `scope` has it) every Shared Drive, then (if `scope` has it) what is shared
/// with the account. A file reachable by several paths is listed once, in the
/// first root that reaches it, in that order (E13). A request is sent for a
/// root only when its switch is on.
///
/// `remembered` is what an earlier listing of this source decided (the
/// segment each Shared Drive and each top item of `Shared with me/` has), so
/// a `name (2)` stays `name (2)` when the earlier `name` is gone (E7, E13):
/// [`Remembered::none`] for a source listed for the first time.
pub(crate) async fn list_whole(
    adapter: &dyn DriveAdapter,
    scope: DriveScope,
    remembered: &Remembered,
) -> Result<WholeListing, RemoteError> {
    let mut seen = Seen::default();
    let mut listing = WholeListing::default();

    // 1. My Drive.
    let mine = list_my_drive(adapter, &mut seen).await?;
    listing.files.extend(mine.files);
    listing.folders.insert(RootKey::My, mine.folders);

    // 2. Shared Drives, every page, the earlier created first.
    if scope.include_shared_drives {
        let drives = list_shared_drive_list(adapter).await?;
        let keep = remembered_drive_segments(adapter, &drives, remembered).await?;
        let segments = shared_drive_segments(&drives, &keep);
        for (drive, segment) in drives.iter().zip(segments) {
            let one = list_one_shared_drive(adapter, &drive.id, &segment, &mut seen).await?;
            listing.files.extend(one.files);
            listing
                .folders
                .insert(RootKey::Drive(drive.id.clone()), one.folders);
            listing.drives.insert(drive.id.clone(), segment);
        }
    }

    // 3. Shared with me, every page.
    if scope.include_shared_with_me {
        let shared =
            list_shared_with_me_root(adapter, &mut seen, &remembered.tops, &remembered.stored)
                .await?;
        listing.files.extend(shared.files);
        listing.fixed = shared.fixed;
        listing.tops = shared.tops;
        listing.folders.insert(RootKey::Shared, shared.folders);
    }
    Ok(listing)
}

/// The path of each file of `listing`, in order: a file that is an entry of
/// `Shared with me/` has the path its root gave it; every other file gets
/// [`assign_paths`]'s (the same rule as a folder of My Drive: the later of two
/// names that clash in one folder gets `(2)`).
pub(crate) fn assign_whole_paths(listing: &WholeListing) -> Vec<String> {
    let occupied: HashSet<String> = listing.fixed.values().map(|p| p.to_lowercase()).collect();
    let rest: Vec<Listed> = listing
        .files
        .iter()
        .filter(|l| !listing.fixed.contains_key(&l.file.id))
        .cloned()
        .collect();
    let mut assigned = assign_paths(&rest, &HashMap::new(), &occupied).into_iter();
    listing
        .files
        .iter()
        .map(|l| match listing.fixed.get(&l.file.id) {
            Some(path) => path.clone(),
            None => assigned.next().unwrap_or_default(),
        })
        .collect()
}

/// The segments the index's own rows say top items have, for a run that
/// remembers nothing (after a restart, or a lost cursor in a new run).
#[derive(Debug, Clone, Default)]
pub(crate) struct StoredSegments {
    /// Every file under `Shared Drives/<segment>/`: its id, and the segment.
    pub drives: Vec<(String, String)>,
    /// A file that is itself a top item of `Shared with me/` (a path of
    /// that prefix and a name only), by its id.
    pub single: HashMap<String, String>,
    /// A file inside a folder of `Shared with me/`, by its id, with the
    /// segment of that folder.
    pub nested: HashMap<String, String>,
}

impl StoredSegments {
    /// Reads the index's rows (file id and path).
    pub(crate) fn from_rows<'a>(
        rows: impl IntoIterator<Item = (Option<&'a str>, &'a str)>,
    ) -> Self {
        let mut out = StoredSegments::default();
        for (file_id, path) in rows {
            let Some(id) = file_id else { continue };
            if let Some(rest) = path.strip_prefix(SHARED_DRIVES_PREFIX) {
                if let Some((segment, _)) = rest.split_once('/') {
                    out.drives.push((id.to_string(), segment.to_string()));
                }
            } else if let Some(rest) = path.strip_prefix(SHARED_WITH_ME_PREFIX) {
                match rest.split_once('/') {
                    Some((segment, _)) => {
                        out.nested.insert(id.to_string(), segment.to_string());
                    }
                    None if !rest.is_empty() => {
                        out.single.insert(id.to_string(), rest.to_string());
                    }
                    None => {}
                }
            }
        }
        out
    }

    /// The segment most of `ids` are stored under, when any is stored.
    fn folder_segment<'a>(&self, ids: impl Iterator<Item = &'a str>) -> Option<String> {
        let mut votes: BTreeMap<&str, usize> = BTreeMap::new();
        for id in ids {
            if let Some(segment) = self.nested.get(id) {
                *votes.entry(segment.as_str()).or_default() += 1;
            }
        }
        votes
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(segment, _)| segment.to_string())
    }
}

/// What a listing of a whole-Drive source is told about the earlier ones.
#[derive(Debug, Clone, Default)]
pub(crate) struct Remembered {
    /// The segment of each Shared Drive, by id, as this run last had it;
    /// `None` when this run has none (the rows are asked then).
    pub drives: Option<HashMap<String, String>>,
    /// The segment of each top item of `Shared with me/`, by id, as this run
    /// last had it.
    pub tops: HashMap<String, String>,
    /// What the index's rows say, for what this run does not remember.
    pub stored: StoredSegments,
}

impl Remembered {
    /// A source that was never listed.
    pub(crate) fn none() -> Self {
        Remembered::default()
    }

    /// What the poller's memory and the index's rows say.
    pub(crate) fn of(mem: &WholeMemory, stored: StoredSegments) -> Self {
        Remembered {
            drives: mem.drives.clone(),
            tops: mem.tops.clone(),
            stored,
        }
    }
}

/// How many files under one segment are asked about the Shared Drive they
/// are in, before the segment is taken as belonging to no drive that is still
/// there.
const DRIVE_PROBES: usize = 5;

/// The segment each of `drives` already has, by drive id: what this run
/// remembers or, when it has nothing, what the rows say. A row has no drive
/// id, so the files under each stored segment are asked which Shared Drive
/// they are in (plain GETs): the drive that answers keeps that segment, and a
/// segment whose files no live drive holds is nobody's (E7, E13).
pub(crate) async fn remembered_drive_segments(
    adapter: &dyn DriveAdapter,
    drives: &[SharedDrive],
    remembered: &Remembered,
) -> Result<HashMap<String, String>, RemoteError> {
    if let Some(had) = &remembered.drives {
        return Ok(had.clone());
    }
    let mut by_segment: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (id, segment) in &remembered.stored.drives {
        by_segment.entry(segment.clone()).or_default().push(id);
    }
    let live: HashSet<&str> = drives.iter().map(|d| d.id.as_str()).collect();
    let mut keep: HashMap<String, String> = HashMap::new();
    for (segment, ids) in by_segment {
        for id in ids.into_iter().take(DRIVE_PROBES) {
            let file = match adapter.get_file_anywhere(id).await {
                Ok(file) => file,
                Err(RemoteError::NotFound | RemoteError::PermissionDenied) => continue,
                Err(e) => return Err(e),
            };
            if let Some(drive) = file.drive_id.filter(|d| live.contains(d.as_str())) {
                keep.entry(drive).or_insert(segment);
            }
            break;
        }
    }
    Ok(keep)
}

/// How long the list of Shared Drives is trusted before it is read again, by
/// the hub's clock (E12).
pub(crate) const SHARED_DRIVES_RELIST: Duration = Duration::from_secs(10 * 60);

/// What the poller of a whole-Drive source remembers between polls. None of
/// it is stored: a restart starts it empty, and the poller then lists each
/// root once, the first time a folder change could concern it. The segments
/// (`drives`, `tops`) are read back from the index's rows when this has none
/// ([`Remembered`]), so a `name (2)` outlives a restart.
#[derive(Debug, Clone, Default)]
pub(crate) struct WholeMemory {
    /// The folders of each root as the last listing in this run saw them
    /// (id to path from the source root). A root with no entry has not been
    /// listed since the start.
    pub folders: BTreeMap<RootKey, HashMap<String, String>>,
    /// The Shared Drives the last list had, with the segment of each; `None`
    /// until one has been read in this run.
    pub drives: Option<HashMap<String, String>>,
    /// The segment of each top item of `Shared with me/`.
    pub tops: HashMap<String, String>,
    /// When the list of Shared Drives was last read, by the hub's clock.
    pub checked: Option<std::time::SystemTime>,
}

impl WholeMemory {
    /// What the listing that just made the source tells the poller.
    pub(crate) fn from_listing(
        listing: &WholeListing,
        scope: DriveScope,
        now: std::time::SystemTime,
    ) -> Self {
        WholeMemory {
            folders: listing.folders.clone(),
            drives: Some(if scope.include_shared_drives {
                listing.drives.clone()
            } else {
                HashMap::new()
            }),
            tops: listing.tops.clone(),
            checked: Some(now),
        }
    }
}

impl SourceRegistry {
    /// `source.add_drive` with no `folder`: the whole Drive as ONE source,
    /// target [`WHOLE_DRIVE_TARGET`]. Its roots are `My Drive/`, every Shared
    /// Drive under `Shared Drives/<drive>/` (unless `scope` turns them off)
    /// and everything shared with the account under `Shared with me/`
    /// (likewise). Metadata only: no content is read and nothing is written
    /// under `remote/<name>/`.
    ///
    /// The order is the folder add's: the name checks, then the credential
    /// (nothing is sent before these pass), who the token is, the changes
    /// start token (for a feed that covers the Shared Drives), the source
    /// with its options row (the two switches and the Google user id) and
    /// that token, and only then the listing. A refusal at any point
    /// leaves no source, no item, no options row and no event.
    ///
    /// Once the listing is stored the background index and the poller of the
    /// whole Drive are started (`spawn_remote_index`, `spawn_remote_poll`):
    /// the answer is `indexing`, and the text is read after it.
    fn register_whole_drive(
        &self,
        name: &str,
        scope: DriveScope,
    ) -> Result<DriveAddWire, RegistryError> {
        self.ensure_name_free(name)?;
        let Some(hub) = self.remote.get().cloned() else {
            return Err(refused(
                "auth_required",
                "this daemon has no credential store, so no Drive source can be added",
            ));
        };
        match credential_state(&*hub.store, Provider::Google) {
            CredentialState::SignedIn => {}
            CredentialState::SignedOut => {
                return Err(refused(
                    "auth_required",
                    "no Google sign-in is stored: run `tephractl auth google` first",
                ))
            }
            CredentialState::AuthRequired(reason) => {
                return Err(refused(
                    "auth_required",
                    format!("the Google sign-in cannot be read: {reason}"),
                ))
            }
        }

        let adapter = hub.drive.clone();
        let user = self
            .runtime
            .block_on(async { adapter.whoami().await.map_err(refuse_drive) })?;
        // E5 (PR-12), early: a second whole-Drive source for the account is
        // refused before the start token is asked for (the check is made
        // again under the cache lock below, for two adds racing).
        if let Some(account) = user
            .permission_id
            .as_deref()
            .or(user.email_address.as_deref())
        {
            let existing = {
                let cache = self.cache.lock().unwrap();
                cache.whole_account_source_for(DRIVE_KIND, WHOLE_DRIVE_TARGET, account)?
            };
            if let Some(existing) = existing {
                return Err(crate::remote::adopt::drive_already_covered(
                    account, &existing,
                ));
            }
        }
        let token = self.runtime.block_on(async {
            adapter
                .start_page_token_anywhere()
                .await
                .map_err(refuse_drive)
        })?;

        // The start token and the options are STORED before the first
        // listing page is asked for, as for a folder.
        let now = now_secs(&*hub.clock);
        let cursor = encode_cursor(&token, None);
        let options = RemoteSourceOptions {
            account: user.permission_id.or(user.email_address),
            include_orgs: true,
            include_forks: true,
            include_shared_drives: scope.include_shared_drives,
            include_shared_with_me: scope.include_shared_with_me,
            subpath: None,
        };
        {
            let cache = self.cache.lock().unwrap();
            // E5 (PR-12): a second whole-Drive source for one Google account
            // is refused whatever its switches, before anything is stored
            // or listed. Checked under the same lock the source is stored
            // under, so of two adds racing exactly one stores.
            if let Some(account) = options.account.as_deref() {
                if let Some(existing) =
                    cache.whole_account_source_for(DRIVE_KIND, WHOLE_DRIVE_TARGET, account)?
                {
                    return Err(crate::remote::adopt::drive_already_covered(
                        account, &existing,
                    ));
                }
            }
            let new = NewRemoteSource {
                name,
                kind: DRIVE_KIND,
                target: WHOLE_DRIVE_TARGET,
                branch: None,
                cursor: &cursor,
                now,
            };
            retry_cache_on_busy(&self.gate, || {
                cache.begin_whole_drive_source(&new, &options)
            })?;
        }
        let listing = match self
            .runtime
            .block_on(list_whole(&*adapter, scope, &Remembered::none()))
            .map_err(refuse_drive)
        {
            Ok(listing) => listing,
            Err(refusal) => {
                self.abandon_drive_source(name);
                return Err(refusal);
            }
        };

        let paths = assign_whole_paths(&listing);
        let listed = build_items(&listing.files, paths);
        let seed = WholeMemory::from_listing(&listing, scope, hub.clock.now());
        // PR-12: the single-folder sources inside this listing become its
        // promoted children, written by the same transaction that stores the
        // listing. The plan is made under the cache lock, from the listing
        // just taken and the cache (no request); what the roots hold is left
        // out of the items so a file is in one source only.
        let (adoption, files) = {
            let cache = self.cache.lock().unwrap();
            let plan = match crate::remote::adopt::plan_drive(
                &cache,
                &listing,
                options.account.as_deref(),
            ) {
                Ok(plan) => plan,
                Err(e) => {
                    drop(cache);
                    self.abandon_drive_source(name);
                    return Err(e.into());
                }
            };
            let listed = crate::remote::adopt::leave_out_items(
                listed,
                |i: &DriveItem| i.path.as_str(),
                &plan.roots,
            );
            let items: Vec<NewRemoteItem<'_>> = listed.iter().map(DriveItem::as_new).collect();
            let filled = retry_cache_on_busy(&self.gate, || {
                cache.fill_whole_drive_source(name, &items, &plan.roots, MAX_INDEXED_BYTES)
            });
            if let Err(e) = filled {
                drop(cache);
                self.abandon_drive_source(name);
                return Err(e.into());
            }
            (plan, items.len())
        };
        drop(listing);
        tracing::info!(
            source = %name,
            files,
            adopted = adoption.adopted.len(),
            include_shared_drives = scope.include_shared_drives,
            include_shared_with_me = scope.include_shared_with_me,
            "whole-Drive source added"
        );

        // Told once it is stored. The index reads the text in the background
        // and the poller keeps the source current; it starts from what this
        // listing saw, so its first folder change does not list a root again.
        hub.whole_seeds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string(), seed);
        self.announce_sources_changed(vec![SourceChange::new(SourceChangeKind::Added, name)]);
        self.spawn_remote_index(name);
        self.spawn_remote_poll(name);
        let progress = {
            let cache = self.cache.lock().unwrap();
            cache.remote_index_progress(name, MAX_INDEXED_BYTES)?
        };
        Ok(DriveAddWire {
            name: name.to_string(),
            kind: DRIVE_KIND,
            folder: WHOLE_DRIVE_TARGET.to_string(),
            folder_name: whole_drive_label(scope),
            files,
            status: STATUS_INDEXING.to_string(),
            index_done: progress.done,
            index_total: progress.total,
            adopted: (!adoption.adopted.is_empty()).then_some(adoption.adopted),
            not_adopted: (!adoption.left.is_empty()).then_some(adoption.left),
            promoted: None,
        })
    }
}

/// The prefix a path folder has in a whole-Drive source: below `My Drive/`.
fn whole_drive_prefix(segments: &[String]) -> String {
    format!("{MY_DRIVE_PREFIX}{}", segments.join("/"))
}

impl SourceRegistry {
    /// The covered add for a Drive folder (PR-12): when a whole-Drive source
    /// holds the folder, `source add drive <name> <folder>` is the promote of
    /// that folder out of it, under `name`. `Ok(None)` when none holds it:
    /// the caller adds a single-folder source as before (F5). With no
    /// whole-Drive source stored, nothing here reads the cache for more than
    /// the source list and no request is made.
    ///
    /// A folder named by path (or a bare name) is found in the cache alone.
    /// A folder named by id needs one read of the folder and its listing to
    /// learn where the parent holds it (a whole-Drive listing stores files,
    /// not folders). The parent-state refusals (`parent_indexing`,
    /// `source_offline`) are the promote's.
    pub(crate) fn covered_drive_add(
        &self,
        name: &str,
        spec: &FolderSpec,
    ) -> Result<Option<DriveAddWire>, RegistryError> {
        let parents: Vec<RemoteSourceRow> = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache
                .remote_sources()?
                .into_iter()
                .filter(|s| s.kind == DRIVE_KIND && s.target == WHOLE_DRIVE_TARGET)
                .collect()
        };
        if parents.is_empty() {
            return Ok(None);
        }

        // By path, in the cache alone.
        let by_path = |segments: &[String]| -> Result<Option<(String, String)>, RegistryError> {
            let prefix = whole_drive_prefix(segments);
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            for parent in &parents {
                // Held: it has files here, or it is a promoted root, or it
                // lies inside one (E4: the promote then refuses it naming
                // that child, and the folder is never a second source).
                let lower = prefix.to_lowercase();
                let held = cache.remote_prefix_in_use(&parent.name, &prefix)?
                    || cache
                        .remote_promoted_roots_of(&parent.name)?
                        .iter()
                        .any(|r| {
                            let root = r.prefix.to_lowercase();
                            root == lower || lower.starts_with(&format!("{root}/"))
                        });
                if held {
                    return Ok(Some((parent.name.clone(), prefix)));
                }
            }
            Ok(None)
        };
        let mut found = match spec {
            FolderSpec::Path(segments) => by_path(segments)?,
            FolderSpec::Bare(word) => by_path(std::slice::from_ref(word))?,
            FolderSpec::Id(_) => None,
        };

        // By id: where does the folder's own listing sit in a parent?
        if found.is_none() {
            let id_spec = match spec {
                FolderSpec::Id(id) => Some(FolderSpec::Id(id.clone())),
                FolderSpec::Bare(word) if is_id_text(word) => Some(FolderSpec::Id(word.clone())),
                _ => None,
            };
            if let (Some(id_spec), Some(hub)) = (id_spec, self.remote.get().cloned()) {
                found = self.find_in_whole_drive(&hub, &parents, &id_spec)?;
            }
        }
        let Some((parent, prefix)) = found else {
            return Ok(None);
        };

        let Some(engine) = self.fix_engine() else {
            return Err(RegistryError::Remote(
                crate::remote_github::RemoteAddError::Failed(format!(
                "\"{}\" is covered by \"{}\": this daemon has no fix engine, so the add cannot \
                 promote it",
                printable(&prefix),
                printable(&parent)
            )),
            ));
        };
        let outcome = self.promote_remote(name, &parent, &prefix, &engine)?;
        let progress = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.remote_index_progress(name, MAX_INDEXED_BYTES).ok()
        };
        let (index_done, index_total) = progress.map_or((0, 0), |p| (p.done, p.total));
        let folder_name = prefix.rsplit('/').next().unwrap_or(&prefix).to_string();
        Ok(Some(DriveAddWire {
            name: name.to_string(),
            kind: DRIVE_KIND,
            folder: outcome.target.clone(),
            folder_name,
            files: outcome.items_moved,
            status: outcome.status.clone(),
            index_done,
            index_total,
            adopted: None,
            not_adopted: None,
            promoted: Some(crate::rpc::backend::RemotePromoteWire::from(outcome)),
        }))
    }

    /// Where a whole-Drive source in `parents` holds the folder `spec` names
    /// by id: the folder is read, its files listed, and the path one of them
    /// has in a parent gives the folder's own path there.
    fn find_in_whole_drive(
        &self,
        hub: &std::sync::Arc<crate::remote_github::RemoteHub>,
        parents: &[RemoteSourceRow],
        spec: &FolderSpec,
    ) -> Result<Option<(String, String)>, RegistryError> {
        let adapter = hub.drive.clone();
        let tree = self.runtime.block_on(async {
            // A folder that cannot be read here is the single add's to
            // refuse, with its own reason.
            let Ok(folder) = resolve_folder(&*adapter, spec).await else {
                return Ok::<_, RegistryError>(None);
            };
            let reach = match folder.drive_id.as_deref() {
                Some(drive) => Reach::Anywhere(Some(drive)),
                None => Reach::Plain,
            };
            Ok(
                walk_tree(&*adapter, reach, &folder.id, &mut Seen::default())
                    .await
                    .ok()
                    .map(|t| (folder.id.clone(), t.files)),
            )
        })?;
        let Some((folder_id, files)) = tree else {
            return Ok(None);
        };
        let relative = assign_paths(&files, &HashMap::new(), &HashSet::new());
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        // The folder is a promoted root of a parent (E4): its files are the
        // child's now, so no file of it is found in the parent below. The
        // promote refuses it, naming the child.
        for parent in parents {
            if let Some(root) = cache
                .remote_promoted_roots_of(&parent.name)?
                .into_iter()
                .find(|r| r.drive_folder_id.as_deref() == Some(folder_id.as_str()))
            {
                return Ok(Some((parent.name.clone(), root.prefix)));
            }
        }
        for parent in parents {
            for (listed, rel) in files.iter().zip(&relative) {
                let Some(path) =
                    cache.remote_item_path_by_file_id(&parent.name, &listed.file.id)?
                else {
                    continue;
                };
                let (path_l, rel_l) = (path.to_lowercase(), format!("/{}", rel.to_lowercase()));
                if let Some(head) = path_l.strip_suffix(&rel_l) {
                    return Ok(Some((parent.name.clone(), path[..head.len()].to_string())));
                }
            }
        }
        Ok(None)
    }
}

/// What a whole-Drive source says it holds, for the add's answer.
fn whole_drive_label(scope: DriveScope) -> String {
    let mut parts = vec!["My Drive"];
    if scope.include_shared_drives {
        parts.push("Shared Drives");
    }
    if scope.include_shared_with_me {
        parts.push("Shared with me");
    }
    format!("the whole Drive ({})", parts.join(", "))
}

// ---------------------------------------------------------------------------
// What a failed request means.
// ---------------------------------------------------------------------------

/// The reason an `offline` Drive source shows for `error`.
pub(crate) fn offline_reason(error: &RemoteError) -> String {
    match error {
        RemoteError::Unreachable(cause) => {
            format!("cannot reach Google Drive ({})", unreachable_text(*cause))
        }
        RemoteError::Server { status } => {
            format!("cannot reach Google Drive (it answered {status})")
        }
        other => format!("cannot reach Google Drive ({other})"),
    }
}

fn unreachable_text(cause: UnreachableCause) -> &'static str {
    cause.as_str()
}

/// The reason a rate-limited Drive source shows while it waits.
pub(crate) fn rate_limit_reason(what: &str, retry_at: std::time::SystemTime) -> String {
    let secs = retry_at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "rate limited by Google Drive; {what} resumes at {}",
        hhmm_utc(secs)
    )
}

/// The reason of a source whose token Google refused.
pub(crate) const REASON_TOKEN: &str = "Google rejected the token: run `tephractl auth google`";

// ---------------------------------------------------------------------------
// The first index.
// ---------------------------------------------------------------------------

/// Why one file's read stopped.
enum ReadStop {
    /// The file is gone (404).
    Gone,
    /// The token may not read the file (403 that is not a rate limit).
    Denied,
    AuthRejected,
    /// The connection is away: the pass stops, the source is `offline`.
    Offline(String),
    /// A server error for this file: it stays listed, the pass goes on.
    Failed(String),
    /// More than [`MAX_INDEXED_BYTES`] came.
    TooLarge,
    Shutdown,
}

/// A media download that is cut off one byte past [`MAX_INDEXED_BYTES`]: a
/// file that is bigger than its listing said is never held whole.
pub(crate) async fn download_capped(
    adapter: &dyn DriveAdapter,
    file_id: &str,
) -> Result<Vec<u8>, RemoteError> {
    let mut stream = adapter.stream_download(file_id).await?;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > MAX_INDEXED_BYTES {
            break;
        }
    }
    Ok(bytes)
}

impl IndexJob {
    /// The Drive index: every text item with no content hash is read once
    /// and written. Returns `true` when the pass reached the end (the source
    /// is then `active`), `false` when it stopped (the failure is recorded on
    /// the source and the poller tries again).
    pub(crate) async fn index_drive(&self, source: &RemoteSourceRow) -> Result<bool, String> {
        if source.status == STATUS_OFFLINE || source.status == STATUS_AUTH_REQUIRED {
            self.reason_set
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let pending = self
            .db(|c, n| c.remote_pending_items(n, MAX_INDEXED_BYTES))
            .await?;
        let mut since_announce = 0usize;
        let mut failed_in_a_row = 0u32;
        for item in pending {
            let Some(file_id) = item.file_id.clone() else {
                continue;
            };
            let native = item.kind.as_deref() == Some(ITEM_KIND_GDOC);
            let path = item.path.clone();
            match self.read_drive(&file_id, native).await {
                Ok(bytes) => {
                    failed_in_a_row = 0;
                    // Parsed on the blocking pool, written, and dropped
                    // there.
                    self.write_drive_one(path, bytes).await?;
                    since_announce += 1;
                    if since_announce >= 200 {
                        since_announce = 0;
                        self.announce();
                    }
                }
                Err(ReadStop::Gone) => {
                    self.db(move |c, n| c.set_remote_item_reason(n, &path, Some(REASON_NOT_FOUND)))
                        .await?;
                }
                Err(ReadStop::Denied) => {
                    self.db(move |c, n| {
                        c.set_remote_item_reason(n, &path, Some(REASON_PERMISSION_DENIED))
                    })
                    .await?;
                }
                Err(ReadStop::TooLarge) => {
                    self.db(move |c, n| c.set_remote_item_reason(n, &path, Some(REASON_TOO_LARGE)))
                        .await?;
                }
                Err(ReadStop::AuthRejected) => {
                    self.stop_with(source, STATUS_AUTH_REQUIRED, REASON_TOKEN.to_string())
                        .await?;
                    return Ok(false);
                }
                Err(ReadStop::Offline(why)) => {
                    self.stop_with(source, STATUS_OFFLINE, why).await?;
                    return Ok(false);
                }
                // One file Drive would not give: it stays listed and a later
                // poll reads it again. The rest of the index goes on, unless
                // Drive fails for every file in a row.
                Err(ReadStop::Failed(why)) => {
                    tracing::warn!(source = %self.name, path = %path, "a Drive read failed: {why}");
                    failed_in_a_row += 1;
                    if failed_in_a_row >= CONSECUTIVE_FAILS {
                        self.stop_with(source, STATUS_OFFLINE, why).await?;
                        return Ok(false);
                    }
                }
                Err(ReadStop::Shutdown) => return Ok(false),
            }
        }
        let now = now_secs(&*self.hub.clock);
        self.db(move |c, n| {
            c.set_remote_index_complete(n, true, now)?;
            c.set_remote_status(n, STATUS_ACTIVE, None, Some(now))
        })
        .await?;
        self.announce();
        Ok(true)
    }

    /// Writes the rows of one file from its bytes, in one transaction.
    async fn write_drive_one(&self, path: String, bytes: Vec<u8>) -> Result<(), String> {
        self.db(move |cache, name| {
            let Some(row) = cache.get_source(name)? else {
                return Ok(());
            };
            let tx = cache.connection().unchecked_transaction()?;
            crate::scan::write_remote_unit(cache, row.id, &path, &bytes)
                .map_err(crate::scan::cache_error_of)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// The bytes of one file, with the waits a rate limit asks for and a few
    /// tries for a connection that drops. A native Doc is the Markdown
    /// export; any other file is read through the media download, stopping
    /// at [`MAX_INDEXED_BYTES`].
    async fn read_drive(&self, file_id: &str, native_doc: bool) -> Result<Vec<u8>, ReadStop> {
        let mut tries = 0;
        loop {
            let answer = if native_doc {
                self.hub.drive.export_markdown(file_id).await
            } else {
                self.download_capped(file_id).await
            };
            match answer {
                Ok(bytes) if bytes.len() as u64 > MAX_INDEXED_BYTES => {
                    return Err(ReadStop::TooLarge)
                }
                Ok(bytes) => {
                    if self
                        .reason_set
                        .swap(false, std::sync::atomic::Ordering::Relaxed)
                    {
                        let _ = self
                            .db(|c, n| c.set_remote_status(n, STATUS_INDEXING, None, None))
                            .await;
                    }
                    return Ok(bytes);
                }
                Err(RemoteError::RateLimited { retry_at }) => self.wait_out_drive(retry_at).await?,
                Err(RemoteError::NotFound) => return Err(ReadStop::Gone),
                Err(RemoteError::PermissionDenied) => return Err(ReadStop::Denied),
                Err(RemoteError::AuthRejected) => return Err(ReadStop::AuthRejected),
                Err(e @ RemoteError::Unreachable(_)) => {
                    tries += 1;
                    if tries >= READ_TRIES {
                        return Err(ReadStop::Offline(offline_reason(&e)));
                    }
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(tries))).await;
                }
                Err(e @ RemoteError::Server { .. }) => {
                    tries += 1;
                    if tries >= READ_TRIES {
                        return Err(ReadStop::Failed(offline_reason(&e)));
                    }
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(tries))).await;
                }
                Err(e) => {
                    return Err(ReadStop::Failed(format!(
                        "could not read from Google Drive: {e}"
                    )))
                }
            }
        }
    }

    /// A media download that is cut off one byte past the cap: a file that
    /// is bigger than its listing said is never held whole.
    async fn download_capped(&self, file_id: &str) -> Result<Vec<u8>, RemoteError> {
        download_capped(&*self.hub.drive, file_id).await
    }

    /// Sleeps until `retry_at`, noting it on the source as `syncing` with the
    /// time (E1). A source that is gone ends the wait.
    async fn wait_out_drive(&self, retry_at: std::time::SystemTime) -> Result<(), ReadStop> {
        let reason = rate_limit_reason("reading", retry_at);
        self.reason_set
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .db(move |c, n| c.set_remote_status(n, STATUS_SYNCING, Some(&reason), None))
            .await;
        self.announce();
        loop {
            let left = retry_at
                .duration_since(self.hub.clock.now())
                .unwrap_or_default();
            if left.is_zero() {
                return Ok(());
            }
            if self.source_gone().await {
                return Err(ReadStop::Shutdown);
            }
            tokio::time::sleep(left.min(RATE_LIMIT_SLICE)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, name: &str, created: &str) -> DriveFile {
        DriveFile {
            id: id.to_string(),
            name: name.to_string(),
            mime_type: "text/markdown".to_string(),
            parents: vec!["p".to_string()],
            head_revision_id: None,
            md5_checksum: None,
            version: None,
            created_time: Some(created.to_string()),
            trashed: false,
            drive_id: None,
            size: Some(1),
            etag: None,
            capabilities: None,
        }
    }

    fn listed(id: &str, name: &str, created: &str) -> Listed {
        Listed {
            file: file(id, name, created),
            dir: String::new(),
        }
    }

    fn paths_of(
        files: &[Listed],
        existing: &HashMap<String, String>,
        occupied: &HashSet<String>,
    ) -> Vec<String> {
        assign_paths(files, existing, occupied)
    }

    #[test]
    fn the_later_file_of_a_name_gets_the_suffix_before_the_extension() {
        let files = [
            listed("b", "Plan.md", "2026-01-02T00:00:00Z"),
            listed("a", "Plan.md", "2026-01-01T00:00:00Z"),
        ];
        let paths = paths_of(&files, &HashMap::new(), &HashSet::new());
        assert_eq!(paths, vec!["Plan (2).md", "Plan.md"]);
    }

    #[test]
    fn names_that_differ_only_by_case_do_not_share_a_path() {
        let files = [
            listed("a", "Plan.md", "2026-01-01T00:00:00Z"),
            listed("b", "plan.md", "2026-01-02T00:00:00Z"),
        ];
        let paths = paths_of(&files, &HashMap::new(), &HashSet::new());
        assert_eq!(paths, vec!["Plan.md", "plan (2).md"]);
    }

    #[test]
    fn created_time_ties_are_broken_by_file_id() {
        let files = [
            listed("z", "N.md", "2026-01-01T00:00:00Z"),
            listed("y", "N.md", "2026-01-01T00:00:00Z"),
        ];
        let paths = paths_of(&files, &HashMap::new(), &HashSet::new());
        assert_eq!(paths, vec!["N (2).md", "N.md"]);
    }

    #[test]
    fn a_file_keeps_its_suffix_when_the_earlier_one_is_gone() {
        let files = [listed("b", "Plan.md", "2026-01-02T00:00:00Z")];
        let existing: HashMap<String, String> =
            [("b".to_string(), "Plan (2).md".to_string())].into();
        let paths = paths_of(&files, &existing, &HashSet::new());
        assert_eq!(paths, vec!["Plan (2).md"]);
    }

    #[test]
    fn a_renamed_file_gets_a_path_for_its_new_name() {
        let files = [listed("b", "Other.md", "2026-01-02T00:00:00Z")];
        let existing: HashMap<String, String> =
            [("b".to_string(), "Plan (2).md".to_string())].into();
        let paths = paths_of(&files, &existing, &HashSet::new());
        assert_eq!(paths, vec!["Other.md"]);
    }

    #[test]
    fn a_name_with_no_extension_takes_the_suffix_at_the_end() {
        let mut a = listed("a", "Notes", "2026-01-01T00:00:00Z");
        a.file.mime_type = SHEET_MIME.to_string();
        let mut b = listed("b", "Notes", "2026-01-02T00:00:00Z");
        b.file.mime_type = SHEET_MIME.to_string();
        let paths = paths_of(&[a, b], &HashMap::new(), &HashSet::new());
        assert_eq!(paths, vec!["Notes", "Notes (2)"]);
    }

    #[test]
    fn a_native_doc_is_a_markdown_path() {
        let mut doc = listed("d", "Plan", "2026-01-01T00:00:00Z");
        doc.file.mime_type = GOOGLE_DOC_MIME.to_string();
        let md = listed("m", "Plan.md", "2026-01-02T00:00:00Z");
        let paths = paths_of(&[doc, md], &HashMap::new(), &HashSet::new());
        assert_eq!(paths, vec!["Plan.md", "Plan (2).md"]);
    }

    #[test]
    fn a_new_file_skips_a_path_a_kept_file_holds() {
        let files = [listed("c", "Plan.md", "2026-01-03T00:00:00Z")];
        let occupied: HashSet<String> = ["plan.md".to_string(), "plan (2).md".to_string()].into();
        let paths = paths_of(&files, &HashMap::new(), &occupied);
        assert_eq!(paths, vec!["Plan (3).md"]);
    }

    #[test]
    fn unsafe_names_become_safe_segments_that_stay_in_the_root() {
        let files = [
            listed("a", "a/b.md", "2026-01-01T00:00:00Z"),
            listed("b", "..", "2026-01-01T00:00:00Z"),
            listed(
                "c",
                &format!("{}.md", "x".repeat(300)),
                "2026-01-01T00:00:00Z",
            ),
        ];
        let paths = paths_of(&files, &HashMap::new(), &HashSet::new());
        assert_eq!(paths[0], "a%2Fb.md");
        assert_eq!(paths[1], "%2E%2E");
        assert!(paths[2].len() <= 255 && !paths[2].contains('/'));
    }

    #[test]
    fn the_folder_text_forms() {
        assert_eq!(
            parse_folder("Notes").unwrap(),
            FolderSpec::Bare("Notes".to_string())
        );
        assert_eq!(
            parse_folder("/Work/Notes/").unwrap(),
            FolderSpec::Path(vec!["Work".to_string(), "Notes".to_string()])
        );
        assert_eq!(
            parse_folder("https://drive.google.com/drive/folders/1AbC_d-9?usp=sharing").unwrap(),
            FolderSpec::Id("1AbC_d-9".to_string())
        );
        assert_eq!(
            parse_folder("https://drive.google.com/drive/u/0/folders/1AbC").unwrap(),
            FolderSpec::Id("1AbC".to_string())
        );
        assert_eq!(
            parse_folder("https://drive.google.com/open?id=1AbC").unwrap(),
            FolderSpec::Id("1AbC".to_string())
        );
        for bad in [
            "",
            "   ",
            "/",
            "//",
            "..",
            "a//b",
            "a/../b",
            "https://example.com/drive/folders/abc",
            "https://drive.google.com/drive/my-drive",
        ] {
            assert!(parse_folder(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn google_files_get_their_own_kinds_and_are_never_text() {
        let mut f = listed("s", "Budget", "2026-01-01T00:00:00Z");
        for (mime, kind) in [
            (SHEET_MIME, "gsheet"),
            (SLIDES_MIME, "gslides"),
            (FORM_MIME, "gform"),
            (DRAWING_MIME, "gdrawing"),
            (SHORTCUT_MIME, "gshortcut"),
            ("application/vnd.google-apps.script", "binary"),
            (GOOGLE_DOC_MIME, "gdoc"),
        ] {
            f.file.mime_type = mime.to_string();
            assert_eq!(kind_and_name(&f.file).0, kind);
        }
        assert!(!tephra_cache::is_text_item_kind("gsheet"));
        assert!(tephra_cache::is_text_item_kind("gdoc"));
        let mut folder = f.file.clone();
        folder.mime_type = tephra_remote::drive::FOLDER_MIME.to_string();
        assert!(folder.is_folder());
    }
    // ---- the whole Drive: pure functions, no network ----------------------

    fn top(id: &str, name: &str, created: &str, folder: bool) -> TopEntry {
        TopEntry {
            id: id.to_string(),
            name: name.to_string(),
            created: created.to_string(),
            folder,
        }
    }

    #[test]
    fn a_name_2_is_kept_when_the_earlier_one_is_gone_and_is_not_taken_by_a_newcomer() {
        // `Team` (1) and `Team (2)` (2) were listed; `Team` is gone.
        let left = [top("2", "Team", "2024-02-01", true)];
        let keep: HashMap<String, String> = [("2".to_string(), "Team (2)".to_string())].into();
        assert_eq!(top_segments_keeping(&left, &keep), ["Team (2)"]);
        assert_eq!(top_segments(&left), ["Team"], "a fresh listing renames it");
        // A newcomer that is called Team and is older than the kept one:
        // the kept one keeps its name; the newcomer takes the free one.
        let both = [
            top("2", "Team", "2024-02-01", true),
            top("9", "Team", "2024-01-01", true),
        ];
        assert_eq!(top_segments_keeping(&both, &keep), ["Team (2)", "Team"]);
        // A kept name that is no longer a name of the entry is let go.
        let renamed = [top("2", "Ops", "2024-02-01", true)];
        assert_eq!(top_segments_keeping(&renamed, &keep), ["Ops"]);
        // Files keep the suffix before the extension.
        let files = [top("5", "Report.md", "2024-01-01", false)];
        let keep: HashMap<String, String> = [("5".to_string(), "Report (2).md".to_string())].into();
        assert_eq!(top_segments_keeping(&files, &keep), ["Report (2).md"]);
    }

    #[test]
    fn the_three_roots_are_the_only_prefixes() {
        assert_eq!(MY_DRIVE_PREFIX, "My Drive/");
        assert_eq!(SHARED_DRIVES_PREFIX, "Shared Drives/");
        assert_eq!(SHARED_WITH_ME_PREFIX, "Shared with me/");
    }

    #[test]
    fn the_later_of_two_same_named_drives_is_two_by_created_time_then_id() {
        let drives = [
            top("z", "Team", "2024-01-01", true),
            top("a", "Team", "2024-02-01", true),
            top("m", "Ops", "2024-03-01", true),
        ];
        // `z` is earlier, so it keeps the plain name whatever its id.
        assert_eq!(top_segments(&drives), ["Team", "Team (2)", "Ops"]);
        // The same created time: the id decides.
        let tie = [
            top("b", "Team", "2024-01-01", true),
            top("a", "Team", "2024-01-01", true),
        ];
        assert_eq!(top_segments(&tie), ["Team (2)", "Team"]);
        // A third one is `(3)`.
        let three = [
            top("1", "Team", "2024-01-01", true),
            top("2", "Team", "2024-02-01", true),
            top("3", "Team", "2024-03-01", true),
        ];
        assert_eq!(top_segments(&three), ["Team", "Team (2)", "Team (3)"]);
    }

    #[test]
    fn a_name_that_is_taken_by_a_suffix_is_skipped_and_case_does_not_matter() {
        let drives = [
            top("1", "Team", "2024-01-01", true),
            top("2", "Team (2)", "2024-02-01", true),
            top("3", "team", "2024-03-01", true),
        ];
        let got = top_segments(&drives);
        assert_eq!(got[0], "Team");
        assert_eq!(got[1], "Team (2)");
        assert_eq!(got[2], "team (3)");
        let lowered: HashSet<String> = got.iter().map(|s| s.to_lowercase()).collect();
        assert_eq!(lowered.len(), 3, "{got:?}");
    }

    #[test]
    fn a_loose_file_takes_the_suffix_before_its_extension() {
        let items = [
            top("1", "Report.md", "2024-01-01", false),
            top("2", "Report.md", "2024-02-01", false),
            top("3", "Report", "2024-03-01", true),
        ];
        assert_eq!(
            top_segments(&items),
            ["Report.md", "Report (2).md", "Report"]
        );
    }

    #[test]
    fn an_unsafe_drive_name_is_one_safe_segment() {
        for name in ["a/b", "..", ".", "ctl\u{7}x", &"x".repeat(300), ""] {
            let got = top_segments(&[top("1", name, "2024-01-01", true)]);
            let seg = &got[0];
            assert!(!seg.is_empty(), "{name:?}");
            assert!(!seg.contains('/'), "{seg:?}");
            assert!(seg != "." && seg != "..", "{seg:?}");
            assert!(!seg.chars().any(|c| c.is_control()), "{seg:?}");
            assert!(seg.len() <= 255, "{}", seg.len());
        }
    }

    fn whole(files: Vec<Listed>, fixed: &[(&str, &str)]) -> WholeListing {
        WholeListing {
            files,
            fixed: fixed
                .iter()
                .map(|(id, path)| (id.to_string(), path.to_string()))
                .collect(),
            ..WholeListing::default()
        }
    }

    fn in_dir(id: &str, name: &str, created: &str, dir: &str) -> Listed {
        Listed {
            file: file(id, name, created),
            dir: dir.to_string(),
        }
    }

    #[test]
    fn every_path_of_a_whole_listing_is_under_its_root_in_the_order_listed() {
        let listing = whole(
            vec![
                in_dir("a", "Plan.md", "2024-01-01", "My Drive/Notes/"),
                in_dir("b", "Spec.md", "2024-01-01", "Shared Drives/Team/Specs/"),
                in_dir("c", "x.md", "2024-01-01", "Shared with me/Proj/"),
            ],
            &[],
        );
        assert_eq!(
            assign_whole_paths(&listing),
            [
                "My Drive/Notes/Plan.md",
                "Shared Drives/Team/Specs/Spec.md",
                "Shared with me/Proj/x.md"
            ]
        );
    }

    #[test]
    fn a_clash_inside_a_folder_follows_the_folder_rule_and_the_top_of_shared_with_me_its_own() {
        let listing = whole(
            vec![
                in_dir("b", "Plan.md", "2024-02-01", "My Drive/Notes/"),
                in_dir("a", "Plan.md", "2024-01-01", "My Drive/Notes/"),
                in_dir("r1", "Report.md", "2024-01-01", SHARED_WITH_ME_PREFIX),
                in_dir("r2", "Report.md", "2024-02-01", SHARED_WITH_ME_PREFIX),
            ],
            &[
                ("r1", "Shared with me/Report.md"),
                ("r2", "Shared with me/Report (2).md"),
            ],
        );
        assert_eq!(
            assign_whole_paths(&listing),
            [
                "My Drive/Notes/Plan (2).md",
                "My Drive/Notes/Plan.md",
                "Shared with me/Report.md",
                "Shared with me/Report (2).md",
            ]
        );
    }

    #[test]
    fn a_file_or_folder_met_twice_is_taken_once() {
        // What the precedence merge rests on: `Seen` remembers an id across
        // the three roots' walks, so the later root does not list it again
        // (the end-to-end order is in tests/drive_whole_source.rs).
        let mut seen = Seen::default();
        assert!(seen.files.insert("both".to_string()));
        assert!(!seen.files.insert("both".to_string()));
        assert!(seen.folders.insert("f".to_string()));
        assert!(!seen.folders.insert("f".to_string()));
    }

    #[test]
    fn the_answer_names_the_roots_that_are_listed() {
        let all = DriveScope::default();
        assert_eq!(
            whole_drive_label(all),
            "the whole Drive (My Drive, Shared Drives, Shared with me)"
        );
        let mine = DriveScope {
            include_shared_drives: false,
            include_shared_with_me: false,
        };
        assert_eq!(whole_drive_label(mine), "the whole Drive (My Drive)");
    }

    #[test]
    fn root_as_a_folder_is_the_whole_drive_refusal() {
        for text in ["root", "/", "  ", ""] {
            match parse_folder(text) {
                Err(RegistryError::Remote(crate::remote_github::RemoteAddError::Refused {
                    reason,
                    message,
                })) => {
                    assert_eq!(reason, "whole_drive", "{text:?}");
                    assert!(message.contains("omit"), "{message}");
                }
                other => panic!("{text:?}: {other:?}"),
            }
        }
    }
}
