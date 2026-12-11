//! The tarball reader (`tephra_remote::tarball`) over tarballs built in
//! the test with a small tar writer: every entry kind, path safety, the
//! per-entry cap, gzip errors and the blob-sha check. No network.

use std::collections::HashMap;

use tephra_remote::github::git_blob_sha;
use tephra_remote::tarball::{
    Listed, PushError, SkipReason, TarEvent, TarballError, TarballReader,
};
use tephra_remote::testing::{gzip, TarBuilder};

const ROOT: &str = "octo-hello-abc1234";
const CAP: u64 = 20 * 1024 * 1024;

fn read_sha(bytes: &[u8]) -> Listed {
    Listed::Read {
        sha: git_blob_sha(bytes),
    }
}

struct Run {
    events: Vec<TarEvent>,
    result: Result<(), TarballError>,
    dropped: u64,
    peak: usize,
}

fn read_all(gz: &[u8], chunk: usize, cap: u64, listed: HashMap<String, Listed>) -> Run {
    let mut reader = TarballReader::new(cap, move |path: &str| {
        listed.get(path).cloned().unwrap_or(Listed::Unlisted)
    });
    let mut events = Vec::new();
    let mut result = Ok(());
    for piece in gz.chunks(chunk) {
        let pushed = reader.push(piece, &mut |event| {
            events.push(event);
            Ok::<(), ()>(())
        });
        match pushed {
            Ok(()) => {}
            Err(PushError::Tarball(e)) => {
                result = Err(e);
                break;
            }
            Err(PushError::Sink(())) => unreachable!("the sink never fails"),
        }
    }
    if result.is_ok() {
        result = reader.finish();
    }
    Run {
        events,
        result,
        dropped: reader.dropped_paths(),
        peak: reader.peak_buffer(),
    }
}

fn file(path: &str, bytes: &[u8]) -> TarEvent {
    TarEvent::File {
        path: path.to_string(),
        bytes: bytes.to_vec(),
    }
}

fn skipped(path: &str, why: SkipReason) -> TarEvent {
    TarEvent::Skipped {
        path: path.to_string(),
        why,
    }
}

fn path_in(name: &str) -> String {
    format!("{ROOT}/{name}")
}

/// An archive with one of every entry kind the reader has a rule for.
fn table_archive() -> (Vec<u8>, HashMap<String, Listed>, u64) {
    let cap = 1024u64;
    let long_dir = "d".repeat(60);
    let pax_long = format!("{long_dir}/{}/pax-long-name.md", "e".repeat(60));
    let gnu_long = format!("{long_dir}/{}/gnu-long-name.md", "f".repeat(60));
    let over_cap = vec![b'x'; cap as usize + 1];
    let at_cap = vec![b'y'; cap as usize];
    let lfs = b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 12\n";

    let mut t = TarBuilder::new();
    t.pax_global("0123456789abcdef0123456789abcdef01234567");
    t.dir(ROOT);
    t.dir(&path_in("src"));
    t.file(&path_in("README.md"), b"# hello\n");
    t.file(&path_in("src/lib.rs"), b"fn main() {}\n");
    t.file(&path_in("empty.txt"), b"");
    t.symlink(&path_in("link.md"), "README.md");
    t.hardlink(&path_in("hard.md"), &path_in("README.md"));
    t.file(&path_in(&pax_long), b"pax\n");
    t.file_gnu_long(&path_in(&gnu_long), b"gnu\n");
    t.file(&path_in("big.md"), &over_cap);
    t.file(&path_in("exact.md"), &at_cap);
    t.file(&path_in("logo.png"), &[0x89, b'P', b'N', b'G', 0, 1, 2]);
    t.file(&path_in("model.bin"), lfs);
    t.file(&path_in("changed.md"), b"the tarball's bytes\n");
    t.file(&path_in("unlisted.md"), b"nobody asked\n");
    // Names that are never safe: none may fail the repo, none is read.
    t.raw(format!("{ROOT}/nul\0name.md").as_bytes(), b'0', b"x", b"");
    t.file_pax_long(&format!("{ROOT}/{}/../../escape.md", "g".repeat(60)), b"x");
    t.file(&format!("{ROOT}/a/../b.md"), b"x");
    t.file("/etc/passwd", b"x");
    t.raw(b"\xff\xfe-not-utf8.md", b'0', b"x", b"");
    let mut bad = format!("{ROOT}/bad").into_bytes();
    bad.extend_from_slice(b"\xff.md");
    t.raw(&bad, b'0', b"x", b"");
    // A character device and a fifo: listed, not files.
    t.raw(path_in("tty0").as_bytes(), b'3', b"", b"");
    t.raw(path_in("pipe").as_bytes(), b'6', b"", b"");
    let gz = t.finish_gz();

    let mut listed = HashMap::new();
    let mut add = |name: &str, l: Listed| {
        listed.insert(name.to_string(), l);
    };
    add("README.md", read_sha(b"# hello\n"));
    add("src/lib.rs", read_sha(b"fn main() {}\n"));
    add("empty.txt", read_sha(b""));
    add("link.md", read_sha(b"README.md"));
    add("hard.md", read_sha(b"# hello\n"));
    add(&pax_long, read_sha(b"pax\n"));
    add(&gnu_long, read_sha(b"gnu\n"));
    add("big.md", read_sha(&over_cap));
    add("exact.md", read_sha(&at_cap));
    add("logo.png", Listed::Skip);
    add("model.bin", read_sha(lfs));
    // The listing has another blob under this name than the tarball has.
    add("changed.md", read_sha(b"what the listing said\n"));
    add("tty0", read_sha(b""));
    add("pipe", read_sha(b""));
    (gz, listed, cap)
}

#[test]
fn every_entry_kind_follows_its_rule_and_none_fails_the_repo() {
    let (gz, listed, cap) = table_archive();
    let pax_long = format!("{}/{}/pax-long-name.md", "d".repeat(60), "e".repeat(60));
    let gnu_long = format!("{}/{}/gnu-long-name.md", "d".repeat(60), "f".repeat(60));
    let run = read_all(&gz, 4096, cap, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(
        run.events,
        vec![
            file("README.md", b"# hello\n"),
            file("src/lib.rs", b"fn main() {}\n"),
            file("empty.txt", b""),
            skipped("link.md", SkipReason::Symlink),
            skipped("hard.md", SkipReason::HardLink),
            file(&pax_long, b"pax\n"),
            file(&gnu_long, b"gnu\n"),
            skipped("big.md", SkipReason::OverCap),
            file("exact.md", &vec![b'y'; cap as usize]),
            // The name says binary: the caller's lookup said Skip, so the
            // reader says nothing of it. An LFS pointer is a small text
            // file to the reader; whoever indexes it knows the pointer.
            file(
                "model.bin",
                b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 12\n"
            ),
            skipped("changed.md", SkipReason::ShaMismatch),
            skipped("tty0", SkipReason::Special),
            skipped("pipe", SkipReason::Special),
        ]
    );
    // NUL, `..` twice, absolute and the two non-UTF-8 names.
    assert_eq!(run.dropped, 5);
}

#[test]
fn the_same_events_whatever_the_size_of_the_pieces() {
    let (gz, listed, cap) = table_archive();
    let whole = read_all(&gz, gz.len(), cap, listed.clone());
    assert_eq!(whole.result, Ok(()));
    for chunk in [1, 7, 511, 512, 513, 4096, 65536] {
        let run = read_all(&gz, chunk, cap, listed.clone());
        assert_eq!(run.result, Ok(()), "chunk {chunk}");
        assert_eq!(run.events, whole.events, "chunk {chunk}");
        assert_eq!(run.dropped, whole.dropped, "chunk {chunk}");
    }
}

#[test]
fn a_pax_size_record_sets_the_size_of_the_next_entry() {
    // The header says 0 bytes; the pax record says the real length.
    let mut t = TarBuilder::new();
    t.pax_size(8);
    t.raw_sized(path_in("README.md").as_bytes(), b'0', 0, b"# hello\n", b"");
    t.file(&path_in("after.md"), b"after\n");
    let gz = t.finish_gz();
    let listed = HashMap::from([
        ("README.md".to_string(), read_sha(b"# hello\n")),
        ("after.md".to_string(), read_sha(b"after\n")),
    ]);
    let run = read_all(&gz, 100, CAP, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(
        run.events,
        vec![
            file("README.md", b"# hello\n"),
            file("after.md", b"after\n")
        ]
    );
}

#[test]
fn only_listed_paths_are_read_and_the_wrapper_directory_is_removed() {
    let mut t = TarBuilder::new();
    t.dir(ROOT);
    t.file(&path_in("a.md"), b"a\n");
    t.file(&path_in("b.md"), b"b\n");
    // A file at the top, outside the wrapper directory, has no path in the repo.
    t.file("loose.md", b"loose\n");
    let gz = t.finish_gz();
    let listed = HashMap::from([("a.md".to_string(), read_sha(b"a\n"))]);
    let run = read_all(&gz, 64, CAP, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.events, vec![file("a.md", b"a\n")]);
}

#[test]
fn a_blob_sha_that_differs_leaves_the_item_unread() {
    let mut t = TarBuilder::new();
    t.file(&path_in("a.md"), b"the tarball's a\n");
    t.file(&path_in("b.md"), b"b\n");
    let gz = t.finish_gz();
    let listed = HashMap::from([
        ("a.md".to_string(), read_sha(b"the listing's a\n")),
        // A sha in capitals is the same sha.
        (
            "b.md".to_string(),
            Listed::Read {
                sha: git_blob_sha(b"b\n").to_uppercase(),
            },
        ),
    ]);
    let run = read_all(&gz, 4096, CAP, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(
        run.events,
        vec![
            skipped("a.md", SkipReason::ShaMismatch),
            file("b.md", b"b\n")
        ]
    );
}

#[test]
fn a_file_one_byte_over_the_cap_is_skipped_without_being_buffered() {
    let over = vec![0u8; CAP as usize + 1];
    let mut t = TarBuilder::new();
    t.file(&path_in("huge.md"), &over);
    t.file(&path_in("after.md"), b"after\n");
    let gz = t.finish_gz();
    let listed = HashMap::from([
        ("huge.md".to_string(), read_sha(&over)),
        ("after.md".to_string(), read_sha(b"after\n")),
    ]);
    // Fed in pieces no bigger than 8 KiB, as a socket would.
    let run = read_all(&gz, 8 * 1024, CAP, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(
        run.events,
        vec![
            skipped("huge.md", SkipReason::OverCap),
            file("after.md", b"after\n")
        ]
    );
    assert!(
        run.peak <= 64 * 1024,
        "the reader held {} bytes at once for a file over the cap",
        run.peak
    );
}

#[test]
fn a_file_exactly_at_the_cap_is_read() {
    let at = vec![b'z'; CAP as usize];
    let mut t = TarBuilder::new();
    t.file(&path_in("at.md"), &at);
    let gz = t.finish_gz();
    let listed = HashMap::from([("at.md".to_string(), read_sha(&at))]);
    let run = read_all(&gz, 16 * 1024, CAP, listed);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.events, vec![file("at.md", &at)]);
    // One entry cap and the fixed buffers, nothing else.
    assert!(run.peak <= CAP as usize + 128 * 1024, "peak {}", run.peak);
}

/// `bytes` as gzip with no compression (stored deflate blocks): a 100 MB
/// archive without the time to compress it.
fn gzip_stored(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    let mut blocks = bytes.chunks(65535).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        out.extend_from_slice(&(block.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        out.extend_from_slice(block);
    }
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out
}

#[test]
fn a_100_mb_archive_of_small_files_is_held_one_entry_at_a_time() {
    const FILES: usize = 24_576;
    const SIZE: usize = 4096;
    let mut t = TarBuilder::new();
    let mut listed = HashMap::new();
    for i in 0..FILES {
        let mut bytes = format!("file {i}\n").into_bytes();
        bytes.resize(SIZE, b'.');
        let name = format!("dir{}/file{i}.md", i % 50);
        t.file(&path_in(&name), &bytes);
        listed.insert(name, read_sha(&bytes));
    }
    let tar = t.finish_tar();
    assert!(
        tar.len() > 100_000_000,
        "the archive is {} bytes",
        tar.len()
    );
    let gz = gzip_stored(&tar);
    drop(tar);

    let mut reader = TarballReader::new(CAP, move |p: &str| {
        listed.get(p).cloned().unwrap_or(Listed::Unlisted)
    });
    let mut files = 0usize;
    let mut payload = 0usize;
    for piece in gz.chunks(16 * 1024) {
        reader
            .push(piece, &mut |e| match e {
                TarEvent::File { bytes, .. } => {
                    files += 1;
                    payload += bytes.len();
                    Ok::<(), ()>(())
                }
                other => panic!("unexpected {other:?}"),
            })
            .expect("the archive reads");
    }
    reader.finish().expect("the archive ended where it should");
    assert_eq!(files, FILES);
    assert_eq!(payload, FILES * SIZE);
    // One 4 KiB entry and the fixed buffers: not the repo.
    assert!(
        reader.peak_buffer() <= 128 * 1024,
        "the reader held {} bytes at once",
        reader.peak_buffer()
    );
}

// ---- gzip and tar errors ---------------------------------------------------

fn simple_gz() -> Vec<u8> {
    let mut t = TarBuilder::new();
    t.file(&path_in("a.md"), &b"alpha beta gamma\n".repeat(200));
    t.file(&path_in("b.md"), &b"delta\n".repeat(100));
    t.finish_gz()
}

fn simple_listed() -> HashMap<String, Listed> {
    HashMap::from([
        (
            "a.md".to_string(),
            read_sha(&b"alpha beta gamma\n".repeat(200)),
        ),
        ("b.md".to_string(), read_sha(&b"delta\n".repeat(100))),
    ])
}

#[test]
fn bytes_that_are_not_gzip_are_a_gzip_error() {
    let run = read_all(b"this is not a tarball at all", 7, CAP, simple_listed());
    assert_eq!(run.result, Err(TarballError::Gzip));
    let run = read_all(
        &[0x1f, 0x8b, 9, 0, 0, 0, 0, 0, 0, 0],
        100,
        CAP,
        simple_listed(),
    );
    assert_eq!(run.result, Err(TarballError::Gzip), "an unknown method");
}

#[test]
fn a_damaged_deflate_stream_is_an_error_not_a_panic() {
    let mut gz = simple_gz();
    let mid = gz.len() / 2;
    for b in &mut gz[mid..mid + 8] {
        *b ^= 0xff;
    }
    let run = read_all(&gz, 64, CAP, simple_listed());
    assert!(run.result.is_err(), "a damaged stream was accepted");
}

#[test]
fn a_wrong_checksum_or_length_in_the_trailer_is_a_gzip_error() {
    for at_from_end in [8, 4] {
        let mut gz = simple_gz();
        let n = gz.len();
        gz[n - at_from_end] ^= 0x01;
        let run = read_all(&gz, 4096, CAP, simple_listed());
        assert_eq!(
            run.result,
            Err(TarballError::Gzip),
            "byte {at_from_end} from the end"
        );
    }
}

#[test]
fn a_stream_that_ends_early_is_truncated() {
    let gz = simple_gz();
    for cut in [5, gz.len() / 3, gz.len() - 9, gz.len() - 1] {
        let run = read_all(&gz[..cut], 4096, CAP, simple_listed());
        assert!(
            matches!(
                run.result,
                Err(TarballError::Truncated) | Err(TarballError::Gzip)
            ),
            "cut at {cut}: {:?}",
            run.result
        );
    }
}

#[test]
fn a_tar_header_with_a_wrong_checksum_is_a_tar_error() {
    let mut t = TarBuilder::new();
    t.file(&path_in("a.md"), b"a\n");
    let mut tar = t.finish_tar();
    tar[10] ^= 0x01; // inside the name: the header checksum no longer holds
    let run = read_all(&gzip(&tar), 4096, CAP, HashMap::new());
    assert_eq!(run.result, Err(TarballError::Tar));
}

#[test]
fn an_archive_that_stops_inside_an_entry_is_truncated() {
    let mut t = TarBuilder::new();
    t.file(&path_in("a.md"), &vec![b'a'; 3000]);
    let mut tar = t.finish_tar();
    tar.truncate(512 + 1000);
    let run = read_all(&gzip(&tar), 4096, CAP, simple_listed());
    assert_eq!(run.result, Err(TarballError::Truncated));
}

#[test]
fn errors_name_nothing_of_the_stream() {
    for e in [
        TarballError::Gzip,
        TarballError::Tar,
        TarballError::Truncated,
    ] {
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(ROOT) && !shown.contains("SECRET"));
    }
}
