//! `tests/cli/args.test` (G8/E "invalid characters"/"conflicting
//! flags"): pure argv-parsing acceptance checks against the real
//! CLI surface, re-expressed as integration-level checks over
//! `tephractl::cli::parse_args` in addition to the module's own unit
//! tests in `src/cli.rs` — these exercise exactly the invocations the
//! spec's examples use, end to end from a `Vec<&str>` to a
//! [`tephractl::cli::Command`].

use tephractl::cli::{self, Action, Command};

fn run(args: &[&str]) -> Result<tephractl::cli::ParsedArgs, cli::ArgsError> {
    match cli::parse_args(args)? {
        Action::Help => panic!("expected a command, got help"),
        Action::Run(parsed) => Ok(parsed),
    }
}

#[test]
fn source_add_happy_path() {
    let parsed = run(&["source", "add", "notes", "/home/dan/Notes"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceAdd {
            name: "notes".to_string(),
            path: "/home/dan/Notes".to_string(),
            no_wait: false,
        }
    );
}

#[test]
fn source_add_rejects_invalid_name_before_any_network_concept_exists() {
    for bad_name in ["my notes", "my/notes", "my@notes"] {
        let err = cli::parse_args(["source", "add", bad_name, "/path"]).unwrap_err();
        assert!(
            err.0.contains("invalid source name"),
            "expected invalid-name error for {bad_name:?}, got: {err}"
        );
    }
}

#[test]
fn link_refactor_rejects_yes_without_apply_as_a_conflicting_flag() {
    let err = cli::parse_args([
        "link", "refactor", "--source", "notes", "--old", "A.md", "--new", "B.md", "--yes",
    ])
    .unwrap_err();
    assert!(err.0.contains("--yes"));
    assert!(err.0.contains("--apply"));
}

#[test]
fn link_resolve_preserves_unicode_wikilink_target_exactly() {
    let target = "[[@notes:Café Notes]]";
    let parsed = run(&["link", "resolve", target]).unwrap();
    match parsed.command {
        Command::LinkResolve { target: t, .. } => assert_eq!(t, target),
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn help_with_no_args_and_explicit_flag_both_print_usage() {
    assert_eq!(cli::parse_args(Vec::<&str>::new()).unwrap(), Action::Help);
    assert_eq!(cli::parse_args(["-h"]).unwrap(), Action::Help);
    assert_eq!(cli::parse_args(["--help"]).unwrap(), Action::Help);
}

#[test]
fn missing_required_positional_args_produce_a_usage_error_not_a_panic() {
    assert!(cli::parse_args(["source", "add", "notes"]).is_err());
    assert!(cli::parse_args(["link", "resolve"]).is_err());
    assert!(cli::parse_args(["link", "refactor", "--source", "notes"]).is_err());
}

// ---- daemon (G14) ----------------------------------------------------

#[test]
fn daemon_install_parses_bare_with_from_and_with_json() {
    let parsed = run(&["daemon", "install"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::DaemonInstall {
            from: None,
            keychain: None
        }
    );
    assert!(!parsed.json);

    let parsed = run(&[
        "daemon",
        "install",
        "--from",
        "/tmp/build/tephrad",
        "--json",
    ])
    .unwrap();
    assert_eq!(
        parsed.command,
        Command::DaemonInstall {
            from: Some("/tmp/build/tephrad".to_string()),
            keychain: None
        }
    );
    assert!(parsed.json);
}

#[test]
fn daemon_install_from_needs_a_value() {
    let err = cli::parse_args(["daemon", "install", "--from"]).unwrap_err();
    assert!(err.0.contains("--from requires a value"), "{err}");
}

#[test]
fn the_hidden_keychain_option_parses_but_is_not_in_the_help_text() {
    let parsed = run(&["daemon", "install", "--keychain", "/tmp/t.keychain-db"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::DaemonInstall {
            from: None,
            keychain: Some("/tmp/t.keychain-db".to_string())
        }
    );
    assert!(!cli::USAGE.contains("--keychain"));
}

#[test]
fn daemon_uninstall_and_status_parse() {
    assert_eq!(
        run(&["daemon", "uninstall"]).unwrap().command,
        Command::DaemonUninstall
    );
    let parsed = run(&["daemon", "status"]).unwrap();
    assert_eq!(parsed.command, Command::DaemonStatus);
    assert!(!parsed.json);
    let parsed = run(&["daemon", "status", "--json"]).unwrap();
    assert_eq!(parsed.command, Command::DaemonStatus);
    assert!(parsed.json);
    let parsed = run(&["--json", "daemon", "status"]).unwrap();
    assert!(parsed.json);
}

#[test]
fn daemon_verbs_reject_flags_they_do_not_take() {
    for args in [
        &["daemon", "uninstall", "--json"][..],
        &["daemon", "status", "--from", "x"][..],
        &["daemon", "install", "--bogus"][..],
    ] {
        let err = cli::parse_args(args.iter().copied()).unwrap_err();
        assert!(err.0.contains("unrecognized argument"), "{args:?}: {err}");
    }
}

#[test]
fn an_unknown_daemon_verb_is_an_error_that_lists_the_real_ones() {
    let err = cli::parse_args(["daemon", "restart"]).unwrap_err();
    assert!(
        err.0.contains("unrecognized daemon subcommand: restart"),
        "{err}"
    );
    assert!(err.0.contains("install, uninstall, or status"), "{err}");

    let err = cli::parse_args(["daemon"]).unwrap_err();
    assert!(err.0.contains("expected a daemon subcommand"), "{err}");
}

#[test]
fn the_help_text_lists_the_daemon_commands() {
    for line in [
        "tephractl daemon install [--from <path>] [--json]",
        "tephractl daemon uninstall",
        "tephractl daemon status [--json]",
    ] {
        assert!(cli::USAGE.contains(line), "help is missing {line:?}");
    }
    assert!(cli::USAGE.contains("macOS only"));
}

/// G14: `daemon install|uninstall|status` need neither the token file
/// nor a running daemon. Runs the real binary with a HOME that has no
/// token and a label that can't be the user's real agent, and checks
/// it never complains about a token or a connection.
#[test]
fn daemon_commands_run_when_no_token_file_exists() {
    let home = tempfile::tempdir().unwrap();
    assert!(!home.path().join(".local/share/tephra/token").exists());

    for args in [&["daemon", "status"][..], &["daemon", "uninstall"][..]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tephractl"))
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env(
                "TEPHRA_LAUNCHD_LABEL",
                "com.danrfletcher.tephrad.test-notoken",
            )
            .output()
            .expect("run tephractl");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.to_lowercase().contains("token"),
            "{args:?}: {stderr}"
        );
        assert!(
            !stderr.to_lowercase().contains("connect"),
            "{args:?}: {stderr}"
        );

        if cfg!(target_os = "macos") {
            assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
            assert_eq!(stdout.trim(), "not installed", "{args:?}");
        } else {
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert_eq!(
                stderr.trim(),
                "tephractl daemon: launchd is macOS only; start tephrad by hand"
            );
        }
    }

    // And a non-daemon command still fails on the missing token, so
    // the bypass above is specific to `daemon`.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tephractl"))
        .args(["source", "list"])
        .env_clear()
        .env("HOME", home.path())
        .output()
        .expect("run tephractl");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr)
        .to_lowercase()
        .contains("token"));
}

/// Every `auth` line of `cli::USAGE` parses to its command (PR-4).
#[test]
fn every_auth_usage_line_parses() {
    use tephra_remote::credentials::Provider;

    let auth_lines: Vec<&str> = cli::USAGE
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("tephractl auth "))
        .collect();
    assert_eq!(auth_lines.len(), 4, "{auth_lines:?}");

    let cases: [(&[&str], Command, bool); 7] = [
        (
            &["auth", "github"],
            Command::AuthGithub { stdin: false },
            false,
        ),
        (
            &["auth", "github", "-"],
            Command::AuthGithub { stdin: true },
            false,
        ),
        (&["auth", "google"], Command::AuthGoogle, false),
        (&["auth", "status"], Command::AuthStatus, false),
        (&["auth", "status", "--json"], Command::AuthStatus, true),
        (
            &["auth", "logout", "github"],
            Command::AuthLogout {
                provider: Provider::Github,
            },
            false,
        ),
        (
            &["auth", "logout", "google"],
            Command::AuthLogout {
                provider: Provider::Google,
            },
            false,
        ),
    ];
    for (args, command, json) in cases {
        let parsed = run(args).unwrap();
        assert_eq!(parsed.command, command, "{args:?}");
        assert_eq!(parsed.json, json, "{args:?}");
    }
}

/// A token or another provider name is a usage error, and the message
/// never repeats what was typed.
#[test]
fn auth_usage_errors_do_not_echo_the_argument() {
    for args in [
        vec!["auth"],
        vec!["auth", "github", "ghp_SENTINELTOKEN"],
        vec!["auth", "github", "-", "ghp_SENTINELTOKEN"],
        vec!["auth", "google", "ya29.SENTINELTOKEN"],
        vec!["auth", "status", "ghp_SENTINELTOKEN"],
        vec!["auth", "logout"],
        vec!["auth", "logout", "ghp_SENTINELTOKEN"],
        vec!["auth", "logout", "github", "google"],
        vec!["auth", "ghp_SENTINELTOKEN"],
    ] {
        let err = cli::parse_args(args.iter().copied()).unwrap_err();
        assert!(!err.0.contains("SENTINEL"), "{args:?}: {err}");
    }
}

/// PR-13: `source remove <name> --force`, with `--json` and `--addr` on
/// either side of it.
#[test]
fn source_remove_force_parses_around_json_and_addr() {
    for argv in [
        &["source", "remove", "g", "--force"][..],
        &["source", "remove", "g", "--force", "--json"],
        &["source", "remove", "g", "--json", "--force"],
        &["source", "remove", "g", "--force", "--addr", "127.0.0.1:9"],
        &["source", "remove", "g", "--addr", "127.0.0.1:9", "--force"],
        &["--json", "source", "remove", "g", "--force"],
    ] {
        let parsed = run(argv).unwrap_or_else(|e| panic!("{argv:?}: {}", e.0));
        assert_eq!(
            parsed.command,
            Command::SourceRemove {
                name: "g".to_string(),
                force: true
            },
            "{argv:?}"
        );
    }
}

#[test]
fn source_remove_without_force_is_not_forced_and_still_needs_a_name() {
    let parsed = run(&["source", "remove", "g"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceRemove {
            name: "g".to_string(),
            force: false
        }
    );
    assert!(cli::parse_args(["source", "remove"])
        .unwrap_err()
        .0
        .contains("requires <name>"));
    assert!(cli::parse_args(["source", "remove", "g", "--forse"]).is_err());
}

#[test]
fn the_usage_text_names_force_for_source_remove() {
    let line = cli::USAGE
        .lines()
        .find(|l| l.contains("source remove"))
        .expect("a usage line for source remove");
    assert!(line.contains("--force"), "{line}");
}

// ---- PR-4 G2: `--no-wait` ------------------------------------------------------

/// The three `source add` forms, as argv without the trailing flags.
fn add_forms() -> Vec<(Vec<&'static str>, Command)> {
    vec![
        (
            vec!["source", "add", "notes", "/home/dan/Notes"],
            Command::SourceAdd {
                name: "notes".to_string(),
                path: "/home/dan/Notes".to_string(),
                no_wait: true,
            },
        ),
        (
            vec!["source", "add", "github", "g", "o/r"],
            Command::SourceAddGithub {
                name: "g".to_string(),
                repo: Some("o/r".to_string()),
                branch: None,
                include_orgs: true,
                include_forks: true,
                no_wait: true,
            },
        ),
        (
            vec!["source", "add", "drive", "d", "Notes/2026"],
            Command::SourceAddDrive {
                name: "d".to_string(),
                folder: Some("Notes/2026".to_string()),
                include_shared_drives: true,
                include_shared_with_me: true,
                no_wait: true,
            },
        ),
    ]
}

#[test]
fn no_wait_is_parsed_by_all_three_forms_in_either_order_with_json_and_addr() {
    for (base, expected) in add_forms() {
        let with = |tail: &[&str]| {
            let mut argv = base.clone();
            argv.extend_from_slice(tail);
            run(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"))
        };

        let alone = with(&["--no-wait"]);
        assert_eq!(alone.command, expected, "{base:?}");
        assert!(!alone.json);
        assert_eq!(alone.addr, None);

        let before_json = with(&["--no-wait", "--json"]);
        assert_eq!(before_json.command, expected);
        assert!(before_json.json);

        let after_json = with(&["--json", "--no-wait"]);
        assert_eq!(after_json.command, expected);
        assert!(after_json.json);

        let with_addr = with(&["--addr", "127.0.0.1:9", "--no-wait", "--json"]);
        assert_eq!(with_addr.command, expected);
        assert_eq!(with_addr.addr.as_deref(), Some("127.0.0.1:9"));
        assert!(with_addr.json);

        let addr_last = with(&["--json", "--no-wait", "--addr", "127.0.0.1:9"]);
        assert_eq!(addr_last.command, expected);
        assert_eq!(addr_last.addr.as_deref(), Some("127.0.0.1:9"));
    }
}

#[test]
fn no_wait_sits_among_the_github_branch_flag_in_any_position() {
    let parsed = run(&[
        "source",
        "add",
        "github",
        "g",
        "o/r",
        "--no-wait",
        "--branch",
        "dev",
    ])
    .unwrap();
    assert_eq!(
        parsed.command,
        Command::SourceAddGithub {
            name: "g".to_string(),
            repo: Some("o/r".to_string()),
            branch: Some("dev".to_string()),
            include_orgs: true,
            include_forks: true,
            no_wait: true,
        }
    );
    let parsed = run(&[
        "source",
        "add",
        "github",
        "g",
        "o/r",
        "--branch",
        "dev",
        "--no-wait",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Command::SourceAddGithub { no_wait: true, .. }
    ));
}

#[test]
fn a_local_source_named_github_or_drive_takes_no_wait_too() {
    for name in ["github", "drive"] {
        let parsed = run(&["source", "add", "--local", name, "/p", "--no-wait"]).unwrap();
        assert_eq!(
            parsed.command,
            Command::SourceAdd {
                name: name.to_string(),
                path: "/p".to_string(),
                no_wait: true,
            }
        );
    }
}

#[test]
fn without_the_flag_no_wait_is_false_in_every_form() {
    for (base, _) in add_forms() {
        let parsed = run(&base).unwrap();
        match parsed.command {
            Command::SourceAdd { no_wait, .. }
            | Command::SourceAddGithub { no_wait, .. }
            | Command::SourceAddDrive { no_wait, .. } => assert!(!no_wait, "{base:?}"),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}

#[test]
fn no_wait_is_a_usage_error_on_every_other_command() {
    let others: Vec<Vec<&str>> = vec![
        vec!["source", "list", "--no-wait"],
        vec!["source", "remove", "notes", "--no-wait"],
        vec!["source", "promote", "p", "/x", "--no-wait"],
        vec!["source", "unpromote", "p", "--no-wait"],
        vec!["source", "rename", "a", "b", "--no-wait"],
        vec!["status", "--no-wait"],
        vec!["ls", "notes", "--no-wait"],
        vec!["search", "q", "--no-wait"],
        vec!["backlinks", "@n:a.md", "--no-wait"],
        vec!["fixes", "--no-wait"],
        vec!["cache", "status", "--no-wait"],
        vec!["daemon", "status", "--no-wait"],
        vec!["link", "resolve", "[[A]]", "--no-wait"],
        // Not a trailing flag of `source add`: before the command it is
        // not a command at all.
        vec!["--no-wait", "source", "add", "notes", "/p"],
    ];
    for argv in others {
        let err = run(&argv).expect_err(&format!("{argv:?} should not parse"));
        assert!(
            err.0.contains("--no-wait"),
            "{argv:?}: the error should name the flag: {err}"
        );
    }
}
