//! A repo tarball (`.tar.gz`), read in memory, one entry at a time, as its
//! bytes arrive. Nothing here opens a file.
//!
//! [`TarballReader`] is fed the compressed bytes piece by piece
//! ([`TarballReader::push`]). It inflates them through a fixed scratch
//! buffer, reads the tar headers out of the inflated bytes, and hands each
//! finished entry to a callback as a [`TarEvent`]. What it holds at any
//! moment is the scratch buffer, one 512-byte header, and the bytes of the
//! one regular file it is reading: never more than [`TarballReader::cap`]
//! for that file, and nothing at all for a file over the cap (its bytes are
//! counted off and dropped as they pass).
//!
//! The reader reads only what the caller asked for. For every entry that
//! could be a file it asks the caller's lookup ([`Listed`]): a path that is
//! not a listed item is never buffered. A listed path is written out as a
//! [`TarEvent::File`] only if its git blob sha (see
//! [`crate::github::GitBlobHasher`]) equals the listed sha, so one source
//! never mixes the commit it listed with the bytes of another.
//!
//! Entry rules (the same for every repo, none of them fails the pass):
//!
//! - the first path component of every entry is GitHub's wrapper
//!   directory (`owner-repo-sha/`) and is removed;
//! - directories and the pax global header are ignored;
//! - a symlink, a hard link, a device or a fifo is reported as skipped;
//! - a path with a NUL, a `..` or `.` component, an empty component, a
//!   leading `/`, or bytes that are not UTF-8 is dropped without a trace
//!   of its name (it can match no listed item);
//! - pax (`x`) and GNU (`L`) long names, and a pax `size`, are honoured;
//! - a corrupt gzip or tar stream, or one that ends early, is a
//!   [`TarballError`]: the caller fails that repo only.
//!
//! No error here carries a byte of the stream, a path or a URL.

use std::fmt;

use flate2::{Crc, Decompress, FlushDecompress, Status};

use crate::github::GitBlobHasher;

/// The scratch buffer the stream is inflated into, one slice at a time.
const SCRATCH: usize = 32 * 1024;
/// The most a pax or GNU long-name record may hold.
const META_CAP: u64 = 1024 * 1024;
/// The most a gzip header (its name and comment fields) may take.
const GZIP_HEADER_CAP: usize = 4096;
const BLOCK: usize = 512;

/// What the caller's lookup says about a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listed {
    /// Not an item of the source: the entry is never buffered.
    Unlisted,
    /// A listed item that is not to be read (a binary extension, say).
    Skip,
    /// A listed item to read, with the git blob sha the listing gave it.
    Read { sha: String },
}

/// Why a listed entry was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Symlink,
    HardLink,
    /// A device, a fifo or another entry that is not a file.
    Special,
    /// More bytes than the cap; none of them were held.
    OverCap,
    /// The bytes are not the listed blob: the tarball is not the listed
    /// commit's, or the file changed under it.
    ShaMismatch,
}

/// One finished entry of the tarball.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarEvent {
    /// A listed regular file, within the cap, whose blob sha is the listed
    /// one.
    File { path: String, bytes: Vec<u8> },
    /// A listed entry that was not read.
    Skipped { path: String, why: SkipReason },
}

/// Why a stream could not be read. Carries nothing of the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarballError {
    /// Not a gzip stream, or a damaged one (header, deflate data, checksum
    /// or length).
    Gzip,
    /// The inflated bytes are not a tar archive.
    Tar,
    /// The stream ended before the archive did.
    Truncated,
}

impl fmt::Display for TarballError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TarballError::Gzip => "tarball is not valid gzip",
            TarballError::Tar => "tarball is not valid tar",
            TarballError::Truncated => "tarball ended early",
        })
    }
}

impl std::error::Error for TarballError {}

/// A failure of [`TarballReader::push`] or [`TarballReader::finish`]: the
/// stream's own, or the callback's.
#[derive(Debug, PartialEq, Eq)]
pub enum PushError<E> {
    Tarball(TarballError),
    Sink(E),
}

impl<E> From<TarballError> for PushError<E> {
    fn from(e: TarballError) -> Self {
        PushError::Tarball(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gz {
    /// Reading the gzip header.
    Header,
    /// Inflating.
    Body,
    /// Reading the 8-byte trailer (CRC-32 and length).
    Trailer,
    Done,
}

enum MetaKind {
    PaxExt,
    LongName,
}

enum What {
    /// Counted off and dropped.
    Discard,
    File {
        path: String,
        sha: String,
        buf: Vec<u8>,
    },
    Meta(MetaKind, Vec<u8>),
}

struct Body {
    remaining: u64,
    pad: usize,
    what: What,
}

enum Tar {
    Header,
    Body(Body),
    /// The end-of-archive block was read.
    Ended,
}

#[derive(Default)]
struct Pending {
    long_name: Option<Vec<u8>>,
    pax_path: Option<Vec<u8>>,
    pax_size: Option<u64>,
}

/// Reads a repo tarball piece by piece. See the module text.
pub struct TarballReader<L> {
    lookup: L,
    cap: u64,
    gz: Gz,
    gz_head: Vec<u8>,
    inflater: Decompress,
    crc: Crc,
    trailer: Vec<u8>,
    scratch: Vec<u8>,
    tar: Tar,
    hdr: Vec<u8>,
    pending: Pending,
    /// Entries dropped for an unsafe path.
    dropped: u64,
    /// The most bytes the reader has held at once (scratch, header,
    /// metadata and the one file's bytes).
    peak: usize,
}

impl<L: FnMut(&str) -> Listed> TarballReader<L> {
    /// `cap` is the most bytes of one file that are read; `lookup` names
    /// the listed items by their path inside the repo (the wrapper
    /// directory removed).
    pub fn new(cap: u64, lookup: L) -> Self {
        let mut reader = TarballReader {
            lookup,
            cap,
            gz: Gz::Header,
            gz_head: Vec::new(),
            inflater: Decompress::new(false),
            crc: Crc::new(),
            trailer: Vec::new(),
            scratch: vec![0u8; SCRATCH],
            tar: Tar::Header,
            hdr: Vec::with_capacity(BLOCK),
            pending: Pending::default(),
            dropped: 0,
            peak: 0,
        };
        reader.note_peak(0);
        reader
    }

    /// The per-file cap this reader was made with.
    pub fn cap(&self) -> u64 {
        self.cap
    }

    /// The most bytes this reader has held at once: its scratch buffer,
    /// the header being read and the one entry being read. Bounded by the
    /// cap plus a fixed few tens of KiB, whatever the archive's size.
    pub fn peak_buffer(&self) -> usize {
        self.peak
    }

    /// How many entries were dropped for an unsafe path.
    pub fn dropped_paths(&self) -> u64 {
        self.dropped
    }

    fn note_peak(&mut self, entry_buf: usize) {
        let meta = match &self.tar {
            Tar::Body(Body {
                what: What::Meta(_, v),
                ..
            }) => v.capacity(),
            _ => 0,
        };
        let now = self.scratch.capacity()
            + self.hdr.capacity()
            + self.gz_head.capacity()
            + entry_buf.max(meta);
        self.peak = self.peak.max(now);
    }

    /// Feeds the next piece of the compressed stream. Every entry it
    /// completes goes to `sink` in order; an error from `sink` stops the
    /// read and comes back as [`PushError::Sink`].
    pub fn push<E>(
        &mut self,
        chunk: &[u8],
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        let mut input = chunk;
        loop {
            match self.gz {
                Gz::Header => {
                    if input.is_empty() {
                        return Ok(());
                    }
                    input = self.read_gzip_header(input)?;
                }
                Gz::Body => return self.inflate(input, sink),
                Gz::Trailer => {
                    return self.read_trailer(input).map_err(PushError::Tarball);
                }
                Gz::Done => {
                    // Anything after the member must be padding.
                    if input.iter().any(|b| *b != 0) {
                        return Err(TarballError::Gzip.into());
                    }
                    return Ok(());
                }
            }
        }
    }

    /// The stream has ended: it must have ended where the archive did.
    pub fn finish(&mut self) -> Result<(), TarballError> {
        if self.gz != Gz::Done {
            return Err(TarballError::Truncated);
        }
        match &self.tar {
            Tar::Ended => Ok(()),
            Tar::Header if self.hdr.is_empty() => Ok(()),
            _ => Err(TarballError::Truncated),
        }
    }

    // ---- gzip ----------------------------------------------------------

    fn read_gzip_header<'a, E>(&mut self, input: &'a [u8]) -> Result<&'a [u8], PushError<E>> {
        let have = self.gz_head.len();
        let take = input.len().min(GZIP_HEADER_CAP.saturating_sub(have));
        self.gz_head.extend_from_slice(&input[..take]);
        match gzip_header_len(&self.gz_head)? {
            Some(n) => {
                self.gz_head = Vec::new();
                self.gz = Gz::Body;
                Ok(&input[n - have..])
            }
            None if take < input.len() || self.gz_head.len() >= GZIP_HEADER_CAP => {
                Err(TarballError::Gzip.into())
            }
            None => {
                self.note_peak(0);
                Ok(&[])
            }
        }
    }

    fn inflate<E>(
        &mut self,
        mut input: &[u8],
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = self.inflate_with(&mut scratch, &mut input, sink);
        self.scratch = scratch;
        result?;
        if self.gz == Gz::Trailer && !input.is_empty() {
            self.read_trailer(input)?;
        }
        Ok(())
    }

    fn inflate_with<E>(
        &mut self,
        scratch: &mut [u8],
        input: &mut &[u8],
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        loop {
            let (before_in, before_out) = (self.inflater.total_in(), self.inflater.total_out());
            let status = self
                .inflater
                .decompress(input, scratch, FlushDecompress::None)
                .map_err(|_| TarballError::Gzip)?;
            let used = (self.inflater.total_in() - before_in) as usize;
            let produced = (self.inflater.total_out() - before_out) as usize;
            *input = &input[used..];
            if produced > 0 {
                self.crc.update(&scratch[..produced]);
                self.tar_feed(&scratch[..produced], sink)?;
            }
            if status == Status::StreamEnd {
                self.gz = Gz::Trailer;
                return Ok(());
            }
            if produced == scratch.len() {
                // The output was full: there may be more to take out.
                continue;
            }
            if input.is_empty() {
                return Ok(());
            }
            if used == 0 && produced == 0 {
                return Err(TarballError::Gzip.into());
            }
        }
    }

    fn read_trailer(&mut self, input: &[u8]) -> Result<(), TarballError> {
        let need = 8 - self.trailer.len();
        let take = input.len().min(need);
        self.trailer.extend_from_slice(&input[..take]);
        if self.trailer.len() == 8 {
            let crc = u32::from_le_bytes([
                self.trailer[0],
                self.trailer[1],
                self.trailer[2],
                self.trailer[3],
            ]);
            let len = u32::from_le_bytes([
                self.trailer[4],
                self.trailer[5],
                self.trailer[6],
                self.trailer[7],
            ]);
            if crc != self.crc.sum() || len != self.crc.amount() {
                return Err(TarballError::Gzip);
            }
            self.gz = Gz::Done;
            if input[take..].iter().any(|b| *b != 0) {
                return Err(TarballError::Gzip);
            }
        }
        Ok(())
    }

    // ---- tar -----------------------------------------------------------

    fn tar_feed<E>(
        &mut self,
        mut data: &[u8],
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        while !data.is_empty() {
            match &mut self.tar {
                Tar::Ended => return Ok(()),
                Tar::Header => {
                    let take = (BLOCK - self.hdr.len()).min(data.len());
                    self.hdr.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.hdr.len() == BLOCK {
                        let mut block = [0u8; BLOCK];
                        block.copy_from_slice(&self.hdr);
                        self.hdr.clear();
                        self.start_entry(&block, sink)?;
                    }
                }
                Tar::Body(body) => {
                    if body.remaining > 0 {
                        let take = (body.remaining.min(data.len() as u64)) as usize;
                        let (piece, rest) = data.split_at(take);
                        data = rest;
                        body.remaining -= take as u64;
                        match &mut body.what {
                            What::Discard => {}
                            What::File { buf, .. } => buf.extend_from_slice(piece),
                            What::Meta(_, v) => v.extend_from_slice(piece),
                        }
                        let held = match &body.what {
                            What::File { buf, .. } => buf.capacity(),
                            _ => 0,
                        };
                        if body.remaining == 0 {
                            self.finish_body(sink)?;
                        }
                        self.note_peak(held);
                    } else {
                        // Padding up to the block, then the next header.
                        let take = body.pad.min(data.len());
                        body.pad -= take;
                        data = &data[take..];
                        if body.pad == 0 {
                            self.tar = Tar::Header;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The body of the entry is complete: report it, then read the padding.
    fn finish_body<E>(
        &mut self,
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        let Tar::Body(body) = std::mem::replace(&mut self.tar, Tar::Header) else {
            return Ok(());
        };
        let pad = body.pad;
        match body.what {
            What::Discard => {}
            What::Meta(MetaKind::LongName, mut v) => {
                while v.last() == Some(&0) {
                    v.pop();
                }
                self.pending.long_name = Some(v);
            }
            What::Meta(MetaKind::PaxExt, v) => {
                let (path, size) = parse_pax(&v)?;
                if path.is_some() {
                    self.pending.pax_path = path;
                }
                if size.is_some() {
                    self.pending.pax_size = size;
                }
            }
            What::File { path, sha, buf } => {
                let mut hasher = GitBlobHasher::new(buf.len() as u64);
                hasher.update(&buf);
                let event = if hasher.finish().eq_ignore_ascii_case(&sha) {
                    TarEvent::File { path, bytes: buf }
                } else {
                    TarEvent::Skipped {
                        path,
                        why: SkipReason::ShaMismatch,
                    }
                };
                sink(event).map_err(PushError::Sink)?;
            }
        }
        if pad > 0 {
            self.tar = Tar::Body(Body {
                remaining: 0,
                pad,
                what: What::Discard,
            });
        }
        Ok(())
    }

    fn start_entry<E>(
        &mut self,
        block: &[u8],
        sink: &mut dyn FnMut(TarEvent) -> Result<(), E>,
    ) -> Result<(), PushError<E>> {
        if block.iter().all(|b| *b == 0) {
            self.tar = Tar::Ended;
            return Ok(());
        }
        if !checksum_ok(block) {
            return Err(TarballError::Tar.into());
        }
        let kind = block[156];
        let header_size = parse_number(&block[124..136]).ok_or(TarballError::Tar)?;
        let pending = std::mem::take(&mut self.pending);
        let size = match kind {
            // A link carries no data of its own.
            b'1' | b'2' => 0,
            // A pax `size` is for the entry that follows the record, not
            // for another record.
            b'x' | b'g' | b'L' | b'K' => header_size,
            _ => pending.pax_size.unwrap_or(header_size),
        };
        let pad = ((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64) as usize;
        let enter = |this: &mut Self, remaining: u64, what: What| {
            this.tar = Tar::Body(Body {
                remaining,
                pad,
                what,
            });
        };

        match kind {
            b'x' | b'L' => {
                if size > META_CAP {
                    return Err(TarballError::Tar.into());
                }
                // A pax record applies to the next entry only; a long name
                // before it still does.
                self.pending = pending;
                let meta = if kind == b'x' {
                    MetaKind::PaxExt
                } else {
                    MetaKind::LongName
                };
                enter(
                    self,
                    size,
                    What::Meta(meta, Vec::with_capacity(size as usize)),
                );
                if size == 0 {
                    self.finish_body(sink)?;
                }
                return Ok(());
            }
            // The pax global header and a GNU long link target: skipped.
            b'g' | b'K' => {
                self.pending = pending;
                enter(self, size, What::Discard);
                return Ok(());
            }
            b'5' => {
                enter(self, size, What::Discard);
                return Ok(());
            }
            _ => {}
        }

        let name = entry_name(block, &pending);
        let path = match name.and_then(|n| safe_path(&n)) {
            Some(p) => p,
            None => {
                if !is_dir_name(block, &pending) {
                    self.dropped += 1;
                }
                enter(self, size, What::Discard);
                return Ok(());
            }
        };
        let is_dir = is_dir_name(block, &pending);
        if is_dir || path.is_empty() {
            enter(self, size, What::Discard);
            return Ok(());
        }
        let listed = (self.lookup)(&path);
        let Listed::Read { sha } = listed else {
            enter(self, size, What::Discard);
            return Ok(());
        };
        let skip = |why| TarEvent::Skipped {
            path: path.clone(),
            why,
        };
        match kind {
            b'0' | 0 | b'7' => {
                if size > self.cap {
                    sink(skip(SkipReason::OverCap)).map_err(PushError::Sink)?;
                    enter(self, size, What::Discard);
                } else {
                    let buf = Vec::with_capacity(size as usize);
                    let held = buf.capacity();
                    enter(self, size, What::File { path, sha, buf });
                    self.note_peak(held);
                    if size == 0 {
                        self.finish_body(sink)?;
                    }
                }
            }
            b'1' => {
                sink(skip(SkipReason::HardLink)).map_err(PushError::Sink)?;
                enter(self, 0, What::Discard);
            }
            b'2' => {
                sink(skip(SkipReason::Symlink)).map_err(PushError::Sink)?;
                enter(self, 0, What::Discard);
            }
            _ => {
                sink(skip(SkipReason::Special)).map_err(PushError::Sink)?;
                enter(self, size, What::Discard);
            }
        }
        // `enter` with nothing left to read still owes the padding step.
        if let Tar::Body(b) = &self.tar {
            if b.remaining == 0 && b.pad == 0 {
                self.tar = Tar::Header;
            }
        }
        Ok(())
    }
}

// ---- helpers ------------------------------------------------------------

/// The length of a gzip header at the start of `bytes`: `None` when more
/// bytes are needed, an error when it is not a gzip header.
fn gzip_header_len(bytes: &[u8]) -> Result<Option<usize>, TarballError> {
    if bytes.len() >= 2 && (bytes[0] != 0x1f || bytes[1] != 0x8b) {
        return Err(TarballError::Gzip);
    }
    if bytes.len() >= 3 && bytes[2] != 8 {
        return Err(TarballError::Gzip);
    }
    if bytes.len() < 10 {
        return Ok(None);
    }
    let flags = bytes[3];
    if flags & 0xe0 != 0 {
        return Err(TarballError::Gzip);
    }
    let mut at = 10;
    if flags & 0x04 != 0 {
        if bytes.len() < at + 2 {
            return Ok(None);
        }
        let xlen = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        at += 2 + xlen;
        if bytes.len() < at {
            return Ok(None);
        }
    }
    for flag in [0x08, 0x10] {
        if flags & flag != 0 {
            match bytes[at.min(bytes.len())..].iter().position(|b| *b == 0) {
                Some(i) => at += i + 1,
                None => return Ok(None),
            }
        }
    }
    if flags & 0x02 != 0 {
        at += 2;
        if bytes.len() < at {
            return Ok(None);
        }
    }
    Ok(Some(at))
}

fn checksum_ok(block: &[u8]) -> bool {
    let Some(stored) = parse_number(&block[148..156]) else {
        return false;
    };
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                *b as u64
            }
        })
        .sum();
    sum == stored
}

/// An octal field (NUL or space padded), or a GNU base-256 one.
fn parse_number(field: &[u8]) -> Option<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            return None; // negative
        }
        let mut n: u64 = (field[0] & 0x3f) as u64;
        for b in &field[1..] {
            n = n.checked_mul(256)?.checked_add(*b as u64)?;
        }
        return Some(n);
    }
    let text: Vec<u8> = field
        .iter()
        .copied()
        .skip_while(|b| *b == b' ')
        .take_while(|b| *b != 0 && *b != b' ')
        .collect();
    if text.is_empty() {
        return Some(0);
    }
    let mut n: u64 = 0;
    for b in text {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        n = n.checked_mul(8)?.checked_add((b - b'0') as u64)?;
    }
    Some(n)
}

fn cstr(field: &[u8]) -> &[u8] {
    match field.iter().position(|b| *b == 0) {
        Some(i) => &field[..i],
        None => field,
    }
}

/// The path an entry names: a pax `path`, else a GNU long name, else the
/// header's own (with the ustar prefix).
fn entry_name(block: &[u8], pending: &Pending) -> Option<Vec<u8>> {
    if let Some(p) = &pending.pax_path {
        return Some(p.clone());
    }
    if let Some(p) = &pending.long_name {
        return Some(p.clone());
    }
    let name = cstr(&block[0..100]);
    if &block[257..263] == b"ustar\0" {
        let prefix = cstr(&block[345..500]);
        if !prefix.is_empty() {
            let mut full = prefix.to_vec();
            full.push(b'/');
            full.extend_from_slice(name);
            return Some(full);
        }
    }
    Some(name.to_vec())
}

fn is_dir_name(block: &[u8], pending: &Pending) -> bool {
    entry_name(block, pending).is_some_and(|n| n.ends_with(b"/"))
}

/// The path inside the repo (the wrapper directory removed), or `None`
/// when the name is not a safe relative path. An empty string is the
/// wrapper directory itself.
fn safe_path(name: &[u8]) -> Option<String> {
    if name.contains(&0) || name.first() == Some(&b'/') {
        return None;
    }
    let text = std::str::from_utf8(name).ok()?;
    let text = text.strip_suffix('/').unwrap_or(text);
    let mut parts = text.split('/');
    let wrapper = parts.next()?;
    if wrapper.is_empty() || wrapper == "." || wrapper == ".." {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return None;
    }
    Some(rest.join("/"))
}

/// The `path` and `size` of a pax extended header (`"<len> key=value\n"`
/// records).
fn parse_pax(mut data: &[u8]) -> Result<(Option<Vec<u8>>, Option<u64>), TarballError> {
    let mut path = None;
    let mut size = None;
    while !data.is_empty() {
        let space = data
            .iter()
            .position(|b| *b == b' ')
            .ok_or(TarballError::Tar)?;
        let len: usize = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(TarballError::Tar)?;
        if len <= space + 1 || len > data.len() {
            return Err(TarballError::Tar);
        }
        let record = &data[space + 1..len];
        data = &data[len..];
        let record = record.strip_suffix(b"\n").ok_or(TarballError::Tar)?;
        let eq = record
            .iter()
            .position(|b| *b == b'=')
            .ok_or(TarballError::Tar)?;
        let (key, value) = (&record[..eq], &record[eq + 1..]);
        match key {
            b"path" => path = Some(value.to_vec()),
            b"size" => {
                size = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .ok_or(TarballError::Tar)?,
                )
            }
            _ => {}
        }
    }
    Ok((path, size))
}
