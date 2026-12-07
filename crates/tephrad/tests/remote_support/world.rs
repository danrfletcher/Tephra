//! One daemon in front of BOTH fake servers (atlas-27 PR-17): the fake
//! GitHub with the `atlas` repository and the fake Drive with a `Notes`
//! folder, each behind a switch that takes the connection away, on one
//! fake clock. The reference tests (`remote_rpc_reference.rs`,
//! `remote_reference_no_secrets.rs`, `remote_fence_no_path.rs`) build their
//! worlds from it, so each test has its own data dir, its own daemon port
//! and its own fake-server ports: two runs never share anything.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tephra_remote::testing::{FakeDrive, LinkGate};
use tephra_remote::{AdapterOptions, FakeClock};

use super::{Daemon, Fake, MemStore, Tuning, QUIET};

/// The names the reference uses for its two sources.
pub const GITHUB_SOURCE: &str = "github-atlas";
pub const DRIVE_SOURCE: &str = "gdrive";

/// How the reference writes the daemon's data dir.
pub const DATA_DIR_IN_DOCS: &str = "/data/tephra";

/// The Drive folder the reference adds, by path from My Drive.
pub const DRIVE_FOLDER: &str = "Notes";

pub struct World {
    pub fake: Arc<Fake>,
    pub drive: FakeDrive,
    pub clock: Arc<FakeClock>,
    pub d: Daemon,
    pub store: Arc<MemStore>,
    /// The switch in front of the fake Drive.
    drive_gate: LinkGate,
    // The fake Drive's server runs on this runtime.
    rt: tokio::runtime::Runtime,
}

/// What Drive holds: the folder `Notes` with `Plan.md` (id `p1`),
/// `Roadmap.md` (`r1`, linked from the Google Doc `Meeting`, `d1`), the
/// Google Sheet `Budget` (`s1`) and `logo.png` (`l1`).
pub fn notes_folder(drive: &FakeDrive) {
    drive.add_folder("fld", DRIVE_FOLDER, None);
    drive.add_file(
        "p1",
        "Plan.md",
        "text/markdown",
        Some("fld"),
        b"# Plan\n\nSee [[Roadmap]].\n",
    );
    drive.add_file(
        "r1",
        "Roadmap.md",
        "text/markdown",
        Some("fld"),
        b"# Roadmap\n",
    );
    drive.add_doc(
        "d1",
        "Meeting",
        Some("fld"),
        "# Meeting\n\nAgenda in [[Roadmap]].\n",
    );
    drive.add_native(
        "s1",
        "Budget",
        "application/vnd.google-apps.spreadsheet",
        Some("fld"),
    );
    drive.add_file(
        "l1",
        "logo.png",
        "image/png",
        Some("fld"),
        &[0x89, b'P', b'N', b'G'],
    );
}

impl World {
    /// Both fakes filled, a signed-in daemon, no source added yet.
    pub fn start() -> World {
        Self::start_tuned(Tuning::default())
    }

    pub fn start_tuned(tuning: Tuning) -> World {
        Self::start_with(MemStore::signed_in(), tuning)
    }

    pub fn start_with(store: Arc<MemStore>, tuning: Tuning) -> World {
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let drive = rt.block_on(FakeDrive::start_with_clock(clock.clone()));
        notes_folder(&drive);
        let host = drive.base_url().trim_end_matches("/drive/v3").to_string();
        let drive_gate = rt.block_on(LinkGate::in_front_of(&host));
        let drive_url = format!("{}/drive/v3", drive_gate.base_url());
        let fake = Fake::start_gated(clock.clone());
        fake.atlas();
        let d = Daemon::start_tuned(
            &fake,
            store.clone(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            Some(&drive_url),
            tuning,
        );
        World {
            fake,
            drive,
            clock,
            d,
            store,
            drive_gate,
            rt,
        }
    }

    /// `source.add_github` and `source.add_drive` with the reference's
    /// names, and both first indexes done.
    pub fn add_both(&self) {
        self.d.ok(
            "source.add_github",
            json!({"name": GITHUB_SOURCE, "repo": super::REPO}),
        );
        self.d.ok(
            "source.add_drive",
            json!({"name": DRIVE_SOURCE, "folder": DRIVE_FOLDER}),
        );
        self.d.wait_active(GITHUB_SOURCE);
        self.d.wait_active(DRIVE_SOURCE);
        self.d.connect().drain_graph_changed(QUIET);
    }

    /// The connection to GitHub goes away / is back.
    pub fn github_down(&self) {
        self.fake.network_down();
    }

    pub fn github_up(&self) {
        self.fake.network_up();
    }

    /// The connection to Drive goes away / is back.
    pub fn drive_down(&self) {
        self.drive_gate.down();
    }

    pub fn drive_up(&self) {
        self.rt.block_on(self.drive_gate.up());
    }

    /// Moves the fake clock one poll interval and waits until a poll of
    /// every source has finished.
    pub fn poll(&self) {
        let before = self.d.registry.remote_polls_done();
        self.clock.advance(super::INTERVAL + Duration::from_secs(1));
        self.d.wait_for("a poll", || {
            (self.d.registry.remote_polls_done() > before).then_some(())
        });
    }

    /// Stops the daemon (its data dir goes with it) and the fake servers.
    pub fn close(self) {
        let World { d, .. } = self;
        d.close();
    }

    /// One `POST /rpc` call: the request as the reference writes it, and the
    /// answer as the reference writes it (`{"result": ..}` or
    /// `{"error": ..}`, with this daemon's data dir written `/data/tephra`).
    pub fn call(&self, method: &str, params: Value) -> (Value, Value) {
        let reply = self.d.rpc(method, params.clone());
        let answer = match reply.get("error") {
            Some(e) => json!({ "error": e }),
            None => json!({ "result": reply["result"] }),
        };
        (
            json!({ "method": method, "params": params }),
            self.normalise(answer),
        )
    }

    /// The data dir is a different temporary directory in every run; the
    /// reference writes it `/data/tephra`.
    pub fn normalise(&self, v: Value) -> Value {
        let dir = self.d.data_dir.display().to_string();
        match v {
            Value::String(s) => Value::String(s.replace(&dir, DATA_DIR_IN_DOCS)),
            Value::Array(a) => Value::Array(a.into_iter().map(|x| self.normalise(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.into_iter().map(|(k, x)| (k, self.normalise(x))).collect())
            }
            other => other,
        }
    }

    /// Waits until `path` of `source` is in `state`; returns its entry.
    pub fn wait_state(&self, source: &str, path: &str, state: &str) -> Value {
        let id = format!("@{source}:{path}");
        self.d.wait_for(&format!("{id} to be {state}"), || {
            self.d
                .entries(source)
                .into_iter()
                .find(|e| e["id"] == json!(id) && e["state"] == json!(state))
        })
    }

    /// Waits until the source row says `status`.
    pub fn wait_status(&self, name: &str, status: &str) -> Value {
        self.d.wait_for(&format!("{name} to be {status}"), || {
            self.d
                .source_row(name)
                .filter(|r| r["status"] == json!(status))
        })
    }

    pub fn row(&self, name: &str) -> Value {
        self.d.source_row(name).unwrap_or_else(|| panic!("{name}"))
    }

    /// The `unit.list` entry of a unit id.
    pub fn entry(&self, source: &str, id: &str) -> Value {
        self.d
            .entries(source)
            .into_iter()
            .find(|e| e["id"] == json!(id))
            .unwrap_or_else(|| panic!("{id} is listed"))
    }

    /// Where a Drive file is cached.
    pub fn drive_root(&self) -> PathBuf {
        self.d.data_dir.join("remote").join(DRIVE_SOURCE)
    }

    /// Where a GitHub file is cached.
    pub fn clone_root(&self) -> PathBuf {
        self.d
            .data_dir
            .join("remote")
            .join(GITHUB_SOURCE)
            .join("clone")
    }
}
