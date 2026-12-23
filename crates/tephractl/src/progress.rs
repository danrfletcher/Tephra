//! `source add` and what follows it (PR-4 G2): the add call itself, then,
//! on an interactive terminal, a live view of the index until it is done.
//!
//! The daemon answers `source.register` / `source.add_github` /
//! `source.add_drive` at once and indexes in the background (PR-1 to PR-3).
//! This module adds no RPC method and reads no new wire field: it polls the
//! existing `source.list` about every [`POLL_INTERVAL`] and shows
//! `index_done` / `index_total`, the fields the daemon already sends.
//!
//! Three things decide whether the view runs, all known before the add call
//! is made: no `--no-wait`, no `--json`, and a terminal on stdout. With any
//! one of them missing the command returns right after the add call (exactly
//! one RPC).
//!
//! Reading a `source.list` row (F2: the wire is the daemon's, not ours):
//! - a remote row (it has a `kind`) is being indexed while its `status` is
//!   `indexing`;
//! - a local row is being indexed while it carries `index_total`. Its
//!   `status` stays `active` meanwhile and is never read for that: a local
//!   row is never `indexing` on the wire, and is never shown `offline` for
//!   being scanned;
//! - `offline`, `permission_denied`, `auth_required` and `needs_attention`
//!   end the view with exit 1, from either kind of row;
//! - a row that is no longer in the list was removed by another client.
//!
//! `Ctrl-C` ends the view with exit 0 and does nothing to the daemon: no
//! `source.unregister`, no `source.rescan`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde_json::{json, Value};

use crate::cli::Command;
use crate::commands::{describe_error, json_text};
use crate::render;
use crate::transport::RpcClient;

/// How often the view asks `source.list` how far the index is.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// What the spinner says until the daemon knows how many files there are.
pub const COUNTING_MESSAGE: &str = "Counting files…";

/// The line under the bar that says how to leave it.
pub const DETACH_HINT: &str = "Press Ctrl-C to stop watching; indexing continues in the background";

/// The longest a pause between polls goes without looking at `Ctrl-C`.
const INTERRUPT_SLICE: Duration = Duration::from_millis(20);

/// Statuses that end the view with exit 1 (the source stopped being
/// indexed and will not recover by itself).
const FAILED_STATUSES: [&str; 4] = [
    "offline",
    "permission_denied",
    "auth_required",
    "needs_attention",
];

// ---- Ctrl-C ---------------------------------------------------------------

/// Whether the person watching asked to stop. A trait so tests can ask at a
/// chosen moment without sending a real signal.
pub trait Interrupt: Send + Sync {
    /// True once `Ctrl-C` was pressed (and for every later check).
    fn requested(&self) -> bool;

    /// Called once the view starts, so the real signal handler is installed
    /// only for a command that watches, and only after the add call is done.
    fn arm(&self) {}
}

/// An interrupt that never comes (the plain, non-watching environment).
pub struct NoInterrupt;

impl Interrupt for NoInterrupt {
    fn requested(&self) -> bool {
        false
    }
}

static SIGINT_SEEN: AtomicBool = AtomicBool::new(false);

/// The real `Ctrl-C`: a `SIGINT` handler that only sets a flag.
pub struct SigintInterrupt;

impl Interrupt for SigintInterrupt {
    fn requested(&self) -> bool {
        SIGINT_SEEN.load(Ordering::SeqCst)
    }

    fn arm(&self) {
        install_sigint_handler();
    }
}

#[cfg(unix)]
extern "C" fn on_sigint(_signal: libc::c_int) {
    // Async-signal-safe: one atomic store, nothing else.
    SIGINT_SEEN.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_sigint_handler() {
    // SAFETY: `sigaction` is given a zeroed struct with only the handler and
    // an empty mask set; the handler is `extern "C"` and async-signal-safe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn install_sigint_handler() {}

// ---- the environment ------------------------------------------------------

/// Everything about the process that `source add` looks at, so a test can
/// give each of them a value: the terminal, the clock, where the bar is
/// drawn and the `Ctrl-C`.
pub struct WatchEnv {
    /// May the view run at all? False for [`WatchEnv::plain`].
    pub allow_watch: bool,
    /// Is stdout a terminal? A piped stdout never gets the view.
    pub stdout_is_terminal: bool,
    /// The pause between two polls. Zero in tests: no wall-clock wait.
    pub poll_interval: Duration,
    /// Where the spinner, the bar and the hint are drawn.
    pub draw_target: ProgressDrawTarget,
    /// `Ctrl-C`.
    pub interrupt: Arc<dyn Interrupt>,
    /// Run a thread that leaves the process the moment `Ctrl-C` is pressed,
    /// even while a poll is still waiting on the daemon. Only the real
    /// binary sets it: it ends the process with `exit(0)`.
    pub exit_on_interrupt: bool,
    /// What a `github`/`drive` add prints when it does not watch: the
    /// daemon's answer rendered in full ([`Unwatched::Rendered`]) or the
    /// one-line no-wait notice ([`Unwatched::NoWaitLine`]).
    pub unwatched: Unwatched,
}

/// See [`WatchEnv::unwatched`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unwatched {
    Rendered,
    NoWaitLine,
}

impl WatchEnv {
    /// The library's plain behaviour (`commands::execute`): never watches,
    /// never looks at the terminal, prints the full rendering of a remote
    /// add's answer.
    pub fn plain() -> Self {
        WatchEnv {
            allow_watch: false,
            stdout_is_terminal: false,
            poll_interval: Duration::ZERO,
            draw_target: ProgressDrawTarget::hidden(),
            interrupt: Arc::new(NoInterrupt),
            exit_on_interrupt: false,
            unwatched: Unwatched::Rendered,
        }
    }

    /// The real process: stdout's terminal-ness, the real stderr for the
    /// bar, the real `Ctrl-C`, a 250ms poll.
    pub fn process() -> Self {
        use std::io::IsTerminal;
        WatchEnv {
            allow_watch: true,
            stdout_is_terminal: std::io::stdout().is_terminal(),
            poll_interval: POLL_INTERVAL,
            draw_target: ProgressDrawTarget::stderr(),
            interrupt: Arc::new(SigintInterrupt),
            exit_on_interrupt: true,
            unwatched: Unwatched::NoWaitLine,
        }
    }
}

/// True for the three `source add` commands.
pub fn is_source_add(command: &Command) -> bool {
    matches!(
        command,
        Command::SourceAdd { .. }
            | Command::SourceAddGithub { .. }
            | Command::SourceAddDrive { .. }
    )
}

// ---- the add call ---------------------------------------------------------

/// Which form was typed, with what the add call needs.
enum Form<'a> {
    Local {
        path: &'a str,
    },
    /// `repo` is `None` for a whole-account add; the switches are true
    /// unless turned off (`--no-orgs`, `--no-forks`).
    Github {
        repo: Option<&'a str>,
        branch: Option<&'a str>,
        include_orgs: bool,
        include_forks: bool,
    },
    /// `folder` is `None` for a whole-Drive add; the switches are true
    /// unless turned off (`--no-shared-drives`, `--no-shared-with-me`).
    Drive {
        folder: Option<&'a str>,
        include_shared_drives: bool,
        include_shared_with_me: bool,
    },
}

/// Runs one `source add` command: the add call, then (when the environment
/// allows) the live view. Text goes to `out` and `err` as it happens (the
/// header is on screen before the bar), and the return value is the exit
/// code. Any other command is a usage bug and returns 2.
pub fn run_source_add(
    command: &Command,
    json: bool,
    client: &RpcClient,
    env: WatchEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (name, no_wait, form) = match command {
        Command::SourceAdd {
            name,
            path,
            no_wait,
        } => (name.as_str(), *no_wait, Form::Local { path }),
        Command::SourceAddGithub {
            name,
            repo,
            branch,
            include_orgs,
            include_forks,
            no_wait,
        } => (
            name.as_str(),
            *no_wait,
            Form::Github {
                repo: repo.as_deref(),
                branch: branch.as_deref(),
                include_orgs: *include_orgs,
                include_forks: *include_forks,
            },
        ),
        Command::SourceAddDrive {
            name,
            folder,
            include_shared_drives,
            include_shared_with_me,
            no_wait,
        } => (
            name.as_str(),
            *no_wait,
            Form::Drive {
                folder: folder.as_deref(),
                include_shared_drives: *include_shared_drives,
                include_shared_with_me: *include_shared_with_me,
            },
        ),
        _ => return 2,
    };

    let call = match &form {
        // Wire param is "root" (`tephrad::rpc::dispatch::source_register`),
        // not "path".
        Form::Local { path } => client.call("source.register", json!({"name": name, "root": path})),
        // The params hold `name`, then only what the person gave: `repo`
        // and `branch` when there are some, and a switch key only when the
        // switch was turned off (`false`).
        Form::Github {
            repo,
            branch,
            include_orgs,
            include_forks,
        } => {
            let mut params = json!({"name": name});
            if let Some(repo) = repo {
                params["repo"] = json!(repo);
            }
            if let Some(branch) = branch {
                params["branch"] = json!(branch);
            }
            if !include_orgs {
                params["include_orgs"] = json!(false);
            }
            if !include_forks {
                params["include_forks"] = json!(false);
            }
            client.call("source.add_github", params)
        }
        Form::Drive {
            folder,
            include_shared_drives,
            include_shared_with_me,
        } => {
            let mut params = json!({"name": name});
            if let Some(folder) = folder {
                params["folder"] = json!(folder);
            }
            if !include_shared_drives {
                params["include_shared_drives"] = json!(false);
            }
            if !include_shared_with_me {
                params["include_shared_with_me"] = json!(false);
            }
            client.call("source.add_drive", params)
        }
    };
    let result = match call {
        Ok(result) => result,
        Err(e) => {
            let _ = writeln!(err, "tephractl: {}", describe_error(&e));
            return 1;
        }
    };

    // F2: `--json` is the daemon's answer, nothing more.
    if json {
        let _ = write!(out, "{}", json_text(&result));
        return 0;
    }

    // An older daemon answers a local register with real scan stats and no
    // `status`: the scan already ran, there is nothing to watch.
    if matches!(form, Form::Local { .. }) && result.get("status").is_none() {
        if let Form::Local { path } = form {
            let _ = write!(out, "{}", render::render_source_added(name, path, &result));
        }
        return 0;
    }

    // A repo with a local clone: nothing is indexed, so nothing to watch.
    if matches!(form, Form::Github { .. }) {
        if let Some(line) = render::render_github_source_skipped(&result) {
            let _ = write!(out, "{line}");
            return 0;
        }
    }

    let watch = env.allow_watch && env.stdout_is_terminal && !no_wait;
    if !watch {
        let text = match (&form, env.unwatched) {
            (Form::Github { .. }, Unwatched::Rendered) => {
                render::render_github_source_added(&result)
            }
            (Form::Drive { .. }, Unwatched::Rendered) => render::render_drive_source_added(&result),
            // A whole-account add, or one that adopted or promoted
            // something, has more to say than the one line (the repos it
            // skipped, the sources it took in): print all of it.
            (Form::Github { .. }, _) if has_notes(&form, &result) => {
                render::render_github_source_added(&result)
            }
            (Form::Drive { .. }, _) if has_notes(&form, &result) => {
                render::render_drive_source_added(&result)
            }
            _ => render::render_source_added_no_wait(name, &location(&form, &result)),
        };
        let _ = write!(out, "{text}");
        return 0;
    }

    let header = match &form {
        Form::Local { path } => render::registered_line(name, path),
        Form::Github { .. } => {
            header_text(&form, &result, render::render_github_source_added(&result))
        }
        Form::Drive { .. } => {
            header_text(&form, &result, render::render_drive_source_added(&result))
        }
    };
    let _ = writeln!(out, "{header}");
    let _ = out.flush();
    watch_index(name, client, env, out, err)
}

/// Where the source is, for the no-wait line: the folder as typed, or
/// `github:<owner/repo>` / `drive:<folder>` as `source list` shows it.
fn location(form: &Form, result: &Value) -> String {
    match form {
        Form::Local { path } => (*path).to_string(),
        Form::Github {
            repo: Some(repo), ..
        } => format!("github:{}", render::printable_text(repo)),
        Form::Github { repo: None, .. } => "github:all repos".to_string(),
        Form::Drive {
            folder: Some(folder),
            ..
        } => {
            let shown = result
                .get("folder_name")
                .and_then(Value::as_str)
                .unwrap_or(folder);
            format!("drive:{}", render::printable_text(shown))
        }
        Form::Drive { folder: None, .. } => "drive:all of Drive".to_string(),
    }
}

/// True when a remote add's answer carries more than the one line the
/// no-wait and watched views print: a whole-account or whole-Drive add, a
/// list of skipped repos, sources adopted or left standalone (PR-12), or a
/// covered add that became a promote.
fn has_notes(form: &Form, result: &Value) -> bool {
    let whole = matches!(
        form,
        Form::Github { repo: None, .. } | Form::Drive { folder: None, .. }
    );
    let some = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
    };
    whole
        || some("skipped")
        || some("adopted")
        || some("not_adopted")
        || result.get("promoted").is_some_and(Value::is_object)
}

/// What the watched view prints above the bar: the first line of the
/// rendered answer, or, when [`has_notes`], all of it except the closing
/// "indexing N text files in the background" line (the bar says that).
fn header_text(form: &Form, result: &Value, rendered: String) -> String {
    if !has_notes(form, result) {
        return first_line(&rendered);
    }
    let mut lines: Vec<&str> = rendered.lines().collect();
    if lines
        .last()
        .is_some_and(|l| l.starts_with("  indexing ") || l.starts_with("  no text files"))
    {
        lines.pop();
    }
    lines.join("\n")
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_string()
}

// ---- the view -------------------------------------------------------------

/// What one `source.list` row says about the index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowState {
    /// Being indexed: files done, files to do (0 while still counting).
    Indexing { done: u64, total: u64 },
    /// Not being indexed (any more).
    Done,
    /// Stopped for good: the status and the reason, if the daemon gave one.
    Failed {
        status: String,
        reason: Option<String>,
    },
}

fn classify(row: &Value) -> RowState {
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    if FAILED_STATUSES.contains(&status) {
        return RowState::Failed {
            status: status.to_string(),
            reason: row
                .get("status_reason")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
    }
    let count = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(0);
    let remote = row.get("kind").is_some();
    let indexing = if remote {
        status == "indexing"
    } else {
        row.get("index_total").and_then(Value::as_u64).is_some()
    };
    if indexing {
        RowState::Indexing {
            done: count("index_done"),
            total: count("index_total"),
        }
    } else {
        RowState::Done
    }
}

/// Both lines of the view are one template: the spinner or the bar, then the
/// hint, so the first frame the person sees already has the hint under it.
fn spinner_style() -> ProgressStyle {
    ProgressStyle::with_template(&format!("{{spinner}} {{msg}}\n{DETACH_HINT}"))
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .tick_chars("|/-\\ ")
}

fn bar_style() -> ProgressStyle {
    ProgressStyle::with_template(&format!(
        "{{prefix}} [{{bar:40}}] {{percent}}% {{pos}}/{{len}}\n{DETACH_HINT}"
    ))
    .unwrap_or_else(|_| ProgressStyle::default_bar())
    .progress_chars("#>-")
}

fn detach_line(name: &str) -> String {
    format!(
        "Stopped watching \"{name}\": indexing continues in the background (run tephractl source list)"
    )
}

/// Waits `interval` in short slices, so `Ctrl-C` is seen within
/// [`INTERRUPT_SLICE`]. A zero interval does not sleep at all.
fn pause(interval: Duration, interrupt: &dyn Interrupt) {
    let start = Instant::now();
    while !interrupt.requested() {
        let elapsed = start.elapsed();
        if elapsed >= interval {
            return;
        }
        thread::sleep((interval - elapsed).min(INTERRUPT_SLICE));
    }
}

fn watch_index(
    name: &str,
    client: &RpcClient,
    env: WatchEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    env.interrupt.arm();

    let bar = ProgressBar::with_draw_target(None, env.draw_target);
    bar.set_style(spinner_style());
    bar.set_message(COUNTING_MESSAGE);
    bar.tick();

    // One line on `Ctrl-C`, whichever of the two places sees it first.
    let detached = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    if env.exit_on_interrupt {
        let (interrupt, bar, detached, finished) = (
            Arc::clone(&env.interrupt),
            bar.clone(),
            Arc::clone(&detached),
            Arc::clone(&finished),
        );
        let line = detach_line(name);
        thread::spawn(move || {
            while !finished.load(Ordering::SeqCst) {
                if interrupt.requested() {
                    if !detached.swap(true, Ordering::SeqCst) {
                        bar.finish_and_clear();
                        println!("{line}");
                        let _ = std::io::stdout().flush();
                    }
                    std::process::exit(0);
                }
                thread::sleep(INTERRUPT_SLICE);
            }
        });
    }

    let code = poll_until_done(
        name,
        client,
        env.poll_interval,
        env.interrupt.as_ref(),
        &bar,
        &detached,
        out,
        err,
    );
    finished.store(true, Ordering::SeqCst);
    code
}

#[allow(clippy::too_many_arguments)]
fn poll_until_done(
    name: &str,
    client: &RpcClient,
    interval: Duration,
    interrupt: &dyn Interrupt,
    bar: &ProgressBar,
    detached: &AtomicBool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut seen_total = 0u64;
    let mut as_bar = false;
    loop {
        if interrupt.requested() {
            // The thread that exits the process may have the line already.
            if detached.swap(true, Ordering::SeqCst) {
                loop {
                    thread::sleep(Duration::from_secs(1));
                }
            }
            bar.finish_and_clear();
            let _ = writeln!(out, "{}", detach_line(name));
            return 0;
        }

        let listed = match client.call("source.list", json!({})) {
            Ok(listed) => listed,
            Err(e) => {
                bar.finish_and_clear();
                let _ = writeln!(
                    err,
                    "tephractl: lost contact with tephrad while watching \"{name}\" ({}); \
                     the source was registered and indexing may still be running: run `tephractl status` to check",
                    describe_error(&e)
                );
                return 1;
            }
        };
        let row = listed
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
            })
            .map(classify);

        match row {
            None => {
                bar.finish_and_clear();
                let _ = writeln!(
                    err,
                    "tephractl: source \"{name}\" was removed while it was being indexed (another client unregistered it)"
                );
                return 1;
            }
            Some(RowState::Failed { status, reason }) => {
                bar.finish_and_clear();
                let why = match reason {
                    Some(reason) => format!(": {}", render::printable_text(&reason)),
                    None => String::new(),
                };
                let _ = writeln!(
                    err,
                    "tephractl: source \"{name}\" is now {status} and indexing stopped{why} (run `tephractl source list`)"
                );
                return 1;
            }
            Some(RowState::Done) => {
                if as_bar {
                    // Show the full bar once before it goes.
                    bar.set_position(seen_total);
                    bar.force_draw();
                }
                bar.finish_and_clear();
                let _ = write!(out, "{}", render::render_source_indexed(name, seen_total));
                return 0;
            }
            Some(RowState::Indexing { done, total }) => {
                if total == 0 {
                    bar.set_message(COUNTING_MESSAGE);
                    bar.tick();
                } else {
                    if !as_bar {
                        as_bar = true;
                        bar.set_style(bar_style());
                        bar.set_prefix(name.to_string());
                        bar.set_length(total);
                    }
                    seen_total = total;
                    bar.set_length(total);
                    bar.set_position(done.min(total));
                    bar.force_draw();
                }
            }
        }

        pause(interval, interrupt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_local_row_is_indexing_while_it_has_a_total_whatever_its_status_says() {
        let row = json!({"name": "n", "status": "active", "index_done": 3, "index_total": 10});
        assert_eq!(classify(&row), RowState::Indexing { done: 3, total: 10 });
        let counting = json!({"name": "n", "status": "active", "index_done": 0, "index_total": 0});
        assert_eq!(
            classify(&counting),
            RowState::Indexing { done: 0, total: 0 }
        );
    }

    #[test]
    fn a_local_row_without_a_total_is_done_and_a_local_indexing_status_is_not_read() {
        let row = json!({"name": "n", "status": "active"});
        assert_eq!(classify(&row), RowState::Done);
        let odd = json!({"name": "n", "status": "indexing"});
        assert_eq!(classify(&odd), RowState::Done);
    }

    #[test]
    fn a_remote_row_is_indexing_only_while_its_status_says_so() {
        let row = json!({"name": "g", "kind": "github", "status": "indexing", "index_done": 1, "index_total": 4});
        assert_eq!(classify(&row), RowState::Indexing { done: 1, total: 4 });
        let done = json!({"name": "g", "kind": "github", "status": "active", "index_done": 4, "index_total": 4});
        assert_eq!(classify(&done), RowState::Done);
    }

    #[test]
    fn offline_and_permission_denied_fail_with_the_reason_when_there_is_one() {
        let row = json!({"name": "n", "status": "offline", "index_total": 5, "status_reason": "root went away"});
        assert_eq!(
            classify(&row),
            RowState::Failed {
                status: "offline".to_string(),
                reason: Some("root went away".to_string())
            }
        );
        let denied = json!({"name": "n", "status": "permission_denied"});
        assert_eq!(
            classify(&denied),
            RowState::Failed {
                status: "permission_denied".to_string(),
                reason: None
            }
        );
    }
}
