//! `tephractl` binary entry point: parses argv, loads the auth
//! token, builds an [`tephractl::transport::RpcClient`], executes the
//! command, and exits with the resulting code. All real logic lives
//! in the library (`src/lib.rs` and friends) so it's testable without
//! spawning this binary as a subprocess.

use std::io::{self, BufReader, Write};
use std::process::ExitCode;

use tephractl::auth;
use tephractl::cli::{self, Action};
use tephractl::commands;
use tephractl::daemon;
use tephractl::progress;
use tephractl::token;
use tephractl::transport::{RpcClient, DEFAULT_ADDR};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let parsed = match cli::parse_args(args) {
        Ok(Action::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Action::Run(parsed)) => parsed,
        Err(e) => {
            eprintln!("tephractl: {e}");
            eprint!("{}", cli::USAGE);
            // A usage error (a bad argument, a bad `--since`) is exit 2,
            // apart from a command that ran and failed, which is 1.
            return ExitCode::from(2);
        }
    };

    // `daemon` commands manage the launchd agent itself: they need
    // neither the token file nor a running daemon (and so work before
    // the first start, when no token exists yet).
    if daemon::is_daemon_command(&parsed.command) {
        let code = daemon::run(
            &parsed.command,
            parsed.json,
            &mut io::stdout(),
            &mut io::stderr(),
        );
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    // `auth` commands sign in to GitHub and Google and use the credential
    // store: no bearer token file, no daemon.
    if auth::is_auth_command(&parsed.command) {
        let code = auth::run_from_environment(
            &parsed.command,
            parsed.json,
            &mut io::stdout(),
            &mut io::stderr(),
        );
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    // Token loading happens before any network call: a missing
    // token file is reported with a single, clear message and a
    // non-zero exit code, never a confusing connection attempt first.
    let token_path = tephractl::paths::default_token_path();
    let bearer_token = match token::load_token(&token_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("tephractl: {e}");
            return ExitCode::FAILURE;
        }
    };

    let addr = parsed
        .addr
        .clone()
        .unwrap_or_else(|| DEFAULT_ADDR.to_string());
    let client = RpcClient::new(addr, bearer_token);

    // `source add` follows the index on a terminal, so it writes as it goes
    // (the header before the bar) instead of returning an outcome to print.
    if progress::is_source_add(&parsed.command) {
        let code = progress::run_source_add(
            &parsed.command,
            parsed.json,
            &client,
            progress::WatchEnv::process(),
            &mut io::stdout(),
            &mut io::stderr(),
        );
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let mut stdin = BufReader::new(io::stdin());
    let outcome = commands::execute(&parsed.command, parsed.json, &client, &mut stdin);

    if !outcome.stdout.is_empty() {
        print!("{}", outcome.stdout);
    }
    if !outcome.stderr.is_empty() {
        eprint!("{}", outcome.stderr);
    }
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    if outcome.exit_code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
