//! atlas-27 PR-17: no credential is in anything the reference shows.
//! Every scenario of the reference runs against a daemon whose credential
//! store holds a GitHub token and a Google token that are known strings.
//! Neither string, nor the telltale start of either, may be in any answer or
//! refusal or push of the reference, in a log line (captured at TRACE for
//! the whole run), or in any file the daemon wrote to its data directory
//! (the cache database and its WAL, the config, the cached files).
#![allow(dead_code)]

mod remote_support;

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use remote_support::catalog::{scenarios, Sample};
use remote_support::{files_under, GOOGLE_TOKEN, TOKEN};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

/// One TRACE-level subscriber for every thread of this test binary, so the
/// daemon's own threads are captured too.
fn log() -> &'static Capture {
    static LOG: OnceLock<Capture> = OnceLock::new();
    LOG.get_or_init(|| {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(capture.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("the one subscriber");
        capture
    })
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// What must appear nowhere: each token whole, and the start of each, which
/// is what a truncated or masked copy would still show.
fn needles() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for token in [TOKEN, GOOGLE_TOKEN] {
        out.push(token.as_bytes().to_vec());
        out.push(token.as_bytes()[..12].to_vec());
    }
    out
}

fn leaks_in(what: &str, bytes: &[u8], found: &mut Vec<String>) {
    for needle in needles() {
        if contains(bytes, &needle) {
            found.push(format!("{what} holds a credential"));
            return;
        }
    }
}

#[test]
fn no_credential_is_in_an_answer_a_push_a_log_line_or_a_file_of_the_data_dir() {
    let log = log();
    let mut found = Vec::new();
    let mut files_seen = 0usize;
    let mut samples_seen = 0usize;

    for scenario in scenarios() {
        let run = (scenario.run)();
        for Sample { name, body, .. } in &run.samples {
            samples_seen += 1;
            leaks_in(
                &format!("[{}] sample `{name}`", scenario.name),
                body.to_string().as_bytes(),
                &mut found,
            );
        }
        let root = run.world.d.data_dir.clone();
        for rel in files_under(&root) {
            let Ok(bytes) = std::fs::read(root.join(&rel)) else {
                continue;
            };
            files_seen += 1;
            leaks_in(
                &format!("[{}] data dir file {}", scenario.name, rel.display()),
                &bytes,
                &mut found,
            );
        }
        run.world.close();
    }

    let logged = log.0.lock().unwrap().clone();
    leaks_in("the daemon's log", &logged, &mut found);

    assert!(found.is_empty(), "{found:#?}");
    // The scan looked at something.
    assert!(samples_seen > 40, "{samples_seen} samples");
    assert!(files_seen > 10, "{files_seen} files in the data dirs");
    assert!(logged.len() > 1000, "{} bytes of log", logged.len());
}

#[test]
fn the_scan_finds_a_credential_when_there_is_one() {
    let mut found = Vec::new();
    leaks_in("a file", format!("x {TOKEN} y").as_bytes(), &mut found);
    leaks_in(
        "a masked file",
        format!("x {}... y", &GOOGLE_TOKEN[..12]).as_bytes(),
        &mut found,
    );
    leaks_in("a clean file", b"nothing here", &mut found);
    assert_eq!(found.len(), 2, "{found:?}");
}
