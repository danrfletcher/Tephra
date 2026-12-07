//! atlas-27 PR-17: every remote command's `--json` output, byte for byte, for
//! the answers the reference shows.
//!
//! Each `fixtures/ref_*.json` is the `response.result` of a sample of the
//! "Remote sources" reference in `docs/ARCHITECTURE.md`, which
//! `tephrad/tests/remote_rpc_reference.rs` checks against a real daemon. So
//! the doc, the fixture and the daemon cannot drift: `docs_match_main.rs`
//! checks the fixtures against the doc, and this file checks what
//! `tephractl` makes of them (the request it sends and the JSON it prints).

use serde_json::{json, Value};
use tephractl::cli::{self, Action};
use tephractl::commands;
use tephractl::transport::RpcClient;

use crate::support::{load_expected, load_fixture, Behavior, MockServer};

struct Case {
    fixture: &'static str,
    argv: &'static [&'static str],
    method: &'static str,
    params: Value,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            fixture: "ref_source_add_github",
            argv: &[
                "source",
                "add",
                "github",
                "github-atlas",
                "danrfletcher/atlas",
            ],
            method: "source.add_github",
            params: json!({"name": "github-atlas", "repo": "danrfletcher/atlas"}),
        },
        Case {
            fixture: "ref_source_add_drive",
            argv: &["source", "add", "drive", "gdrive", "Notes"],
            method: "source.add_drive",
            params: json!({"name": "gdrive", "folder": "Notes"}),
        },
        Case {
            fixture: "ref_unit_list",
            argv: &["ls", "github-atlas", "docs"],
            method: "unit.list",
            params: json!({"source": "github-atlas", "folder": "docs", "recursive": false}),
        },
        Case {
            fixture: "ref_unit_fetch",
            argv: &["fetch", "@github-atlas:README.md"],
            method: "unit.fetch",
            params: json!({"unit": "@github-atlas:README.md"}),
        },
        Case {
            fixture: "ref_unit_pin",
            argv: &["pin", "--yes", "@github-atlas:docs/"],
            method: "unit.pin",
            // `--yes` is `confirm: true` (see `unit.pin` in the reference).
            params: json!({"unit": "@github-atlas:docs/", "confirm": true}),
        },
        Case {
            fixture: "ref_unit_unpin",
            argv: &["unpin", "@github-atlas:docs/"],
            method: "unit.unpin",
            params: json!({"unit": "@github-atlas:docs/"}),
        },
        Case {
            fixture: "ref_cache_status",
            argv: &["cache", "status"],
            method: "cache.status",
            params: json!({}),
        },
        Case {
            fixture: "ref_cache_set_limit",
            argv: &["cache", "set-limit", "5 GB"],
            method: "cache.set_limit",
            params: json!({"limit": "5 GB"}),
        },
        Case {
            fixture: "ref_source_set_cache",
            argv: &["cache", "off", "gdrive"],
            method: "source.set_cache",
            params: json!({"name": "gdrive", "cache": false}),
        },
        Case {
            fixture: "ref_resolve",
            argv: &["resolve", "@gdrive:Roadmap.md", "--theirs"],
            method: "resolve",
            params: json!({"unit": "@gdrive:Roadmap.md", "keep": "theirs"}),
        },
    ]
}

fn run_json(case: &Case) -> (commands::CommandOutcome, MockServer) {
    let server = MockServer::start(vec![Behavior::Respond {
        status: 200,
        body: load_fixture(case.fixture),
    }]);
    let mut argv: Vec<&str> = case.argv.to_vec();
    argv.push("--json");
    let parsed = match cli::parse_args(&argv).unwrap() {
        Action::Run(parsed) => parsed,
        Action::Help => panic!("{argv:?} is help"),
    };
    assert!(parsed.json, "{argv:?}");
    let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
    let mut stdin: &[u8] = &[];
    let outcome = commands::execute(&parsed.command, true, &client, &mut stdin);
    (outcome, server)
}

#[test]
fn each_remote_command_sends_the_documented_request_and_prints_the_answer_as_json() {
    for case in cases() {
        let (outcome, server) = run_json(&case);
        assert_eq!(outcome.exit_code, 0, "{}: {}", case.fixture, outcome.stderr);
        assert_eq!(
            outcome.stdout,
            load_expected(&format!("{}_json", case.fixture)),
            "{}",
            case.fixture
        );
        // The JSON on stdout is the daemon's whole `result`, and nothing else.
        let printed: Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(
            printed,
            load_fixture(case.fixture)["result"],
            "{}",
            case.fixture
        );
        let received = server.received();
        assert_eq!(received.len(), 1, "{}", case.fixture);
        assert_eq!(received[0].body["method"], case.method, "{}", case.fixture);
        assert_eq!(received[0].body["params"], case.params, "{}", case.fixture);
    }
}

#[test]
fn no_remote_json_answer_shows_a_token() {
    for case in cases() {
        let (outcome, _) = run_json(&case);
        let all = format!("{}{}", outcome.stdout, outcome.stderr);
        for needle in ["ghp_", "ya29.", "Bearer", "test-token"] {
            assert!(!all.contains(needle), "{} shows {needle}", case.fixture);
        }
    }
}

/// `source remove` lists first, to refuse a name it cannot find, then
/// unregisters. The list is the same on every run, so the fixture is the one
/// answer of the second call.
#[test]
fn source_remove_lists_first_then_sends_the_documented_unregister() {
    let list = json!({"jsonrpc": "2.0", "id": 1, "result": [
        {"name": "gdrive", "path": "drive:fld", "status": "active", "files": 5},
    ]});
    let server = MockServer::start(vec![
        Behavior::Respond {
            status: 200,
            body: list,
        },
        Behavior::Respond {
            status: 200,
            body: load_fixture("ref_source_unregister"),
        },
    ]);
    let parsed = match cli::parse_args(["source", "remove", "gdrive", "--json"]).unwrap() {
        Action::Run(parsed) => parsed,
        Action::Help => panic!("help"),
    };
    let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
    let mut stdin: &[u8] = &[];
    let outcome = commands::execute(&parsed.command, true, &client, &mut stdin);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, load_expected("ref_source_unregister_json"));
    let received = server.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].body["method"], "source.list");
    assert_eq!(received[1].body["method"], "source.unregister");
    assert_eq!(received[1].body["params"], json!({"name": "gdrive"}));
}
