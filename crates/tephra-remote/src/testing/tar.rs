//! A small tar writer for tests: the tarballs the fake GitHub serves, and
//! the odd ones (long names, hard links, a NUL in a name) that the reader
//! in [`crate::tarball`] has to take.

use std::io::Write;

const BLOCK: usize = 512;

/// Builds a tar archive in memory, entry by entry.
#[derive(Default)]
pub struct TarBuilder {
    buf: Vec<u8>,
    entries: usize,
}

impl TarBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many entries (of any kind, extension records included) were
    /// written.
    pub fn entries(&self) -> usize {
        self.entries
    }

    /// The bytes so far, with no end-of-archive blocks.
    pub fn bytes_so_far(&self) -> &[u8] {
        &self.buf
    }

    /// One entry with any name bytes and any type: the raw tool.
    pub fn raw(&mut self, name: &[u8], kind: u8, data: &[u8], link: &[u8]) -> &mut Self {
        self.raw_sized(name, kind, data.len() as u64, data, link)
    }

    /// Like [`TarBuilder::raw`] with the size the header declares given
    /// apart from the data written (a pax `size` entry needs the header
    /// to say something else).
    pub fn raw_sized(
        &mut self,
        name: &[u8],
        kind: u8,
        declared: u64,
        data: &[u8],
        link: &[u8],
    ) -> &mut Self {
        let mut h = [0u8; BLOCK];
        let n = name.len().min(100);
        h[..n].copy_from_slice(&name[..n]);
        octal(&mut h[100..108], 0o644);
        octal(&mut h[108..116], 0);
        octal(&mut h[116..124], 0);
        octal(&mut h[124..136], declared);
        octal(&mut h[136..148], 0);
        h[148..156].fill(b' ');
        h[156] = kind;
        let l = link.len().min(100);
        h[157..157 + l].copy_from_slice(&link[..l]);
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|b| *b as u64).sum();
        let text = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(text.as_bytes());
        self.buf.extend_from_slice(&h);
        self.buf.extend_from_slice(data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        self.buf.extend(std::iter::repeat_n(0u8, pad));
        self.entries += 1;
        self
    }

    /// The pax global header `git archive` starts with.
    pub fn pax_global(&mut self, comment: &str) -> &mut Self {
        let record = pax_record("comment", comment.as_bytes());
        self.raw(b"pax_global_header", b'g', &record, b"")
    }

    pub fn dir(&mut self, path: &str) -> &mut Self {
        let name = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        };
        if name.len() > 100 {
            self.pax_path(&name);
        }
        self.raw(name.as_bytes(), b'5', b"", b"")
    }

    /// A regular file. A path over 100 bytes goes in a pax `path` record.
    pub fn file(&mut self, path: &str, bytes: &[u8]) -> &mut Self {
        if path.len() > 100 {
            self.pax_path(path);
        }
        self.raw(path.as_bytes(), b'0', bytes, b"")
    }

    /// A regular file whose path is always a GNU long name (`L`) entry.
    pub fn file_gnu_long(&mut self, path: &str, bytes: &[u8]) -> &mut Self {
        let mut name = path.as_bytes().to_vec();
        name.push(0);
        self.raw(b"././@LongLink", b'L', &name, b"");
        self.raw(&path.as_bytes()[..path.len().min(100)], b'0', bytes, b"")
    }

    /// A regular file whose path is always a pax `path` record.
    pub fn file_pax_long(&mut self, path: &str, bytes: &[u8]) -> &mut Self {
        self.pax_path(path);
        self.raw(&path.as_bytes()[..path.len().min(100)], b'0', bytes, b"")
    }

    pub fn symlink(&mut self, path: &str, target: &str) -> &mut Self {
        self.raw(path.as_bytes(), b'2', b"", target.as_bytes())
    }

    pub fn hardlink(&mut self, path: &str, target: &str) -> &mut Self {
        self.raw(path.as_bytes(), b'1', b"", target.as_bytes())
    }

    fn pax_path(&mut self, path: &str) {
        let record = pax_record("path", path.as_bytes());
        self.raw(b"PaxHeader/entry", b'x', &record, b"");
    }

    /// A pax record that gives the next entry this `size`.
    pub fn pax_size(&mut self, size: u64) -> &mut Self {
        let record = pax_record("size", size.to_string().as_bytes());
        self.raw(b"PaxHeader/entry", b'x', &record, b"")
    }

    /// The archive with its end-of-archive blocks.
    pub fn finish_tar(mut self) -> Vec<u8> {
        self.buf.extend(std::iter::repeat_n(0u8, BLOCK * 2));
        self.buf
    }

    /// The archive, with its end blocks, gzip-compressed.
    pub fn finish_gz(self) -> Vec<u8> {
        gzip(&self.finish_tar())
    }
}

/// `"<len> key=value\n"`, where `len` counts itself.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body_len = key.len() + value.len() + 3; // ' ', '=', '\n'
    let mut digits = 1;
    loop {
        let total = body_len + digits;
        if total.to_string().len() == digits {
            let mut out = format!("{total} {key}=").into_bytes();
            out.extend_from_slice(value);
            out.push(b'\n');
            return out;
        }
        digits += 1;
    }
}

fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    field[..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
}

/// `bytes` as one complete gzip member.
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(bytes).expect("writing to memory");
    enc.finish().expect("finishing in memory")
}

/// `bytes` as the start of a gzip member that is never finished: the
/// compressed bytes of everything so far and no trailer, as a connection
/// cut mid-body leaves them.
pub fn gzip_unfinished(bytes: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(bytes).expect("writing to memory");
    enc.flush().expect("flushing in memory");
    enc.get_ref().clone()
}
