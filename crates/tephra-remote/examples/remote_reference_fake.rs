//! The fake GitHub and fake Drive of the "Remote sources" reference, for
//! `scripts/verify/remote-pr-17.sh`.
//!
//!   cargo run -p tephra-remote --features test-support --example remote_reference_fake -- URL_FILE
//!
//! It serves the same two trees `crates/tephrad/tests/remote_rpc_reference.rs`
//! drives, so a call against it answers what the reference shows:
//!
//! - GitHub: the repo `danrfletcher/atlas` (branch `main`: `README.md`,
//!   `docs/Guide.md`, `src/lib.rs`, `assets/logo.png`);
//! - Drive: the My Drive folder `Notes` (id `fld`): `Plan.md`, `Roadmap.md`,
//!   the Google Doc `Meeting`, the Google Sheet `Budget` and `logo.png`.
//!
//! Each listens on a loopback port the system picks, behind a gate that can
//! cut the connection. URL_FILE gets two lines, `github <base url>` and
//! `drive <base url>`. Any token is accepted. Then it reads one command per
//! line on stdin, answering each with one line on stdout:
//!
//!   down | up   both connections are refused / back, on the same ports
//!   quit        stop
//!
//! It binds loopback only, and exits when stdin closes.

use std::io::BufRead;

use tephra_remote::testing::{FakeDrive, FakeGithub, LinkGate};

const REPO: &str = "danrfletcher/atlas";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(url_file) = std::env::args().nth(1) else {
        eprintln!("usage: remote_reference_fake URL_FILE");
        std::process::exit(2);
    };

    let github = FakeGithub::start().await;
    github.add_repo(REPO, "main");
    github.put_file(
        REPO,
        "main",
        "README.md",
        b"# Atlas\n\nSee [[@vault:note]] and [[Guide]].\n\n## Setup\n",
    );
    github.put_file(
        REPO,
        "main",
        "docs/Guide.md",
        b"# Guide\n\nBack to [[README]].\n",
    );
    github.put_file(
        REPO,
        "main",
        "src/lib.rs",
        b"pub fn atlas() -> u32 {\n    1\n}\n",
    );
    github.put_file(
        REPO,
        "main",
        "assets/logo.png",
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    let github_gate = LinkGate::in_front_of(github.base_url()).await;

    let drive = FakeDrive::start().await;
    drive.add_folder("fld", "Notes", None);
    drive.add_file(
        "p1",
        "Plan.md",
        "text/markdown",
        Some("fld"),
        b"# Plan\n\nSee [[Roadmap]].\n",
    );
    drive.add_file(
        "r1",
        "Roadmap.md",
        "text/markdown",
        Some("fld"),
        b"# Roadmap\n",
    );
    drive.add_doc(
        "d1",
        "Meeting",
        Some("fld"),
        "# Meeting\n\nAgenda in [[Roadmap]].\n",
    );
    drive.add_native(
        "s1",
        "Budget",
        "application/vnd.google-apps.spreadsheet",
        Some("fld"),
    );
    drive.add_file(
        "l1",
        "logo.png",
        "image/png",
        Some("fld"),
        &[0x89, b'P', b'N', b'G'],
    );
    // The gate fronts the host; the API root is `/drive/v3` under it.
    let host = drive.base_url().trim_end_matches("/drive/v3").to_string();
    let drive_gate = LinkGate::in_front_of(&host).await;

    std::fs::write(
        &url_file,
        format!(
            "github {}\ndrive {}/drive/v3\n",
            github_gate.base_url(),
            drive_gate.base_url()
        ),
    )
    .expect("write the URL file");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(line) = rx.recv().await {
        let answer = match line.trim() {
            "down" => {
                github_gate.down();
                drive_gate.down();
                "ok down"
            }
            "up" => {
                github_gate.up().await;
                drive_gate.up().await;
                "ok up"
            }
            "quit" => {
                println!("ok quit");
                return;
            }
            other => {
                println!("error: unknown command `{other}`");
                continue;
            }
        };
        println!("{answer}");
    }
}
