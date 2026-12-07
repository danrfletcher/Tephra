//! A fake GitHub you steer from a script, for `scripts/verify/remote-pr-14.sh`.
//!
//!   cargo run -p tephra-remote --features test-support --example fix_fake -- URL_FILE REQUEST_LOG
//!
//! It serves the repo `danrfletcher/atlas` (branch `main`: `README.md` and
//! `notes/other.md`, which link `[[@github-atlas:docs/setup.md]]`, and
//! `docs/setup.md`) on a loopback port the system picks, writes the base URL
//! to URL_FILE, and reads one command per line on stdin, answering each with
//! one line on stdout that starts `ok`:
//!
//!   put PATH TEXT...   a new commit that sets PATH to TEXT and a newline
//!   rename OLD NEW     a new commit that moves OLD to NEW, same bytes
//!   tree DIR           writes every file at the tip of `main` under DIR (so
//!                      a script can mirror GitHub's tree into a git repo)
//!   last               the tip: `ok <sha> <message of the commit>`
//!   file PATH          `ok <the bytes of PATH, a newline written \n>`
//!   protect | unprotect  the branch refuses (422) / takes ref updates
//!   writes             how many requests that were not a GET were seen
//!   dump               write the requests so far to REQUEST_LOG, one
//!                      `METHOD PATH` line each (never a header, so never a
//!                      token)
//!   quit               stop
//!
//! It binds loopback only, and exits when stdin closes.

use std::io::BufRead;

use tephra_remote::testing::{FakeGithub, Protection};

const REPO: &str = "danrfletcher/atlas";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(url_file), Some(log_file)) = (args.next(), args.next()) else {
        eprintln!("usage: fix_fake URL_FILE REQUEST_LOG");
        std::process::exit(2);
    };

    let github = FakeGithub::start().await;
    github.add_repo(REPO, "main");
    github.put_file(
        REPO,
        "main",
        "README.md",
        b"# Atlas\n\nInstall: [[@github-atlas:docs/setup.md]]\n",
    );
    github.put_file(
        REPO,
        "main",
        "notes/other.md",
        b"# Other\n\nSee [[@github-atlas:docs/setup.md|the setup]].\n",
    );
    github.put_file(REPO, "main", "docs/setup.md", b"setup\n");
    std::fs::write(&url_file, github.base_url()).expect("write the URL file");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(line) = rx.recv().await {
        let (command, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        let answer = match command {
            "put" => match rest.split_once(' ') {
                Some((path, text)) => {
                    let sha = github.put_file(REPO, "main", path, format!("{text}\n").as_bytes());
                    format!("ok put {path} -> {sha}")
                }
                None => "error: put PATH TEXT".to_string(),
            },
            "rename" => match rest.split_once(' ') {
                Some((old, new)) => {
                    let sha = github.rename_files(REPO, "main", &[(old, new)]);
                    format!("ok rename {old} -> {new} ({sha})")
                }
                None => "error: rename OLD NEW".to_string(),
            },
            "tree" => {
                let dir = std::path::Path::new(rest.trim());
                let mut written = 0;
                for path in github.paths(REPO, "main") {
                    let bytes = github.file(REPO, "main", &path).unwrap_or_default();
                    let target = dir.join(&path);
                    std::fs::create_dir_all(target.parent().unwrap()).expect("make a folder");
                    std::fs::write(&target, bytes).expect("write a file");
                    written += 1;
                }
                // A file that has gone since the last mirror is removed.
                remove_gone(dir, dir, &github.paths(REPO, "main"));
                format!("ok tree {written} files")
            }
            "last" => {
                let commits = github.commits(REPO, "main");
                let last = commits.last().expect("a commit");
                format!("ok {} {}", last.sha, last.message)
            }
            "file" => match github.file(REPO, "main", rest.trim()) {
                Some(bytes) => format!(
                    "ok {}",
                    String::from_utf8_lossy(&bytes).replace('\n', "\\n")
                ),
                None => "error: no such file".to_string(),
            },
            "protect" => {
                github.protect_branch(REPO, "main", Some(Protection::Unprocessable422));
                "ok protect".to_string()
            }
            "unprotect" => {
                github.protect_branch(REPO, "main", None);
                "ok unprotect".to_string()
            }
            "writes" => {
                let n = github
                    .request_log()
                    .all()
                    .iter()
                    .filter(|r| r.method != "GET")
                    .count();
                format!("ok {n}")
            }
            "dump" => {
                let mut text = String::new();
                for r in github.request_log().all() {
                    text.push_str(&format!("{} {}\n", r.method, r.path));
                }
                std::fs::write(&log_file, text).expect("write the request log");
                "ok dump".to_string()
            }
            "quit" => {
                println!("ok quit");
                return;
            }
            other => format!("error: unknown command `{other}`"),
        };
        println!("{answer}");
    }
}

/// Removes the files under `dir` that are not paths of the tree (never
/// `.git`).
fn remove_gone(root: &std::path::Path, dir: &std::path::Path, paths: &[String]) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if path.is_dir() {
            remove_gone(root, &path, paths);
        } else if let Ok(rel) = path.strip_prefix(root) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !paths.contains(&rel) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}
