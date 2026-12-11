//! The harness of the PR-16 tests (`docs_link_fix.rs`, `docs_refusals.rs`,
//! `docs_block_id.rs`): a daemon over the fake Drive (PR-3) with a native
//! Google Doc, "Project Notes", that has structure, and a text file,
//! `Plan.md`, that gets renamed. The fix engine runs on its own manual
//! clock (E15): a retry is made due by moving it, not by waiting.
#![allow(dead_code)]

use crate::remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};
use tephra_remote::testing::{FakeDoc, FakeDrive};
use tephrad::fixes::ManualClock;

pub const DOC: &str = "g1";
pub const DOC_PATH: &str = "Project Notes.md";

/// A rig: the daemon, and the clock the fix engine counts on.
pub struct Rig {
    pub dd: DriveDaemon,
    pub fix_clock: &'static ManualClock,
    /// The vault of the local source `notes`, when the rig has one.
    pub notes: Option<tempfile::TempDir>,
}

pub fn start(doc: FakeDoc) -> Rig {
    start_with(doc, |_| {})
}

pub fn start_with(doc: FakeDoc, extra: impl FnOnce(&FakeDrive)) -> Rig {
    start_inner(doc, &[], extra)
}

/// [`start`] with a local source `notes` that holds `files` (relative path,
/// text), registered before the Drive source is added, so the Doc's links
/// into it resolve.
pub fn start_with_notes(doc: FakeDoc, files: &[(&str, &str)]) -> Rig {
    start_inner(doc, files, |_| {})
}

fn start_inner(doc: FakeDoc, notes: &[(&str, &str)], extra: impl FnOnce(&FakeDrive)) -> Rig {
    let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
    let dd = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            fix_clock: Some(fix_clock),
            ..Tuning::default()
        },
        None,
        |f| {
            f.add_folder("fld", "Atlas", None);
            f.add_file(
                "p1",
                "Plan.md",
                "text/markdown",
                Some("fld"),
                b"# Plan\n\nSteps.\n",
            );
            f.add_google_doc(DOC, "Project Notes", Some("fld"), doc);
            extra(f);
        },
    );
    let notes = (!notes.is_empty()).then(|| {
        let dir = tempfile::tempdir().expect("a vault");
        for (rel, text) in notes {
            std::fs::write(dir.path().join(rel), text).expect("a note");
        }
        dd.d.registry
            .register_and_wait("notes", dir.path())
            .expect("the local source `notes`");
        dir
    });
    dd.add_active("gdrive", "fld");
    Rig {
        dd,
        fix_clock,
        notes,
    }
}

impl Rig {
    /// Dan renames `Plan.md` in Drive; the poll that sees it is done.
    pub fn rename_plan(&self) {
        self.dd.drive.rename_file("p1", "Roadmap.md");
        self.dd.poll_applied();
    }

    /// The vault's root as the registry stores it.
    pub fn notes_root(&self) -> std::path::PathBuf {
        self.notes
            .as_ref()
            .expect("a rig with a vault")
            .path()
            .canonicalize()
            .expect("the vault's root")
    }

    /// Dan renames a note of the vault on disk, the registry's index is
    /// brought up to date, and the app's `link.rename_event` RPC reports it
    /// (as `fix_world`'s `mv_and_rescan` and `event` do). Returns the reply.
    pub fn rename_note(&self, old: &str, new: &str) -> Value {
        let root = self.notes_root();
        std::fs::rename(root.join(old), root.join(new)).expect("rename on disk");
        self.dd.d.registry.rescan("notes").expect("rescan");
        self.dd.d.rpc(
            "link.rename_event",
            json!({
                "old_path": root.join(old).display().to_string(),
                "new_path": root.join(new).display().to_string(),
            }),
        )
    }

    /// A sync cycle: the fix engine's clock moves past any backoff, then a
    /// poll is made.
    pub fn sync(&self) {
        self.fix_clock.advance(3_600);
        self.dd.poll();
    }

    pub fn fixes(&self) -> Vec<Value> {
        self.dd
            .d
            .ok("fix.list", json!({}))
            .as_array()
            .unwrap()
            .clone()
    }

    /// Waits (bounded) for a fix entry in `status`.
    pub fn wait_fix(&self, status: &str) -> Value {
        self.dd.d.wait_for(&format!("a fix that is {status}"), || {
            self.fixes()
                .into_iter()
                .find(|f| f["status"] == json!(status))
        })
    }

    /// The files of one fix log entry, as its detail records them.
    pub fn fix_files(&self, id: i64) -> Vec<tephrad::fixes::log::FileEntry> {
        let entry = tephra_cache::Cache::open_read_only(&self.dd.d.cache_path)
            .unwrap()
            .get_fix_log(id)
            .unwrap()
            .expect("the entry is in the log");
        tephrad::fixes::FixDetail::parse(entry.detail_json.as_deref()).files
    }

    /// Every write that was made to Drive or Docs, as `METHOD path`.
    pub fn writes(&self) -> Vec<String> {
        self.dd.writes()
    }

    /// The kinds of the requests the Doc took, in order.
    pub fn request_kinds(&self) -> Vec<String> {
        self.dd
            .drive
            .doc_requests()
            .iter()
            .map(|(_, r)| r.as_object().unwrap().keys().next().unwrap().clone())
            .collect()
    }

    pub fn doc(&self) -> FakeDoc {
        self.dd.drive.doc(DOC)
    }
}

impl Rig {
    /// The rows that wait, from the cache.
    pub fn pending(&self) -> Vec<tephra_cache::PendingFixRow> {
        tephra_cache::Cache::open_read_only(&self.dd.d.cache_path)
            .unwrap()
            .pending_fixes(Some("gdrive"), None)
            .unwrap()
    }

    /// Waits (bounded) for a row that waits with a reason, and returns it.
    pub fn wait_pending(&self) -> tephra_cache::PendingFixRow {
        self.dd.d.wait_for("a waiting fix", || {
            self.pending()
                .into_iter()
                .find(|r| r.reason.as_deref().is_some_and(|w| !w.is_empty()))
        })
    }
}
