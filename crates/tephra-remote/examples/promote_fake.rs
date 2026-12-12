//! A fake Google Drive for `scripts/verify/remote-promote.sh` (tephra-3 PR-9),
//! steered from a script.
//!
//!   cargo run -p tephra-remote --features test-support --example promote_fake -- URL_FILE REQUEST_LOG
//!
//! It serves a whole Drive on a loopback port the system picks, writes the
//! base URL to URL_FILE, then reads one command per line on stdin and
//! answers each with one line on stdout (`ok <value>` or `error: ...`).
//!
//! The tree:
//!
//!   My Drive/Notes/2026/x.md          `# X`, the file a link points at
//!   My Drive/Notes/2026/Deep/y.md     links `[[@gdrive:My Drive/Notes/2026/x.md]]`
//!   My Drive/Notes/Ref.md             links it with an anchor and an alias
//!   My Drive/Notes/Locked.md          links it too, but is view-only
//!   My Drive/Notes/Plan.md            a file (a refusal: not a folder)
//!   Shared Drives/Team/{Two,Three}.md a Shared Drive
//!   Shared with me/Proj/a.md          a folder somebody else shared
//!   Shared with me/Proj/Sub/b.md      links a.md
//!   My Drive/Notes/SharedRef.md       links `Shared with me/Proj/a.md`
//!
//! Commands:
//!
//!   text ID           the bytes Drive holds for a file (a newline is `\n`)
//!   uploads ID        how many uploads Drive applied to a file
//!   view-only ID on|off   whether the account may only view the file
//!   add ID NAME PARENT TEXT   a new Markdown file in the folder PARENT
//!   clear             forget the requests so far
//!   dump              write the requests so far to REQUEST_LOG, one
//!                     `METHOD PATH QUERY` line each (never a header, so
//!                     never a token)
//!   writes            how many requests that were not a GET were seen
//!   quit              stop
//!
//! The ids are `x`, `y`, `ref`, `locked`, `plan`, `sharedref`, `pa` and `pb`
//! for the files, `notes`, `y2026`, `deep`, `proj` and `sub` for the folders
//! and `team` for the Shared Drive.
//! It binds loopback only, and exits when stdin closes.

use std::io::BufRead;

use tephra_remote::testing::FakeDrive;

const MD: &str = "text/markdown";

fn tree(drive: &FakeDrive) {
    drive.add_folder("notes", "Notes", None);
    drive.add_folder("y2026", "2026", Some("notes"));
    drive.add_folder("deep", "Deep", Some("y2026"));
    drive.add_file("x", "x.md", MD, Some("y2026"), b"# X\n\nA note.\n");
    drive.add_file(
        "y",
        "y.md",
        MD,
        Some("deep"),
        b"# Y\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
    drive.add_file(
        "ref",
        "Ref.md",
        MD,
        Some("notes"),
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#Top|the note]].\n",
    );
    drive.add_file(
        "locked",
        "Locked.md",
        MD,
        Some("notes"),
        b"# Locked\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
    drive.set_view_only("locked", true);
    drive.add_file("plan", "Plan.md", MD, Some("notes"), b"# Plan\n");
    // A folder somebody else shared with the account: Drive shows no parent
    // of it, so it is a top of "Shared with me".
    drive.add_folder("proj", "Proj", Some("elsewhere"));
    drive.add_folder("sub", "Sub", Some("proj"));
    drive.add_file("pa", "a.md", MD, Some("proj"), b"# A\n\nShared.\n");
    drive.add_file(
        "pb",
        "b.md",
        MD,
        Some("sub"),
        b"# B\n\nSee [[@gdrive:Shared with me/Proj/a.md#Top|a]].\n",
    );
    drive.share_with_me("proj");
    drive.hide_parents("proj");
    drive.add_file(
        "sharedref",
        "SharedRef.md",
        MD,
        Some("notes"),
        b"# SharedRef\n\nSee [[@gdrive:Shared with me/Proj/a.md]].\n",
    );
    drive.add_shared_drive("team", "Team");
    drive.add_file("two", "Two.md", MD, Some("team"), b"# Two\n");
    drive.add_file("three", "Three.md", MD, Some("team"), b"# Three\n");
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(url_file), Some(log_file)) = (args.next(), args.next()) else {
        eprintln!("usage: promote_fake URL_FILE REQUEST_LOG");
        std::process::exit(2);
    };
    let drive = FakeDrive::start().await;
    tree(&drive);
    std::fs::write(&url_file, drive.base_url()).expect("write the URL file");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(line) = rx.recv().await {
        let mut words = line.splitn(5, ' ');
        let command = words.next().unwrap_or("");
        let (a, b, c, d) = (
            words.next().unwrap_or(""),
            words.next().unwrap_or(""),
            words.next().unwrap_or(""),
            words.next().unwrap_or(""),
        );
        let answer = match command {
            "text" if !a.is_empty() => format!(
                "ok {}",
                String::from_utf8_lossy(&drive.content(a)).replace('\n', "\\n")
            ),
            "uploads" if !a.is_empty() => format!("ok {}", drive.upload_count(a)),
            "view-only" if !a.is_empty() && matches!(b.trim(), "on" | "off") => {
                drive.set_view_only(a, b.trim() == "on");
                format!("ok view-only {a} {}", b.trim())
            }
            "add" if !a.is_empty() && !b.is_empty() && !c.is_empty() => {
                let text = format!("# {}\n", d.trim());
                drive.add_file(a, b, MD, Some(c), text.as_bytes());
                format!("ok add {a}")
            }
            "clear" => {
                drive.request_log().clear();
                "ok clear".to_string()
            }
            "dump" => {
                let lines: Vec<String> = drive
                    .request_log()
                    .all()
                    .iter()
                    .map(|r| format!("{} {}", r.method, r.target()))
                    .collect();
                match std::fs::write(&log_file, lines.join("\n") + "\n") {
                    Ok(()) => format!("ok dump {}", lines.len()),
                    Err(e) => format!("error: {e}"),
                }
            }
            "writes" => format!(
                "ok {}",
                drive
                    .request_log()
                    .all()
                    .iter()
                    .filter(|r| r.method != "GET")
                    .count()
            ),
            "quit" => {
                println!("ok quit");
                return;
            }
            other => format!("error: unknown command `{other}`"),
        };
        println!("{answer}");
    }
}
