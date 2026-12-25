//! `tests/cli/source_add_progress.rs` (PR-4 G2, GP1, GP2, E2, E6, E7): `source
//! add` and the live view that follows it, for every form (local, `github`,
//! `drive`) and every mode (a terminal, `--no-wait`, `--json`, a piped
//! stdout), against the scripted mock server.
//!
//! No test waits on the wall clock: the poll interval is zero (or, where a
//! test must show that no further tick is waited for, an hour that is never
//! slept), and the bar is drawn into an in-memory terminal that records
//! every frame, so no real terminal is involved. `Ctrl-C` is an injected
//! [`Interrupt`] that turns true at a chosen check.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{InMemoryTerm, ProgressDrawTarget, TermLike};
use serde_json::{json, Value};

use tephractl::cli::Command;
use tephractl::progress::{
    run_source_add, Interrupt, NoInterrupt, Unwatched, WatchEnv, COUNTING_MESSAGE, DETACH_HINT,
};
use tephractl::transport::RpcClient;

use crate::support::{err_envelope, load_fixture, ok_envelope, Behavior, MockServer};

// ---- an in-memory terminal that remembers every frame ----------------------

/// [`InMemoryTerm`] plus the screen as it stood after every flush.
#[derive(Debug, Clone)]
struct Screen {
    term: InMemoryTerm,
    frames: Arc<Mutex<Vec<String>>>,
}

impl Screen {
    fn new() -> Self {
        Screen {
            term: InMemoryTerm::new(24, 100),
            frames: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn frames(&self) -> Vec<String> {
        self.frames.lock().unwrap().clone()
    }

    /// The first frame (index) that holds `needle`.
    fn first_with(&self, needle: &str) -> Option<usize> {
        self.frames().iter().position(|f| f.contains(needle))
    }
}

impl TermLike for Screen {
    fn width(&self) -> u16 {
        self.term.width()
    }
    fn height(&self) -> u16 {
        self.term.height()
    }
    fn move_cursor_up(&self, n: usize) -> std::io::Result<()> {
        self.term.move_cursor_up(n)
    }
    fn move_cursor_down(&self, n: usize) -> std::io::Result<()> {
        self.term.move_cursor_down(n)
    }
    fn move_cursor_right(&self, n: usize) -> std::io::Result<()> {
        self.term.move_cursor_right(n)
    }
    fn move_cursor_left(&self, n: usize) -> std::io::Result<()> {
        self.term.move_cursor_left(n)
    }
    fn write_line(&self, s: &str) -> std::io::Result<()> {
        self.term.write_line(s)
    }
    fn write_str(&self, s: &str) -> std::io::Result<()> {
        self.term.write_str(s)
    }
    fn clear_line(&self) -> std::io::Result<()> {
        self.term.clear_line()
    }
    fn flush(&self) -> std::io::Result<()> {
        self.term.flush()?;
        self.frames.lock().unwrap().push(self.term.contents());
        Ok(())
    }
}

/// `Ctrl-C` that turns true at the `n+1`th look and stays true (so a second
/// `Ctrl-C` changes nothing). `AfterChecks(0)` is a `Ctrl-C` before the first
/// poll.
struct AfterChecks {
    n: usize,
    seen: AtomicUsize,
}

impl AfterChecks {
    fn new(n: usize) -> Arc<Self> {
        Arc::new(AfterChecks {
            n,
            seen: AtomicUsize::new(0),
        })
    }
}

impl Interrupt for AfterChecks {
    fn requested(&self) -> bool {
        self.seen.fetch_add(1, Ordering::SeqCst) >= self.n
    }
}

// ---- running one command ---------------------------------------------------

struct Ran {
    code: i32,
    out: String,
    err: String,
    screen: Screen,
    server: MockServer,
    elapsed: Duration,
}

impl Ran {
    fn methods(&self) -> Vec<String> {
        self.server
            .received()
            .iter()
            .map(|r| r.body["method"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

struct Setup {
    tty: bool,
    json: bool,
    interrupt: Arc<dyn Interrupt>,
    interval: Duration,
    unwatched: Unwatched,
    client_timeout: Option<Duration>,
}

impl Setup {
    fn tty() -> Self {
        Setup {
            tty: true,
            json: false,
            interrupt: Arc::new(NoInterrupt),
            interval: Duration::ZERO,
            unwatched: Unwatched::NoWaitLine,
            client_timeout: None,
        }
    }

    fn piped() -> Self {
        Setup {
            tty: false,
            ..Setup::tty()
        }
    }
}

fn run(command: &Command, setup: Setup, behaviors: Vec<Behavior>) -> Ran {
    let server = MockServer::start(behaviors);
    let client = match setup.client_timeout {
        Some(t) => RpcClient::with_timeouts(
            server.addr.clone(),
            "test-token".to_string(),
            t,
            Duration::from_secs(5),
            Duration::from_secs(2),
        ),
        None => RpcClient::new(server.addr.clone(), "test-token".to_string()),
    };
    let screen = Screen::new();
    let env = WatchEnv {
        allow_watch: true,
        stdout_is_terminal: setup.tty,
        poll_interval: setup.interval,
        draw_target: ProgressDrawTarget::term_like(Box::new(screen.clone())),
        interrupt: setup.interrupt,
        exit_on_interrupt: false,
        unwatched: setup.unwatched,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let started = Instant::now();
    let code = run_source_add(command, setup.json, &client, env, &mut out, &mut err);
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
        screen,
        server,
        elapsed: started.elapsed(),
    }
}

fn respond(body: Value) -> Behavior {
    Behavior::Respond { status: 200, body }
}

fn list(rows: Vec<Value>) -> Behavior {
    respond(ok_envelope(Value::Array(rows)))
}

// ---- the three forms ---------------------------------------------------------

struct Form {
    label: &'static str,
    name: &'static str,
    command: fn(bool) -> Command,
    register_fixture: &'static str,
    method: &'static str,
    params: Value,
    /// First line of the watch (what is printed before the bar).
    header: &'static str,
    /// What `--no-wait` and a piped stdout print.
    no_wait_line: &'static str,
    /// The row `source.list` answers: `Some((done, total))` while indexing,
    /// `None` once done.
    row: fn(Option<(u64, u64)>) -> Value,
}

fn local_row(state: Option<(u64, u64)>) -> Value {
    let mut row = json!({"name": "notes", "path": "/home/dan/Notes", "status": "active",
        "last_scanned_at": null});
    if let Some((done, total)) = state {
        row["index_done"] = json!(done);
        row["index_total"] = json!(total);
    } else {
        row["last_scanned_at"] = json!(1_700_000_000);
    }
    row
}

fn github_row(state: Option<(u64, u64)>) -> Value {
    let (status, done, total) = match state {
        Some((d, t)) => ("indexing", d, t),
        None => ("active", 100, 100),
    };
    json!({"name": "github-atlas", "path": "github:danrfletcher/atlas", "status": status,
        "last_scanned_at": null, "kind": "github", "repo": "danrfletcher/atlas",
        "branch": "main", "cache": true, "cache_bytes": 0, "git_bytes": 0,
        "index_done": done, "index_total": total})
}

fn drive_row(state: Option<(u64, u64)>) -> Value {
    let (status, done, total) = match state {
        Some((d, t)) => ("indexing", d, t),
        None => ("active", 100, 100),
    };
    json!({"name": "gdrive", "path": "drive:Notes", "status": status,
        "last_scanned_at": null, "kind": "drive", "repo": "Notes", "branch": null,
        "cache": true, "cache_bytes": 0, "git_bytes": 0,
        "index_done": done, "index_total": total, "not_pushed": 0, "behind": 0})
}

fn forms() -> Vec<Form> {
    vec![
        Form {
            label: "local",
            name: "notes",
            command: |no_wait| Command::SourceAdd {
                name: "notes".to_string(),
                path: "/home/dan/Notes".to_string(),
                no_wait,
            },
            register_fixture: "source_register_indexing",
            method: "source.register",
            params: json!({"name": "notes", "root": "/home/dan/Notes"}),
            header: "Registered source \"notes\" at /home/dan/Notes",
            no_wait_line: "Registered source \"notes\" at /home/dan/Notes — indexing in background (run tephractl source list)\n",
            row: local_row,
        },
        Form {
            label: "github",
            name: "github-atlas",
            command: |no_wait| Command::SourceAddGithub {
                name: "github-atlas".to_string(),
                repo: Some("danrfletcher/atlas".to_string()),
                branch: None,
                include_orgs: true,
                include_forks: true,
                no_wait,
            },
            register_fixture: "source_add_github_success",
            method: "source.add_github",
            params: json!({"name": "github-atlas", "repo": "danrfletcher/atlas"}),
            header: "Registered GitHub source \"github-atlas\": danrfletcher/atlas @ main (commit 3fa2b1c)",
            no_wait_line: "Registered source \"github-atlas\" at github:danrfletcher/atlas — indexing in background (run tephractl source list)\n",
            row: github_row,
        },
        Form {
            label: "drive",
            name: "gdrive",
            command: |no_wait| Command::SourceAddDrive {
                name: "gdrive".to_string(),
                folder: Some("Notes".to_string()),
                include_shared_drives: true,
                include_shared_with_me: true,
                no_wait,
            },
            register_fixture: "source_add_drive_success",
            method: "source.add_drive",
            params: json!({"name": "gdrive", "folder": "Notes"}),
            header: "Registered Google Drive source \"gdrive\": Notes",
            no_wait_line: "Registered source \"gdrive\" at drive:Notes — indexing in background (run tephractl source list)\n",
            row: drive_row,
        },
    ]
}

/// The scripted watch: counting, 40%, 100%, then done.
fn watch_script(form: &Form) -> Vec<Behavior> {
    vec![
        respond(load_fixture(form.register_fixture)),
        list(vec![(form.row)(Some((0, 0)))]),
        list(vec![(form.row)(Some((40, 100)))]),
        list(vec![(form.row)(Some((100, 100)))]),
        list(vec![(form.row)(None)]),
    ]
}

fn json_of(fixture: &str) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&load_fixture(fixture)["result"]).unwrap()
    )
}

fn assert_only_add_and_list(ran: &Ran, form: &Form) {
    let methods = ran.methods();
    assert_eq!(methods[0], form.method, "{}", form.label);
    for m in &methods[1..] {
        assert_eq!(
            m, "source.list",
            "{}: only polls follow the add",
            form.label
        );
    }
    assert_eq!(ran.server.received()[0].body["params"], form.params);
    assert!(
        ran.server.received()[0].headers["authorization"].contains("test-token"),
        "{}: every call carries the bearer token",
        form.label
    );
}

// ---- G2 / GP1 / GP2: every form in every mode ------------------------------------

#[test]
fn a_terminal_watch_polls_source_list_and_ends_with_a_completion_line_for_every_form() {
    for form in forms() {
        let ran = run(&(form.command)(false), Setup::tty(), watch_script(&form));

        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(
            ran.out,
            format!(
                "{}\nIndexed source \"{}\": 100 files\n",
                form.header, form.name
            ),
            "{}",
            form.label
        );
        assert_eq!(ran.err, "", "{}", form.label);
        // The add call, then one poll per scripted answer.
        assert_eq!(ran.server.call_count(), 5, "{}", form.label);
        assert_only_add_and_list(&ran, &form);
    }
}

#[test]
fn the_frames_show_the_spinner_then_the_percentage_and_done_total_with_the_hint() {
    for form in forms() {
        let ran = run(&(form.command)(false), Setup::tty(), watch_script(&form));
        let frames = ran.screen.frames();
        assert!(!frames.is_empty(), "{}: nothing was drawn", form.label);

        let counting = ran
            .screen
            .first_with(COUNTING_MESSAGE)
            .unwrap_or_else(|| panic!("{}: no spinner frame in {frames:#?}", form.label));
        let forty = ran
            .screen
            .first_with("40%")
            .unwrap_or_else(|| panic!("{}: no 40% frame in {frames:#?}", form.label));
        let full = ran
            .screen
            .first_with("100%")
            .unwrap_or_else(|| panic!("{}: no 100% frame in {frames:#?}", form.label));
        assert!(counting < forty && forty < full, "{}: order", form.label);

        // The spinner frame has no bar and no percentage yet.
        assert!(!frames[counting].contains('%'), "{}", form.label);
        // The bar frames carry done/total, the source name and the bar.
        assert!(frames[forty].contains("40/100"), "{}", form.label);
        assert!(frames[forty].contains(form.name), "{}", form.label);
        assert!(frames[forty].contains('['), "{}", form.label);
        assert!(frames[full].contains("100/100"), "{}", form.label);
        assert!(
            !frames[forty].contains(COUNTING_MESSAGE),
            "{}: the spinner text goes once the total is known",
            form.label
        );

        // The Ctrl-C hint is on screen in every frame that shows anything.
        assert!(DETACH_HINT.contains("Ctrl-C"));
        for (i, frame) in frames.iter().enumerate() {
            assert!(
                frame.is_empty() || frame.contains(DETACH_HINT),
                "{}: frame {i} lacks the hint: {frame:?}",
                form.label
            );
        }
        assert!(frames[forty].lines().count() >= 2, "{}", form.label);

        // Once done the bar and the hint are gone from the screen.
        assert_eq!(ran.screen.term.contents(), "", "{}", form.label);
    }
}

#[test]
fn no_wait_json_and_a_piped_stdout_each_send_exactly_one_rpc_and_return_at_once() {
    for form in forms() {
        // --no-wait on a terminal.
        let ran = run(
            &(form.command)(true),
            Setup::tty(),
            vec![respond(load_fixture(form.register_fixture))],
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(ran.out, form.no_wait_line, "--no-wait {}", form.label);
        assert_eq!(ran.err, "", "{}", form.label);
        assert_eq!(ran.server.call_count(), 1, "--no-wait {}", form.label);
        assert_only_add_and_list(&ran, &form);
        assert!(ran.screen.frames().is_empty(), "no bar for --no-wait");
        assert!(ran.elapsed < Duration::from_secs(1));

        // --json on a terminal: the daemon's answer byte for byte.
        let ran = run(
            &(form.command)(false),
            Setup {
                json: true,
                ..Setup::tty()
            },
            vec![respond(load_fixture(form.register_fixture))],
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(
            ran.out,
            json_of(form.register_fixture),
            "--json {}",
            form.label
        );
        assert_eq!(ran.err, "", "{}", form.label);
        assert_eq!(ran.server.call_count(), 1, "--json {}", form.label);
        assert!(ran.screen.frames().is_empty(), "no bar for --json");
        assert!(ran.elapsed < Duration::from_secs(1));

        // A piped stdout: the no-wait line.
        let ran = run(
            &(form.command)(false),
            Setup::piped(),
            vec![respond(load_fixture(form.register_fixture))],
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(ran.out, form.no_wait_line, "piped {}", form.label);
        assert_eq!(ran.err, "", "{}", form.label);
        assert_eq!(ran.server.call_count(), 1, "piped {}", form.label);
        assert!(ran.screen.frames().is_empty(), "no bar for a pipe");
        assert!(ran.elapsed < Duration::from_secs(1));
    }
}

#[test]
fn the_no_wait_line_is_the_golden_file() {
    let form = &forms()[0];
    let ran = run(
        &(form.command)(true),
        Setup::tty(),
        vec![respond(load_fixture(form.register_fixture))],
    );
    assert_eq!(
        ran.out,
        crate::support::load_expected("source_add_no_wait_rendered")
    );
}

#[test]
fn the_plain_environment_never_watches_and_keeps_the_full_remote_rendering() {
    // `commands::execute` (the library entry the earlier golden tests use):
    // the same add call, no polling even where a terminal is claimed.
    for form in forms().into_iter().skip(1) {
        let server = MockServer::start(vec![respond(load_fixture(form.register_fixture))]);
        let client = RpcClient::new(server.addr.clone(), "test-token".to_string());
        let mut stdin: &[u8] = &[];
        let outcome =
            tephractl::commands::execute(&(form.command)(false), false, &client, &mut stdin);
        assert_eq!(outcome.exit_code, 0);
        assert!(
            outcome
                .stdout
                .contains("in the background: see `tephractl source list`"),
            "{}: {}",
            form.label,
            outcome.stdout
        );
        assert_eq!(server.call_count(), 1, "{}", form.label);
    }
}

// ---- the add call's own outcomes ---------------------------------------------------

#[test]
fn an_older_daemon_answer_with_real_scan_stats_and_no_status_keeps_the_old_output() {
    let form = &forms()[0];
    // On a terminal and not: the same old rendering, one RPC, no bar.
    for setup in [Setup::tty(), Setup::piped()] {
        let ran = run(
            &(form.command)(false),
            setup,
            vec![respond(load_fixture("source_register_success"))],
        );
        assert_eq!(ran.code, 0, "{}", ran.err);
        assert_eq!(
            ran.out,
            crate::support::load_expected("source_add_rendered")
        );
        assert_eq!(ran.server.call_count(), 1);
        assert!(ran.screen.frames().is_empty());
    }
}

#[test]
fn a_refused_add_prints_the_reason_exits_1_and_never_starts_the_bar() {
    let cases: Vec<(Form, Value, &str)> = vec![
        (
            forms().remove(0),
            err_envelope(
                -32000,
                "a source named \"notes\" is already registered",
                None,
            ),
            "a source named \"notes\" is already registered",
        ),
        (
            forms().remove(0),
            err_envelope(-32000, "root /nope does not exist", None),
            "root /nope does not exist",
        ),
        (
            forms().remove(1),
            load_fixture("source_add_github_refused_auth_required"),
            "",
        ),
        (
            forms().remove(2),
            load_fixture("source_add_drive_refused_auth_required"),
            "",
        ),
    ];
    for (form, body, reason) in cases {
        let ran = run(&(form.command)(false), Setup::tty(), vec![respond(body)]);
        assert_eq!(ran.code, 1, "{}", form.label);
        assert_eq!(ran.out, "", "{}", form.label);
        assert!(
            ran.err.starts_with("tephractl: "),
            "{}: {}",
            form.label,
            ran.err
        );
        assert!(ran.err.contains(reason), "{}: {}", form.label, ran.err);
        assert!(ran.err.len() > "tephractl: \n".len(), "{}", form.label);
        assert_eq!(ran.server.call_count(), 1, "{}: no poll", form.label);
        assert!(ran.screen.frames().is_empty(), "{}: no bar", form.label);
    }
}

// ---- E6: nothing to wait for ------------------------------------------------------

#[test]
fn a_source_already_done_at_the_first_poll_ends_at_once_without_a_further_tick() {
    for form in forms() {
        // An hour between polls: any sleep would hang the test.
        let ran = run(
            &(form.command)(false),
            Setup {
                interval: Duration::from_secs(3600),
                ..Setup::tty()
            },
            vec![
                respond(load_fixture(form.register_fixture)),
                list(vec![(form.row)(None)]),
            ],
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(
            ran.out,
            format!("{}\nIndexed source \"{}\"\n", form.header, form.name),
            "{}",
            form.label
        );
        assert_eq!(ran.server.call_count(), 2, "{}", form.label);
        assert!(ran.elapsed < Duration::from_secs(5), "{}", form.label);
        assert_eq!(ran.screen.term.contents(), "", "{}", form.label);
    }
}

#[test]
fn a_source_with_zero_files_ends_with_a_completion_line_not_a_stuck_spinner() {
    let form = &forms()[0];
    // The count stays 0 for two polls, then the daemon drops the counters.
    let ran = run(
        &(form.command)(false),
        Setup::tty(),
        vec![
            respond(load_fixture(form.register_fixture)),
            list(vec![(form.row)(Some((0, 0)))]),
            list(vec![(form.row)(Some((0, 0)))]),
            list(vec![(form.row)(None)]),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(
        ran.out,
        "Registered source \"notes\" at /home/dan/Notes\nIndexed source \"notes\"\n"
    );
    assert_eq!(ran.server.call_count(), 4);
    assert!(ran.screen.first_with(COUNTING_MESSAGE).is_some());
    assert!(ran.screen.first_with('%'.to_string().as_str()).is_none());
    assert_eq!(ran.screen.term.contents(), "");
}

// ---- E7: the daemon or the source goes wrong while watching ----------------------

fn assert_lost_contact(ran: &Ran, name: &str) {
    assert_eq!(ran.code, 1, "{}", ran.err);
    assert!(
        ran.err.starts_with("tephractl: lost contact with tephrad"),
        "{}",
        ran.err
    );
    assert!(ran.err.contains(&format!("\"{name}\"")), "{}", ran.err);
    assert!(ran.err.contains("was registered"), "{}", ran.err);
    assert!(ran.err.contains("tephractl status"), "{}", ran.err);
    assert_eq!(ran.err.matches('\n').count(), 1, "one line: {}", ran.err);
    assert_eq!(ran.screen.term.contents(), "", "the bar is cleared");
}

#[test]
fn a_dropped_connection_while_watching_exits_1_and_says_where_to_look() {
    for form in forms() {
        // A read is tried once more after a drop: two drops.
        let ran = run(
            &(form.command)(false),
            Setup::tty(),
            vec![
                respond(load_fixture(form.register_fixture)),
                list(vec![(form.row)(Some((10, 100)))]),
                Behavior::Drop,
                Behavior::Drop,
            ],
        );
        assert_lost_contact(&ran, form.name);
        assert_eq!(ran.out, format!("{}\n", form.header), "{}", form.label);
    }
}

#[test]
fn an_unreachable_daemon_while_watching_exits_1_and_says_where_to_look() {
    let form = &forms()[0];
    // The server stops after the register answer: the polls find nobody.
    let ran = run(
        &(form.command)(false),
        Setup::tty(),
        vec![respond(load_fixture(form.register_fixture))],
    );
    assert_lost_contact(&ran, form.name);
}

#[test]
fn a_timed_out_poll_exits_1_without_hanging() {
    let form = &forms()[0];
    let ran = run(
        &(form.command)(false),
        Setup {
            client_timeout: Some(Duration::from_millis(150)),
            ..Setup::tty()
        },
        vec![
            respond(load_fixture(form.register_fixture)),
            Behavior::Slow {
                delay: Duration::from_millis(700),
                status: 200,
                body: ok_envelope(json!([local_row(Some((1, 10)))])),
            },
        ],
    );
    assert_lost_contact(&ran, form.name);
    assert!(ran.err.contains("did not respond"), "{}", ran.err);
    assert!(ran.elapsed < Duration::from_secs(5));
}

#[test]
fn a_row_that_turns_offline_or_permission_denied_exits_1_with_the_status_and_reason() {
    let local = &forms()[0];
    let github = &forms()[1];
    let cases = [
        (
            local,
            json!({"name": "notes", "path": "/home/dan/Notes", "status": "offline",
                   "last_scanned_at": null, "index_done": 5, "index_total": 10,
                   "status_reason": "root /home/dan/Notes is gone"}),
            "tephractl: source \"notes\" is now offline and indexing stopped: root /home/dan/Notes is gone (run `tephractl source list`)\n",
        ),
        (
            local,
            json!({"name": "notes", "path": "/home/dan/Notes", "status": "permission_denied",
                   "last_scanned_at": null}),
            "tephractl: source \"notes\" is now permission_denied and indexing stopped (run `tephractl source list`)\n",
        ),
        (
            github,
            {
                let mut row = github_row(Some((3, 10)));
                row["status"] = json!("offline");
                row["status_reason"] = json!("cannot reach GitHub");
                row
            },
            "tephractl: source \"github-atlas\" is now offline and indexing stopped: cannot reach GitHub (run `tephractl source list`)\n",
        ),
    ];
    for (form, row, expected) in cases {
        let ran = run(
            &(form.command)(false),
            Setup::tty(),
            vec![
                respond(load_fixture(form.register_fixture)),
                list(vec![(form.row)(Some((2, 10)))]),
                list(vec![row]),
            ],
        );
        assert_eq!(ran.code, 1, "{}", form.label);
        assert_eq!(ran.err, expected, "{}", form.label);
        assert_eq!(ran.out, format!("{}\n", form.header), "{}", form.label);
        assert_eq!(ran.server.call_count(), 3, "{}", form.label);
        assert_eq!(ran.screen.term.contents(), "", "the bar is cleared");
    }
}

#[test]
fn a_row_that_vanishes_from_the_list_exits_1_saying_the_source_was_removed() {
    for form in forms() {
        let other = json!({"name": "other", "path": "/o", "status": "active",
                           "last_scanned_at": 1});
        let ran = run(
            &(form.command)(false),
            Setup::tty(),
            vec![
                respond(load_fixture(form.register_fixture)),
                list(vec![(form.row)(Some((2, 10))), other.clone()]),
                list(vec![other]),
            ],
        );
        assert_eq!(ran.code, 1, "{}", form.label);
        assert_eq!(
            ran.err,
            format!(
                "tephractl: source \"{}\" was removed while it was being indexed (another client unregistered it)\n",
                form.name
            ),
            "{}",
            form.label
        );
        assert_eq!(ran.screen.term.contents(), "", "the bar is cleared");
    }
}

// ---- E2: Ctrl-C -------------------------------------------------------------------

fn detach_line(name: &str) -> String {
    format!(
        "Stopped watching \"{name}\": indexing continues in the background (run tephractl source list)\n"
    )
}

#[test]
fn ctrl_c_during_the_bar_clears_it_prints_one_line_exits_0_and_touches_nothing() {
    for form in forms() {
        // Two polls happen (checks: top, pause, top, pause), then Ctrl-C.
        let ran = run(
            &(form.command)(false),
            Setup {
                interrupt: AfterChecks::new(4),
                ..Setup::tty()
            },
            watch_script(&form),
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(
            ran.out,
            format!("{}\n{}", form.header, detach_line(form.name)),
            "{}",
            form.label
        );
        assert_eq!(ran.out.matches("continues in the background").count(), 1);
        assert_eq!(ran.err, "", "{}", form.label);
        // The bar was up, and is cleared.
        assert!(ran.screen.first_with("%").is_some(), "{}", form.label);
        assert_eq!(ran.screen.term.contents(), "", "{}", form.label);
        // Nothing was removed or rescanned, and the polls stopped.
        let methods = ran.methods();
        assert_eq!(methods, vec![form.method, "source.list", "source.list"]);
        assert!(!methods.iter().any(|m| m == "source.unregister"));
        assert!(!methods.iter().any(|m| m == "source.rescan"));
    }
}

#[test]
fn ctrl_c_before_the_first_poll_and_a_second_ctrl_c_also_exit_0() {
    for form in forms() {
        // Before the first poll: the add call only.
        let ran = run(
            &(form.command)(false),
            Setup {
                interrupt: AfterChecks::new(0),
                ..Setup::tty()
            },
            watch_script(&form),
        );
        assert_eq!(ran.code, 0, "{}: {}", form.label, ran.err);
        assert_eq!(
            ran.out,
            format!("{}\n{}", form.header, detach_line(form.name)),
            "{}",
            form.label
        );
        assert_eq!(ran.err, "", "{}", form.label);
        assert_eq!(ran.methods(), vec![form.method], "{}", form.label);
        assert_eq!(ran.screen.term.contents(), "", "{}", form.label);

        // A second Ctrl-C is just the flag set again: `AfterChecks` stays
        // true for every later look, and the one line is still printed once.
        let ran = run(
            &(form.command)(false),
            Setup {
                interrupt: AfterChecks::new(2),
                ..Setup::tty()
            },
            watch_script(&form),
        );
        assert_eq!(ran.code, 0, "{}", form.label);
        assert_eq!(ran.out.matches("Stopped watching").count(), 1);
        assert_eq!(ran.methods().len(), 2, "{}: one poll", form.label);
    }
}

#[test]
fn ctrl_c_in_the_middle_of_a_pause_between_polls_is_seen_within_the_pause() {
    let form = &forms()[0];
    // A pause of an hour is cut short by the interrupt: the test would hang
    // if the pause were a plain sleep.
    let ran = run(
        &(form.command)(false),
        Setup {
            interval: Duration::from_secs(3600),
            interrupt: AfterChecks::new(3),
            ..Setup::tty()
        },
        watch_script(form),
    );
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(ran.out.matches("Stopped watching").count(), 1);
    assert!(ran.elapsed < Duration::from_secs(5));
}

// ---- the whole-account forms (tephra-3) ----------------------------------------

/// What the daemon answers to a whole-account add that skipped a repo and
/// took one single source in.
fn whole_account_answer() -> Value {
    ok_envelope(json!({
        "name": "gh", "repos": 2, "files": 7, "index_total": 5,
        "skipped": [{"repo": "o/locked", "reason": "SAML enforcement"}],
        "adopted": [{"source": "atlas", "folder": "o/atlas", "branch": "main"}],
    }))
}

fn whole_account_command(no_wait: bool) -> Command {
    Command::SourceAddGithub {
        name: "gh".to_string(),
        repo: None,
        branch: None,
        include_orgs: false,
        include_forks: true,
        no_wait,
    }
}

#[test]
fn a_whole_account_add_sends_only_what_was_given_and_no_wait_keeps_its_notes() {
    let ran = run(
        &whole_account_command(true),
        Setup::tty(),
        vec![respond(whole_account_answer())],
    );
    assert_eq!(ran.code, 0, "{}", ran.err);
    // Name, and the one switch that was turned off: no repo, no branch.
    assert_eq!(
        ran.server.received()[0].body["params"],
        json!({"name": "gh", "include_orgs": false})
    );
    assert_eq!(ran.server.call_count(), 1);
    // The skipped repo and the adoption are not lost to the one-line form.
    assert!(ran
        .out
        .starts_with("Registered GitHub source \"gh\": 2 repos\n"));
    assert!(
        ran.out.contains("o/locked: SAML enforcement"),
        "{}",
        ran.out
    );
    assert!(ran.out.contains("atlas: o/atlas @ main"), "{}", ran.out);
    assert!(ran.screen.frames().is_empty(), "no bar for --no-wait");
}

#[test]
fn a_watched_whole_account_add_prints_its_notes_above_the_bar_without_the_closing_line() {
    let ran = run(
        &whole_account_command(false),
        Setup::tty(),
        vec![
            respond(whole_account_answer()),
            list(vec![json!({"name": "gh", "path": "github (all repos)",
                "status": "active", "last_scanned_at": null, "kind": "github",
                "index_done": 5, "index_total": 5})]),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(
        ran.out.contains("o/locked: SAML enforcement"),
        "{}",
        ran.out
    );
    assert!(ran.out.contains("atlas: o/atlas @ main"), "{}", ran.out);
    assert!(
        !ran.out.contains("in the background: see"),
        "the bar says that: {}",
        ran.out
    );
    assert!(
        ran.out.ends_with("Indexed source \"gh\"\n") || ran.out.contains("Indexed source \"gh\"")
    );
}

// ---- a repo with a local clone (tephra-6) ----------------------------------

#[test]
fn a_skipped_repo_prints_the_same_line_in_every_mode_and_lists_nothing() {
    let line = "Added \"github-atlas\": skipped, local copy at /Users/dan/dev/atlas?[31m?\n";
    for (tty, no_wait, unwatched) in [
        (true, false, Unwatched::NoWaitLine),
        (false, false, Unwatched::NoWaitLine),
        (true, true, Unwatched::NoWaitLine),
        (false, false, Unwatched::Rendered),
    ] {
        let command = Command::SourceAddGithub {
            name: "github-atlas".to_string(),
            repo: Some("danrfletcher/atlas".to_string()),
            branch: None,
            include_orgs: true,
            include_forks: true,
            no_wait,
        };
        let setup = Setup {
            tty,
            unwatched,
            ..Setup::tty()
        };
        let ran = run(
            &command,
            setup,
            vec![respond(load_fixture("source_add_github_skipped"))],
        );
        assert_eq!(ran.code, 0, "stderr: {}", ran.err);
        assert_eq!(ran.out, line, "tty {tty}, no_wait {no_wait}");
        assert_eq!(ran.err, "");
        assert_eq!(ran.methods(), ["source.add_github"]);
        assert!(ran.screen.frames().is_empty());
    }
}
