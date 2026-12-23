//! `tests/cli/source_add_github.rs` (PR-5 G4/G8): `tephractl source add
//! github <name> <owner/repo> [--branch <b>]`, from argv to rendered output.
//! Rendered and `--json` output are compared byte for byte with the golden
//! files `tests/fixtures/expected/source_add_github_*.txt`; the params sent
//! are asserted exactly; a refusal that argv alone decides is made before
//! any request (the mock server sees none).

use tephractl::cli::{self, Action, ArgsError, Command, ParsedArgs};
use tephractl::commands;
use tephractl::render;
use tephractl::transport::RpcClient;

use crate::support::{load_expected, load_fixture, Behavior, MockServer};

fn run(args: &[&str]) -> Result<ParsedArgs, ArgsError> {
    match cli::parse_args(args)? {
        Action::Help => panic!("expected a command, got help"),
        Action::Run(parsed) => Ok(parsed),
    }
}

fn github(name: &str, repo: &str, branch: Option<&str>) -> Command {
    Command::SourceAddGithub {
        name: name.to_string(),
        repo: Some(repo.to_string()),
        branch: branch.map(str::to_string),
        include_orgs: true,
        include_forks: true,
        no_wait: false,
    }
}

fn client_for(server: &MockServer) -> RpcClient {
    RpcClient::new(server.addr.clone(), "test-token".to_string())
}

fn respond(fixture: &str) -> MockServer {
    MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: load_fixture(fixture),
    }])
}

fn execute(server: &MockServer, command: &Command, json: bool) -> commands::CommandOutcome {
    let mut stdin: &[u8] = &[];
    commands::execute(command, json, &client_for(server), &mut stdin)
}

// ---- argument parsing ------------------------------------------------------

#[test]
fn parses_name_and_repo_with_the_branch_unset() {
    let parsed = run(&[
        "source",
        "add",
        "github",
        "github-atlas",
        "danrfletcher/atlas",
    ])
    .unwrap();
    assert_eq!(
        parsed.command,
        github("github-atlas", "danrfletcher/atlas", None)
    );
    assert!(!parsed.json);
    assert_eq!(parsed.addr, None);
}

#[test]
fn parses_branch_json_and_addr_in_any_order_after_the_two_positionals() {
    let a = run(&[
        "source",
        "add",
        "github",
        "g",
        "o/r",
        "--branch",
        "release/1.x",
        "--json",
    ])
    .unwrap();
    assert_eq!(a.command, github("g", "o/r", Some("release/1.x")));
    assert!(a.json);

    let b = run(&[
        "source",
        "add",
        "github",
        "g",
        "o/r",
        "--json",
        "--addr",
        "127.0.0.1:9",
        "--branch",
        "dev",
    ])
    .unwrap();
    assert_eq!(b.command, github("g", "o/r", Some("dev")));
    assert_eq!(b.addr.as_deref(), Some("127.0.0.1:9"));

    let c = run(&["--json", "source", "add", "github", "g", "o/r"]).unwrap();
    assert!(c.json);
}

#[test]
fn a_branch_with_a_slash_unicode_or_a_hash_is_taken_as_typed() {
    for branch in ["feature/x", "ünï", "v1#2", "a b"] {
        let parsed = run(&["source", "add", "github", "g", "o/r", "--branch", branch]).unwrap();
        assert_eq!(parsed.command, github("g", "o/r", Some(branch)), "{branch}");
    }
}

#[test]
fn branch_needs_a_value_and_only_one_is_allowed() {
    let err = run(&["source", "add", "github", "g", "o/r", "--branch"]).unwrap_err();
    assert!(err.0.contains("--branch requires a value"), "{err}");
    let err = run(&[
        "source", "add", "github", "g", "o/r", "--branch", "a", "--branch", "b",
    ])
    .unwrap_err();
    assert!(err.0.contains("one branch"), "{err}");
    for bad in ["", "-x", "a\nb"] {
        let err = run(&["source", "add", "github", "g", "o/r", "--branch", bad]).unwrap_err();
        assert!(err.0.contains("invalid branch name"), "{bad:?}: {err}");
    }
}

#[test]
fn the_source_name_rules_are_the_local_ones() {
    for bad in ["my notes", "my/notes", "my@notes", "my:notes", "my*notes"] {
        let err = run(&["source", "add", "github", bad, "o/r"]).unwrap_err();
        assert!(err.0.contains("invalid source name"), "{bad}: {err}");
    }
}

#[test]
fn f4_anything_but_one_owner_slash_repo_is_refused_with_pick_one_repo() {
    for bad in [
        "danrfletcher",
        "danrfletcher/*",
        "*/*",
        "*/atlas",
        "https://github.com/danrfletcher",
        "https://github.com/orgs/some-org",
        "https://github.com/danrfletcher/atlas",
        "github.com/danrfletcher/atlas",
        "danrfletcher/atlas/extra",
        "danrfletcher/atlas/",
        "/atlas",
        "danrfletcher/",
        "danrfletcher/atlas?tab=repos",
        "danrfletcher/atlas#readme",
        "danrfletcher atlas",
        "../atlas",
        "danrfletcher/..",
        "danrfletcher/at\nlas",
        "",
    ] {
        let err = run(&["source", "add", "github", "g", bad]).unwrap_err();
        assert!(
            err.0.contains("pick one repo"),
            "{bad:?} should be refused: {err}"
        );
        assert!(
            !err.0.contains('\n'),
            "control characters are shown as ?: {err:?}"
        );
    }
}

#[test]
fn a_refusal_decided_by_argv_alone_sends_no_request() {
    // The command never reaches `execute`: `parse_args` fails first, so no
    // client is built. The mock server proves nothing was sent either way.
    let server = MockServer::start(vec![]);
    assert!(run(&["source", "add", "github", "g", "owner/*"]).is_err());
    assert!(server.received().is_empty());
}

#[test]
fn more_than_two_positionals_or_stray_flags_are_errors() {
    let err = run(&["source", "add", "github", "g", "o/r", "extra"]).unwrap_err();
    assert!(err.0.contains("pick one repo"), "{err}");
    let err = run(&["source", "add", "github", "g", "o/r", "--nope"]).unwrap_err();
    assert!(err.0.contains("unrecognized argument: --nope"), "{err}");
}

// ---- a local source literally named `github` -------------------------------

#[test]
fn a_local_source_named_github_takes_local() {
    let parsed = run(&["source", "add", "--local", "github", "/home/dan/gh-notes"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceAdd {
            name: "github".to_string(),
            path: "/home/dan/gh-notes".to_string(),
            no_wait: false,
        }
    );
    // Flags still follow, as for any local add.
    let parsed = run(&[
        "source",
        "add",
        "--local",
        "github",
        "/home/dan/gh-notes",
        "--json",
    ])
    .unwrap();
    assert!(parsed.json);
}

#[test]
fn the_old_one_argument_habit_fails_on_the_name_rule_and_points_at_local() {
    // `source add github /path` is the GitHub form now: `/path` is its name.
    let err = run(&["source", "add", "github", "/home/dan/gh-notes"]).unwrap_err();
    assert!(err.0.contains("invalid source name"), "{err}");
    assert!(
        err.0.contains("tephractl source add --local <name> <path>"),
        "{err}"
    );
}

#[test]
fn two_arguments_after_github_are_always_the_github_form() {
    // `source add github github /some/path` is NOT a local source: it is
    // name "github", repo "/some/path", which is refused as not one repo.
    let err = run(&["source", "add", "github", "github", "/some/path"]).unwrap_err();
    assert!(err.0.contains("pick one repo"), "{err}");
    // And a GitHub source may itself be named github.
    let parsed = run(&["source", "add", "github", "github", "o/r"]).unwrap();
    assert_eq!(parsed.command, github("github", "o/r", None));
}

#[test]
fn branch_is_not_a_local_flag_and_a_bare_add_github_is_an_error() {
    let err = run(&[
        "source",
        "add",
        "--local",
        "github",
        "/home/dan/x",
        "--branch",
        "b",
    ])
    .unwrap_err();
    assert!(err.0.contains("unrecognized argument: --branch"), "{err}");
    let err = run(&["source", "add", "github"]).unwrap_err();
    assert!(err.0.contains("source add github requires <name>"), "{err}");
    let err = run(&["source", "add", "github", "--json"]).unwrap_err();
    assert!(err.0.contains("source add github requires <name>"), "{err}");
}

#[test]
fn other_local_names_are_untouched_by_the_rule() {
    let parsed = run(&["source", "add", "notes", "/home/dan/Notes"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceAdd {
            name: "notes".to_string(),
            path: "/home/dan/Notes".to_string(),
            no_wait: false,
        }
    );
    // `github-atlas` is just a name.
    let parsed = run(&["source", "add", "github-atlas", "/p"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceAdd {
            name: "github-atlas".to_string(),
            path: "/p".to_string(),
            no_wait: false,
        }
    );
}

// ---- what is sent, and what is shown --------------------------------------

#[test]
fn add_sends_source_add_github_with_name_and_repo_and_no_branch_key_by_default() {
    let server = respond("source_add_github_success");
    let outcome = execute(
        &server,
        &github("github-atlas", "danrfletcher/atlas", None),
        false,
    );
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    assert_eq!(outcome.stdout, load_expected("source_add_github_rendered"));
    assert_eq!(outcome.stderr, "");

    let received = server.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].body["method"], "source.add_github");
    assert_eq!(
        received[0].body["params"],
        serde_json::json!({"name": "github-atlas", "repo": "danrfletcher/atlas"})
    );
}

#[test]
fn add_with_a_branch_sends_it() {
    let server = respond("source_add_github_success");
    let outcome = execute(
        &server,
        &github("github-atlas", "danrfletcher/atlas", Some("release")),
        false,
    );
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        server.received()[0].body["params"],
        serde_json::json!({"name": "github-atlas", "repo": "danrfletcher/atlas", "branch": "release"})
    );
}

#[test]
fn add_json_prints_the_daemons_result_byte_for_byte() {
    let server = respond("source_add_github_success");
    let outcome = execute(
        &server,
        &github("github-atlas", "danrfletcher/atlas", None),
        true,
    );
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.stdout, load_expected("source_add_github_json"));
}

#[test]
fn an_empty_repo_says_no_commits_and_no_text_to_index() {
    let server = respond("source_add_github_empty");
    let outcome = execute(
        &server,
        &github("empty-repo", "danrfletcher/empty", None),
        false,
    );
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        outcome.stdout,
        load_expected("source_add_github_empty_rendered")
    );
}

#[test]
fn daemon_refusals_print_the_plain_reason_exit_1_and_nothing_on_stdout() {
    for (fixture, message) in [
        (
            "source_add_github_refused_auth_required",
            "no GitHub token is stored: run `tephractl auth github` first",
        ),
        (
            "source_add_github_refused_not_found",
            "danrfletcher/nope does not exist, or the token has no access to it (GitHub answers the same for both)",
        ),
        (
            "source_add_github_refused_unknown_branch",
            "danrfletcher/atlas has no branch \"nope\"",
        ),
        (
            "source_add_github_refused_pick_one_repo",
            "\"danrfletcher\" is not one repository: give owner/repo (pick one repo: an owner alone, a wildcard, a URL or a path inside a repo is not one)",
        ),
    ] {
        let server = respond(fixture);
        let outcome = execute(&server, &github("g", "o/r", None), false);
        assert_eq!(outcome.exit_code, 1, "{fixture}");
        assert_eq!(outcome.stderr, format!("tephractl: {message}\n"), "{fixture}");
        assert_eq!(outcome.stdout, "", "{fixture}");
        // One call only: a refused add is never retried.
        assert_eq!(server.received().len(), 1, "{fixture}");
    }
}

// ---- source list and ls ---------------------------------------------------

#[test]
fn source_list_shows_indexing_progress_branch_cache_and_last_sync() {
    let server = respond("source_list_github_indexing");
    let outcome = execute(&server, &Command::SourceList, false);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    assert_eq!(
        outcome.stdout,
        load_expected("source_add_github_source_list")
    );
}

#[test]
fn source_list_shows_a_last_sync_time_and_a_status_note() {
    let rows: Vec<serde_json::Value> = vec![serde_json::json!({
        "name": "g", "path": "github:o/r", "status": "active",
        "last_scanned_at": 1_700_000_000, "kind": "github", "repo": "o/r",
        "branch": "main", "cache": true, "cache_bytes": 0, "git_bytes": 0,
        "index_done": 3, "index_total": 3, "status_reason": "waiting out a rate limit",
    })];
    let out = render::render_source_table_with(&rows, &|t| format!("T{t}"));
    assert_eq!(
        out,
        concat!(
            "NAME                 STATUS    PATH\n",
            "g                    active    github:o/r\n",
            "                     branch main, cache on, cached 0 bytes, .git 0 bytes, last sync T1700000000\n",
            "                     note: waiting out a rate limit\n",
        )
    );
}

#[test]
fn a_folder_of_a_repo_has_no_clone_so_no_git_figure_is_shown() {
    // The daemon leaves `git_bytes` out of the row of a source that is a
    // folder of a repo (no clone slot); a repo row with it keeps `.git`.
    let rows: Vec<serde_json::Value> = vec![
        serde_json::json!({
            "name": "atlas-docs", "path": "github:o/r", "status": "active",
            "last_scanned_at": 1_700_000_000, "kind": "github", "repo": "o/r",
            "branch": "main", "cache": true, "cache_bytes": 0,
            "index_done": 3, "index_total": 3,
        }),
        serde_json::json!({
            "name": "whole", "path": "github:o/r", "status": "active",
            "last_scanned_at": 1_700_000_000, "kind": "github", "repo": "o/r",
            "branch": "main", "cache": true, "cache_bytes": 0, "git_bytes": 0,
            "index_done": 3, "index_total": 3,
        }),
    ];
    let out = render::render_source_table_with(&rows, &|t| format!("T{t}"));
    assert_eq!(
        out,
        concat!(
            "NAME                 STATUS    PATH\n",
            "atlas-docs           active    github:o/r\n",
            "                     branch main, cache on, cached 0 bytes, last sync T1700000000\n",
            "whole                active    github:o/r\n",
            "                     branch main, cache on, cached 0 bytes, .git 0 bytes, last sync T1700000000\n",
        )
    );
}

#[test]
fn local_only_source_lists_render_exactly_as_before() {
    let rows: Vec<serde_json::Value> = vec![
        serde_json::json!({"name": "notes", "path": "/home/dan/Notes", "status": "active", "last_scanned_at": 1}),
        serde_json::json!({"name": "old", "path": "/mnt/x", "status": "offline", "last_scanned_at": null}),
    ];
    assert_eq!(
        render::render_source_table(&rows),
        concat!(
            "NAME                 STATUS    PATH\n",
            "notes                active    /home/dan/Notes\n",
            "old                  offline   /mnt/x (offline)\n",
        )
    );
}

#[test]
fn ls_of_a_remote_source_shows_state_cache_bytes_and_why_a_file_is_name_only() {
    let server = respond("unit_list_remote");
    let outcome = execute(
        &server,
        &Command::Ls {
            source: "github-atlas".to_string(),
            folder: String::new(),
            recursive: false,
        },
        false,
    );
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, load_expected("source_add_github_ls"));
}

#[test]
fn ls_renders_a_hostile_remote_name_safely() {
    let server = respond("unit_list_remote_hostile");
    let outcome = execute(
        &server,
        &Command::Ls {
            source: "github-atlas".to_string(),
            folder: String::new(),
            recursive: false,
        },
        false,
    );
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        outcome.stdout,
        load_expected("source_add_github_ls_hostile")
    );
    // No escape, no newline inside the row, no direction override.
    assert!(!outcome.stdout.contains('\u{1b}'));
    assert!(!outcome.stdout.contains('\u{202e}'));
    assert_eq!(outcome.stdout.matches('\n').count(), 1);
}

#[test]
fn a_local_listing_keeps_its_layout() {
    let result = serde_json::json!({
        "source": "notes", "folder": "", "recursive": false, "offline": false,
        "entries": [{"id": "@notes:a.md", "kind": "prose", "name": "a.md",
                     "rel_path": "a.md", "size": 12, "mtime": 1_700_000_000}],
    });
    let out = render::render_unit_list_with(&result, &|t| format!("T{t}"));
    assert_eq!(out, "prose              12 T1700000000      a.md\n");
}

#[test]
fn usage_documents_the_github_form_the_switches_and_local() {
    assert!(cli::USAGE.contains(
        "tephractl source add github <name> [<owner/repo>] [--branch <b>] [--no-orgs] [--no-forks]"
    ));
    assert!(cli::USAGE.contains("tephractl source add --local <name> <path>"));
    assert!(cli::USAGE.contains("--no-orgs"));
    assert!(cli::USAGE.contains("--no-forks"));
}

// ---- adoption and the covered add (tephra-3 PR-12) ---------------------------

fn whole(name: &str) -> Command {
    Command::SourceAddGithub {
        name: name.to_string(),
        repo: None,
        branch: None,
        include_orgs: true,
        include_forks: true,
        no_wait: false,
    }
}

fn respond_with(result: serde_json::Value) -> MockServer {
    MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}),
    }])
}

fn whole_reply(extra: serde_json::Value) -> serde_json::Value {
    let mut reply = serde_json::json!({
        "name": "gh", "kind": "github", "repo": "@account", "branch": "", "commit": "",
        "files": 12, "status": "indexing", "index_done": 0, "index_total": 209,
        "repos": 209, "skipped": []
    });
    for (k, v) in extra.as_object().unwrap() {
        reply[k] = v.clone();
    }
    reply
}

#[test]
fn a_whole_account_add_names_each_adopted_child() {
    let server = respond_with(whole_reply(serde_json::json!({
        "adopted": [
            {"source": "tephra", "folder": "danrfletcher/Tephra", "branch": "dev"},
            {"source": "atlas-one", "folder": "danrfletcher/atlas", "branch": "main"}
        ]
    })));
    let outcome = execute(&server, &whole("gh"), false);
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    assert_eq!(outcome.stderr, "");
    assert!(
        outcome
            .stdout
            .starts_with("Registered GitHub source \"gh\": 209 repos\n"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains(
            "  2 existing sources adopted as promoted children (nothing moved, no link rewritten):\n\
             \x20   tephra: danrfletcher/Tephra @ dev\n\
             \x20   atlas-one: danrfletcher/atlas @ main\n"
        ),
        "{}",
        outcome.stdout
    );
}

#[test]
fn one_adopted_child_is_worded_in_the_singular() {
    let server = respond_with(whole_reply(serde_json::json!({
        "adopted": [{"source": "tephra", "folder": "danrfletcher/Tephra", "branch": "dev"}]
    })));
    let outcome = execute(&server, &whole("gh"), false);
    assert!(
        outcome
            .stdout
            .contains("1 existing source adopted as promoted child"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn a_source_left_standalone_is_named_with_its_reason() {
    let server = respond_with(whole_reply(serde_json::json!({
        "adopted": [{"source": "tephra", "folder": "danrfletcher/Tephra", "branch": "dev"}],
        "not_adopted": [{"source": "tephra-next", "reason": "overlaps_adopted",
                         "message": "the same repo as \"tephra\""}]
    })));
    let outcome = execute(&server, &whole("gh"), false);
    assert!(
        outcome.stdout.contains(
            "  left standalone: tephra-next (overlaps_adopted: the same repo as \"tephra\")\n"
        ),
        "{}",
        outcome.stdout
    );
}

#[test]
fn a_whole_add_with_nothing_adopted_prints_no_adoption_line() {
    let server = respond_with(whole_reply(serde_json::json!({})));
    let outcome = execute(&server, &whole("gh"), false);
    assert_eq!(outcome.exit_code, 0);
    assert!(!outcome.stdout.contains("adopted"), "{}", outcome.stdout);
    assert!(!outcome.stdout.contains("standalone"), "{}", outcome.stdout);
}

#[test]
fn json_carries_the_adopted_list_as_the_daemon_sent_it() {
    let adopted = serde_json::json!([
        {"source": "tephra", "folder": "danrfletcher/Tephra", "branch": "dev"}
    ]);
    let server = respond_with(whole_reply(serde_json::json!({ "adopted": adopted })));
    let outcome = execute(&server, &whole("gh"), true);
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    let printed: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(printed["adopted"], adopted, "{}", outcome.stdout);
}

#[test]
fn a_covered_add_prints_the_promote() {
    let server = respond_with(serde_json::json!({
        "name": "atlas-one", "kind": "github", "repo": "danrfletcher/atlas",
        "branch": "main", "commit": "", "files": 4, "status": "active",
        "index_done": 3, "index_total": 3,
        "promoted": {
            "name": "atlas-one", "kind": "github", "target": "danrfletcher/atlas",
            "parent": "gh", "folder": "danrfletcher/atlas", "units_moved": 4,
            "files_changed": 2, "deferred": 0, "status": "applied", "skipped": []
        }
    }));
    let outcome = execute(
        &server,
        &github("atlas-one", "danrfletcher/atlas", None),
        false,
    );
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    assert!(
        outcome.stdout.starts_with(
            "Promoted \"danrfletcher/atlas\" of \"gh\" to the github source \"atlas-one\"\n"
        ),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("files moved: 4, files with links rewritten: 2"),
        "{}",
        outcome.stdout
    );
}

// ---- PR-4 G2: --no-wait and the watch --------------------------------------

fn terminal_env(draw: indicatif::ProgressDrawTarget) -> tephractl::progress::WatchEnv {
    tephractl::progress::WatchEnv {
        allow_watch: true,
        stdout_is_terminal: true,
        poll_interval: std::time::Duration::ZERO,
        draw_target: draw,
        interrupt: std::sync::Arc::new(tephractl::progress::NoInterrupt),
        exit_on_interrupt: false,
        unwatched: tephractl::progress::Unwatched::NoWaitLine,
    }
}

#[test]
fn github_no_wait_prints_the_registered_line_after_one_add_call_with_the_branch_sent() {
    let parsed = run(&[
        "source",
        "add",
        "github",
        "github-atlas",
        "danrfletcher/atlas",
        "--branch",
        "main",
        "--no-wait",
    ])
    .unwrap();
    let server = MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: load_fixture("source_add_github_success"),
    }]);
    let client = client_for(&server);
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let code = tephractl::progress::run_source_add(
        &parsed.command,
        parsed.json,
        &client,
        terminal_env(indicatif::ProgressDrawTarget::hidden()),
        &mut out,
        &mut err,
    );

    assert_eq!(code, 0);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "Registered source \"github-atlas\" at github:danrfletcher/atlas — indexing in background (run tephractl source list)\n"
    );
    assert!(err.is_empty());
    assert_eq!(server.call_count(), 1);
    let call = &server.received()[0].body;
    assert_eq!(call["method"], "source.add_github");
    assert_eq!(call["params"]["branch"], "main");
}

#[test]
fn github_watch_ends_with_a_completion_line_once_the_row_stops_indexing() {
    let parsed = run(&[
        "source",
        "add",
        "github",
        "github-atlas",
        "danrfletcher/atlas",
    ])
    .unwrap();
    let row = |status: &str, done: u64| {
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": [{
            "name": "github-atlas", "path": "github:danrfletcher/atlas", "status": status,
            "last_scanned_at": null, "kind": "github", "repo": "danrfletcher/atlas",
            "branch": "main", "cache": true, "cache_bytes": 0, "git_bytes": 0,
            "index_done": done, "index_total": 3}]})
    };
    let server = MockServer::start(vec![
        Behavior::Respond {
            status: 200,
            body: load_fixture("source_add_github_success"),
        },
        Behavior::Respond {
            status: 200,
            body: row("indexing", 1),
        },
        Behavior::Respond {
            status: 200,
            body: row("active", 3),
        },
    ]);
    let client = client_for(&server);
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let code = tephractl::progress::run_source_add(
        &parsed.command,
        parsed.json,
        &client,
        terminal_env(indicatif::ProgressDrawTarget::hidden()),
        &mut out,
        &mut err,
    );

    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with(
        "Registered GitHub source \"github-atlas\": danrfletcher/atlas @ main (commit 3fa2b1c)\n"
    ));
    assert!(
        out.ends_with("Indexed source \"github-atlas\": 3 files\n"),
        "{out}"
    );
    assert_eq!(server.call_count(), 3);
}

// ---- a repo with a local clone (tephra-6) ----------------------------------

/// The path in the fixture holds an escape and a bidi override.
const SKIPPED_LINE: &str =
    "Added \"github-atlas\": skipped, local copy at /Users/dan/dev/atlas?[31m?\n";

#[test]
fn a_skipped_repo_prints_one_line_with_a_hostile_path_made_safe() {
    let server = respond("source_add_github_skipped");
    let outcome = execute(
        &server,
        &github("github-atlas", "danrfletcher/atlas", None),
        false,
    );
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    assert_eq!(outcome.stdout, SKIPPED_LINE);
    assert_eq!(outcome.stderr, "");
}

#[test]
fn a_skipped_repo_with_json_is_the_daemons_answer() {
    let server = respond("source_add_github_skipped");
    let outcome = execute(
        &server,
        &github("github-atlas", "danrfletcher/atlas", None),
        true,
    );
    assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    let printed: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(printed, load_fixture("source_add_github_skipped")["result"]);
}
