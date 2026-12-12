//! tephra-3 PR-4 (F1): a whole-account first index keeps no archive on disk.
//! The daemon runs in this process, so this file's one test points the
//! process's `TMPDIR` at an empty directory BEFORE anything starts, runs a
//! full pass (every repo of the account, the odd entries included), and
//! checks that directory is still empty and that neither it nor the data
//! dir holds a `.tar`, `.gz` or `.tgz` file. It is a file of its own, with
//! one test, so no other test of a binary shares the changed `TMPDIR`.
#![allow(dead_code)]

mod remote_support;

use remote_support::{archives_under, files_under, Daemon, Fake};
use serde_json::json;

#[test]
fn a_full_pass_leaves_the_temp_dir_empty_and_no_archive_anywhere() {
    // The scanner finds what it is meant to find (so an empty result means
    // something): a stray archive of each kind is seen, a note is not.
    let probe = tempfile::tempdir().unwrap();
    for name in ["a.tar", "b.GZ", "c/d.tgz"] {
        let path = probe.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }
    std::fs::write(probe.path().join("note.md"), b"x").unwrap();
    assert_eq!(archives_under(probe.path()).len(), 3);

    // The data dir is made where the system puts temp files; THEN `TMPDIR`
    // moves to an empty directory (nothing else is running yet).
    let data_dir = tempfile::tempdir().unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    std::env::set_var("TMPDIR", temp_dir.path());
    assert_eq!(
        std::fs::canonicalize(std::env::temp_dir()).unwrap(),
        std::fs::canonicalize(temp_dir.path()).unwrap(),
        "TMPDIR is in effect for this process"
    );
    // A temp file made now lands in it (so a daemon's would too).
    drop(tempfile::NamedTempFile::new().unwrap());
    assert!(files_under(temp_dir.path()).is_empty());

    let fake = Fake::start();
    let gh = &fake.gh;
    gh.set_login("danrfletcher");
    gh.set_org_owner("northcoders", true);
    for full in ["danrfletcher/alpha", "northcoders/course"] {
        gh.add_repo(full, "main");
        gh.put_file(full, "main", "README.md", b"# readme\n\nA paragraph.\n");
        gh.put_file(
            full,
            "main",
            "src/lib.rs",
            b"pub fn one() -> u32 {\n    1\n}\n",
        );
    }
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "assets/logo.png",
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "notes/model.md",
        b"version https://git-lfs.github.com/spec/v1\noid sha256:abc123\nsize 12345\n",
    );
    gh.put_symlink("danrfletcher/alpha", "main", "link.md", "README.md");
    // A file that is itself an archive by name is read as any other file.
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "dist/bundle.tar.gz",
        &[0x1f, 0x8b, 8, 0],
    );
    gh.add_repo("danrfletcher/void", "main");
    gh.set_empty("danrfletcher/void", true);

    let d = Daemon::restart(&fake, data_dir.path());
    d.ok("source.add_github", json!({"name": "gh"}));
    let row = d.wait_active("gh");
    assert_eq!(row["index_done"], row["index_total"], "{row}");
    assert_eq!(fake.gh.tarball_requests().len(), 2, "the passes did run");
    // The cache was written (the pass really indexed something).
    assert!(data_dir.path().join("cache.db").exists());

    assert!(
        files_under(temp_dir.path()).is_empty(),
        "TMPDIR is not empty: {:?}",
        files_under(temp_dir.path())
    );
    assert!(
        std::fs::read_dir(temp_dir.path()).unwrap().next().is_none(),
        "TMPDIR holds a directory"
    );
    assert!(archives_under(temp_dir.path()).is_empty());
    assert!(
        archives_under(data_dir.path()).is_empty(),
        "{:?}",
        archives_under(data_dir.path())
    );
    assert!(files_under(&data_dir.path().join("remote")).is_empty());
    d.close();
    assert!(files_under(temp_dir.path()).is_empty());
}
