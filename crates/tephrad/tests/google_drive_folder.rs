//! G17 / G18 / F5 / F9: Google Drive's own folder on the Mac is never a
//! new local source, and a source rooted above it leaves it out. Every
//! fixture is a temporary folder that only has the SHAPE of the real one
//! (`Library/CloudStorage/GoogleDrive-x`); nothing reads the real home,
//! a real Drive folder or an account. Real registry, scan, catch-up,
//! rescan, watcher, listing and RPC server; no mocks.

mod fix_world;
mod fixtures;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fix_world::{announced, real_writer, wait_until, Client, Daemon, QUIET, WAIT};
use fixtures::TempSource;
use serde_json::{json, Value};
use tephra_cache::{Cache, NewUnit, SourceStatus};
use tephrad::fixes::FixEngine;
use tephrad::registry::SourceRegistry;
use tephrad::unit_list::UnitListError;

const DRIVE: &str = "Library/CloudStorage/GoogleDrive-x";

/// Files under Drive's own folder, in both of its accepted names.
const DRIVE_FILES: [&str; 3] = [
    "Library/CloudStorage/GoogleDrive-x/top.md",
    "Library/CloudStorage/GoogleDrive-x/My Drive/Notes/deep.md",
    "Library/CloudStorage/GoogleDrive/bare.md",
];

/// Near misses (E13) and other sync folders (F5): ordinary content.
const OTHER_FILES: [&str; 7] = [
    "real.md",
    "Library/CloudStorage/Dropbox/d.md",
    "Library/CloudStorage/GoogleDriveNotes/n.md",
    "Library/CloudStorage/OneDrive-Personal/o.md",
    "Library/CloudStorage/Box-Box/b.md",
    "Library/Mobile Documents/com~apple~CloudDocs/i.md",
    "My Drive/mirrored.md",
];

fn tree() -> TempSource {
    let src = fixtures::empty_source();
    for rel in DRIVE_FILES.iter().chain(OTHER_FILES.iter()) {
        src.write(rel, &format!("# {rel}\n"));
    }
    src
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().expect("canonicalize")
}

fn cached_paths(cache_path: &Path, source: &str) -> Vec<String> {
    let cache = Cache::open_read_only(cache_path).expect("open read-only");
    let id = cache.get_source(source).unwrap().expect("source").id;
    let mut paths: Vec<String> = cache
        .units_of_source(id)
        .unwrap()
        .into_iter()
        .map(|u| u.rel_path)
        .collect();
    paths.sort();
    paths
}

fn sorted(paths: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
    out.sort();
    out
}

fn registry_at(cache_path: &Path) -> SourceRegistry {
    SourceRegistry::new(Cache::open(cache_path).expect("cache")).expect("registry")
}

// ---- refusals (G17) -------------------------------------------------------

/// Everything a refusal must leave alone, as plain values.
#[derive(Debug, PartialEq)]
struct World {
    files: BTreeMap<String, (Vec<u8>, SystemTime)>,
    sources: Vec<(String, String, String)>,
    units: Vec<(String, String)>,
    promoted: usize,
    log: usize,
    pending: usize,
    queued_scans: usize,
}

fn world(d: &Daemon, outside: &TempSource) -> World {
    let cache = Cache::open(&d.cache_path).expect("cache");
    let mut files = BTreeMap::new();
    for (prefix, root) in [
        ("notes", d.notes.root()),
        ("other", d.other.root()),
        ("outside", outside.root()),
    ] {
        files.extend(
            fixtures::tree_snapshot(root)
                .into_iter()
                .map(|(k, v)| (format!("{prefix}/{k}"), v)),
        );
    }
    let sources = d
        .registry
        .list()
        .unwrap()
        .into_iter()
        .map(|r| (r.name, r.path, format!("{:?}", r.status)))
        .collect();
    let mut units = Vec::new();
    for name in ["notes", "other"] {
        units.extend(
            cached_paths(&d.cache_path, name)
                .into_iter()
                .map(|p| (name.to_string(), p)),
        );
    }
    World {
        files,
        sources,
        units,
        promoted: cache.promoted_roots().unwrap().len(),
        log: d.engine.list(None, 100).unwrap().len(),
        pending: cache.pending_fixes(None, None).unwrap().len(),
        queued_scans: d.registry.queued_scans(),
    }
}

/// Calls `method` with `{name, root}`, wants the `google_drive_folder`
/// refusal and an unchanged world; returns the message.
fn refused(
    d: &Daemon,
    client: &mut Client,
    outside: &TempSource,
    method: &str,
    name: &str,
    root: &Path,
) -> String {
    let before = world(d, outside);
    let reply = client.call(method, json!({ "name": name, "root": root }));
    let error = &reply["error"];
    assert_eq!(error["code"], json!(-32011), "{method} {root:?}: {reply}");
    assert_eq!(
        error["data"]["reason"],
        json!("google_drive_folder"),
        "{method} {root:?}: {reply}"
    );
    let message = error["message"].as_str().expect("a message").to_string();
    assert!(
        message.contains("tephractl source add drive <name> <folder>"),
        "{message}"
    );
    assert_eq!(world(d, outside), before, "{method} {root:?}");
    assert!(!d.registry.is_indexing(name), "no scan may be queued");
    let pushed = announced(client.drain(Duration::from_millis(600)));
    assert!(pushed.is_empty(), "nothing may be pushed: {pushed:?}");
    message
}

/// A daemon whose `notes` source (rooted above the folder) holds a
/// Drive folder, plus a second one outside every source.
fn refusal_world() -> (Daemon, TempSource) {
    let deep = format!("{DRIVE}/My Drive/Notes/n.md");
    let d = Daemon::start(
        &[("A.md", "# A\n"), ("sub/B.md", "# B\n"), (&deep, "# n\n")],
        &[("Other.md", "# other\n")],
        real_writer(),
        false,
    );
    let outside = fixtures::empty_source();
    outside.write(&deep, "# n\n");
    (d, outside)
}

#[test]
fn register_refuses_the_drive_folder_anything_in_it_and_symlinks_to_it() {
    let (d, outside) = refusal_world();
    let drive = outside.root().join(DRIVE);
    let deep = drive.join("My Drive/Notes");
    let links = fixtures::empty_source();
    let to_drive = links.root().join("to-drive");
    let into_drive = links.root().join("into-drive");
    symlink(&drive, &to_drive).unwrap();
    symlink(&deep, &into_drive).unwrap();

    let mut client = d.connect();
    client.settle();
    for root in [&drive, &deep, &to_drive, &into_drive] {
        refused(&d, &mut client, &outside, "source.register", "mine", root);
    }
    // Before the name check.
    refused(
        &d,
        &mut client,
        &outside,
        "source.register",
        "notes",
        &drive,
    );
    // After the path check: a Drive path that is not there.
    let gone = client.call(
        "source.register",
        json!({ "name": "mine", "root": drive.join("gone") }),
    );
    assert_eq!(gone["error"]["data"]["reason"], json!("not_a_folder"));
    d.close();
}

#[test]
fn promote_refuses_the_drive_folder_and_symlinks_to_it_with_the_same_sentence() {
    let (d, outside) = refusal_world();
    let drive = d.notes_root().join(DRIVE);
    let deep = drive.join("My Drive/Notes");
    let link_within = d.notes_root().join("sub/to-drive");
    let link_out = d.notes_root().join("sub/to-outside-drive");
    symlink(&drive, &link_within).unwrap();
    symlink(outside.root().join(DRIVE), &link_out).unwrap();

    let mut client = d.connect();
    client.settle();
    for root in [&drive, &deep, &link_within, &link_out] {
        let promoted = refused(&d, &mut client, &outside, "source.promote", "mine", root);
        let registered = refused(&d, &mut client, &outside, "source.register", "mine", root);
        assert_eq!(promoted, registered, "{root:?}");
    }
    // Before the name checks.
    for name in ["other", "has space"] {
        refused(&d, &mut client, &outside, "source.promote", name, &drive);
    }
    d.close();
}

#[test]
fn promote_of_a_folder_above_the_drive_folder_leaves_it_out() {
    let files: Vec<(String, &str)> = DRIVE_FILES
        .iter()
        .chain(OTHER_FILES.iter())
        .map(|rel| (rel.to_string(), "# x\n"))
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(r, t)| (r.as_str(), *t)).collect();
    let d = Daemon::start(&files, &[], real_writer(), false);
    let mut client = d.connect();

    let reply = client.call(
        "source.promote",
        json!({ "name": "lib", "root": d.notes_root().join("Library") }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(wait_until(WAIT, || !d.registry.is_indexing("lib")));

    let expected: Vec<&str> = OTHER_FILES
        .iter()
        .filter_map(|p| p.strip_prefix("Library/"))
        .collect();
    assert_eq!(cached_paths(&d.cache_path, "lib"), sorted(&expected));
    d.close();
}

// ---- the index (G18, E13, F5) ---------------------------------------------

#[test]
fn a_fresh_scan_of_a_bigger_source_leaves_the_drive_folder_out() {
    let src = tree();
    let before = fixtures::tree_snapshot(src.root());
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    let registry = registry_at(&cache_path);
    registry.register_and_wait("big", src.root()).expect("big");

    assert_eq!(cached_paths(&cache_path, "big"), sorted(&OTHER_FILES));
    assert_eq!(fixtures::tree_snapshot(src.root()), before);
}

#[test]
fn a_source_at_cloud_storage_leaves_drive_out_and_keeps_dropbox() {
    let src = tree();
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    let registry = registry_at(&cache_path);
    registry
        .register_and_wait("cloud", src.root().join("Library/CloudStorage"))
        .expect("cloud");

    assert_eq!(
        cached_paths(&cache_path, "cloud"),
        sorted(&[
            "Box-Box/b.md",
            "Dropbox/d.md",
            "GoogleDriveNotes/n.md",
            "OneDrive-Personal/o.md",
        ])
    );
}

/// The F5 folders are not refused as sources of their own either.
#[test]
fn other_sync_folders_and_near_misses_can_be_sources() {
    let src = tree();
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    let registry = registry_at(&cache_path);
    for (i, rel) in OTHER_FILES[1..].iter().enumerate() {
        let (folder, file) = rel.rsplit_once('/').unwrap();
        let name = format!("s{i}");
        registry
            .register_and_wait(&name, src.root().join(folder))
            .unwrap_or_else(|e| panic!("{folder}: {e}"));
        assert_eq!(cached_paths(&cache_path, &name), [file], "{folder}");
    }
}

// ---- rows indexed before the rule (F9) ------------------------------------

/// The folder name a tree is first scanned under, so that the rows an
/// older daemon would have written for Drive's folder are real scan rows.
const BEFORE: &str = "Library/CloudStorage/Elsewhere";

const LINKER: &str = "# Linker\n\n[[Dup]] and [[Moved]]\n";

/// A source `big` above the Drive folder whose cache holds rows for the
/// files in it, as a scan before the rule wrote them (hashes, inodes and
/// links included): the files are scanned under [`BEFORE`], then the
/// folder and its rows are renamed to [`DRIVE`].
fn source_with_drive_rows() -> (TempSource, tempfile::TempDir, PathBuf) {
    let src = fixtures::empty_source();
    src.write("Linker.md", LINKER);
    src.write("Moved.md", "# Moved, the control\n");
    src.write("keep.md", "# keep\n");
    src.write(&format!("{BEFORE}/Dup.md"), "# The same content\n");
    src.write(&format!("{BEFORE}/My Drive/deep.md"), "# deep\n");
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    registry_at(&cache_path)
        .register_and_wait("big", src.root())
        .expect("big");

    fs::rename(src.root().join(BEFORE), src.root().join(DRIVE)).unwrap();
    let renamed = Cache::open(&cache_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE units SET rel_path = replace(rel_path, ?1, ?2)",
            [BEFORE, DRIVE],
        )
        .unwrap();
    assert!(renamed > 0);
    let seeded = cached_paths(&cache_path, "big");
    assert!(seeded.contains(&format!("{DRIVE}/Dup.md")), "{seeded:?}");
    (src, data, cache_path)
}

#[test]
fn startup_catch_up_drops_drive_rows_without_rewriting_or_logging_anything_for_them() {
    let (src, _data, cache_path) = source_with_drive_rows();
    // The same content as a row about to be dropped, outside Drive, and
    // a real rename as the control that the fixer is listening.
    src.write("Copy.md", "# The same content\n");
    fs::rename(src.root().join("Moved.md"), src.root().join("Renamed.md")).unwrap();

    let registry = Arc::new(registry_at(&cache_path));
    let engine = Arc::new(FixEngine::new(&cache_path, real_writer()));
    registry.set_rename_fixer(engine.clone());
    engine.set_sink(registry.clone());
    registry.start_all(|| false);

    assert!(wait_until(WAIT, || !engine
        .list(None, 100)
        .unwrap()
        .is_empty()));
    std::thread::sleep(QUIET);
    assert_eq!(
        cached_paths(&cache_path, "big"),
        sorted(&["Copy.md", "Linker.md", "Renamed.md", "keep.md"])
    );
    let log = engine.list(None, 100).unwrap();
    assert_eq!(log.len(), 1, "only the control: {log:?}");
    assert!(
        log[0].old.as_deref().is_some_and(|o| o.contains("Moved")),
        "{log:?}"
    );
    assert_eq!(
        fs::read_to_string(src.root().join("Linker.md")).unwrap(),
        "# Linker\n\n[[Dup]] and [[Renamed]]\n",
        "the link to the dropped file keeps its text"
    );
}

#[test]
fn rescan_drops_drive_rows_without_rewriting_or_logging_anything() {
    let (src, _data, cache_path) = source_with_drive_rows();
    src.write("Copy.md", "# The same content\n");
    let before = fixtures::tree_snapshot(src.root());

    let registry = Arc::new(registry_at(&cache_path));
    let engine = Arc::new(FixEngine::new(&cache_path, real_writer()));
    registry.set_rename_fixer(engine.clone());
    engine.set_sink(registry.clone());
    registry.rescan("big").expect("rescan");
    std::thread::sleep(QUIET);

    assert_eq!(
        cached_paths(&cache_path, "big"),
        sorted(&["Copy.md", "Linker.md", "Moved.md", "keep.md"])
    );
    assert!(engine.list(None, 100).unwrap().is_empty());
    assert_eq!(fixtures::tree_snapshot(src.root()), before);
}

#[test]
fn a_source_already_inside_the_drive_folder_keeps_every_file() {
    const FILES: [&str; 3] = ["a.md", "sub/b.md", "Library/CloudStorage/c.md"];
    let outer = fixtures::empty_source();
    let root = outer.root().join(DRIVE);
    for rel in FILES {
        outer.write(&format!("{DRIVE}/{rel}"), "# x\n");
    }
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    // Seeded straight into the cache: register refuses this root now.
    {
        let cache = Cache::open(&cache_path).unwrap();
        let id = cache
            .register_source(
                "drive",
                canonical(&root).to_str().unwrap(),
                SourceStatus::Active,
            )
            .unwrap();
        for rel in FILES {
            cache
                .insert_unit(&NewUnit {
                    source_id: id,
                    rel_path: rel,
                    mtime: None,
                    frontmatter_json: None,
                    kind: "prose",
                    size: None,
                    too_large: false,
                    hash: None,
                    inode: None,
                    device: None,
                })
                .unwrap();
        }
        cache.mark_scan_started(id).unwrap();
        cache.mark_scan_finished(id).unwrap();
    }

    let registry = registry_at(&cache_path);
    registry.start_all(|| false);
    assert_eq!(cached_paths(&cache_path, "drive"), sorted(&FILES));
    registry.rescan("drive").expect("rescan");
    assert_eq!(cached_paths(&cache_path, "drive"), sorted(&FILES));
}

// ---- unit.list and the watcher --------------------------------------------

#[test]
fn unit_list_never_shows_the_drive_folder() {
    let src = tree();
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    let registry = registry_at(&cache_path);
    registry.register_and_wait("big", src.root()).expect("big");

    let list = |folder: &str, recursive: bool| -> Vec<String> {
        let wire = registry.list_units("big", folder, recursive).expect(folder);
        let wire: Value = serde_json::to_value(wire).unwrap();
        wire["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["rel_path"].as_str().unwrap().to_string())
            .collect()
    };
    let all = list("", true);
    assert!(all.iter().any(|p| p == "Library/CloudStorage/Dropbox/d.md"));
    assert!(
        !all.iter().any(|p| p
            .split('/')
            .any(|c| c == "GoogleDrive-x" || c == "GoogleDrive")),
        "{all:?}"
    );
    let cloud = list("Library/CloudStorage", false);
    assert_eq!(cloud.len(), 4, "{cloud:?}");

    for folder in [
        DRIVE,
        "Library/CloudStorage/GoogleDrive",
        "Library/CloudStorage/GoogleDrive-x/My Drive",
    ] {
        let error = match registry.list_units("big", folder, false) {
            Err(UnitListError::Source(message)) => message,
            other => panic!("{folder}: {:?}", other.map(|w| w.folder)),
        };
        assert_eq!(error, format!("no such folder: {folder}"));
    }
}

#[test]
fn the_watcher_does_not_index_a_file_written_in_the_drive_folder() {
    let src = tree();
    let data = tempfile::tempdir().unwrap();
    let cache_path = data.path().join("cache.db");
    let registry = registry_at(&cache_path);
    registry.register_and_wait("big", src.root()).expect("big");

    // Written again each round: a watcher that has only just started can
    // miss the first event.
    let deadline = Instant::now() + WAIT;
    let mut round = 0;
    loop {
        round += 1;
        src.write(&format!("{DRIVE}/new-{round}.md"), "# drive\n");
        src.write(&format!("control-{round}.md"), "# control\n");
        let control = format!("control-{round}.md");
        if wait_until(Duration::from_millis(1500), || {
            cached_paths(&cache_path, "big").contains(&control)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "the control was never indexed");
    }
    let paths = cached_paths(&cache_path, "big");
    assert!(
        !paths.iter().any(|p| p.starts_with(DRIVE)),
        "nothing under Drive: {paths:?}"
    );
}
