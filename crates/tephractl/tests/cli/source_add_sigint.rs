//! `tests/cli/source_add_sigint.rs` (PR-4 E2): the real `tephractl` binary on a
//! pseudo-terminal against the scripted mock server. A pty makes stdout and
//! stderr a terminal, so the binary takes the watching path for real: the
//! bar, the hint, the `SIGINT` handler and the thread that leaves the process.
//! `SIGINT` is sent to the child's pid, as a terminal's `Ctrl-C` would, and the
//! test asserts exit 0, one detach line and that the only calls the mock server
//! saw are the add and the polls (no `source.unregister`, no `source.rescan`).
//!
//! Unix only: it needs `openpty` and signals.

#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::support::{load_fixture, ok_envelope, Behavior, MockServer};

/// A pty pair: the master we read, the slave the child writes.
fn open_pty() -> (fs::File, OwnedFd) {
    let (mut master, mut slave) = (0 as libc::c_int, 0 as libc::c_int);
    // SAFETY: `openpty` fills the two descriptors; null name, termios and
    // window size are allowed.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    // SAFETY: both descriptors are fresh and owned here.
    unsafe { (fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

struct Watched {
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    server: MockServer,
    _data: tempfile::TempDir,
}

impl Watched {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "never saw {needle:?} on the terminal; saw {:?}",
            self.text()
        );
    }

    fn sigint(&self) {
        // SAFETY: signals the child this test spawned and still owns.
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(rc, 0);
    }

    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("tephractl did not exit after Ctrl-C; saw {:?}", self.text());
    }
}

/// Starts `tephractl source add notes /home/dan/Notes` on a pty, against a
/// mock server that answers the add and then says "40 of 100" for as long
/// as it is asked.
fn start() -> Watched {
    let scanning = json!([{
        "name": "notes", "path": "/home/dan/Notes", "status": "active",
        "last_scanned_at": null, "index_done": 40, "index_total": 100
    }]);
    let mut script = vec![Behavior::Respond {
        status: 200,
        body: load_fixture("source_register_indexing"),
    }];
    for _ in 0..400 {
        script.push(Behavior::Respond {
            status: 200,
            body: ok_envelope(scanning.clone()),
        });
    }
    let server = MockServer::start(script);

    let data = tempfile::tempdir().unwrap();
    fs::create_dir_all(data.path().join("tephra")).unwrap();
    fs::write(data.path().join("tephra/token"), "test-token\n").unwrap();

    let (mut master, slave) = open_pty();
    let child = Command::new(env!("CARGO_BIN_EXE_tephractl"))
        .args([
            "source",
            "add",
            "notes",
            "/home/dan/Notes",
            "--addr",
            &server.addr,
        ])
        .env("XDG_DATA_HOME", data.path())
        .env("TERM", "xterm")
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave))
        .spawn()
        .expect("spawn tephractl");

    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        // Reads until the slave side closes (EIO on Linux, 0 on macOS).
        while let Ok(n) = master.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });

    Watched {
        child,
        output,
        server,
        _data: data,
    }
}

fn assert_only_add_and_polls(watched: &Watched) {
    let methods: Vec<String> = watched
        .server
        .received()
        .iter()
        .map(|r| r.body["method"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(methods[0], "source.register");
    assert!(methods.len() >= 2, "no poll happened: {methods:?}");
    for m in &methods[1..] {
        assert_eq!(m, "source.list", "{methods:?}");
    }
}

#[test]
fn ctrl_c_on_a_terminal_exits_0_with_one_detach_line_and_no_unregister() {
    let mut watched = start();
    // The bar is up: the spinner or the percentage, and the hint.
    watched.wait_for("40%");
    assert!(watched.text().contains("Counting files…"));
    assert!(watched.text().contains("Press Ctrl-C"));

    watched.sigint();
    let code = watched.exit_code();

    assert_eq!(code, Some(0), "output: {:?}", watched.text());
    let text = watched.text();
    assert_eq!(
        text.matches("Stopped watching \"notes\": indexing continues in the background")
            .count(),
        1,
        "{text:?}"
    );
    assert!(text.contains("Registered source \"notes\" at /home/dan/Notes"));
    assert_only_add_and_polls(&watched);
}

#[test]
fn a_second_ctrl_c_straight_after_the_first_also_exits_0_without_a_panic() {
    let mut watched = start();
    watched.wait_for("40%");

    watched.sigint();
    watched.sigint();
    let code = watched.exit_code();

    assert_eq!(code, Some(0), "output: {:?}", watched.text());
    let text = watched.text();
    assert!(!text.contains("panicked"), "{text:?}");
    assert_eq!(text.matches("Stopped watching").count(), 1, "{text:?}");
    assert_only_add_and_polls(&watched);
}
