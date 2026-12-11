//! The walk-parse-insert pipeline shared by an initial full scan
//! (GP2/GP3), a forced rescan (`source.rescan`), and the batched
//! change-apply path used by the debounced watcher (GP6/E5).
//!
//! Both entry points dispatch on the file's kind: prose goes through
//! `tephra_parser::parse_unit` (or `parse_unit_bytes`), code through
//! `tephra_parser::parse_code_unit` (see [`parse_file`], the one
//! dispatch). Both write through `tephra_cache`'s typed row shapes
//! (`NewUnit`/`NewLink`/`NewTag`/`NewBlock`/`NewFtsRow`), so a unit's cache row
//! shape here is always in sync with what the parser crate produces
//! — there is no separate re-description of that schema in this
//! module.
//!
//! Every non-ignored file becomes a unit (G2), not just Markdown. Each
//! file is classified by [`crate::file_kind::classify`] into `prose`,
//! `code`, `document`, `text-other` or `binary` from its name and its
//! first 8 KB. Every file that classifies as `prose` (`.md`,
//! `.markdown`, `.txt`, `.org`, `.rst`, `.adoc`, any case) is fed
//! through the prose parser (G3), which picks its rules from the
//! extension: links, `^id` blocks, paragraphs and — for Markdown only
//! — tags, plus headings for Markdown, org, rst and adoc. Every file
//! that classifies as `code` (an extension with a bundled tree-sitter
//! grammar, or a recognised shebang) is fed through the code parser
//! (G4), which reads links only inside comments and docstrings: a
//! `[[wikilink]]` in a string literal, a heredoc or code is never a
//! link. The code parse also records the file's symbols (G4) in the
//! `symbols` table and each `^id` comment as a `blocks` row owned by
//! its symbol (G13), written in the same chunk transaction as the
//! unit row. Nothing here writes to the file (F4) or resolves a
//! `#name` anchor to a symbol (F3).
//! Every file that classifies as `document` (`.docx`, `.pptx`, `.pdf`)
//! is fed through the document parser (G5), which reads its text and
//! links, its headings (docx heading styles, pptx slide titles, the
//! PDF outline) and its paragraphs with their page, slide or paragraph
//! number (stored as `blocks` rows with no `block_id`). A document that
//! cannot be read (corrupt, encrypted) or a PDF with no text layer is
//! kept as a `document` unit by name only, with one warning naming the
//! path and the reason; the scan carries on. Documents are never
//! written (F4) and never OCRed (F6).
//! Every other file — `text-other`, `binary`, and so a
//! `.kt`, `.rb`, `.json` or `.ini` file, which has no grammar — is
//! written as a unit carrying name, kind, size and mtime and nothing
//! else — no links, headings or blocks. A `.txt` or `.py` with a NUL
//! byte (which classifies as `binary`) is never parsed. Parsing never
//! writes to the file (F4).
//!
//! `^^` index (G10): the same transaction that writes a unit also
//! writes its `block_fts` rows ([`insert_index_rows`]): headings and
//! paragraphs of prose, symbols and comment blocks of code, paragraphs
//! of a document, and the blank-line-separated blocks of a `text-other`
//! file (the one kind of unit with no other rows that is still read in
//! full). A `binary` file, a `too_large` one and a document that could
//! not be read get none. Replacing or deleting a unit removes its rows
//! with it, so a watcher batch keeps the index in step with the unit
//! rows. The
//! walk ([`walk_and_write`]), the directory-upsert path and the
//! debounced batch-apply path ([`apply_change_batch`]) all go through
//! the same [`write_unit`], so they classify identically.
//!
//! Size cap (G7): a file over [`crate::file_kind::MAX_INDEXED_BYTES`]
//! (20 MiB) is indexed by name only. Its size comes from `metadata()`
//! before any read of the file. It keeps its real kind: the kind comes
//! from the same name-plus-first-8-KB classification as any other file
//! (one bounded `read_head`, never more than the sniff window), so an
//! unknown-extension file with a NUL in its head is `binary`, not
//! `text-other`. It is never parsed (no links, tags or blocks), gets
//! `too_large = 1`, and one `info` line names the path and size. A
//! file of exactly the cap is parsed normally.
//!
//! Interrupted scans (E11): [`scan_source`] and [`rescan_source`]
//! record "started" in the cache's `scan_state` table before they
//! touch any row, and "finished" only after the walk completes. A
//! process killed in between leaves the source "started, never
//! finished"; `tephrad` rescans such a source from the top on its next
//! start (see `main.rs`), with no resume logic.
//!
//! Transaction strategy (R11 review finding): a full scan or forced
//! rescan commits its writes in bounded chunks ([`SCAN_COMMIT_CHUNK_SIZE`])
//! rather than holding one open transaction (and so SQLite's single
//! writer lock) for the entire walk — a large source's scan must not
//! make every other source's watcher batch, or the shared registry's
//! own `list`/`register`/`rescan` connection, sit out the busy timeout
//! and fail for the whole scan's duration (breaking GP4/GP6 in
//! practice even though every source's in-process state is already
//! independent). The debounced batch-apply path ([`apply_change_batch`])
//! stays single-transaction (E5: "a single rescan transaction ...
//! never one write per event"), but now opens it with `BEGIN
//! IMMEDIATE` and retries on `SQLITE_BUSY` instead of reading first
//! (risking a failed upgrade) and dropping the whole batch on the
//! first contention it hits.
//!
//! Chunk hand-off (R18 review finding): every chunk's `BEGIN
//! IMMEDIATE`/commit cycle — in a full scan, a forced rescan, and a
//! debounced batch-apply alike — is bracketed by
//! `crate::writer_gate::WriterGate::acquire` rather than an
//! unconditional sleep. Before this fix, `walk_and_write` slept a
//! fixed duration after every single chunk commit regardless of
//! whether anything else was waiting, to give another connection a
//! real chance at the lock between chunks (R16) — correct, but paid
//! on every chunk of every scan, even a completely uncontended one
//! (measured 5.3x slower on a 100k-file scan, worse on macOS due to
//! timer coalescing). The writer gate makes the hand-off itself
//! deterministic and free when uncontended instead: see
//! `crate::writer_gate`'s module doc comment for the full rationale.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rusqlite::{Transaction, TransactionBehavior};
use tephra_cache::{Cache, NewFtsRow, NewUnit};
use tephra_parser::IndexRow;

use crate::dup_ids::{self, CachedId, Fixed};
use crate::file_kind::{self, FileKind, MAX_INDEXED_BYTES};
use crate::ignore::IgnoreRules;
use crate::refactor::{self, AtomicFs, RealFs};
use crate::writer_gate::{self, WriterGate, WriterGateGuard};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    pub files_seen: usize,
    pub files_ignored: usize,
    pub units_written: usize,
    pub links_written: usize,
    pub tags_written: usize,
    pub blocks_written: usize,
}

impl ScanStats {
    /// Folds another batch's counts into this one — used whenever one
    /// file's [`write_unit`] result needs to be added into a running
    /// total, in both the full-walk and the directory-upsert paths.
    fn accumulate(&mut self, other: ScanStats) {
        self.units_written += other.units_written;
        self.links_written += other.links_written;
        self.tags_written += other.tags_written;
        self.blocks_written += other.blocks_written;
    }
}

/// The result of [`apply_change_batch`]: the usual per-batch counts,
/// plus the set of absolute paths that were actually upserted or
/// deleted — distinct from the raw set of changed paths the watcher
/// observed, which may include ignored paths, directories, or paths
/// that turned out not to need any cache write at all (R5 review
/// finding). A caller reporting `source_changed` uses
/// `changed_paths`, not the raw input batch.
///
/// `deferred` are the paths of files left alone because their duplicate
/// block ID rename ([`Fixed::Deferred`]) could not be written yet: the
/// file's rows are as they were. The caller tries them again
/// ([`settle_deferred`]).
#[derive(Debug, Default, Clone)]
pub struct ChangeOutcome {
    pub stats: ScanStats,
    pub changed_paths: Vec<PathBuf>,
    pub deferred: Vec<PathBuf>,
    /// The tracked files this batch found gone, as their cached rows
    /// held them before the batch deleted them (the file itself, or
    /// every file under a folder that is gone). `os` is unset: the
    /// caller adds what the OS said about the path. Only the rename
    /// detector reads this ([`crate::rename_detect`]).
    pub vanished: Vec<crate::rename_detect::Vanished>,
    /// The files this batch found that had no cached row, as they were
    /// indexed. Same reader, same unset `os`.
    pub appeared: Vec<crate::rename_detect::Appeared>,
}

#[derive(Debug)]
pub enum ScanError {
    Io(std::io::Error),
    Walk(walkdir::Error),
    Cache(tephra_cache::CacheError),
    Sqlite(rusqlite::Error),
    /// The source's own root could not be listed because the OS
    /// refused (E13: macOS Full Disk Access not granted, or a mode
    /// that forbids it). The scan stops here and writes nothing: an
    /// unreadable root is never "an empty folder", so the cached
    /// rows must not be cleared. The caller marks the source
    /// `permission_denied`.
    PermissionDenied(PathBuf),
    /// The scan's cancellation token was set (a `source.rescan` restart,
    /// an unregister or a shutdown): the walk stopped at the next file and
    /// the chunk it had open was rolled back. Only a [`ScanControl`] scan
    /// can return it.
    Cancelled,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanError::Io(e) => write!(f, "{e}"),
            ScanError::Walk(e) => write!(f, "{e}"),
            ScanError::Cache(e) => write!(f, "{e}"),
            ScanError::Sqlite(e) => write!(f, "{e}"),
            ScanError::PermissionDenied(path) => {
                write!(f, "permission denied reading {}", path.display())
            }
            ScanError::Cancelled => write!(f, "the scan was cancelled"),
        }
    }
}

impl std::error::Error for ScanError {}

/// A failed [`write_remote_unit`] as the cache error it is, so that a busy
/// database stays a busy database (the caller's retry on busy keys on it)
/// and is not flattened into an I/O error with the same text.
pub(crate) fn cache_error_of(e: ScanError) -> tephra_cache::CacheError {
    match e {
        ScanError::Cache(e) => e,
        ScanError::Sqlite(e) => tephra_cache::CacheError::Sqlite(e),
        other => tephra_cache::CacheError::Io(std::io::Error::other(other.to_string())),
    }
}

impl From<std::io::Error> for ScanError {
    fn from(e: std::io::Error) -> Self {
        ScanError::Io(e)
    }
}

impl From<walkdir::Error> for ScanError {
    fn from(e: walkdir::Error) -> Self {
        ScanError::Walk(e)
    }
}

impl From<tephra_cache::CacheError> for ScanError {
    fn from(e: tephra_cache::CacheError) -> Self {
        ScanError::Cache(e)
    }
}

impl From<rusqlite::Error> for ScanError {
    fn from(e: rusqlite::Error) -> Self {
        ScanError::Sqlite(e)
    }
}

/// Number of files written per committed chunk during a full scan or
/// forced rescan (R11): bounded so a long walk over a very large
/// source periodically commits and releases SQLite's single writer
/// lock, instead of holding one open transaction for the walk's
/// entire duration. This trades strict all-or-nothing atomicity for
/// the whole walk (a genuine cache-level write failure partway
/// through now leaves whatever chunks already committed in place,
/// rather than rolling the entire walk back) for that interleaving —
/// the realistic per-entry failure modes (an unreadable file, a
/// non-UTF8 file, an unreadable directory) are already handled by
/// logging and skipping rather than propagating (see [`write_unit`]
/// and the walk loop below), so the only way a chunk's commit is
/// never reached at all is a genuine SQLite-level failure (disk full,
/// corruption) — already a serious failure mode regardless of
/// transaction boundaries.
const SCAN_COMMIT_CHUNK_SIZE: usize = 500;

/// The pause a background (controlled) scan takes after each chunk commit
/// (F3, G6): on top of the writer-gate hand-off, a short real yield so a
/// reader or another source's writer is never starved by a long run of
/// back-to-back chunks. Paid once per [`SCAN_COMMIT_CHUNK_SIZE`] files
/// (about 2 ms in 500 files), and only by a [`ScanControl`] scan: the
/// synchronous paths keep R18's "no tax when nothing contends".
const CHUNK_YIELD: Duration = Duration::from_millis(2);

/// What a background local scan hands the walk: the cancellation token it
/// checks before every file, and the live progress counters it moves as
/// files are processed (`source.list`'s `index_done`/`index_total`).
///
/// `total` is set by the pre-count ([`count_files`]) before the walk and
/// only ever raised by the walk: a file created after the pre-count
/// raises it to `done`, so `done <= total` always holds (the walk stores
/// `total` first, then `done`), and a file deleted after the pre-count
/// just leaves the final `done` below `total` (the counters are dropped
/// when the scan completes).
pub struct ScanControl<'a> {
    pub cancel: &'a AtomicBool,
    pub done: &'a AtomicUsize,
    pub total: &'a AtomicUsize,
    /// Called after every chunk commit with the files done so far. A test
    /// seam (it can hold the scan between chunks); a no-op in the daemon.
    pub on_chunk: Option<&'a dyn Fn(usize)>,
    /// `true` for a scan resumed after a restart (G4): the source already
    /// has rows from the run that was cut short, so the walk starts from
    /// file 0 but reuses a row whose size and modification time still
    /// match the file, and, once it has finished, deletes (in batches)
    /// the rows of files it did not meet (gone, or now ignored such as a
    /// `venv/` tree) instead of clearing the source first.
    pub incremental: bool,
}

impl ScanControl<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// One more file processed.
    fn file_done(&self) {
        let n = self.done.load(Ordering::SeqCst) + 1;
        // `total` first, then `done`: a reader that loads `done` and then
        // `total` can never see `done > total`.
        self.total.fetch_max(n, Ordering::SeqCst);
        self.done.store(n, Ordering::SeqCst);
    }
}

/// How many times a `SQLITE_BUSY` failure is retried, and the backoff
/// slept between attempts (R11). SQLite's own `busy_timeout` (set on
/// every connection, see `tephra_cache::cache::apply_pragmas`) already
/// waits out a lock that's currently held before returning
/// `SQLITE_BUSY` to the caller — these retries are a second, coarser
/// layer on top of that: a whole failed attempt (not just the
/// `BEGIN`) is retried wholesale, so a batch that loses the race
/// entirely (rather than merely waiting out a brief lock hold) is
/// retried rather than silently discarded on its very first
/// `SQLITE_BUSY`, which is what this module's previous "log and drop"
/// behavior did.
const MAX_BUSY_RETRIES: u32 = 8;
const BUSY_RETRY_BACKOFF: Duration = Duration::from_millis(150);

/// Whether `err` is SQLite's `SQLITE_BUSY` (the database is locked by
/// another connection), as opposed to any other failure that retrying
/// would just reproduce identically.
fn is_database_busy(err: &ScanError) -> bool {
    matches!(
        err,
        ScanError::Sqlite(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::DatabaseBusy
    )
}

/// Retries `attempt` up to [`MAX_BUSY_RETRIES`] times, sleeping
/// [`BUSY_RETRY_BACKOFF`] between attempts, whenever it fails with a
/// `SQLITE_BUSY`-classified error (R11) — any other error (including
/// a non-busy SQLite error) is returned immediately on its first
/// occurrence, since retrying those would just repeat the same
/// failure.
fn retry_on_busy<T>(mut attempt: impl FnMut() -> Result<T, ScanError>) -> Result<T, ScanError> {
    let mut tries = 0;
    loop {
        match attempt() {
            Ok(v) => return Ok(v),
            Err(e) if is_database_busy(&e) && tries < MAX_BUSY_RETRIES => {
                tries += 1;
                std::thread::sleep(BUSY_RETRY_BACKOFF);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Opens a `BEGIN IMMEDIATE` transaction against `cache`'s connection
/// (R11): acquires SQLite's write lock up front, rather than the
/// `BEGIN DEFERRED` a plain `unchecked_transaction()` uses, which only
/// takes a lock lazily on a connection's first write — leaving a
/// transaction that reads before it writes (as
/// [`apply_change_batch`] does, via `get_unit_by_rel_path`) exposed to
/// an immediate, non-retryable failure if another connection committed
/// a change in between, rather than a retryable "the lock is currently
/// held" wait.
fn begin_immediate(cache: &Cache) -> Result<Transaction<'_>, ScanError> {
    Transaction::new_unchecked(cache.connection(), TransactionBehavior::Immediate)
        .map_err(ScanError::from)
}

/// Acquires `gate` (R18) and then opens a `BEGIN IMMEDIATE`
/// transaction against `cache`. The returned guard must be kept alive
/// for exactly as long as the transaction it opened is open, and
/// dropped only once that transaction has committed (or failed) —
/// dropping it releases the gate and wakes the next in-process writer
/// waiting on it, so releasing it before the commit lands would let
/// another writer in while this chunk's write lock is technically
/// still held, and releasing it long after the commit (e.g. only at
/// the end of a whole scan) would defeat the point of acquiring it
/// per chunk in the first place.
fn open_chunk<'c, 'g>(
    cache: &'c Cache,
    gate: &'g WriterGate,
) -> Result<(WriterGateGuard<'g>, Transaction<'c>), ScanError> {
    let permit = gate.acquire();
    let tx = begin_immediate(cache)?;
    Ok((permit, tx))
}

/// A rescan's duplicate ID context: the filesystem a rename writes
/// through, the cache's block IDs per file path from before it cleared,
/// and where the files left for a retry are collected ([`DupCtx`]'s
/// `can_defer`): the rescan retries them once its walk has committed.
#[derive(Clone, Copy)]
struct DupSource<'a> {
    fs: &'a dyn AtomicFs,
    cached: &'a HashMap<String, Vec<CachedId>>,
    deferred: &'a std::cell::RefCell<Vec<PathBuf>>,
}

/// What `write_unit` needs to rename a duplicate block ID (G19): the
/// block IDs the cache held for the file before this write, and the
/// filesystem the rename writes through. A file with no context (a new
/// one, a first scan) is never written (E7).
struct DupCtx<'a> {
    fs: &'a dyn AtomicFs,
    cached: &'a [CachedId],
    /// Whether a file someone else is changing (or that another writer
    /// holds) may be left for a retry ([`Fixed::Deferred`]) instead of
    /// being indexed with the duplicate in it. The caller then retries
    /// it ([`settle_deferred`]); only a caller's last try says no, so
    /// that a file that never settles still gets indexed as it is.
    can_defer: bool,
    /// Set when `write_unit` left the file alone for that reason: it
    /// wrote nothing and changed no row.
    deferred: std::cell::Cell<bool>,
}

/// Every block ID the cache holds for `source_id`'s files, by path, with
/// the text indexed for it: the cache as it was before a rescan clears
/// it, so an ID that is repeated after an edit made while the daemon was
/// stopped is told from one the file already had twice.
fn cached_ids_of_source(
    cache: &Cache,
    source_id: i64,
) -> Result<HashMap<String, Vec<CachedId>>, ScanError> {
    let mut out: HashMap<String, Vec<CachedId>> = HashMap::new();
    cache.for_each_id_block(source_id, None, |b| {
        out.entry(b.rel_path.clone()).or_default().push((&b).into());
    })?;
    Ok(out)
}

/// The block IDs the cache holds for the one file `rel_path`.
fn cached_ids_of_file(
    cache: &Cache,
    source_id: i64,
    rel_path: &str,
) -> Result<Vec<CachedId>, ScanError> {
    let mut out = Vec::new();
    cache.for_each_id_block(source_id, Some(rel_path), |b| out.push((&b).into()))?;
    Ok(out)
}

/// Relative path, normalized to forward slashes regardless of
/// platform, for storage in `units.rel_path` and for matching against
/// [`IgnoreRules`].
///
/// `None` when `abs` is not below `root`, is `root` itself, or has any
/// component that is not valid UTF-8. A path is never stored with such a
/// component dropped: that would let two different files share one
/// `rel_path`, or map `dir/bad\xff.md` onto the directory's own path.
pub(crate) fn to_rel_string(root: &Path, abs: &Path) -> Option<String> {
    let rel = abs.strip_prefix(root).ok()?;
    let joined = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<Vec<&str>>>()?;
    if joined.is_empty() {
        None
    } else {
        Some(joined.join("/"))
    }
}

/// Seconds since the epoch of `metadata`'s modification time.
pub(crate) fn metadata_mtime(metadata: &fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since_epoch.as_secs() as i64)
}

/// What a scan records about a file besides its parse: the SHA-256 of
/// its bytes and its identity on disk (inode and volume), the two facts
/// a rename can later be recognised by. Read from the local filesystem
/// only (`std::fs` metadata and the file's own bytes).
///
/// The hash is `None` for a file over [`MAX_INDEXED_BYTES`] (identity
/// only, never read) and for one whose bytes could not be read. The
/// identity is `None` on a platform with no inode and device numbers
/// (anything not Unix).
#[derive(Debug, Default)]
struct ContentStamp {
    hash: Option<String>,
    inode: Option<u64>,
    device: Option<u64>,
}

/// A file's identity from a `stat`: its inode and volume.
#[cfg(unix)]
fn stat_identity(metadata: &fs::Metadata) -> (Option<u64>, Option<u64>) {
    use std::os::unix::fs::MetadataExt;
    (Some(metadata.ino()), Some(metadata.dev()))
}

/// No inode or device number to read: identity stays `None`. This is
/// the only part of the stamp that differs by platform, so it is the
/// only `cfg` split.
#[cfg(not(unix))]
fn stat_identity(_metadata: &fs::Metadata) -> (Option<u64>, Option<u64>) {
    (None, None)
}

impl ContentStamp {
    /// The identity half, from a `stat` of the file.
    fn of(metadata: &fs::Metadata) -> Self {
        let (inode, device) = stat_identity(metadata);
        ContentStamp {
            hash: None,
            inode,
            device,
        }
    }

    /// Makes the identity and the hash one snapshot. The identity comes
    /// from a `stat` taken before the bytes were read; an editor that
    /// saves by temp file and rename in between leaves the old inode
    /// next to the new file's hash. `after` is a second `stat` taken
    /// once the last read is done. If it names another file (or the
    /// file is gone), the identity is the one `after` reports and the
    /// hash is dropped: the bytes may be from either file, and a row
    /// with no hash is never taken for a rename match. Where there is
    /// no identity (non-Unix) nothing can disagree and this does
    /// nothing. Returns whether the two stats agreed.
    fn settle(&mut self, after: Option<&fs::Metadata>) -> bool {
        let (inode, device) = after.map_or((None, None), stat_identity);
        if self.inode.is_none() && self.device.is_none() {
            return true;
        }
        if after.is_some() && inode == self.inode && device == self.device {
            return true;
        }
        self.inode = inode;
        self.device = device;
        self.hash = None;
        false
    }

    /// The hash half: SHA-256 of the file's raw bytes, with no text
    /// conversion, so a non-UTF-8 file and a binary hash like any other.
    /// For a UTF-8 file this is the parser's `ParsedUnit::content_hash`.
    fn set_hash(&mut self, bytes: &[u8]) {
        self.hash = Some(tephra_parser::content_hash_bytes(bytes));
    }

    fn apply<'a>(&'a self, unit: &mut NewUnit<'a>) {
        unit.hash = self.hash.as_deref();
        unit.inode = self.inode;
        unit.device = self.device;
    }
}

/// Reads at most `MAX_INDEXED_BYTES + 1` bytes of `path`: enough to
/// tell a file that grew past the cap after its `metadata()` check
/// without ever holding more than the cap in memory.
fn read_capped(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    fs::File::open(path)?
        .take(MAX_INDEXED_BYTES + 1)
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// Whether `abs`, or any directory between `root` and it, is a symlink.
/// Checked component by component with `symlink_metadata`, so nothing
/// is followed. A component that doesn't exist (a path that was just
/// deleted, or lies below a deleted symlink) is not a symlink: there is
/// nothing there to read, and the caller treats it as a removal.
///
/// The root itself is not checked: it is whatever path the user
/// registered, and may legitimately be reached through a link.
fn passes_through_symlink(root: &Path, abs: &Path) -> bool {
    let Ok(rel) = abs.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Classifies one file and writes its unit row (and, for a prose or
/// code file, its link/tag/block/heading rows) under the given
/// `source_id`. Returns
/// `Ok(None)` (not an error) for a file whose metadata or leading
/// bytes couldn't be read at all (permission denied, deleted
/// mid-walk) — a single unreadable file must not abort the rest of the
/// scan or the whole rescan transaction (E1/E5: the walk and the
/// change-apply batch both keep going past one bad file), and is
/// skipped with a warning whatever its kind. A symlink is skipped the
/// same way, without a warning and without being read: a unit is a
/// regular file inside the source, so a link can never pull in content
/// from outside the root.
///
/// Order of operations (G7): `metadata().len()` first, before any read.
/// The first 8 KB are then read (one bounded read, whatever the size)
/// and classified ([`file_kind::classify`]), so a too-large file keeps
/// its real kind. Over [`MAX_INDEXED_BYTES`] that is all that is read:
/// the file is stored by name only, with that kind and `too_large = 1`,
/// and is never parsed. Otherwise only a file that classifies
/// as `prose` or `code` is read in full and parsed (a UTF-16 prose
/// file with a BOM is decoded first; a code file goes to the code
/// parser, which has its own time budget — a file it gives up on is
/// kept as a `code` unit with no links, and the timeout is logged).
/// A prose or code file whose later bytes turn out not to be valid
/// UTF-8 is stored as `binary`, by name only, with a warning — it is
/// still a file in the source. Every other kind is stored with name,
/// kind, size and mtime only.
///
/// Always an upsert, never a blind insert (R15 review finding): any
/// existing row at this `(source_id, rel_path)` is deleted first.
/// Before this fix, only [`upsert_directory`] and
/// [`apply_change_batch_once`] deleted the old row first — the plain
/// full-walk path ([`walk_and_write`]'s main loop, shared by
/// [`scan_source`] and [`rescan_source`]) called `insert_unit`
/// directly. That blind insert hits `UNIQUE(source_id, rel_path)` and
/// aborts the whole walk whenever a row for this path already exists
/// when the walk reaches it — which a forced rescan can trigger on
/// its own: `rescan_source` clears a source's rows and commits that
/// clear in its very first chunk ([`SCAN_COMMIT_CHUNK_SIZE`]), so the
/// live watcher's own debounced batch can land on a not-yet-walked
/// file in a later chunk — via its own, independent connection —
/// after the clear committed but before this walk gets there,
/// upserting a fresh row for it. Deleting any existing row here first
/// makes every write-path in this module idempotent with respect to a
/// pre-existing row, regardless of how it got there. (That also
/// flips a file's kind cleanly: the old row's links/tags/blocks go
/// with it, so a prose file overwritten with binary bytes keeps no
/// stale link rows.)
fn write_unit(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    abs_path: &Path,
    dup: Option<&DupCtx<'_>>,
) -> Result<Option<ScanStats>, ScanError> {
    let rel_path = match to_rel_string(root, abs_path) {
        Some(r) => r,
        None => return Ok(None),
    };
    let file_name = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&rel_path);

    // G7: the size comes from metadata, before any read. A symlink is
    // never indexed (see the doc comment above), so look at the entry
    // itself first: `fs::metadata` would follow it.
    match fs::symlink_metadata(abs_path) {
        Ok(m) if m.file_type().is_symlink() => return Ok(None),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(path = %abs_path.display(), error = %e, "failed to stat file during scan; skipping");
            return Ok(None);
        }
    }
    let metadata = match fs::metadata(abs_path) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(path = %abs_path.display(), error = %e, "failed to stat file during scan; skipping");
            return Ok(None);
        }
    };
    let mtime = metadata_mtime(&metadata);
    let mut size = metadata.len();
    let mut too_large = size > MAX_INDEXED_BYTES;
    // The file's identity (inode and volume) comes from the same `stat`
    // as its size, so it is there even for a file over the cap. The hash
    // is filled in below, from the bytes each branch reads.
    let mut stamp = ContentStamp::of(&metadata);

    // The kind comes from the name and the first 8 KB, for a too-large
    // file too (G7: it keeps its real kind). `read_head` is bounded, so
    // this never reads past the sniff window whatever the file's size.
    let head = match file_kind::read_head(abs_path) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(path = %abs_path.display(), error = %e, "failed to read file during scan; skipping");
            return Ok(None);
        }
    };
    let mut kind = file_kind::classify(file_name, &head);
    let mut parsed = None;
    let mut parsed_doc = None;
    // G10: the rows this file adds to the `^^` index, built from the
    // same parse (or the same text) as its other rows and written in
    // the same transaction. Empty for a binary, a too-large or a
    // name-only file.
    let mut index_rows: Vec<IndexRow> = Vec::new();
    if !too_large && kind == FileKind::Document {
        // G5: a docx, pptx or PDF is read whole (bounded by the cap) and
        // handed to the document parser. One that cannot be read stays
        // a `document` unit by name only, with one warning (E4); it
        // never fails the scan.
        let bytes = match read_capped(abs_path) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(path = %abs_path.display(), error = %e, "failed to read file during scan; skipping");
                return Ok(None);
            }
        };
        size = bytes.len() as u64;
        if size > MAX_INDEXED_BYTES {
            // Grew past the cap between the stat and the read.
            too_large = true;
        } else {
            stamp.set_hash(&bytes);
            parsed_doc = parse_document(abs_path, &bytes);
        }
    }
    // G19: size and mtime from before the read, for the check just
    // before a duplicate ID rename. Taken only for a file the cache has
    // block IDs for: no other file can be renamed.
    // A file whose rename was given up on at the last try (and so was
    // indexed with its duplicate) plans against the IDs it had before
    // that edit, not against the cache's rows, which now hold the ID
    // twice.
    let given_up = dup.and_then(|_| dup_ids::given_up_ids(cache.path(), source_id, &rel_path));
    let dup = dup.filter(|d| !d.cached.is_empty() || given_up.is_some());
    let fingerprint = dup.as_ref().and_then(|d| d.fs.fingerprint(abs_path).ok());
    if !too_large && matches!(kind, FileKind::Prose | FileKind::Code) {
        let bytes = match read_capped(abs_path) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(path = %abs_path.display(), error = %e, "failed to read file during scan; skipping");
                return Ok(None);
            }
        };
        size = bytes.len() as u64;
        if size > MAX_INDEXED_BYTES {
            // Grew past the cap between the stat and the read.
            too_large = true;
        } else {
            stamp.set_hash(&bytes);
            match parse_file(kind, abs_path, file_name, &head, &bytes) {
                Ok(Some((unit, rows))) => {
                    // G19: an ID the file had in the cache that an
                    // edit made appear again is renamed on disk, and
                    // the file is read again (once: no context the
                    // second time) so the rows hold the new ID.
                    if let (Some(d), Ok(text)) = (&dup, std::str::from_utf8(&bytes)) {
                        let lang = file_kind::language_for(file_name, &head);
                        let parse = |t: &str| match (kind, lang) {
                            (FileKind::Code, Some(lang)) => {
                                tephra_parser::parse_code_unit(abs_path, lang, t)
                            }
                            _ => tephra_parser::parse_unit(abs_path, t),
                        };
                        let unit_id = || {
                            let name = cache
                                .list_sources()
                                .ok()
                                .and_then(|all| all.into_iter().find(|s| s.id == source_id))
                                .map_or_else(|| source_id.to_string(), |s| s.name);
                            format!("@{name}:{rel_path}")
                        };
                        let cached = given_up.as_deref().unwrap_or(d.cached);
                        let fixed = dup_ids::fix_file(
                            d.fs,
                            abs_path,
                            &unit_id,
                            text,
                            fingerprint,
                            &unit,
                            &rows,
                            cached,
                            &parse,
                            &mut rand::thread_rng(),
                        );
                        match fixed {
                            Fixed::Renamed(_) => {
                                dup_ids::forget_given_up(cache.path(), source_id, &rel_path);
                                return write_unit(cache, source_id, root, abs_path, None);
                            }
                            Fixed::Deferred if d.can_defer => {
                                d.deferred.set(true);
                                return Ok(None);
                            }
                            Fixed::Deferred => {
                                // The last try: the file is indexed with
                                // its duplicate below, so keep what the
                                // cache held, or the planner would take
                                // the ID for an old duplicate (E7) and
                                // never rename it.
                                dup_ids::remember_given_up(
                                    cache.path(),
                                    source_id,
                                    &rel_path,
                                    cached,
                                );
                            }
                            Fixed::Untouched => {
                                dup_ids::forget_given_up(cache.path(), source_id, &rel_path);
                            }
                        }
                    }
                    parsed = Some(unit);
                    index_rows = rows;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(path = %abs_path.display(), error = %e, kind = kind.as_str(), "file is not valid UTF-8; indexed by name only as binary");
                    kind = FileKind::Binary;
                }
            }
        }
    }
    if !too_large && kind == FileKind::TextOther {
        // G6/G10: a text file of an unknown type is searched by its
        // blocks of text, split on blank lines. It is still a
        // `text-other` unit with no links, symbols or headings. Bytes
        // that are not UTF-8 give no rows (the kind is the sniff's,
        // and stays so).
        match read_capped(abs_path) {
            Ok(bytes) => {
                size = bytes.len() as u64;
                if size > MAX_INDEXED_BYTES {
                    too_large = true;
                } else {
                    stamp.set_hash(&bytes);
                    if let Some(text) = text_of(&bytes) {
                        index_rows = tephra_parser::text_other_rows(&text);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(path = %abs_path.display(), error = %e, "failed to read file during scan; skipping");
                return Ok(None);
            }
        }
    }
    if !too_large && stamp.hash.is_none() {
        // No branch above read this file (a binary: it is indexed by
        // name only, so nothing parsed it). Read it for its hash alone. A
        // prose or code file found not to be UTF-8 was hashed already,
        // from the bytes it was read as. A read that fails costs the hash
        // and nothing else: the file is still indexed by name.
        match read_capped(abs_path) {
            Ok(bytes) if bytes.len() as u64 > MAX_INDEXED_BYTES => {
                // Grew past the cap between the stat and the read.
                size = bytes.len() as u64;
                too_large = true;
            }
            Ok(bytes) => {
                size = bytes.len() as u64;
                stamp.set_hash(&bytes);
            }
            Err(e) => {
                tracing::warn!(path = %abs_path.display(), error = %e, "failed to read file for its content hash; indexed without one");
            }
        }
    }
    // Re-stat after the last read: identity and hash must describe the
    // same file (see `ContentStamp::settle`).
    if !stamp.settle(fs::metadata(abs_path).ok().as_ref()) {
        tracing::warn!(
            path = %abs_path.display(),
            "file was replaced while it was being read; indexed without a content hash"
        );
    }
    if too_large {
        tracing::info!(
            path = %abs_path.display(),
            size_bytes = size,
            limit_bytes = MAX_INDEXED_BYTES,
            "file is over the size limit; indexed by name only"
        );
    }

    // R15: delete any existing row for this path before inserting the
    // freshly built one, so this is always an upsert.
    delete_existing_unit(cache, source_id, &rel_path)?;

    let mut stats = ScanStats {
        files_seen: 0,
        files_ignored: 0,
        units_written: 1,
        links_written: 0,
        tags_written: 0,
        blocks_written: 0,
    };

    if let Some(doc) = &parsed_doc {
        return write_document(cache, source_id, &rel_path, mtime, size, &stamp, doc, stats)
            .map(Some);
    }

    let Some(parsed) = parsed else {
        let unit_id = cache.insert_unit(&NewUnit {
            source_id,
            rel_path: &rel_path,
            mtime,
            frontmatter_json: None,
            kind: kind.as_str(),
            size: Some(size as i64),
            too_large,
            hash: stamp.hash.as_deref(),
            inode: stamp.inode,
            device: stamp.device,
        })?;
        insert_index_rows(cache, unit_id, &index_rows)?;
        return Ok(Some(stats));
    };

    // E7: an ID that appears twice is stored twice (below) and
    // reported here. E12: so is a code parse that was given up on.
    // The one write a scan makes is G19's rename of an ID an edit made
    // appear again (above, in the parse step, before this point); a
    // duplicate that was there when the file was first scanned is never
    // written.
    for diag in &parsed.diagnostics {
        match diag.kind {
            tephra_parser::DiagnosticKind::DuplicateBlockId => tracing::warn!(
                path = %abs_path.display(),
                line = diag.line,
                "{}",
                diag.message
            ),
            tephra_parser::DiagnosticKind::ParseTimeout
            | tephra_parser::DiagnosticKind::ParseSkippedTooLarge
            | tephra_parser::DiagnosticKind::ParseFailed
            | tephra_parser::DiagnosticKind::SyntaxErrors => tracing::warn!(
                path = %abs_path.display(),
                "{}",
                diag.message
            ),
            _ => {}
        }
    }

    let mut new_unit = parsed.to_new_unit(source_id, &rel_path, mtime);
    // `to_new_unit` says `prose`; a code unit says `code`.
    new_unit.kind = kind.as_str();
    new_unit.size = Some(size as i64);
    stamp.apply(&mut new_unit);
    let unit_id = cache.insert_unit(&new_unit)?;

    for link in parsed.to_new_links(unit_id) {
        cache.insert_link(&link)?;
        stats.links_written += 1;
    }
    for tag in parsed.to_new_tags(unit_id) {
        cache.insert_tag(&tag)?;
        stats.tags_written += 1;
    }
    // A code file's symbols go in first: its `^id` block rows name the
    // symbol that owns them (G13). Prose has none.
    let mut symbol_ids = Vec::with_capacity(parsed.symbols.len());
    for symbol in parsed.to_new_symbols(unit_id) {
        symbol_ids.push(cache.insert_symbol(&symbol)?);
    }
    for block in parsed.to_new_blocks_with_symbols(unit_id, &symbol_ids) {
        cache.insert_block(&block)?;
        stats.blocks_written += 1;
    }
    // Headings feed the listing's prose title (first heading when the
    // frontmatter has none). `delete_unit` removes them with the row.
    for heading in parsed.to_new_headings(unit_id) {
        cache.insert_heading(&heading)?;
    }
    insert_index_rows(cache, unit_id, &index_rows)?;

    Ok(Some(stats))
}

/// Writes the unit of one REMOTE file from the `bytes` the first index read
/// through the API: the same kind rules and the same parsers as
/// [`write_unit`] (links, tags, blocks, headings, symbols, the `^^` rows,
/// a document's text layer), with nothing read from a disk. The bytes are
/// the caller's and are dropped by it; only the rows and the content hash
/// are kept. `rel_path` is the path in the repository.
///
/// The kind comes from the name and the first bytes, as for a local file,
/// so a file the listing could only call `text-other` by its name becomes
/// `code`, or `binary` (NUL bytes, not UTF-8), here. A file whose bytes are
/// not valid text is kept by name as `binary`. Writes no file anywhere and
/// edits nothing: there is no duplicate-ID rename for a file that cannot be
/// written to (F2).
pub(crate) fn write_remote_unit(
    cache: &Cache,
    source_id: i64,
    rel_path: &str,
    bytes: &[u8],
) -> Result<ScanStats, ScanError> {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let abs_path = Path::new(rel_path);
    let size = bytes.len() as u64;
    let head = &bytes[..bytes.len().min(file_kind::SNIFF_BYTES + 1)];
    let mut kind = file_kind::classify(file_name, head);
    let mut stamp = ContentStamp::default();
    stamp.set_hash(bytes);

    let mut parsed = None;
    let mut parsed_doc = None;
    let mut index_rows: Vec<IndexRow> = Vec::new();
    match kind {
        FileKind::Document => parsed_doc = parse_document(abs_path, bytes),
        FileKind::Prose | FileKind::Code => {
            match parse_file(kind, abs_path, file_name, head, bytes) {
                Ok(Some((unit, rows))) => {
                    parsed = Some(unit);
                    index_rows = rows;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(path = %rel_path, error = %e, kind = kind.as_str(), "remote file is not valid UTF-8; indexed by name only as binary");
                    kind = FileKind::Binary;
                }
            }
        }
        FileKind::TextOther => {
            if let Some(text) = text_of(bytes) {
                index_rows = tephra_parser::text_other_rows(&text);
            }
        }
        FileKind::Binary => {}
    }

    delete_existing_unit(cache, source_id, rel_path)?;
    let mut stats = ScanStats {
        files_seen: 0,
        files_ignored: 0,
        units_written: 1,
        links_written: 0,
        tags_written: 0,
        blocks_written: 0,
    };
    if let Some(doc) = &parsed_doc {
        return write_document(cache, source_id, rel_path, None, size, &stamp, doc, stats);
    }
    let Some(parsed) = parsed else {
        let unit_id = cache.insert_unit(&NewUnit {
            source_id,
            rel_path,
            mtime: None,
            frontmatter_json: None,
            kind: kind.as_str(),
            size: Some(size as i64),
            too_large: false,
            hash: stamp.hash.as_deref(),
            inode: None,
            device: None,
        })?;
        insert_index_rows(cache, unit_id, &index_rows)?;
        return Ok(stats);
    };
    let mut new_unit = parsed.to_new_unit(source_id, rel_path, None);
    new_unit.kind = kind.as_str();
    new_unit.size = Some(size as i64);
    stamp.apply(&mut new_unit);
    let unit_id = cache.insert_unit(&new_unit)?;
    for link in parsed.to_new_links(unit_id) {
        cache.insert_link(&link)?;
        stats.links_written += 1;
    }
    for tag in parsed.to_new_tags(unit_id) {
        cache.insert_tag(&tag)?;
        stats.tags_written += 1;
    }
    let mut symbol_ids = Vec::with_capacity(parsed.symbols.len());
    for symbol in parsed.to_new_symbols(unit_id) {
        symbol_ids.push(cache.insert_symbol(&symbol)?);
    }
    for block in parsed.to_new_blocks_with_symbols(unit_id, &symbol_ids) {
        cache.insert_block(&block)?;
        stats.blocks_written += 1;
    }
    for heading in parsed.to_new_headings(unit_id) {
        cache.insert_heading(&heading)?;
    }
    insert_index_rows(cache, unit_id, &index_rows)?;
    Ok(stats)
}

/// The text of a file's `bytes`: UTF-16 with a BOM decoded, else strict
/// UTF-8. `None` when it is neither.
fn text_of(bytes: &[u8]) -> Option<std::borrow::Cow<'_, str>> {
    match file_kind::decode_utf16_with_bom(bytes) {
        Some(text) => Some(std::borrow::Cow::Owned(text)),
        None => std::str::from_utf8(bytes)
            .ok()
            .map(std::borrow::Cow::Borrowed),
    }
}

/// Writes `rows` as `unit_id`'s `^^` index rows (G10), in the caller's
/// transaction: the same one that wrote the unit row, so a reader never
/// sees a unit without its rows or rows without its unit, and
/// `delete_existing_unit` (the next write of this path) removes them
/// with the unit.
fn insert_index_rows(cache: &Cache, unit_id: i64, rows: &[IndexRow]) -> Result<(), ScanError> {
    if rows.is_empty() {
        return Ok(());
    }
    let new_rows: Vec<NewFtsRow<'_>> = rows
        .iter()
        .map(|r| NewFtsRow {
            kind: r.kind,
            line: r.line,
            block_id: r.block_id.as_deref(),
            name: r.name.as_deref(),
            label: r.label.as_deref(),
            place: r.place,
            place_n: r.place_n,
            idx: r.idx,
            text: &r.text,
        })
        .collect();
    cache.insert_fts_rows(unit_id, &new_rows)?;
    Ok(())
}

/// Parses a `document` file's bytes. `None` means the unit is kept by
/// name only: the document could not be read (corrupt, encrypted) or
/// has no text layer, and one warning names the path and the reason
/// (E4). Never fails the scan and never panics.
fn parse_document(abs_path: &Path, bytes: &[u8]) -> Option<tephra_parser::ParsedDocument> {
    match tephra_parser::parse_document_bytes(abs_path, bytes) {
        Ok(doc) => {
            if let Some(diag) = doc
                .diagnostics
                .iter()
                .find(|d| d.kind == tephra_parser::DiagnosticKind::NoTextLayer)
            {
                tracing::warn!(
                    path = %abs_path.display(),
                    reason = "no text layer",
                    "{}",
                    diag.message
                );
                return None;
            }
            Some(doc)
        }
        Err(e) => {
            tracing::warn!(
                path = %abs_path.display(),
                reason = %e,
                "document could not be read; indexed by name only"
            );
            None
        }
    }
}

/// Writes a parsed document's unit row with its links, headings and
/// paragraph rows (G5), in the same transaction as every other write of
/// the chunk. The paragraphs go into `blocks` with no `block_id`; their
/// `line` is the page, slide or paragraph number. They also go into the
/// `^^` index (G10) with that place and their position within it.
/// Nothing is written to the document itself (F4).
#[allow(clippy::too_many_arguments)]
fn write_document(
    cache: &Cache,
    source_id: i64,
    rel_path: &str,
    mtime: Option<i64>,
    size: u64,
    stamp: &ContentStamp,
    doc: &tephra_parser::ParsedDocument,
    mut stats: ScanStats,
) -> Result<ScanStats, ScanError> {
    let mut new_unit = doc.to_new_unit(source_id, rel_path, mtime);
    new_unit.kind = FileKind::Document.as_str();
    new_unit.size = Some(size as i64);
    stamp.apply(&mut new_unit);
    let unit_id = cache.insert_unit(&new_unit)?;
    for link in doc.to_new_links(unit_id) {
        cache.insert_link(&link)?;
        stats.links_written += 1;
    }
    for heading in doc.to_new_headings(unit_id) {
        cache.insert_heading(&heading)?;
    }
    for block in doc.to_new_blocks(unit_id) {
        cache.insert_block(&block)?;
        stats.blocks_written += 1;
    }
    insert_index_rows(cache, unit_id, &doc.index_rows())?;
    Ok(stats)
}

/// The one dispatch from a file's kind to its parser. `bytes` is the
/// whole file, `head` its first bytes (what [`file_kind::classify`]
/// saw). `Ok(None)` is a kind this does not parse (or a code file with
/// no grammar, which `classify` never produces). `Err` carries the
/// reason the bytes are not text; the caller then stores the file as
/// `binary`. `Ok(Some((unit, rows)))` is the parse and the `^^` index
/// rows ([`IndexRow`]) built from it and the text it was parsed from.
///
/// - `Prose`: `parse_unit`, after decoding a UTF-16 file with a BOM,
///   else on strict UTF-8.
/// - `Code`: `parse_code_unit` in the language the name or shebang
///   gives ([`file_kind::language_for`]), on strict UTF-8.
///
/// Used by every write path ([`write_unit`] is the only caller), so a
/// file is parsed the same way in a full scan, a rescan and the
/// watcher's batch.
fn parse_file(
    kind: FileKind,
    abs_path: &Path,
    file_name: &str,
    head: &[u8],
    bytes: &[u8],
) -> Result<Option<(tephra_parser::ParsedUnit, Vec<IndexRow>)>, String> {
    match kind {
        FileKind::Prose => {
            let text = match file_kind::decode_utf16_with_bom(bytes) {
                Some(text) => std::borrow::Cow::Owned(text),
                None => std::borrow::Cow::Borrowed(std::str::from_utf8(bytes).map_err(|e| {
                    tephra_parser::InvalidUtf8 {
                        valid_up_to: e.valid_up_to(),
                    }
                    .to_string()
                })?),
            };
            let unit = tephra_parser::parse_unit(abs_path, &text);
            let rows = unit.index_rows(&text);
            Ok(Some((unit, rows)))
        }
        FileKind::Code => {
            let Some(lang) = file_kind::language_for(file_name, head) else {
                return Ok(None);
            };
            let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
            let unit = tephra_parser::parse_code_unit(abs_path, lang, text);
            let rows = unit.index_rows(text);
            Ok(Some((unit, rows)))
        }
        // A document goes through `parse_document` instead: its bytes
        // are not text, so it has no `ParsedUnit`. A `text-other` file
        // is read for its index rows in `write_unit`.
        FileKind::Document | FileKind::TextOther | FileKind::Binary => Ok(None),
    }
}

/// Whether the file at `abs` is called `rel` on disk, as far as a disk
/// that ignores case can tell: a path whose spelling differs from the
/// real one only in ASCII case (`plan.md` for `Plan.md`) is not. The
/// real spelling comes from `canonicalize`, which gives the case the
/// directory holds on macOS and Windows, and the path itself on a disk
/// that keeps case (where every stat that succeeds is exact). Anything
/// else (a failed lookup, a different normalisation of the same name, a
/// path that is not under `rel`'s shape) says the path is fine: this
/// only ever rules out the one case it names.
fn is_spelled_as_on_disk(_root: &Path, abs: &Path, rel: &str) -> bool {
    let Ok(real) = fs::canonicalize(abs) else {
        return true;
    };
    let wanted: Vec<&str> = rel.split('/').collect();
    let real_parts: Vec<std::borrow::Cow<'_, str>> = real
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    if real_parts.len() < wanted.len() {
        return true;
    }
    let tail = &real_parts[real_parts.len() - wanted.len()..];
    wanted
        .iter()
        .zip(tail)
        .all(|(w, r)| *w == r.as_ref() || !w.eq_ignore_ascii_case(r))
}

/// Deletes the one unit row at `source_id`/`rel_path` (if any) and
/// its cascading links/tags/blocks, via `cache`'s typed helpers.
/// Returns whether a row actually existed to delete.
fn delete_existing_unit(cache: &Cache, source_id: i64, rel_path: &str) -> Result<bool, ScanError> {
    if let Some(existing) = cache.get_unit_by_rel_path(source_id, rel_path)? {
        cache.delete_unit(existing.id)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// One cached row of a source whose scan is being resumed.
struct ResumeRow {
    id: i64,
    size: Option<i64>,
    mtime: Option<i64>,
    /// A provisional row restored across a rebuild: always indexed again.
    provisional: bool,
}

/// What an incremental walk (a scan resumed after a restart, G4) knows
/// about the rows the interrupted run already wrote.
struct ResumeState {
    /// The cached rows of the source the walk has not met yet, by
    /// `rel_path`. A file the walk meets and finds unchanged leaves it;
    /// what is left at the end is gone from disk or ignored now.
    unmet: HashMap<String, ResumeRow>,
    /// Set when the walk could not list something below the root: a row
    /// it did not meet may still be on disk, so none is pruned.
    incomplete: bool,
}

/// How many rows one pruning transaction deletes (F3).
const PRUNE_CHUNK_SIZE: usize = 250;

fn load_resume_state(cache: &Cache, source_id: i64) -> Result<ResumeState, ScanError> {
    let mut stmt = cache.connection().prepare(
        "SELECT id, rel_path, size, mtime, needs_rescan FROM units WHERE source_id = ?1",
    )?;
    let rows = stmt.query_map([source_id], |r| {
        Ok((
            r.get::<_, String>(1)?,
            ResumeRow {
                id: r.get(0)?,
                size: r.get(2)?,
                mtime: r.get(3)?,
                provisional: r.get(4)?,
            },
        ))
    })?;
    let mut unmet = HashMap::new();
    for row in rows {
        let (path, row) = row?;
        unmet.insert(path, row);
    }
    Ok(ResumeState {
        unmet,
        incomplete: false,
    })
}

/// Whether the file at `abs` still has the size and modification time its
/// cached `row` was indexed with (so it need not be read again).
fn unchanged_since(row: &ResumeRow, abs: &Path) -> bool {
    if row.provisional || row.size.is_none() {
        return false;
    }
    match fs::symlink_metadata(abs) {
        Ok(m) if m.file_type().is_symlink() => return false,
        Ok(_) => {}
        Err(_) => return false,
    }
    match fs::metadata(abs) {
        Ok(m) => i64::try_from(m.len()).ok() == row.size && metadata_mtime(&m) == row.mtime,
        Err(_) => false,
    }
}

/// Deletes the rows an incremental walk did not meet, in transactions of
/// [`PRUNE_CHUNK_SIZE`] rows with a pause between them (F3), stopping at
/// the next chunk once `ctl` is cancelled. Nothing is deleted when the
/// walk could not list part of the tree.
fn prune_unmet(
    cache: &Cache,
    gate: &WriterGate,
    resume: ResumeState,
    ctl: &ScanControl<'_>,
) -> Result<usize, ScanError> {
    if resume.incomplete {
        if !resume.unmet.is_empty() {
            tracing::warn!(
                rows = resume.unmet.len(),
                "the resumed walk could not list part of the tree; keeping the rows it did not meet"
            );
        }
        return Ok(0);
    }
    let ids: Vec<i64> = resume.unmet.into_values().map(|r| r.id).collect();
    for chunk in ids.chunks(PRUNE_CHUNK_SIZE) {
        if ctl.cancelled() {
            return Err(ScanError::Cancelled);
        }
        let (permit, tx) = open_chunk(cache, gate)?;
        for id in chunk {
            cache.delete_unit(*id)?;
        }
        tx.commit()?;
        drop(permit);
        std::thread::sleep(CHUNK_YIELD);
    }
    Ok(ids.len())
}

/// Shared walk core for [`scan_source`] and [`rescan_source`]: walks
/// `root` (streaming — see the module doc and E1), applying `ignore`
/// before descending into any directory so an ignored subtree's files
/// are never even listed, let alone parsed. Every non-ignored
/// file is classified and written via `cache`; only prose files
/// (links, tags, blocks) and code files (comment/docstring links) are
/// parsed (G2, G4).
///
/// A single unreadable directory entry (e.g. a permission-denied
/// subdirectory) is logged and skipped rather than aborting the whole
/// walk (R2) — the same "log and keep going" treatment
/// [`write_unit`] already gives one unreadable file. The one exception
/// is the root itself: if it cannot be listed because of a permission
/// error the walk returns [`ScanError::PermissionDenied`] instead of
/// finishing "empty" (E13), so a forced rescan never wipes the cached
/// rows of a source the OS merely refuses to show it.
///
/// This never collects the full file list into memory at once: the
/// `walkdir::WalkDir` iterator yields one entry at a time, and each
/// file's rows are written to the cache before moving to the next —
/// peak memory is bounded by one file's content plus its parsed
/// structures, not by the size of the source tree.
///
/// `first_chunk` is the already-open gate permit and transaction this
/// walk's first chunk writes into (so a caller, e.g.
/// [`rescan_source`], can fold a preceding delete into that same
/// first chunk); every [`SCAN_COMMIT_CHUNK_SIZE`]th file commits it,
/// releases the gate permit, and reacquires a fresh one for the next
/// chunk (R11/R18 — see the module doc comment for the full
/// rationale), and the final (possibly partial) chunk is committed
/// (and its permit released) once the walk is exhausted.
// `ctl` (PR-2) is the one argument over clippy's limit; the walk's inputs
// are each a distinct piece of the scan, not a group worth a struct.
#[allow(clippy::too_many_arguments)]
fn walk_and_write(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    ignore: &IgnoreRules,
    gate: &WriterGate,
    first_chunk: (WriterGateGuard<'_>, Transaction<'_>),
    dup: Option<DupSource<'_>>,
    ctl: Option<&ScanControl<'_>>,
    mut resume: Option<&mut ResumeState>,
) -> Result<ScanStats, ScanError> {
    let mut stats = ScanStats::default();
    let (mut permit, mut tx) = (Some(first_chunk.0), Some(first_chunk.1));
    let mut since_commit: usize = 0;

    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if !entry.file_type().is_dir() {
                return true;
            }
            let rel = match entry.path().strip_prefix(root) {
                Ok(r) => r,
                Err(_) => return true,
            };
            !ignore.is_ignored(rel)
        });

    for entry in walker {
        // A cancelled background scan stops before the next file: the
        // open chunk is dropped (rolled back) with this return.
        if ctl.is_some_and(|c| c.cancelled()) {
            return Err(ScanError::Cancelled);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // E13: the root itself refusing to be listed must not
                // read as "the folder is empty". Stop before anything
                // is committed past what the caller already holds in
                // its open first chunk (dropped, so rolled back, on
                // this return): the cached rows stay as they were.
                if walk_error_is_root_permission_denied(&e) {
                    return Err(ScanError::PermissionDenied(root.to_path_buf()));
                }
                // A background scan whose root vanished is not a scan of
                // an empty folder either: it fails, and the registry
                // marks the source offline.
                if ctl.is_some() && walk_error_is_root_gone(&e) {
                    return Err(ScanError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("the source root {} is gone", root.display()),
                    )));
                }
                tracing::warn!(error = %e, "failed to walk a directory entry during scan; skipping");
                if let Some(resume) = resume.as_deref_mut() {
                    resume.incomplete = true;
                }
                continue;
            }
        };
        if entry.file_type().is_dir() {
            continue;
        }

        let rel = match entry.path().strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };

        if let Some(file_name) = entry.path().file_name().and_then(|n| n.to_str()) {
            if refactor::is_stale_temp_file_name(file_name) {
                // The temp file of a rewrite running right now in this
                // process is not stale: leave it for its writer, who
                // renames it into place.
                if refactor::is_live_temp(entry.path()) {
                    continue;
                }
                // R3 review finding: a process killed between
                // `rewrite_links_atomic`'s `write_new` and `rename`
                // can leave one of these behind in the user's own
                // source tree forever, since nothing else ever
                // revisits it. Every full walk — `register`'s
                // initial scan and every `rescan` — already visits
                // every file here anyway, so sweep any stale one away
                // now rather than leaving it on disk indefinitely or
                // indexing it as if it were real note content.
                match fs::remove_file(entry.path()) {
                    Ok(()) => tracing::info!(
                        path = %entry.path().display(),
                        "removed a stale refactor temp file left behind by a killed apply_refactor"
                    ),
                    Err(e) => tracing::warn!(
                        path = %entry.path().display(),
                        error = %e,
                        "failed to remove a stale refactor temp file"
                    ),
                }
                continue;
            }
        }

        stats.files_seen += 1;
        if ignore.is_ignored(rel) {
            stats.files_ignored += 1;
            continue;
        }
        // A resumed scan (G4) leaves a file alone whose cached row still
        // has its size and modification time; it is counted as done.
        if let Some(resume) = resume.as_deref_mut() {
            if let Some(row) =
                to_rel_string(root, entry.path()).and_then(|rel| resume.unmet.remove(&rel))
            {
                if unchanged_since(&row, entry.path()) {
                    if let Some(ctl) = ctl {
                        ctl.file_done();
                    }
                    continue;
                }
            }
        }
        let ctx = dup.and_then(|d| {
            let cached = d.cached.get(&to_rel_string(root, entry.path())?)?;
            Some(DupCtx {
                fs: d.fs,
                cached,
                can_defer: true,
                deferred: std::cell::Cell::new(false),
            })
        });
        let written = write_unit(cache, source_id, root, entry.path(), ctx.as_ref())?;
        if ctx.as_ref().is_some_and(|c| c.deferred.get()) {
            // Not indexed: the rescan's rows for it were cleared, so
            // the walk leaves it out and the rescan retries it after
            // this walk commits (with the same cached IDs).
            if let Some(d) = dup {
                d.deferred.borrow_mut().push(entry.path().to_path_buf());
            }
        } else if let Some(file_stats) = written {
            stats.accumulate(file_stats);
        }
        if let Some(ctl) = ctl {
            ctl.file_done();
        }

        since_commit += 1;
        if since_commit >= SCAN_COMMIT_CHUNK_SIZE {
            tx.take()
                .expect("a transaction is always open mid-walk")
                .commit()?;
            // R18: drop this chunk's gate permit only after the
            // commit lands — releasing it wakes the next in-process
            // writer waiting on this database (if any) immediately
            // and deterministically, with no sleep or poll needed on
            // either side (see `crate::writer_gate`'s module doc
            // comment).
            drop(permit.take());
            if let Some(ctl) = ctl {
                // F3/G6: a background scan gives readers and other
                // writers a real turn between chunks, and a test can hold
                // it here.
                std::thread::sleep(CHUNK_YIELD);
                if let Some(on_chunk) = ctl.on_chunk {
                    on_chunk(ctl.done.load(Ordering::SeqCst));
                }
            }
            let (next_permit, next_tx) = open_chunk(cache, gate)?;
            permit = Some(next_permit);
            tx = Some(next_tx);
            since_commit = 0;
        }
    }

    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(stats)
}

/// Whether a walk error is the walk's own root (depth 0) failing because
/// it is gone.
fn walk_error_is_root_gone(err: &walkdir::Error) -> bool {
    err.depth() == 0
        && err
            .io_error()
            .is_some_and(|io| io.kind() == io::ErrorKind::NotFound)
}

/// Whether a walk error is the walk's own root (depth 0) failing with a
/// permission error, as opposed to one unreadable subdirectory or file
/// further down (which is logged and skipped, E1/R2).
fn walk_error_is_root_permission_denied(err: &walkdir::Error) -> bool {
    err.depth() == 0
        && err
            .io_error()
            .is_some_and(|io| io.kind() == io::ErrorKind::PermissionDenied)
}

/// Sweeps every stale `.{original-file-name}.tephra-tmp-{n}` leftover
/// (see [`refactor::is_stale_temp_file_name`]) out of `root`, without
/// touching the cache at all — a plain filesystem walk, safe to call
/// with no open transaction and no `WriterGate` permit held.
///
/// R8 review finding: the only sweep that previously existed ran
/// inside [`walk_and_write`] above, so it only ever happened on
/// `source.register`'s initial scan or a `source.rescan` — neither of
/// which a plain daemon restart performs (`SourceRegistry::new` only
/// re-reads the existing cache rows; it never walks the filesystem,
/// and re-registering an already-registered source is refused). A
/// file left behind by a process killed between `write_new` and
/// `rename` in `crate::refactor::rewrite_links_atomic_with` therefore
/// survived a restart indefinitely, with no RPC call able to trigger
/// a sweep either. This is meant to be called once per registered
/// source at daemon startup (see `main.rs`), independent of
/// `register`/`rescan`.
///
/// Directory-level ignore rules ([`IgnoreRules::is_ignored`]) are
/// still honored for *pruning which directories are even walked*
/// (consistent with, and for the same performance reason as,
/// [`walk_and_write`]'s own walk) — but a stale temp file is removed
/// purely by its own name, never gated on whether the file itself
/// would be ignored, since it was never real note content to begin
/// with.
pub fn sweep_stale_temp_files(root: &Path) -> io::Result<usize> {
    let ignore = IgnoreRules::load(root)?;
    let mut removed = 0usize;

    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if !entry.file_type().is_dir() {
                return true;
            }
            let rel = match entry.path().strip_prefix(root) {
                Ok(r) => r,
                Err(_) => return true,
            };
            !ignore.is_ignored(rel)
        });

    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "failed to walk a directory entry while sweeping stale refactor temp files; skipping");
                continue;
            }
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let Some(file_name) = entry.path().file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !refactor::is_stale_temp_file_name(file_name) || refactor::is_live_temp(entry.path()) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {
                removed += 1;
                tracing::info!(
                    path = %entry.path().display(),
                    "removed a stale refactor temp file left behind by a killed apply_refactor"
                );
            }
            Err(e) => tracing::warn!(
                path = %entry.path().display(),
                error = %e,
                "failed to remove a stale refactor temp file"
            ),
        }
    }

    Ok(removed)
}

/// Records "scan started" for `source_id` (E11) in its own committed
/// write, *before* the scan's first chunk opens — so a process killed
/// at any point from here on, even before that first chunk commits,
/// leaves the source marked unfinished. Takes the writer gate like
/// every other write so it never races an in-process chunk.
fn record_scan_started(cache: &Cache, gate: &WriterGate, source_id: i64) -> Result<(), ScanError> {
    retry_on_busy(|| {
        let _permit = gate.acquire();
        cache.mark_scan_started(source_id).map_err(ScanError::from)
    })
}

/// Records "scan finished" for `source_id`, only reached once the walk
/// returned `Ok`. A failed or killed scan never gets here, which is
/// what leaves it unfinished.
fn record_scan_finished(cache: &Cache, gate: &WriterGate, source_id: i64) -> Result<(), ScanError> {
    retry_on_busy(|| {
        let _permit = gate.acquire();
        cache.mark_scan_finished(source_id).map_err(ScanError::from)
    })
}

/// `source.register`'s initial full scan (GP2/GP3), against a source
/// with no pre-existing rows. Commits in bounded chunks rather than
/// one transaction for the whole walk (R11 — see the module doc
/// comment).
pub fn scan_source(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    ignore: &IgnoreRules,
) -> Result<ScanStats, ScanError> {
    let gate = writer_gate::for_path(cache.path());
    record_scan_started(cache, &gate, source_id)?;
    let first_chunk = open_chunk(cache, &gate)?;
    let stats = walk_and_write(
        cache,
        source_id,
        root,
        ignore,
        &gate,
        first_chunk,
        None,
        None,
        None,
    )?;
    record_scan_finished(cache, &gate, source_id)?;
    Ok(stats)
}

/// [`scan_source`] as the background local scan worker runs it: the same
/// walk and the same chunked commits, but it stops at the next file once
/// `ctl`'s token is set ([`ScanError::Cancelled`]), moves `ctl`'s progress
/// counters as it goes, pauses briefly after each chunk, and fails when
/// the root went away or became unreadable during the walk (instead of
/// finishing "empty", E13) before it records the scan as finished. With
/// `ctl.incremental` (a scan resumed after a restart) it keeps the rows the
/// interrupted run wrote for files that have not changed and deletes, in
/// batches, the rows of files it no longer meets (see
/// [`ScanControl::incremental`]), never clearing the source in one
/// transaction.
pub fn scan_source_controlled(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    ignore: &IgnoreRules,
    ctl: &ScanControl<'_>,
) -> Result<ScanStats, ScanError> {
    let gate = writer_gate::for_path(cache.path());
    record_scan_started(cache, &gate, source_id)?;
    let mut resume = if ctl.incremental {
        Some(load_resume_state(cache, source_id)?)
    } else {
        None
    };
    let first_chunk = open_chunk(cache, &gate)?;
    let stats = walk_and_write(
        cache,
        source_id,
        root,
        ignore,
        &gate,
        first_chunk,
        None,
        Some(ctl),
        resume.as_mut(),
    )?;
    // The walk skips an unreadable subfolder and goes on, so a root that
    // vanished or was locked after its first listing would read as a
    // finished scan. It must not be recorded as one.
    check_root_listable(root)?;
    if ctl.cancelled() {
        return Err(ScanError::Cancelled);
    }
    if let Some(resume) = resume {
        let pruned = prune_unmet(cache, &gate, resume, ctl)?;
        if pruned > 0 {
            tracing::info!(
                source_id,
                pruned,
                "the resumed scan removed rows of files that are gone or ignored now"
            );
        }
    }
    record_scan_finished(cache, &gate, source_id)?;
    Ok(stats)
}

/// Whether `root` can still be listed: `Err` with the same errors a walk
/// of it would give (`PermissionDenied`, or an I/O `NotFound`).
fn check_root_listable(root: &Path) -> Result<(), ScanError> {
    match fs::read_dir(root) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(1) => {
            Err(ScanError::PermissionDenied(root.to_path_buf()))
        }
        Err(e) => Err(ScanError::Io(e)),
    }
}

/// The ignore-aware pre-count of a background scan: how many files the
/// walk will process (every file that is not ignored and not a stale
/// refactor temp file), found by the same pruned walk but with no read of
/// any file, so `index_total` is known within a second or so on a large
/// source. A snapshot: the walk raises the total if the tree grew since.
/// Stops with [`ScanError::Cancelled`] once `cancel` is set, and fails as
/// the walk does when the root is unreadable or gone.
pub fn count_files(
    root: &Path,
    ignore: &IgnoreRules,
    cancel: &AtomicBool,
) -> Result<usize, ScanError> {
    check_root_listable(root)?;
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if !entry.file_type().is_dir() {
                return true;
            }
            let rel = match entry.path().strip_prefix(root) {
                Ok(r) => r,
                Err(_) => return true,
            };
            !ignore.is_ignored(rel)
        });
    let mut count = 0usize;
    for entry in walker {
        if cancel.load(Ordering::SeqCst) {
            return Err(ScanError::Cancelled);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if walk_error_is_root_permission_denied(&e) {
                    return Err(ScanError::PermissionDenied(root.to_path_buf()));
                }
                if walk_error_is_root_gone(&e) {
                    return Err(ScanError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("the source root {} is gone", root.display()),
                    )));
                }
                continue;
            }
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        if entry
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(refactor::is_stale_temp_file_name)
        {
            continue;
        }
        if ignore.is_ignored(rel) {
            continue;
        }
        count += 1;
    }
    Ok(count)
}

/// `source.rescan`'s forced full re-walk: clears this source's
/// existing rows and re-walks it, with the clear folded into the
/// walk's first committed chunk (R2/R11) — unlike a naive "delete,
/// then scan" pair run as fully separate transactions, a failure
/// before the first chunk commits rolls the delete back too, instead
/// of leaving the source's rows wiped with nothing re-inserted at
/// all. Past that first chunk, later chunks commit independently (R11
/// — see the module doc comment): a failure deep into a very large
/// rescan can still leave the source with only part of its rows
/// restored until the next rescan, a deliberate trade against holding
/// the sole SQLite writer lock for the whole walk.
///
/// G19: the block IDs the rows held before the clear are what tells an
/// ID that an edit made while the daemon was stopped repeated (renamed)
/// from one the file had twice already (left alone). A source with no
/// rows to clear (a schema rebuild emptied it) has none, so nothing is
/// renamed (E7).
pub fn rescan_source(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    ignore: &IgnoreRules,
) -> Result<ScanStats, ScanError> {
    rescan_source_with(cache, source_id, root, ignore, &RealFs)
}

/// [`rescan_source`] with the filesystem a duplicate ID rename writes
/// through injected (a test makes the write fail or the file change).
pub fn rescan_source_with(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    ignore: &IgnoreRules,
    fs_ops: &dyn AtomicFs,
) -> Result<ScanStats, ScanError> {
    let gate = writer_gate::for_path(cache.path());
    record_scan_started(cache, &gate, source_id)?;
    let first_chunk = open_chunk(cache, &gate)?;
    let cached = cached_ids_of_source(cache, source_id)?;
    cache.delete_units_for_source(source_id)?;
    let deferred = std::cell::RefCell::new(Vec::new());
    let mut stats = walk_and_write(
        cache,
        source_id,
        root,
        ignore,
        &gate,
        first_chunk,
        Some(DupSource {
            fs: fs_ops,
            cached: &cached,
            deferred: &deferred,
        }),
        None,
        None,
    )?;
    // A file whose rename could not be written during the walk (another
    // writer held it, or it changed under the read) has no rows yet:
    // try it again, with the IDs the cache held for it before the clear,
    // until it settles. The scan is not finished until then.
    let pending: HashSet<PathBuf> = deferred.into_inner().into_iter().collect();
    if !pending.is_empty() {
        let outcome = settle_deferred(
            pending,
            DEFER_RETRY_DELAY,
            |paths, can_defer| {
                retry_on_busy(|| {
                    apply_change_batch_once(
                        cache,
                        source_id,
                        root,
                        paths,
                        ignore,
                        fs_ops,
                        BatchOpts {
                            can_defer,
                            cached: Some(&cached),
                        },
                    )
                })
            },
            |_| {},
        )?;
        stats.accumulate(outcome.stats);
    }
    record_scan_finished(cache, &gate, source_id)?;
    Ok(stats)
}

/// How many times a file whose duplicate ID rename could not be written
/// yet is tried again, and the pause between tries (about two seconds in
/// all). After the last one the file is indexed as it is, with the
/// duplicate; the IDs the cache held for it are kept in memory
/// ([`dup_ids::remember_given_up`]), so its next re-parse (an edit, a
/// rescan) renames the copy. A restart forgets them, and the file then
/// counts as one scanned with its duplicate (E7).
pub const DEFER_RETRIES: u32 = 8;
pub const DEFER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Runs `attempt` on `changed` and then, until none is left, on the
/// paths it hands back as [`ChangeOutcome::deferred`], pausing `delay`
/// between rounds. `attempt` gets the paths and whether it may defer
/// again: the last round may not, so every file ends up indexed from
/// what is on disk. The pause runs with no lock of the caller's held
/// (`attempt` takes what it needs for one round only). `report` sees
/// every round's outcome as it happens. Returns the rounds merged.
pub fn settle_deferred(
    changed: HashSet<PathBuf>,
    delay: Duration,
    mut attempt: impl FnMut(&HashSet<PathBuf>, bool) -> Result<ChangeOutcome, ScanError>,
    mut report: impl FnMut(&ChangeOutcome),
) -> Result<ChangeOutcome, ScanError> {
    let mut total = ChangeOutcome::default();
    let mut pending = changed;
    for round in 0..=DEFER_RETRIES {
        let can_defer = round < DEFER_RETRIES;
        if !can_defer {
            tracing::warn!(
                paths = ?pending,
                "a duplicate block ID could not be renamed after {DEFER_RETRIES} tries; indexing the file as it is"
            );
        }
        let outcome = attempt(&pending, can_defer)?;
        report(&outcome);
        total.stats.accumulate(outcome.stats);
        total.stats.files_seen += outcome.stats.files_seen;
        total.stats.files_ignored += outcome.stats.files_ignored;
        total.changed_paths.extend(outcome.changed_paths);
        total.vanished.extend(outcome.vanished);
        total.appeared.extend(outcome.appeared);
        if outcome.deferred.is_empty() {
            return Ok(total);
        }
        std::thread::sleep(delay);
        pending = outcome.deferred.into_iter().collect();
    }
    Ok(total)
}

/// Walks an existing directory that arrived as one changed path (a
/// create or a move-in: R4) and upserts every non-ignored
/// file under it, the same way [`walk_and_write`] does for a full
/// scan — except scoped to this one subtree instead of the whole
/// source, and recording every touched absolute path into
/// `touched_paths` so the caller can report exactly what changed.
fn upsert_directory(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    abs_dir: &Path,
    ignore: &IgnoreRules,
    stats: &mut ScanStats,
    found: &mut DirFound<'_>,
) -> Result<(), ScanError> {
    let walker = walkdir::WalkDir::new(abs_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if !entry.file_type().is_dir() {
                return true;
            }
            let rel = match entry.path().strip_prefix(root) {
                Ok(r) => r,
                Err(_) => return true,
            };
            !ignore.is_ignored(rel)
        });

    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "failed to walk a directory change event; skipping entry");
                continue;
            }
        };
        if entry.file_type().is_dir() {
            continue;
        }

        let rel = match entry.path().strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if ignore.is_ignored(rel) {
            stats.files_ignored += 1;
            continue;
        }
        if is_writer_temp_path(entry.path()) {
            continue;
        }
        let rel_path = match to_rel_string(root, entry.path()) {
            Some(r) => r,
            None => continue,
        };

        let had_existing = delete_existing_unit(cache, source_id, &rel_path)?;
        stats.files_seen += 1;
        let mut wrote_unit = false;
        if let Some(file_stats) = write_unit(cache, source_id, root, entry.path(), None)? {
            stats.accumulate(file_stats);
            wrote_unit = true;
        }
        if had_existing || wrote_unit {
            found.touched.push(entry.path().to_path_buf());
        }
        if wrote_unit && !had_existing {
            note_appeared(cache, source_id, &rel_path, found.appeared)?;
        }
    }

    Ok(())
}

/// What [`upsert_directory`] reports back to its batch: the paths it
/// changed, and the files that had no row before.
struct DirFound<'a> {
    touched: &'a mut Vec<PathBuf>,
    appeared: &'a mut Vec<crate::rename_detect::Appeared>,
}

/// Records the file at `rel_path` as new to the index, from the row
/// that was just written for it.
fn note_appeared(
    cache: &Cache,
    source_id: i64,
    rel_path: &str,
    appeared: &mut Vec<crate::rename_detect::Appeared>,
) -> Result<(), ScanError> {
    if let Some(row) = cache.get_unit_by_rel_path(source_id, rel_path)? {
        appeared.push(crate::rename_detect::Appeared {
            // The registry names the source when it takes the facts in.
            source: String::new(),
            path: rel_path.to_string(),
            identity: identity_of(&row),
            hash: row.hash,
            os: None,
        });
    }
    Ok(())
}

/// Records the cached rows of what is about to be deleted: `rel_path`
/// itself, and everything under it when it was a folder.
fn note_vanished(
    cache: &Cache,
    source_id: i64,
    rel_path: &str,
    vanished: &mut Vec<crate::rename_detect::Vanished>,
) -> Result<(), ScanError> {
    let mut rows = cache.units_under_prefix(source_id, rel_path)?;
    if let Some(own) = cache.get_unit_by_rel_path(source_id, rel_path)? {
        rows.insert(0, own);
    }
    vanished.extend(rows.into_iter().map(|row| crate::rename_detect::Vanished {
        source: String::new(),
        identity: identity_of(&row),
        path: row.rel_path,
        hash: row.hash,
        os: None,
    }));
    Ok(())
}

fn identity_of(row: &tephra_cache::UnitRow) -> Option<crate::rename_detect::Identity> {
    match (row.device, row.inode) {
        (Some(device), Some(inode)) => Some(crate::rename_detect::Identity { device, inode }),
        _ => None,
    }
}

/// Whether `path` is named like the temp file of one of Tephra's own
/// atomic rewrites (`.<name>.tephra-tmp-<digits>`).
fn is_writer_temp_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(refactor::is_stale_temp_file_name)
}

/// Applies one debounce-coalesced batch of changed absolute paths
/// (GP6) as a single cache transaction (E5: "coalesces into a single
/// rescan transaction against the cache, never one write per
/// event") — re-parsing and writing only the file(s) that actually
/// changed, never the whole source.
///
/// Each changed path is handled by what it currently is on disk,
/// since a shell `mv` arrives as a bare delete+create rather than a
/// rename the project can tell apart (R4, a team lesson from the
/// Obsidian side of this project too):
/// - An existing regular file: its old row (if any) is replaced by a
///   freshly classified one (and, for a prose or code file, a fresh
///   parse, through the same [`parse_file`] as a full scan), so a
///   file that changed kind leaves no stale rows of its old kind. A
///   file that can't be read is removed and skipped with a warning.
/// - An existing directory (a create or a move-in): walked and every
///   non-ignored file under it is upserted ([`upsert_directory`]) — a
///   directory arriving as a single changed path is otherwise never
///   reconciled at all.
/// - A path that no longer exists (a delete or a move-out): its own
///   row (if any) is deleted, *and* every row whose `rel_path` is
///   nested under it is deleted too — covering a directory that was
///   removed or moved out, whose own files would otherwise be left
///   behind as stale rows forever.
///
/// Retries the whole attempt on `SQLITE_BUSY` (R11 — see the module
/// doc comment) rather than logging and discarding the batch on its
/// first contention with another connection (this source's own
/// in-progress rescan, or another source's scan sharing the same
/// WAL-mode database file): each retried attempt opens its own fresh
/// transaction and starts from this batch's original `changed` set
/// again, so a batch is only ever fully applied once or not at all,
/// never partially re-applied across attempts.
pub fn apply_change_batch(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    changed: &HashSet<PathBuf>,
    ignore: &IgnoreRules,
) -> Result<ChangeOutcome, ScanError> {
    apply_change_batch_with(cache, source_id, root, changed, ignore, &RealFs)
}

/// [`apply_change_batch`] with the filesystem a duplicate block ID
/// rename (G19) writes through injected: a test makes the write fail or
/// the file change between the read and the write. A changed file the
/// cache already has block IDs for is parsed, and an ID it held once that
/// the file now holds again is renamed on disk before the file's rows
/// replace the cached ones; every other file is only read.
pub fn apply_change_batch_with(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    changed: &HashSet<PathBuf>,
    ignore: &IgnoreRules,
    fs_ops: &dyn AtomicFs,
) -> Result<ChangeOutcome, ScanError> {
    apply_change_batch_deferring(cache, source_id, root, changed, ignore, fs_ops, true)
}

/// [`apply_change_batch_with`] where the caller says whether a file whose
/// rename cannot be written yet may be left for another try
/// (`can_defer`, [`ChangeOutcome::deferred`]) or must be indexed as it is
/// on disk. A caller that can try again ([`settle_deferred`]) passes
/// `true` until its last round.
pub fn apply_change_batch_deferring(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    changed: &HashSet<PathBuf>,
    ignore: &IgnoreRules,
    fs_ops: &dyn AtomicFs,
    can_defer: bool,
) -> Result<ChangeOutcome, ScanError> {
    retry_on_busy(|| {
        apply_change_batch_once(
            cache,
            source_id,
            root,
            changed,
            ignore,
            fs_ops,
            BatchOpts {
                can_defer,
                cached: None,
            },
        )
    })
}

/// How one attempt at a batch treats duplicate block IDs.
#[derive(Clone, Copy)]
struct BatchOpts<'a> {
    /// See [`DupCtx`]'s `can_defer`.
    can_defer: bool,
    /// The block IDs to take as the cache's for each file path, in place
    /// of reading the cache: a rescan's retry of a file has no rows of
    /// its own any more, only the IDs the cache held before the clear.
    cached: Option<&'a HashMap<String, Vec<CachedId>>>,
}

/// One attempt at [`apply_change_batch`]'s work, run inside its own
/// `BEGIN IMMEDIATE` transaction (R11): the write lock is acquired up
/// front, before any of this batch's reads (e.g.
/// `delete_existing_unit`'s `get_unit_by_rel_path` lookup), so this
/// never hits the specific "read first, then fail to upgrade to a
/// writer because another connection committed in between" failure
/// mode a `BEGIN DEFERRED` transaction is exposed to.
fn apply_change_batch_once(
    cache: &Cache,
    source_id: i64,
    root: &Path,
    changed: &HashSet<PathBuf>,
    ignore: &IgnoreRules,
    fs_ops: &dyn AtomicFs,
    opts: BatchOpts<'_>,
) -> Result<ChangeOutcome, ScanError> {
    let mut stats = ScanStats::default();
    let mut touched_paths: Vec<PathBuf> = Vec::new();
    let mut deferred_paths: Vec<PathBuf> = Vec::new();
    let mut vanished: Vec<crate::rename_detect::Vanished> = Vec::new();
    let mut appeared: Vec<crate::rename_detect::Appeared> = Vec::new();

    // Brackets the whole batch in one BEGIN IMMEDIATE/COMMIT (E5):
    // `cache`'s typed insert/delete helpers below still operate
    // through `cache`'s own `&self` methods, but since those execute
    // against the very same underlying SQLite connection this
    // transaction guard was opened on, every one of them runs inside
    // it. Dropped without `commit()` (e.g. via an early `?` return
    // below) rolls the whole batch back instead of leaving a partial
    // write.
    //
    // Acquired through the writer gate (R18), not held across
    // `retry_on_busy`'s retries: this function's own `?` returns drop
    // the permit immediately on any failure, before `retry_on_busy`
    // sleeps and tries again, so a batch stuck retrying past a
    // genuinely busy database never also blocks another source's
    // unrelated writes for the whole retry window.
    let gate = writer_gate::for_path(cache.path());
    let permit = gate.acquire();
    let tx_guard = begin_immediate(cache)?;

    for abs_path in changed {
        let rel_path = match to_rel_string(root, abs_path) {
            Some(r) => r,
            None => continue,
        };
        let rel = Path::new(&rel_path);
        if ignore.is_ignored(rel) {
            stats.files_ignored += 1;
            continue;
        }
        // A temp file of one of Tephra's own atomic writes. It is on its
        // way to being renamed over the real file, which has its own
        // event, so it is never a unit: indexing it would report it as a
        // change (and a new file to pair with a vanished one) for as long
        // as a slow write keeps it on disk.
        if is_writer_temp_path(abs_path) {
            continue;
        }

        // T2: never read through a symlink. A changed path that is a
        // symlink, or lies below one, is not content of this source: a
        // link made inside the root to /etc must not pull /etc in
        // (`fs::metadata` and a walk's root both follow links). Drop
        // any rows already cached for it instead, so a link that was
        // indexed before this check existed is cleaned up too.
        if passes_through_symlink(root, abs_path) {
            let had_existing = delete_existing_unit(cache, source_id, &rel_path)?;
            let nested_deleted = cache.delete_units_under_prefix(source_id, &rel_path)?;
            if had_existing || nested_deleted > 0 {
                touched_paths.push(abs_path.clone());
            }
            continue;
        }

        match fs::metadata(abs_path) {
            Ok(meta) if meta.is_dir() => {
                upsert_directory(
                    cache,
                    source_id,
                    root,
                    abs_path,
                    ignore,
                    &mut stats,
                    &mut DirFound {
                        touched: &mut touched_paths,
                        appeared: &mut appeared,
                    },
                )?;
            }
            Ok(meta) if meta.is_file() && !is_spelled_as_on_disk(root, abs_path, &rel_path) => {
                // The old spelling after a case-only rename, on a disk
                // that ignores case: it stats as the file, but no file is
                // called that. Indexing it would bring back a unit for a
                // name that is gone, beside the real one (which has its
                // own event). Treated as gone: its row, if any, goes.
                note_vanished(cache, source_id, &rel_path, &mut vanished)?;
                if delete_existing_unit(cache, source_id, &rel_path)? {
                    touched_paths.push(abs_path.clone());
                }
            }
            Ok(meta) if meta.is_file() => {
                // G19: what the cache held for the file, before its
                // row is replaced.
                let cached = match opts.cached {
                    Some(map) => map.get(&rel_path).cloned().unwrap_or_default(),
                    None => cached_ids_of_file(cache, source_id, &rel_path)?,
                };
                let had_existing = cache.get_unit_by_rel_path(source_id, &rel_path)?.is_some();
                let ctx = DupCtx {
                    fs: fs_ops,
                    cached: &cached,
                    can_defer: opts.can_defer,
                    deferred: std::cell::Cell::new(false),
                };
                let written = write_unit(cache, source_id, root, abs_path, Some(&ctx))?;
                if ctx.deferred.get() {
                    // A file in flux: its rows are as they were (none,
                    // in a rescan's retry), and the caller tries it
                    // again.
                    deferred_paths.push(abs_path.clone());
                    continue;
                }
                stats.files_seen += 1;
                let wrote_unit = match written {
                    Some(file_stats) => {
                        stats.accumulate(file_stats);
                        true
                    }
                    None => {
                        // Nothing to index (it vanished, is a symlink,
                        // or cannot be read): its old row goes.
                        note_vanished(cache, source_id, &rel_path, &mut vanished)?;
                        delete_existing_unit(cache, source_id, &rel_path)?;
                        false
                    }
                };
                if had_existing || wrote_unit {
                    touched_paths.push(abs_path.clone());
                }
                if wrote_unit && !had_existing {
                    note_appeared(cache, source_id, &rel_path, &mut appeared)?;
                }
            }
            Ok(_) => {
                // Neither a regular file nor a directory (e.g. a
                // socket/FIFO/device node) — not something this scan
                // pipeline tracks as a unit; nothing to do.
            }
            Err(_) => {
                // The path no longer exists: a delete, or a move-out
                // of a file or a whole directory (R4). Clean up both
                // its own row (if it was a tracked file) and every
                // row nested under it (if it was a tracked
                // directory) — exactly one of these two deletes will
                // ever find anything for a given real-world path, but
                // trying both means a directory's full subtree is
                // reliably reclaimed without having to know in
                // advance which one it used to be.
                note_vanished(cache, source_id, &rel_path, &mut vanished)?;
                let had_existing = delete_existing_unit(cache, source_id, &rel_path)?;
                let nested_deleted = cache.delete_units_under_prefix(source_id, &rel_path)?;
                // A file that is gone has no rename to wait for.
                dup_ids::forget_given_up(cache.path(), source_id, &rel_path);
                if had_existing || nested_deleted > 0 {
                    touched_paths.push(abs_path.clone());
                }
            }
        }
    }

    tx_guard.commit()?;
    drop(permit);
    Ok(ChangeOutcome {
        stats,
        changed_paths: touched_paths,
        deferred: deferred_paths,
        vanished,
        appeared,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    /// A busy database met while writing a remote file stays busy when it
    /// is turned into a cache error, so the retry on busy sees it (a
    /// first index used to stop on "database is locked" instead).
    #[test]
    fn a_busy_write_of_a_remote_file_is_still_busy_as_a_cache_error() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_string()),
        );
        for e in [
            ScanError::Sqlite(busy),
            ScanError::Cache(tephra_cache::CacheError::Sqlite(
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                ),
            )),
        ] {
            let converted = cache_error_of(e);
            assert!(
                matches!(
                    &converted,
                    tephra_cache::CacheError::Sqlite(rusqlite::Error::SqliteFailure(inner, _))
                        if inner.code == rusqlite::ErrorCode::DatabaseBusy
                ),
                "{converted:?}"
            );
        }
        let other = cache_error_of(ScanError::PermissionDenied(PathBuf::from("/x")));
        assert!(matches!(other, tephra_cache::CacheError::Io(_)));
    }

    /// E26: a path with any component that is not valid UTF-8 has no
    /// relative path, so the file is skipped (never stored under a path
    /// with that component dropped, which could collide with another
    /// file or with the directory's own path). Valid multi-byte names
    /// pass through as they are.
    #[test]
    fn to_rel_string_rejects_a_path_with_a_non_utf8_component() {
        let root = Path::new("/vault");
        let join = |parts: &[&[u8]]| {
            let mut p = root.to_path_buf();
            for part in parts {
                p.push(OsStr::from_bytes(part));
            }
            p
        };
        assert_eq!(
            to_rel_string(root, &join(&["Résumé—v2.docx".as_bytes()])),
            Some("Résumé—v2.docx".to_string())
        );
        assert_eq!(
            to_rel_string(root, &join(&[b"bad\xff.md"])),
            None,
            "a file whose own name is not UTF-8 is skipped"
        );
        assert_eq!(
            to_rel_string(root, &join(&[b"d\xff", b"inner.md"])),
            None,
            "a file under a directory whose name is not UTF-8 is skipped"
        );
        assert_eq!(
            to_rel_string(root, &join(&[b"dir", b"bad\xff.md"])),
            None,
            "an invalid name inside a valid directory must not map to the directory's path"
        );
        assert_eq!(
            to_rel_string(
                root,
                &join(&["日本".as_bytes(), b"d\xff", "Todo…ab".as_bytes()])
            ),
            None
        );
        assert_eq!(
            to_rel_string(root, &join(&["日本".as_bytes(), "Todo…ab".as_bytes()])),
            Some("日本/Todo…ab".to_string())
        );
    }

    /// An editor that saves by temp file and rename between the stat and
    /// the read leaves the old inode beside the new bytes' hash. The
    /// second stat catches it: the identity follows the file now at the
    /// path and the hash is dropped. A file left alone keeps both.
    #[test]
    fn settle_drops_the_hash_when_the_file_was_replaced_during_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "old text").unwrap();

        let mut untouched = ContentStamp::of(&fs::metadata(&path).unwrap());
        untouched.set_hash(b"old text");
        let before = (untouched.inode, untouched.device);
        assert!(untouched.settle(fs::metadata(&path).ok().as_ref()));
        assert_eq!((untouched.inode, untouched.device), before);
        assert!(untouched.hash.is_some(), "an unchanged file keeps its hash");

        let mut replaced = ContentStamp::of(&fs::metadata(&path).unwrap());
        replaced.set_hash(b"old text");
        let temp = dir.path().join("note.md.tmp");
        fs::write(&temp, "new text").unwrap();
        fs::rename(&temp, &path).unwrap();
        let after = fs::metadata(&path).unwrap();
        assert!(!replaced.settle(Some(&after)));
        let (inode, device) = stat_identity(&after);
        assert_eq!((replaced.inode, replaced.device), (inode, device));
        assert_ne!(replaced.inode, before.0, "the replacement is another inode");
        assert!(replaced.hash.is_none(), "the hash may be of either file");

        let mut vanished = ContentStamp::of(&fs::metadata(&path).unwrap());
        vanished.set_hash(b"new text");
        fs::remove_file(&path).unwrap();
        assert!(!vanished.settle(fs::metadata(&path).ok().as_ref()));
        assert!(vanished.hash.is_none() && vanished.inode.is_none());
    }

    /// On a disk that ignores case, the old spelling of a case-only
    /// rename still stats as the file. A batch that names it must not
    /// bring that spelling back as a unit (a ghost beside the real one).
    #[test]
    fn a_batch_naming_the_old_spelling_of_a_case_only_rename_indexes_only_the_real_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("Plan.md"), "# Plan\n").unwrap();
        let cache = Cache::open(root.join("cache.db")).unwrap();
        let id = cache
            .register_source(
                "notes",
                &root.to_string_lossy(),
                tephra_cache::SourceStatus::Active,
            )
            .unwrap();
        scan_source(&cache, id, &root, &IgnoreRules::default()).unwrap();
        assert!(cache.get_unit_by_rel_path(id, "Plan.md").unwrap().is_some());

        fs::rename(root.join("Plan.md"), root.join("Plan.tmp")).unwrap();
        fs::rename(root.join("Plan.tmp"), root.join("plan.md")).unwrap();
        if fs::metadata(root.join("Plan.md")).is_err() {
            // A disk that keeps case: the old spelling is simply gone, and
            // there is no ghost to guard against.
            return;
        }
        let changed: HashSet<PathBuf> = [root.join("Plan.md"), root.join("plan.md")].into();
        apply_change_batch(&cache, id, &root, &changed, &IgnoreRules::default()).unwrap();

        assert!(
            cache.get_unit_by_rel_path(id, "Plan.md").unwrap().is_none(),
            "no unit for the spelling that is gone"
        );
        assert!(cache.get_unit_by_rel_path(id, "plan.md").unwrap().is_some());
    }
}
