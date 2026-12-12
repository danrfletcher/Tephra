//! `tests/cli/source_add_scope.rs` (tephra-3 PR-2, G10/E10): the whole-account
//! forms of `tephractl source add github|drive`, from argv to the request
//! sent. The params sent are asserted exactly (`{name}`, or `{name,
//! include_*: false}`, never a stray key); a refusal that argv alone decides
//! sends no request (the mock server sees none); and the daemon's plain
//! refusal of a whole-account call prints on stderr with exit 1 and nothing
//! on stdout.

use serde_json::{json, Value};
use tephractl::cli::{self, Action, ArgsError, Command};
use tephractl::commands::{self, CommandOutcome};
use tephractl::render;
use tephractl::transport::RpcClient;

use crate::support::{load_expected, load_fixture, Behavior, MockServer};

const GITHUB_REFUSAL: &str = "adding a whole GitHub account is not available yet: nothing was added and GitHub was not called (to add one repository, give owner/repo)";
const DRIVE_REFUSAL: &str = "adding the whole Google Drive is not available yet: nothing was added and Google was not called (to add one folder, give the folder)";

fn parse(args: &[&str]) -> Result<Command, ArgsError> {
    match cli::parse_args(args)? {
        Action::Help => panic!("expected a command, got help"),
        Action::Run(parsed) => Ok(parsed.command),
    }
}

/// Parses `args` (it must parse) and runs the command against a mock server
/// that answers with `fixture`. Returns the outcome and the one request.
fn run_against(args: &[&str], fixture: &str) -> (CommandOutcome, Vec<Value>) {
    let server = MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: load_fixture(fixture),
    }]);
    let command = parse(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
    let mut stdin: &[u8] = &[];
    let outcome = commands::execute(&command, false, &client, &mut stdin);
    let sent = server.received().into_iter().map(|r| r.body).collect();
    (outcome, sent)
}

// ---- the exact params sent -------------------------------------------------

#[test]
fn a_whole_account_call_sends_the_name_and_nothing_else_by_default() {
    let (outcome, sent) = run_against(
        &["source", "add", "github", "gh"],
        "source_add_github_refused_whole_account",
    );
    assert_eq!(sent.len(), 1, "one call, never retried");
    assert_eq!(sent[0]["method"], "source.add_github");
    assert_eq!(sent[0]["params"], json!({"name": "gh"}));
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.stdout, "");
    assert_eq!(outcome.stderr, format!("tephractl: {GITHUB_REFUSAL}\n"));
}

#[test]
fn a_whole_drive_call_sends_the_name_and_nothing_else_by_default() {
    let (outcome, sent) = run_against(
        &["source", "add", "drive", "gdrive"],
        "source_add_drive_refused_whole_drive",
    );
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["method"], "source.add_drive");
    assert_eq!(sent[0]["params"], json!({"name": "gdrive"}));
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.stdout, "");
    assert_eq!(outcome.stderr, format!("tephractl: {DRIVE_REFUSAL}\n"));
}

#[test]
fn a_switch_key_is_sent_only_for_a_switch_turned_off() {
    let github: [(&[&str], Value); 3] = [
        (&["--no-orgs"], json!({"name": "gh", "include_orgs": false})),
        (
            &["--no-forks"],
            json!({"name": "gh", "include_forks": false}),
        ),
        (
            &["--no-forks", "--no-orgs"],
            json!({"name": "gh", "include_orgs": false, "include_forks": false}),
        ),
    ];
    for (flags, params) in github {
        let mut args = vec!["source", "add", "github", "gh"];
        args.extend(flags);
        let (outcome, sent) = run_against(&args, "source_add_github_refused_whole_account");
        assert_eq!(sent.len(), 1, "{flags:?}");
        assert_eq!(sent[0]["params"], params, "{flags:?}");
        assert_eq!(outcome.exit_code, 1, "{flags:?}");
        assert_eq!(outcome.stdout, "", "{flags:?}");
    }
    let drive: [(&[&str], Value); 3] = [
        (
            &["--no-shared-drives"],
            json!({"name": "gd", "include_shared_drives": false}),
        ),
        (
            &["--no-shared-with-me"],
            json!({"name": "gd", "include_shared_with_me": false}),
        ),
        (
            &["--no-shared-with-me", "--no-shared-drives"],
            json!({"name": "gd", "include_shared_drives": false, "include_shared_with_me": false}),
        ),
    ];
    for (flags, params) in drive {
        let mut args = vec!["source", "add", "drive", "gd"];
        args.extend(flags);
        let (outcome, sent) = run_against(&args, "source_add_drive_refused_whole_drive");
        assert_eq!(sent.len(), 1, "{flags:?}");
        assert_eq!(sent[0]["method"], "source.add_drive", "{flags:?}");
        assert_eq!(sent[0]["params"], params, "{flags:?}");
        assert_eq!(outcome.exit_code, 1, "{flags:?}");
        assert_eq!(outcome.stdout, "", "{flags:?}");
    }
}

#[test]
fn a_single_repo_and_a_single_folder_send_what_they_always_sent() {
    let (_, sent) = run_against(
        &["source", "add", "github", "g", "o/r"],
        "source_add_github_success",
    );
    assert_eq!(sent[0]["params"], json!({"name": "g", "repo": "o/r"}));
    let (_, sent) = run_against(
        &["source", "add", "github", "g", "o/r", "--branch", "dev"],
        "source_add_github_success",
    );
    assert_eq!(
        sent[0]["params"],
        json!({"name": "g", "repo": "o/r", "branch": "dev"})
    );
    let (_, sent) = run_against(
        &["source", "add", "drive", "d", "Notes"],
        "source_add_drive_success",
    );
    assert_eq!(sent[0]["params"], json!({"name": "d", "folder": "Notes"}));
}

// ---- E10: refused by the CLI, no request -----------------------------------

#[test]
fn e10_refusals_by_argv_send_zero_requests() {
    let server = MockServer::start(vec![]);
    let cases: [(&[&str], &str); 8] = [
        (
            &["source", "add", "github", "gh", "--branch", "main"],
            "needs <owner/repo>",
        ),
        (
            &["source", "add", "github", "gh", "o/r", "--no-forks"],
            "--no-forks cannot be used with <owner/repo>",
        ),
        (
            &["source", "add", "github", "gh", "o/r", "--no-orgs"],
            "--no-orgs cannot be used with <owner/repo>",
        ),
        (
            &[
                "source",
                "add",
                "drive",
                "gd",
                "Notes",
                "--no-shared-drives",
            ],
            "--no-shared-drives cannot be used with <folder>",
        ),
        (
            &[
                "source",
                "add",
                "drive",
                "gd",
                "Notes",
                "--no-shared-with-me",
            ],
            "--no-shared-with-me cannot be used with <folder>",
        ),
        (
            &["source", "add", "drive", "gd", "--no-forks"],
            "unrecognized argument: --no-forks",
        ),
        (
            &["source", "add", "github", "gh", "--no-shared-drives"],
            "unrecognized argument: --no-shared-drives",
        ),
        (
            &["source", "add", "github", "gh", "owner/*"],
            "pick one repo",
        ),
    ];
    for (args, phrase) in cases {
        let err = parse(args).expect_err(&format!("{args:?} should be refused"));
        assert!(err.0.contains(phrase), "{args:?}: {err}");
        assert!(!err.0.contains("cannot be added"), "{args:?}: {err}");
    }
    assert!(server.received().is_empty());
}

#[test]
fn the_old_habit_and_a_misplaced_local_send_zero_requests() {
    let server = MockServer::start(vec![]);
    let err = parse(&["source", "add", "github", "/home/dan/notes"]).unwrap_err();
    assert!(err.0.contains("invalid source name"), "{err}");
    assert!(err.0.contains("--local"), "{err}");
    for args in [
        &["source", "add", "github", "--local", "g", "/p"][..],
        &["source", "add", "drive", "--local", "d", "/p"][..],
        &["source", "add", "--local", "--local", "n", "/p"][..],
        &["source", "add", "--local", "n", "/p", "--branch", "b"][..],
        &["source", "add", "--local", "n", "/p", "--no-orgs"][..],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
    assert!(server.received().is_empty());
}

// ---- --local ---------------------------------------------------------------

#[test]
fn local_adds_a_local_source_named_github_or_drive_through_source_register() {
    for name in ["github", "drive"] {
        let server = MockServer::start(vec![Behavior::Respond {
            status: 200,
            body: load_fixture("source_register_success"),
        }]);
        let command = parse(&["source", "add", "--local", name, "/some/folder"]).unwrap();
        assert_eq!(
            command,
            Command::SourceAdd {
                name: name.to_string(),
                path: "/some/folder".to_string(),
                no_wait: false,
            }
        );
        let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
        let mut stdin: &[u8] = &[];
        let outcome = commands::execute(&command, false, &client, &mut stdin);
        assert_eq!(outcome.exit_code, 0, "{name}: {}", outcome.stderr);
        let sent = server.received();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body["method"], "source.register", "{name}");
        assert_eq!(sent[0].body["params"]["name"], name);
    }
}

// ---- source list: a whole-source row ---------------------------------------

#[test]
fn source_list_prints_the_scope_and_the_count_of_whole_rows_beside_a_single_repo() {
    let server = MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: load_fixture("source_list_whole_account"),
    }]);
    let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
    let mut stdin: &[u8] = &[];
    let outcome = commands::execute(&Command::SourceList, false, &client, &mut stdin);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    // The time is the local zone's: compare it through the render seam.
    let rows = load_fixture("source_list_whole_account")["result"]
        .as_array()
        .unwrap()
        .clone();
    let shown = render::render_source_table_with(&rows, &|t| format!("T{t}"));
    assert_eq!(shown, load_expected("source_list_whole_account_rendered"));
    // A whole source has no branch and no clone: neither its PATH line nor
    // the detail line under it mentions them.
    let lines: Vec<&str> = shown.lines().collect();
    let mut whole_rows = 0;
    for (at, line) in lines.iter().enumerate() {
        if line.contains("(all ") {
            whole_rows += 1;
            for shown_line in [line, &lines[at + 1]] {
                assert!(!shown_line.contains("branch"), "{shown_line}");
                assert!(!shown_line.contains(".git"), "{shown_line}");
            }
        }
    }
    assert_eq!(whole_rows, 8);
}
