//! The harness of the PR-14 tests (`remote_github_fix.rs`,
//! `remote_github_fix_fence.rs`): the in-process fake GitHub (PR-3), a daemon
//! wired like `main.rs` with the fix port, and a real git clone whose
//! `origin` is a local bare repository standing in for GitHub's git side.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use crate::remote_support::{Daemon, Fake, MemStore, Tuning, TOKEN};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

pub const REPO: &str = crate::remote_support::REPO;
pub const SRC: &str = "github-atlas";
pub const OLD: &str = "docs/setup.md";
pub const NEW: &str = "docs/install.md";
pub const README: &[u8] = b"# Atlas\r\n\r\nInstall: [[@github-atlas:docs/setup.md]]\r\n";
pub const OTHER: &[u8] = b"# Other\n\n> quoted [[@github-atlas:docs/setup.md]]\n\nSee [[@github-atlas:docs/setup.md|the setup]].";
pub const SETUP: &[u8] = b"setup\n";

pub fn message(old: &str, new: &str) -> String {
    format!("Tephra: update links after rename {old} \u{2192} {new}")
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_raw(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

pub fn git_raw(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(["-c", "user.name=Dan", "-c", "user.email=dan@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

pub fn write(dir: &Path, rel: &str, bytes: &[u8]) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

pub struct Rig {
    pub fake: Arc<Fake>,
    pub clock: Arc<FakeClock>,
    /// The fix engine's own clock: a retry's backoff is counted on it.
    pub fix_clock: &'static ManualClock,
    pub d: Daemon,
    pub store: Arc<MemStore>,
    pub origin: tempfile::TempDir,
    pub other: tempfile::TempDir,
    /// A local vault whose note links into the repo (when asked for).
    pub vault: Option<crate::fixtures::TempSource>,
    /// The data dir once a restart has taken it from the first daemon.
    pub dir: Option<tempfile::TempDir>,
}

pub fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

impl Rig {
    /// `github-atlas` with a README and a second file linking
    /// `docs/setup.md`, a clone of it, and the sync that makes it known.
    pub fn start() -> Rig {
        Self::start_with(|_| {})
    }

    pub fn start_with(build: impl FnOnce(&Fake)) -> Rig {
        Self::start_tuned(build, false, Tuning::default())
    }

    pub fn start_tuned(build: impl FnOnce(&Fake), with_vault: bool, tuning: Tuning) -> Rig {
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = if tuning.gated {
            Fake::start_gated(clock.clone())
        } else {
            Fake::start_with_clock(clock.clone())
        };
        fake.gh.add_repo(REPO, "main");
        fake.gh.put_files(
            REPO,
            "main",
            [
                ("README.md".to_string(), README),
                ("notes/other.md".to_string(), OTHER),
                (OLD.to_string(), SETUP),
            ],
        );
        build(&fake);
        let store = MemStore::signed_in();
        let d = Daemon::start_tuned(
            &fake,
            store.clone(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            Tuning {
                fixes: true,
                fix_clock: Some(fix_clock),
                ..tuning
            },
        );
        let vault = with_vault.then(|| {
            let v = crate::fixtures::empty_source();
            v.write(
                "note.md",
                "# Note\n\nThe setup: [[@github-atlas:docs/setup.md]]\n",
            );
            d.ok(
                "source.register",
                json!({"name": "vault", "root": v.root().to_string_lossy()}),
            );
            v
        });
        d.add_github(SRC, REPO);
        d.wait_active(SRC);
        let origin = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "--bare", "-b", "main", "."]);
        git(other.path(), &["init", "-b", "main", "."]);
        git(
            other.path(),
            &[
                "remote",
                "add",
                "origin",
                &origin.path().display().to_string(),
            ],
        );
        let rig = Rig {
            fake,
            clock,
            fix_clock,
            d,
            store,
            origin,
            other,
            vault,
            dir: None,
        };
        rig.mirror("first");
        let clone = rig.clone_dir();
        std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
        git(
            rig.d.data_dir.as_path(),
            &[
                "clone",
                "-b",
                "main",
                &rig.origin.path().display().to_string(),
                &clone.display().to_string(),
            ],
        );
        // The links are in the graph before anything is renamed.
        rig.d.ok_when(
            "graph.get_forward_links",
            json!({ "id": format!("@{SRC}:README.md") }),
            |r| r.as_array().is_some_and(|a| !a.is_empty()),
        );
        rig.sync();
        rig
    }

    pub fn clone_dir(&self) -> PathBuf {
        self.d.data_dir.join("remote").join(SRC).join("clone")
    }

    /// Dan's own git in the clone.
    pub fn dan(&self, args: &[&str]) -> String {
        git(&self.clone_dir(), args)
    }

    /// The git side of "GitHub" takes what the fake's branch holds now,
    /// as the commit `message`.
    pub fn mirror(&self, message: &str) {
        let now: std::collections::BTreeSet<String> =
            self.fake.gh.paths(REPO, "main").into_iter().collect();
        for rel in git(self.other.path(), &["ls-files"]).lines() {
            if !now.contains(rel) {
                let _ = std::fs::remove_file(self.other.path().join(rel));
            }
        }
        for rel in &now {
            let bytes = self.fake.gh.file(REPO, "main", rel).unwrap();
            write(self.other.path(), rel, &bytes);
        }
        git(self.other.path(), &["add", "-A"]);
        git(
            self.other.path(),
            &["commit", "--allow-empty", "-m", message],
        );
        git(self.other.path(), &["push", "origin", "main"]);
    }

    /// Dan pushes a rename: the fake and the bare repository both have it.
    pub fn dan_renames(&self, pairs: &[(&str, &str)]) {
        self.fake.gh.rename_files(REPO, "main", pairs);
        self.mirror("rename");
    }

    /// What Tephra committed to the fake last, mirrored to the git side.
    pub fn mirror_tephra_commit(&self) {
        let last = self.fake.gh.commits(REPO, "main").pop().unwrap();
        self.mirror(&last.message);
    }

    /// A sync cycle: the clock moves past the poll interval and this waits
    /// until the poller (and what follows it) is done.
    pub fn sync(&self) {
        let before = self.d.registry.remote_polls_done();
        // A waiting fix is due again (its backoff is under a minute).
        self.fix_clock.advance(120);
        self.clock.advance(Duration::from_secs(61));
        self.d.wait_for("a sync cycle", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
    }

    pub fn row(&self) -> Value {
        self.d.source_row(SRC).expect("the source is listed")
    }

    pub fn fixes(&self) -> Vec<Value> {
        self.d.ok("fix.list", json!({})).as_array().unwrap().clone()
    }

    /// The files of one fix log entry, as its detail records them.
    pub fn fix_files(&self, id: i64) -> Vec<tephrad::fixes::log::FileEntry> {
        let entry = Cache::open_read_only(&self.d.cache_path)
            .unwrap()
            .get_fix_log(id)
            .unwrap()
            .expect("the entry is in the log");
        tephrad::fixes::FixDetail::parse(entry.detail_json.as_deref()).files
    }

    pub fn commits(&self) -> Vec<tephra_remote::testing::FakeCommit> {
        self.fake.gh.commits(REPO, "main")
    }

    pub fn file(&self, path: &str) -> String {
        String::from_utf8(self.fake.gh.file(REPO, "main", path).unwrap()).unwrap()
    }

    /// Waits (bounded) for a fix entry that is no longer pending.
    pub fn wait_fix(&self, status: &str) -> Value {
        self.d.wait_for(&format!("a fix {status}"), || {
            self.fixes()
                .into_iter()
                .find(|e| e["status"] == json!(status))
        })
    }
}

impl Rig {
    /// The rows that wait, from the cache.
    pub fn pending(&self) -> Vec<tephra_cache::PendingFixRow> {
        Cache::open_read_only(&self.d.cache_path)
            .unwrap()
            .pending_fixes(Some(SRC), None)
            .unwrap()
    }

    /// Waits for a row that waits with a reason of its own (not the mark of
    /// a commit under way).
    pub fn wait_pending(&self) -> Vec<tephra_cache::PendingFixRow> {
        self.d.wait_for("a waiting fix", || {
            let rows = self.pending();
            (!rows.is_empty()
                && rows.iter().all(|r| {
                    r.reason
                        .as_deref()
                        .is_some_and(|w| w != tephrad::fixes::remote::IN_FLIGHT)
                }))
            .then_some(rows)
        })
    }

    /// Requests that moved something on GitHub, by route.
    pub fn writes(&self, route: &str) -> usize {
        self.fake
            .non_get_requests()
            .iter()
            .filter(|r| r.contains(route))
            .count()
    }

    pub fn status(&self) -> String {
        self.row()["status"].as_str().unwrap_or("").to_string()
    }

    /// Nothing anywhere an answer can carry a token.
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

impl Rig {
    /// The daemon stops and starts again on the same data dir, fake and
    /// clock (a kill, and the start after it).
    pub fn restart(self, tuning: Tuning) -> Rig {
        let Rig {
            fake,
            clock,
            fix_clock,
            d,
            store,
            origin,
            other,
            vault,
            dir,
        } = self;
        let dir = match dir {
            Some(dir) => {
                d.close();
                dir
            }
            None => d.close_keeping_data(),
        };
        let d = Daemon::start_tuned(
            &fake,
            store.clone(),
            Some(dir.path().to_path_buf()),
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            Tuning {
                fixes: true,
                fix_clock: Some(fix_clock),
                ..tuning
            },
        );
        d.wait_active(SRC);
        Rig {
            fake,
            clock,
            fix_clock,
            d,
            store,
            origin,
            other,
            vault,
            dir: Some(dir),
        }
    }
}
