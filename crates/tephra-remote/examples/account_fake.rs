//! A fake GitHub holding a 209-repo account signed in as `danrfletcher`
//! (`FakeGithub::seed_whole_account`, with a few more files in some repos,
//! and in `danrfletcher/repo-100` a binary `assets/logo.png`, an LFS pointer
//! `notes/model.md` and a symlink `link.md`), steered from a script, for
//! `scripts/verify/account-pr-4.sh`.
//!
//!   cargo run -p tephra-remote --features test-support --example account_fake -- URL_FILE REQUEST_LOG
//!
//! It serves the API on a loopback port the system picks (the tarball
//! download host is a second loopback port of the fake's own), writes the
//! API base URL to URL_FILE, then reads one command per line on stdin and
//! answers each with one line on stdout:
//!
//!   cut N      the next download is cut after N entries (the connection
//!              fails part way through the body)
//!   skip       the next download is served whole (it takes a turn of the
//!              `cut` script, so `skip` then `cut 1` cuts the second one)
//!   delay MS   every download starts to answer MS milliseconds late
//!   clear      forget the requests so far
//!   dump       write the requests so far to REQUEST_LOG, one line each:
//!              `api METHOD PATH [auth]` for the API (`auth` when it carried
//!              an Authorization header) and `download METHOD [auth]` for
//!              the download host (a path is a signed URL and is not kept)
//!   quit       stop
//!
//! It binds loopback only and exits when stdin closes. A line of the log
//! never holds a header value, so never a token.

use std::io::BufRead;

use tephra_remote::testing::FakeGithub;

/// One word that only this repo's notes hold: `owner/repo-1` is `ownerrepo1`.
fn marker(repo: &str) -> String {
    repo.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(url_file), Some(log_file)) = (args.next(), args.next()) else {
        eprintln!("usage: account_fake URL_FILE REQUEST_LOG");
        std::process::exit(2);
    };

    let github = FakeGithub::start().await;
    github.seed_whole_account();
    for repo in github.account_repo_names() {
        if repo == "danrfletcher/empty-repo" {
            continue;
        }
        github.put_file(
            &repo,
            "main",
            "docs/notes.md",
            format!("# Notes\n\nSee [[README]]. A block of {}.\n", marker(&repo)).as_bytes(),
        );
        github.put_file(
            &repo,
            "main",
            "src/lib.rs",
            b"pub fn one() -> u32 {\n    1\n}\n",
        );
    }
    // The odd entries, in one repo (`danrfletcher/repo-100`): a binary file,
    // a Git LFS pointer standing in for a note, and a symlink. A pass keeps
    // each listed by name and reads none of them.
    let odd = "danrfletcher/repo-100";
    github.put_file(
        odd,
        "main",
        "assets/logo.png",
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    github.put_file(
        odd,
        "main",
        "notes/model.md",
        b"version https://git-lfs.github.com/spec/v1\noid sha256:abc123\nsize 12345\n",
    );
    github.put_symlink(odd, "main", "link.md", "README.md");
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
            "cut" => match rest.trim().parse::<usize>() {
                Ok(n) => {
                    github.cut_next_tarball_after(n);
                    format!("ok cut {n}")
                }
                Err(_) => "error: cut N".to_string(),
            },
            "skip" => {
                github.cut_next_tarball_after(usize::MAX);
                "ok skip".to_string()
            }
            "delay" => match rest.trim().parse::<u64>() {
                Ok(ms) => {
                    github.set_tarball_delay(std::time::Duration::from_millis(ms));
                    format!("ok delay {ms}")
                }
                Err(_) => "error: delay MS".to_string(),
            },
            "clear" => {
                github.request_log().clear();
                github.codeload_log().clear();
                "ok clear".to_string()
            }
            "dump" => {
                let mut text = String::new();
                for r in github.request_log().all() {
                    let auth = r.headers.iter().any(|(k, _)| k == "authorization");
                    text.push_str(&format!(
                        "api {} {}{}\n",
                        r.method,
                        r.path,
                        if auth { " auth" } else { "" }
                    ));
                }
                for r in github.codeload_log().all() {
                    let auth = r.headers.iter().any(|(k, _)| k == "authorization");
                    text.push_str(&format!(
                        "download {}{}\n",
                        r.method,
                        if auth { " auth" } else { "" }
                    ));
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
