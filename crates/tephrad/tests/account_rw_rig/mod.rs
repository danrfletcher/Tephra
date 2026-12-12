//! The harness of the PR-6 tests (`remote_account_rw.rs`,
//! `remote_account_read_only.rs`): the fake GitHub with a small account, a
//! daemon wired like `main.rs` (the rename fixer and the GitHub commit port
//! are set) with the whole-account source `gh` added, on a `FakeClock`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::remote_support::{Daemon, Fake, MemStore, Tuning, TOKEN};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::{FakeCommit, FakeGithub};
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

pub const SRC: &str = "gh";
pub const ALPHA: &str = "danrfletcher/alpha";
pub const BETA: &str = "danrfletcher/beta";
pub const COURSE: &str = "northcoders/course";
pub const OLD: &str = "docs/setup.md";
pub const NEW: &str = "docs/install.md";
pub const SETUP: &str = "# Setup\n\nHow to set it up.\n";

pub fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The link to the setup page of alpha, as a note of ANY repo writes it.
pub fn setup_link() -> String {
    format!("[[@{SRC}:{ALPHA}/{OLD}]]")
}

pub fn message(old: &str, new: &str) -> String {
    format!("Tephra: update links after rename {old} \u{2192} {new}")
}

/// `alpha`: the setup page and a README that links it. `beta`: a note that
/// links the setup page of alpha. `course`: a page that links nothing, and
/// the same file names as the others (`README.md`, `docs/guide.md`).
pub fn account(gh: &FakeGithub) {
    gh.set_login("danrfletcher");
    gh.set_org_owner("northcoders", true);
    for (full, term) in [
        (ALPHA, "zebrafinch"),
        (BETA, "yellowhammer"),
        (COURSE, "xenops"),
    ] {
        gh.add_repo(full, "main");
        gh.put_file(
            full,
            "main",
            "README.md",
            format!("# {full}\n\nA paragraph about the {term}.\n").as_bytes(),
        );
        gh.put_file(
            full,
            "main",
            "docs/guide.md",
            format!("# Guide\n\nGuide of {full}.\n").as_bytes(),
        );
        gh.put_file(
            full,
            "main",
            "src/lib.rs",
            format!("// {full}\npub fn add(a: i32, b: i32) -> i32 {{\n    a + b\n}}\n").as_bytes(),
        );
    }
    gh.put_file(ALPHA, "main", OLD, SETUP.as_bytes());
    gh.put_file(
        ALPHA,
        "main",
        "docs/links.md",
        format!("# Links\n\nThe setup: {}\n", setup_link()).as_bytes(),
    );
    gh.put_file(
        BETA,
        "main",
        "notes/setup-ref.md",
        format!("# Ref\n\nSee {} for the setup.\n", setup_link()).as_bytes(),
    );
}

pub struct Acct {
    pub fake: Arc<Fake>,
    pub clock: Arc<FakeClock>,
    pub fix_clock: &'static ManualClock,
    pub d: Daemon,
}

impl Acct {
    pub fn start() -> Acct {
        Self::start_with(|_| {})
    }

    /// `extra` runs after [`account`] and before the source is added.
    pub fn start_with(extra: impl FnOnce(&FakeGithub)) -> Acct {
        Self::start_with_git(extra, None)
    }

    /// [`Acct::start_with`] with `git` as the program the daemon runs for a
    /// clone (a recording stand-in, to see what it is asked).
    pub fn start_with_git(extra: impl FnOnce(&FakeGithub), git: Option<&'static str>) -> Acct {
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        account(&fake.gh);
        extra(&fake.gh);
        let d = Daemon::start_tuned(
            &fake,
            MemStore::signed_in(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            Tuning {
                fixes: true,
                fix_clock: Some(fix_clock),
                git,
                ..Tuning::default()
            },
        );
        d.ok("source.add_github", json!({"name": SRC}));
        d.wait_active(SRC);
        // The first index and its graph refresh may still be pushing.
        d.connect()
            .drain_graph_changed(crate::remote_support::QUIET);
        let a = Acct {
            fake,
            clock,
            fix_clock,
            d,
        };
        a.sync();
        a
    }

    pub fn synced(&self) -> i64 {
        self.d.source_row(SRC).unwrap()["last_scanned_at"]
            .as_i64()
            .unwrap_or(0)
    }

    /// A poll cycle: the clock moves past the interval and this waits until
    /// a poll that got through is done and what follows it has had time to
    /// run (a waiting fix is due again: its backoff is under a minute).
    pub fn sync(&self) {
        let before = self.d.registry.remote_polls_done();
        self.fix_clock.advance(120);
        self.clock.advance(Duration::from_secs(61));
        self.d.wait_for("a poll cycle", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
    }

    pub fn unit(path: &str) -> String {
        format!("@{SRC}:{path}")
    }

    pub fn fetch(&self, path: &str) -> Value {
        self.d.rpc("unit.fetch", json!({"unit": Self::unit(path)}))
    }

    pub fn fetched_path(&self, path: &str) -> PathBuf {
        let r = self.fetch(path);
        assert!(r.get("error").is_none(), "{path}: {r}");
        PathBuf::from(r["result"]["path"].as_str().expect("a path"))
    }

    pub fn ensure(&self, path: &str, line: u64) -> Value {
        self.d.rpc(
            "block.ensure_id",
            json!({"unit": Self::unit(path), "line": line}),
        )
    }

    pub fn source_dir(&self) -> PathBuf {
        self.d.data_dir.join("remote").join(SRC)
    }

    /// The commits Tephra made to `repo`'s default branch for a rename.
    pub fn fix_commits(&self, repo: &str) -> Vec<FakeCommit> {
        self.fake
            .gh
            .commits(repo, "main")
            .into_iter()
            .filter(|c| c.message.starts_with("Tephra: update links"))
            .collect()
    }

    pub fn commits(&self, repo: &str) -> Vec<FakeCommit> {
        self.fake.gh.commits(repo, "main")
    }

    pub fn file(&self, repo: &str, path: &str) -> String {
        String::from_utf8(self.fake.gh.file(repo, "main", path).expect("file")).unwrap()
    }

    pub fn fixes(&self) -> Vec<Value> {
        self.d.ok("fix.list", json!({})).as_array().unwrap().clone()
    }

    pub fn pending(&self) -> Vec<tephra_cache::PendingFixRow> {
        Cache::open_read_only(&self.d.cache_path)
            .unwrap()
            .pending_fixes(Some(SRC), None)
            .unwrap()
    }

    /// Requests that moved something on GitHub (not GETs).
    pub fn writes(&self) -> Vec<String> {
        self.fake.non_get_requests()
    }

    pub fn writes_to(&self, repo: &str) -> usize {
        self.writes().iter().filter(|r| r.contains(repo)).count()
    }

    /// Every file under the source's cache directory.
    pub fn cached_files(&self) -> Vec<String> {
        let root = self.source_dir();
        let mut found = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    found.push(
                        p.strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        found.sort();
        found
    }

    pub fn assert_no_token(&self) {
        let shown = format!(
            "{}{}{:?}",
            self.d.rpc("source.list", json!({})),
            self.d.rpc("fix.list", json!({})),
            self.pending()
        );
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(!shown.contains("Bearer"), "{shown}");
    }
}
