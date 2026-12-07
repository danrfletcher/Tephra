//! atlas-27 PR-17, F1: a remote file that nobody fetched or pinned has no
//! path on disk, no answer gives one, and the product does not put one there
//! by another route (a mount, a File Provider extension, rclone, Drive for
//! desktop). Tephra's cache holds what was asked for and nothing else.
#![allow(dead_code)]

mod remote_support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use remote_support::files_under;
use remote_support::world::{World, DRIVE_SOURCE, GITHUB_SOURCE};

fn rel(files: Vec<PathBuf>) -> BTreeSet<String> {
    files
        .into_iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Every string in `v`, with the key it is under.
fn strings(v: &Value, key: &str, out: &mut Vec<(String, String)>) {
    match v {
        Value::String(s) => out.push((key.to_string(), s.clone())),
        Value::Array(a) => a.iter().for_each(|x| strings(x, key, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| strings(x, k, out)),
        _ => {}
    }
}

#[test]
fn nothing_is_on_disk_after_listing_and_indexing_and_no_answer_has_a_path() {
    let w = World::start();
    w.add_both();
    w.d.wait_active(GITHUB_SOURCE);
    w.d.wait_active(DRIVE_SOURCE);

    // The whole of both sources is listed, and indexed (the text read once and
    // dropped), and the data dir holds no content file for either.
    assert_eq!(
        rel(files_under(&w.clone_root())),
        set(&[]),
        "the GitHub cache"
    );
    assert_eq!(
        rel(files_under(&w.drive_root())),
        set(&[]),
        "the Drive cache"
    );
    assert_eq!(
        rel(files_under(&w.d.data_dir.join("remote"))),
        set(&[]),
        "anything under remote/"
    );

    let data_dir = w.d.data_dir.display().to_string();
    for source in [GITHUB_SOURCE, DRIVE_SOURCE] {
        let listing = w.d.ok(
            "unit.list",
            json!({ "source": source, "folder": "", "recursive": true }),
        );
        let files: Vec<&Value> = listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e.get("state").is_some())
            .collect();
        assert!(!files.is_empty(), "{source} lists files");
        for entry in files {
            assert_eq!(entry["state"], json!("remote"), "{entry}");
            assert_eq!(entry["cache_bytes"], json!(0), "{entry}");
            for key in entry.as_object().unwrap().keys() {
                assert!(
                    !["path", "local_path", "file", "uri", "url"].contains(&key.as_str()),
                    "an uncached file has a `{key}`: {entry}"
                );
            }
        }
        // No string of any answer points into the data dir or at an absolute
        // path.
        let mut all = Vec::new();
        strings(&listing, "", &mut all);
        strings(&w.d.ok("source.list", json!({})), "", &mut all);
        for (key, s) in all {
            assert!(!s.contains(&data_dir), "`{key}` shows the data dir: {s}");
            assert!(
                !s.starts_with('/') || key == "folder",
                "`{key}` is an absolute path: {s}"
            );
        }
    }
    w.close();
}

#[test]
fn only_a_fetched_or_pinned_file_is_ever_on_disk() {
    let w = World::start();
    w.add_both();
    w.d.wait_active(GITHUB_SOURCE);
    w.d.wait_active(DRIVE_SOURCE);

    // One fetch and one pin on each side.
    let fetched =
        w.d.ok("unit.fetch", json!({ "unit": "@github-atlas:README.md" }));
    assert_eq!(
        Path::new(fetched["path"].as_str().unwrap()),
        w.clone_root().join("README.md")
    );
    w.d.ok("unit.pin", json!({ "unit": "@github-atlas:docs/" }));
    w.wait_state(GITHUB_SOURCE, "docs/Guide.md", "pinned");

    w.d.ok("unit.fetch", json!({ "unit": "@gdrive:Plan.md" }));
    w.d.ok("unit.pin", json!({ "unit": "@gdrive:Roadmap.md" }));
    w.wait_state(DRIVE_SOURCE, "Roadmap.md", "pinned");

    assert_eq!(
        rel(files_under(&w.clone_root())),
        set(&["README.md", "docs/Guide.md"]),
        "the GitHub cache is what was fetched or pinned"
    );
    assert_eq!(
        rel(files_under(&w.drive_root())),
        set(&["Plan.md", "Roadmap.md"]),
        "the Drive cache is what was fetched or pinned"
    );

    // Everything else is still `remote`, with no bytes.
    let listing = w.d.ok(
        "unit.list",
        json!({ "source": GITHUB_SOURCE, "folder": "", "recursive": true }),
    );
    for entry in listing["entries"].as_array().unwrap() {
        let id = entry["id"].as_str().unwrap();
        if entry.get("state").is_some()
            && id != "@github-atlas:README.md"
            && id != "@github-atlas:docs/Guide.md"
        {
            assert_eq!(entry["state"], json!("remote"), "{entry}");
            assert_eq!(entry["cache_bytes"], json!(0), "{entry}");
        }
    }
    w.close();
}

// ---- the dependency and source fence ------------------------------------------------

/// Crates whose job is to put a remote's files on disk by another route.
const BANNED_CRATES: &[&str] = &[
    "fuse",
    "fuser",
    "fuse3",
    "fuse-rs",
    "libfuse",
    "macfuse",
    "osxfuse",
    "fskit",
    "fileprovider",
    "file-provider",
    "nfsserve",
    "rclone",
    "rust-rclone",
    "sys-mount",
    "mount",
    "libmount",
    "proc-mounts",
    "drivefs",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf()
}

#[test]
fn the_dependency_tree_has_no_mount_file_provider_fuse_or_rclone_crate() {
    let out = Command::new(env!("CARGO"))
        .args(["tree", "--workspace", "--prefix", "none", "--edges", "all"])
        .current_dir(workspace_root())
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let crates: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(
        crates.len() > 50,
        "cargo tree listed {} crates",
        crates.len()
    );
    let found: Vec<&&str> = crates
        .iter()
        .filter(|c| BANNED_CRATES.contains(&c.to_ascii_lowercase().as_str()))
        .collect();
    assert!(
        found.is_empty(),
        "a mount-style crate is in the tree: {found:?}"
    );
}

/// A whole-word, case-blind match, so `refused` is not `fuse`.
fn has_word(text: &str, word: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(i) = lower[from..].find(word) {
        let at = from + i;
        let before = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let end = at + word.len();
        let after = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before && after {
            return true;
        }
        from = at + 1;
    }
    false
}

/// The two files whose job is to name what is banned.
const BAN_LISTS: &[&str] = &[
    "remote_fence_no_path.rs",
    "fence_headless_no_gui_or_client_deps.rs",
];

/// What no crate may name. Mount and rclone commands in `src` are fenced by
/// `fence_no_mount_deps.rs` (the spikes' own tests still name rclone, which
/// is why it is not here).
const BANNED_WORDS: &[&str] = &[
    "drive for desktop",
    "google drive for desktop",
    "drivefs",
    "file provider",
    "fileprovider",
    "nsfileprovider",
];

fn walk(dir: &Path, visit: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name()
                .is_some_and(|n| n == "target" || n == "fixtures")
            {
                continue;
            }
            walk(&p, visit);
        } else {
            visit(&p);
        }
    }
}

#[test]
fn no_crate_refers_to_drive_for_desktop_a_mount_or_a_file_provider() {
    let crates = workspace_root().join("crates");
    let mut offenders = Vec::new();
    let mut looked_at = 0usize;
    walk(&crates, &mut |p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !(ext == "rs" || name == "Cargo.toml") || BAN_LISTS.contains(&name) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(p) else {
            return;
        };
        looked_at += 1;
        for word in BANNED_WORDS {
            if has_word(&text, word) {
                offenders.push(format!("{}: {word}", p.display()));
            }
        }
    });
    assert!(looked_at > 100, "looked at {looked_at} files");
    assert!(offenders.is_empty(), "{offenders:#?}");
}

#[test]
fn the_word_matcher_tells_a_mount_from_a_refusal() {
    assert!(has_word("mounted with FUSE here", "fuse"));
    assert!(has_word("a File Provider extension", "file provider"));
    assert!(has_word("fuse", "fuse"));
    assert!(!has_word("the call is refused", "fuse"));
    assert!(!has_word("diffuse", "fuse"));
    assert!(has_word("Google Drive for Desktop", "drive for desktop"));
}
