//! The samples of the "Remote sources" reference in `docs/ARCHITECTURE.md`
//! (atlas-27 PR-17), each one produced by driving a real daemon against the
//! fake GitHub and Drive servers. Nothing here is written by hand: the
//! reference tests compare the doc's blocks with what these scenarios
//! capture, and `TEPHRA_WRITE_REFERENCE=<dir>` writes the captures out so a
//! doc block is pasted from a run, never typed.
//!
//! A scenario builds its own [`World`] (its own data dir, its own daemon
//! port, its own fake-server ports) and returns the samples it captured with
//! the world still running, so a caller can look at the data dir, the cache
//! and the logs of the run that made them.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use tephra_cache::{Cache, LocalCloneRow, NewRemoteItem, NewRemoteSource, SourceStatus};
use tephra_remote::testing::GithubLimit;

use super::world::{World, DRIVE_FOLDER, DRIVE_SOURCE, GITHUB_SOURCE};
use super::{exec_sql, save, seed_queued_upload, MemStore, Tuning, QUIET, REPO, WAIT};

/// One block of the reference: `name` is the block's `"sample"` key, `body`
/// its other keys (`request` and `response`, `entry`, `row` or
/// `notification`).
pub struct Sample {
    pub name: String,
    pub body: Value,
    /// Keys whose value is compared by type, besides [`VOLATILE`].
    pub volatile: &'static [&'static str],
}

/// What a run changes whatever the test does: times, and what git sizes a
/// clone's `.git` at. They are compared by type; every other key and string
/// is compared exactly.
pub const VOLATILE: &[&str] = &[
    "last_scanned_at",
    "last_sync",
    "mtime",
    "commit",
    "git_bytes",
];

pub struct Run {
    pub samples: Vec<Sample>,
    pub world: World,
}

pub struct Scenario {
    pub name: &'static str,
    pub run: fn() -> Run,
}

/// Every scenario of the reference, in the order the reference tells them.
pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "the calls",
            run: the_calls,
        },
        Scenario {
            name: "refusals at add",
            run: refusals_at_add,
        },
        Scenario {
            name: "whole sources",
            run: whole_sources,
        },
        Scenario {
            name: "skipped repo",
            run: skipped_repo,
        },
        Scenario {
            name: "adopted",
            run: adopted,
        },
        Scenario {
            name: "adopted drive",
            run: adopted_drive,
        },
        Scenario {
            name: "covered add",
            run: covered_add,
        },
        Scenario {
            name: "promoted folder",
            run: promoted_folder,
        },
        Scenario {
            name: "unpromoted",
            run: unpromoted,
        },
        Scenario {
            name: "signed out",
            run: signed_out,
        },
        Scenario {
            name: "rate limited at add",
            run: rate_limited_at_add,
        },
        Scenario {
            name: "offline at add",
            run: offline_at_add,
        },
        Scenario {
            name: "status indexing",
            run: status_indexing,
        },
        Scenario {
            name: "status syncing",
            run: status_syncing,
        },
        Scenario {
            name: "status offline",
            run: status_offline,
        },
        Scenario {
            name: "status auth_required",
            run: status_auth_required,
        },
        Scenario {
            name: "state pending_upload",
            run: state_pending_upload,
        },
        Scenario {
            name: "state needs_attention",
            run: state_needs_attention,
        },
        Scenario {
            name: "state downloading",
            run: state_downloading,
        },
        Scenario {
            name: "state not_pushed",
            run: state_not_pushed,
        },
        Scenario {
            name: "state missing",
            run: state_missing,
        },
    ]
}

// ---- building samples ---------------------------------------------------------

fn call(name: &str, (request, response): (Value, Value)) -> Sample {
    Sample {
        name: name.to_string(),
        body: json!({ "request": request, "response": response }),
        volatile: &[],
    }
}

fn call_volatile(name: &str, answer: (Value, Value), volatile: &'static [&'static str]) -> Sample {
    Sample {
        volatile,
        ..call(name, answer)
    }
}

fn entry(w: &World, name: &str, source: &str, id: &str) -> Sample {
    let request = json!({
        "method": "unit.list",
        "params": { "source": source, "folder": "", "recursive": true }
    });
    let found = w.entry(source, id);
    Sample {
        name: name.to_string(),
        body: json!({ "request": request, "entry": w.normalise(found) }),
        volatile: &[],
    }
}

fn row(w: &World, name: &str, source: &str) -> Sample {
    row_volatile(w, name, source, &[])
}

fn row_volatile(w: &World, name: &str, source: &str, volatile: &'static [&'static str]) -> Sample {
    Sample {
        name: name.to_string(),
        body: json!({
            "request": { "method": "source.list", "params": {} },
            "row": w.normalise(w.row(source)),
        }),
        volatile,
    }
}

fn notification(name: &str, params: Value) -> Sample {
    Sample {
        name: name.to_string(),
        body: json!({ "notification": { "method": "graph:changed", "params": params } }),
        volatile: &[],
    }
}

/// The index's progress while a source is being read is whatever a fast or a
/// slow run has got to.
const WHILE_INDEXING: &[&str] = &["status", "index_done"];

// ---- the calls ----------------------------------------------------------------

fn the_calls() -> Run {
    let w = World::start();
    let mut out = Vec::new();

    out.push(call_volatile(
        "source.add_github",
        w.call(
            "source.add_github",
            json!({ "name": GITHUB_SOURCE, "repo": REPO }),
        ),
        WHILE_INDEXING,
    ));
    out.push(call_volatile(
        "source.add_drive",
        w.call(
            "source.add_drive",
            json!({ "name": DRIVE_SOURCE, "folder": DRIVE_FOLDER }),
        ),
        WHILE_INDEXING,
    ));
    w.d.wait_active(GITHUB_SOURCE);
    w.d.wait_active(DRIVE_SOURCE);
    w.d.connect().drain_graph_changed(QUIET);

    out.push(row(&w, "source.list row: github, active", GITHUB_SOURCE));
    out.push(row(&w, "source.list row: drive, active", DRIVE_SOURCE));
    out.push(call(
        "unit.list",
        w.call(
            "unit.list",
            json!({ "source": GITHUB_SOURCE, "folder": "docs" }),
        ),
    ));
    out.push(entry(
        &w,
        "unit.list entry: remote",
        GITHUB_SOURCE,
        "@github-atlas:README.md",
    ));

    // A file nobody has asked for is not on disk, whatever the listing says.
    let on_disk = super::files_under(&w.d.data_dir.join("remote"));
    assert!(on_disk.is_empty(), "no file before a fetch: {on_disk:?}");

    out.push(call(
        "unit.fetch",
        w.call("unit.fetch", json!({ "unit": "@github-atlas:README.md" })),
    ));
    out.push(entry(
        &w,
        "unit.list entry: cached",
        GITHUB_SOURCE,
        "@github-atlas:README.md",
    ));
    out.push(call(
        "unit.fetch refused: not_fetchable, Google Sheet",
        w.call("unit.fetch", json!({ "unit": "@gdrive:Budget" })),
    ));
    out.push(call(
        "unit.fetch refused: not_fetchable, Google Doc",
        w.call("unit.fetch", json!({ "unit": "@gdrive:Meeting.md" })),
    ));
    out.push(call(
        "unit.fetch refused: unknown_unit",
        w.call("unit.fetch", json!({ "unit": "@github-atlas:nothing.md" })),
    ));

    out.push(call(
        "unit.pin",
        w.call("unit.pin", json!({ "unit": "@github-atlas:docs/" })),
    ));
    w.wait_state(GITHUB_SOURCE, "docs/Guide.md", "pinned");
    out.push(entry(
        &w,
        "unit.list entry: pinned",
        GITHUB_SOURCE,
        "@github-atlas:docs/Guide.md",
    ));
    out.push(call(
        "unit.unpin",
        w.call("unit.unpin", json!({ "unit": "@github-atlas:docs/" })),
    ));

    out.push(call("cache.status", w.call("cache.status", json!({}))));
    out.push(call(
        "cache.set_limit",
        w.call("cache.set_limit", json!({ "limit": "5 GB" })),
    ));
    out.push(call(
        "cache.set_limit refused: bad_limit",
        w.call("cache.set_limit", json!({ "limit": "abc" })),
    ));
    out.push(call(
        "source.set_cache",
        w.call(
            "source.set_cache",
            json!({ "name": DRIVE_SOURCE, "cache": false }),
        ),
    ));

    // A write the remote does not allow is refused before any request.
    out.push(call(
        "block.ensure_id refused: Google Sheet",
        w.call(
            "block.ensure_id",
            json!({ "unit": "@gdrive:Budget", "line": 1 }),
        ),
    ));

    // One remote change, one `graph:changed`.
    let mut client = w.d.connect();
    w.drive.add_file(
        "n1",
        "Ideas.md",
        "text/markdown",
        Some("fld"),
        b"# Ideas\n\nSee [[Plan]].\n",
    );
    w.poll();
    let pushed = client
        .next_graph_changed(WAIT)
        .expect("a graph:changed after a remote change");
    assert_eq!(
        client.drain_graph_changed(QUIET),
        0,
        "one remote change sends one graph:changed"
    );
    out.push(notification("graph:changed: a remote change", pushed));

    // Removing a source is one push too.
    let mut client = w.d.connect();
    out.push(call(
        "source.unregister",
        w.call("source.unregister", json!({ "name": DRIVE_SOURCE })),
    ));
    let removed = loop {
        let push = client
            .next_graph_changed(WAIT)
            .expect("a graph:changed after a removal");
        if push.get("sources_changed").is_some() {
            break push;
        }
    };
    out.push(notification("graph:changed: a source removed", removed));

    Run {
        samples: out,
        world: w,
    }
}

// ---- refusals at add ----------------------------------------------------------

fn refusals_at_add() -> Run {
    let w = World::start();
    let mut out = Vec::new();
    out.push(call(
        "source.add_github refused: not_found",
        w.call(
            "source.add_github",
            json!({ "name": "missing", "repo": "danrfletcher/missing" }),
        ),
    ));
    out.push(call(
        "source.add_github refused: pick_one_repo",
        w.call(
            "source.add_github",
            json!({ "name": "everything", "repo": "danrfletcher" }),
        ),
    ));
    out.push(call(
        "source.add_github refused: invalid_name",
        w.call(
            "source.add_github",
            json!({ "name": "notes/work", "repo": REPO }),
        ),
    ));
    w.d.ok(
        "source.add_github",
        json!({ "name": GITHUB_SOURCE, "repo": REPO }),
    );
    out.push(call(
        "source.add_github refused: name_taken",
        w.call(
            "source.add_github",
            json!({ "name": "GitHub-Atlas", "repo": REPO }),
        ),
    ));
    out.push(call(
        "source.add_drive refused: not_found",
        w.call(
            "source.add_drive",
            json!({ "name": "nothing", "folder": "No Such Folder" }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

/// The call shapes of a whole-account source (tephra-3 PR-2 and PR-3): the
/// whole-account GitHub add and the `already_covered` refusal of a second
/// one, the whole-Drive add (tephra-3 PR-7) and the refusal of the root as a
/// folder, the two shape refusals, and the `source.list` row of a whole
/// GitHub account and of a whole Drive. The GitHub row is seeded the way a
/// later change will write it (the Drive one is made by the call above).
fn whole_sources() -> Run {
    let w = World::start();
    let mut out = Vec::new();
    out.push(call(
        "source.add_github: whole account",
        w.call("source.add_github", json!({ "name": "account" })),
    ));
    out.push(call(
        "source.add_github refused: already_covered",
        w.call(
            "source.add_github",
            json!({ "name": "everything", "include_forks": false }),
        ),
    ));
    out.push(call(
        "source.add_github refused: branch without repo",
        w.call(
            "source.add_github",
            json!({ "name": "everything", "branch": "main" }),
        ),
    ));
    out.push(call_volatile(
        "source.add_drive: whole Drive",
        w.call(
            "source.add_drive",
            json!({ "name": "all-drive", "include_shared_with_me": false }),
        ),
        WHILE_INDEXING,
    ));
    out.push(call(
        "source.add_drive refused: whole root as a folder",
        w.call(
            "source.add_drive",
            json!({ "name": "root-drive", "folder": "root" }),
        ),
    ));
    out.push(call(
        "source.add_drive refused: switch with folder",
        w.call(
            "source.add_drive",
            json!({ "name": "all-drive", "folder": DRIVE_FOLDER, "include_shared_drives": false }),
        ),
    ));
    seed_whole(
        &w,
        ("everything", "github", "@account"),
        &[],
        "INSERT INTO remote_source_options (source, account, include_orgs, include_forks) \
         VALUES ('everything', 'danrfletcher', 0, 0); \
         INSERT INTO remote_account_repos (source, owner, repo) VALUES \
         ('everything', 'danrfletcher', 'atlas'), ('everything', 'danrfletcher', 'tephra'), \
         ('everything', 'danrfletcher', 'notes');",
    );
    out.push(row(
        &w,
        "source.list row: github, whole account",
        "everything",
    ));
    // The Drive source is still being read when the add returns, so the row
    // is read mid-index or after it: the progress is compared by type.
    out.push(row_volatile(
        &w,
        "source.list row: drive, whole Drive",
        "all-drive",
        WHILE_INDEXING,
    ));
    Run {
        samples: out,
        world: w,
    }
}

/// The row of a whole GitHub account that leaves a repo out for a local
/// clone. The local source and its clone are seeded at a fixed path that does
/// not exist, so the sample reads the same in every run and shows
/// `offline: true`.
fn skipped_repo() -> Run {
    let w = World::start();
    seed_whole(
        &w,
        ("gh", "github", "@account"),
        &[],
        "INSERT INTO remote_source_options (source, account, include_orgs, include_forks) \
         VALUES ('gh', 'danrfletcher', 1, 1); \
         INSERT INTO remote_account_repos (source, owner, repo) VALUES \
         ('gh', 'danrfletcher', 'atlas'), ('gh', 'danrfletcher', 'tephra');",
    );
    let cache = Cache::open(&w.d.cache_path).expect("open the cache");
    cache
        .register_source("dev", "/data/dev", SourceStatus::Active)
        .expect("a local source");
    cache
        .insert_local_clone(&LocalCloneRow {
            source: "dev".to_string(),
            rel_path: "atlas".to_string(),
            owner: "danrfletcher".to_string(),
            repo: "atlas".to_string(),
            is_worktree: false,
        })
        .expect("a clone");
    drop(cache);
    let out = vec![row(&w, "source.list row: github, skipped repo", "gh")];
    Run {
        samples: out,
        world: w,
    }
}

/// A folder of a repo of the whole-account source becomes a source of its own
/// (PR-10): the reply of `source.promote`, and the refusal of a folder that is
/// not one.
/// A whole-account add takes in the single source inside its scope (PR-12):
/// the reply lists it under `adopted`, and nothing was moved or rewritten.
fn adopted() -> Run {
    let w = World::start_tuned(Tuning {
        fixes: true,
        ..Tuning::default()
    });
    w.d.ok(
        "source.add_github",
        json!({ "name": "atlas-one", "repo": "danrfletcher/atlas" }),
    );
    w.d.wait_active("atlas-one");
    let mut out = Vec::new();
    out.push(call_volatile(
        "source.add_github: whole account adopting a single source",
        w.call("source.add_github", json!({ "name": "account" })),
        WHILE_INDEXING,
    ));
    out.push(call(
        "source.add_github refused: already_covered, a second whole account",
        w.call(
            "source.add_github",
            json!({ "name": "again", "include_orgs": false }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

/// A whole-Drive add takes in the single-folder source inside its scope
/// (PR-12): the reply lists it under `adopted`, by folder id, and a second
/// whole Drive for the same Google account is refused as `already_covered`.
fn adopted_drive() -> Run {
    let w = World::start_tuned(Tuning {
        fixes: true,
        ..Tuning::default()
    });
    w.d.ok(
        "source.add_drive",
        json!({ "name": "notes-one", "folder": DRIVE_FOLDER }),
    );
    w.d.wait_active("notes-one");
    let mut out = Vec::new();
    out.push(call_volatile(
        "source.add_drive: whole Drive adopting a single folder",
        w.call("source.add_drive", json!({ "name": "all-drive" })),
        WHILE_INDEXING,
    ));
    out.push(call(
        "source.add_drive refused: already_covered, a second whole Drive",
        w.call(
            "source.add_drive",
            json!({ "name": "again", "include_shared_with_me": false }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

/// A repo the whole-account source already covers is promoted out of it
/// under the name given (PR-12): the reply of the add carries `promoted`.
fn covered_add() -> Run {
    let w = World::start_tuned(Tuning {
        fixes: true,
        ..Tuning::default()
    });
    w.d.ok("source.add_github", json!({ "name": "account" }));
    w.d.wait_active("account");
    let mut out = Vec::new();
    out.push(call(
        "source.add_github: a covered repo is promoted",
        w.call(
            "source.add_github",
            json!({ "name": "atlas-one", "repo": "danrfletcher/atlas" }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

fn promoted_folder() -> Run {
    let w = World::start_tuned(Tuning {
        fixes: true,
        ..Tuning::default()
    });
    w.d.ok("source.add_github", json!({ "name": "account" }));
    w.d.wait_active("account");
    let mut out = Vec::new();
    out.push(call(
        "source.promote refused: not_found, a folder that is not in the repo",
        w.call(
            "source.promote",
            json!({ "name": "atlas-docs", "source": "account", "folder": "danrfletcher/atlas/doc" }),
        ),
    ));
    out.push(call(
        "source.promote: a folder of a repo",
        w.call(
            "source.promote",
            json!({ "name": "atlas-docs", "source": "account", "folder": "danrfletcher/atlas/docs" }),
        ),
    ));
    // The child has no clone slot: its row has no `git_bytes`.
    out.push(row(&w, "source.list row: a folder of a repo", "atlas-docs"));
    Run {
        samples: out,
        world: w,
    }
}

/// A folder or a whole repo that was promoted goes back into the account
/// source (PR-11): the reply of `source.unpromote` for a folder, for a repo
/// whose clone is kept, and the refusals that change nothing.
fn unpromoted() -> Run {
    let w = World::start_tuned(Tuning {
        fixes: true,
        ..Tuning::default()
    });
    w.d.ok("source.add_github", json!({ "name": "account" }));
    w.d.wait_active("account");
    let mut out = Vec::new();

    // A folder of a repo has no clone to keep.
    w.d.ok(
        "source.promote",
        json!({ "name": "atlas-docs", "source": "account", "folder": "danrfletcher/atlas/docs" }),
    );
    out.push(call(
        "source.unpromote: a folder of a repo",
        w.call("source.unpromote", json!({ "name": "atlas-docs" })),
    ));

    // A whole repo does: its clone is moved, not copied.
    w.d.ok(
        "source.promote",
        json!({ "name": "atlas-src", "source": "account", "folder": "danrfletcher/atlas" }),
    );
    let clone = w.d.data_dir.join("remote").join("atlas-src").join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    git(&clone, &["init", "-b", "main", "."]);
    write(&clone, "README.md", b"# atlas\n");
    git(&clone, &["add", "README.md"]);
    git(&clone, &["commit", "-m", "first"]);
    // Edits waiting to be written to GitHub: nothing moves.
    seed_queued_upload(&w.d.cache_path, "atlas-src", "README.md");
    out.push(call(
        "source.unpromote refused: queued_uploads",
        w.call("source.unpromote", json!({ "name": "atlas-src" })),
    ));
    exec_sql(&w.d.cache_path, "DELETE FROM upload_queue;");

    // The other refusals, each with the clone and the child where they were
    // (the reply of each is the reference's, and nothing moved).
    exec_sql(
        &w.d.cache_path,
        "UPDATE remote_sources SET status = 'offline' WHERE name = 'account';",
    );
    out.push(call(
        "source.unpromote refused: source_offline",
        w.call("source.unpromote", json!({ "name": "atlas-src" })),
    ));
    exec_sql(
        &w.d.cache_path,
        "UPDATE remote_sources SET status = 'indexing' WHERE name = 'account';",
    );
    out.push(call(
        "source.unpromote refused: parent_indexing",
        w.call("source.unpromote", json!({ "name": "atlas-src" })),
    ));
    exec_sql(
        &w.d.cache_path,
        "UPDATE remote_sources SET status = 'active' WHERE name = 'account';",
    );
    // A source promoted out of the child (nothing but a whole-account source
    // can be promoted out of today, so the row is seeded).
    exec_sql(
        &w.d.cache_path,
        "INSERT INTO remote_sources (name, kind, target, status, created_at) \
         VALUES ('atlas-guide', 'github', 'danrfletcher/atlas/docs', 'active', 1700000000); \
         INSERT INTO remote_promoted_roots (source, parent_source, prefix) \
         VALUES ('atlas-guide', 'atlas-src', 'docs');",
    );
    out.push(call(
        "source.unpromote refused: has_promoted_children",
        w.call("source.unpromote", json!({ "name": "atlas-src" })),
    ));
    exec_sql(
        &w.d.cache_path,
        "DELETE FROM remote_promoted_roots WHERE source = 'atlas-guide'; \
         DELETE FROM remote_sources WHERE name = 'atlas-guide';",
    );
    out.push(call(
        "source.unpromote: a repo with a clone",
        w.call("source.unpromote", json!({ "name": "atlas-src" })),
    ));
    out.push(call(
        "source.unpromote refused: not_promoted",
        w.call("source.unpromote", json!({ "name": "account" })),
    ));
    Run {
        samples: out,
        world: w,
    }
}

/// A whole-account source as the listing of a later change will store it:
/// its `remote_sources` row (with `items` as its files) and `sql` for its
/// options and the repos it saw.
fn seed_whole(w: &World, (name, kind, target): (&str, &str, &str), items: &[&str], sql: &str) {
    let items: Vec<NewRemoteItem<'_>> = items
        .iter()
        .map(|path| NewRemoteItem {
            path,
            kind: "prose",
            sha: "",
            size: Some(1),
            file_id: Some(path),
            revision: Some("1"),
        })
        .collect();
    let cache = Cache::open(&w.d.cache_path).expect("open the cache");
    cache
        .add_remote_source(
            &NewRemoteSource {
                name,
                kind,
                target,
                branch: None,
                cursor: "",
                now: 1_700_000_000,
            },
            &items,
            1 << 20,
        )
        .expect("a whole source");
    cache
        .set_remote_index_complete(name, true, 1_700_000_000)
        .expect("index complete");
    drop(cache);
    exec_sql(
        &w.d.cache_path,
        &format!("UPDATE remote_sources SET status = 'active' WHERE name = '{name}'; {sql}"),
    );
}

fn signed_out() -> Run {
    let w = World::start_with(MemStore::signed_out(), Tuning::default());
    let mut out = Vec::new();
    out.push(call(
        "source.add_github refused: auth_required",
        w.call(
            "source.add_github",
            json!({ "name": GITHUB_SOURCE, "repo": REPO }),
        ),
    ));
    out.push(call(
        "source.add_drive refused: auth_required",
        w.call(
            "source.add_drive",
            json!({ "name": DRIVE_SOURCE, "folder": DRIVE_FOLDER }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

fn rate_limited_at_add() -> Run {
    let w = World::start();
    w.fake
        .gh
        .rate_limit_for(Duration::from_secs(300), GithubLimit::RetryAfter403);
    let out = vec![call(
        "source.add_github refused: rate_limited",
        w.call(
            "source.add_github",
            json!({ "name": GITHUB_SOURCE, "repo": REPO }),
        ),
    )];
    Run {
        samples: out,
        world: w,
    }
}

fn offline_at_add() -> Run {
    let w = World::start();
    w.github_down();
    let out = vec![call(
        "source.add_github refused: offline",
        w.call(
            "source.add_github",
            json!({ "name": GITHUB_SOURCE, "repo": REPO }),
        ),
    )];
    Run {
        samples: out,
        world: w,
    }
}

// ---- the five source statuses ---------------------------------------------------

fn status_indexing() -> Run {
    let w = World::start();
    w.drive.hold_content_after(0);
    w.d.ok(
        "source.add_drive",
        json!({ "name": DRIVE_SOURCE, "folder": DRIVE_FOLDER }),
    );
    w.wait_status(DRIVE_SOURCE, "indexing");
    let out = vec![row_volatile(
        &w,
        "source.list row: drive, indexing",
        DRIVE_SOURCE,
        &["index_done"],
    )];
    w.drive.release_content();
    w.d.wait_active(DRIVE_SOURCE);
    Run {
        samples: out,
        world: w,
    }
}

fn status_syncing() -> Run {
    let w = World::start();
    w.add_both();
    w.fake
        .gh
        .rate_limit_for(Duration::from_secs(300), GithubLimit::RetryAfter403);
    w.poll();
    w.wait_status(GITHUB_SOURCE, "syncing");
    let out = vec![row(&w, "source.list row: github, syncing", GITHUB_SOURCE)];
    Run {
        samples: out,
        world: w,
    }
}

fn status_offline() -> Run {
    let w = World::start();
    w.add_both();
    w.github_down();
    w.poll();
    w.wait_status(GITHUB_SOURCE, "offline");
    let out = vec![row(&w, "source.list row: github, offline", GITHUB_SOURCE)];
    Run {
        samples: out,
        world: w,
    }
}

fn status_auth_required() -> Run {
    let w = World::start();
    w.add_both();
    w.fake.gh.revoke_token();
    w.poll();
    w.wait_status(GITHUB_SOURCE, "auth_required");
    let out = vec![row(
        &w,
        "source.list row: github, auth_required",
        GITHUB_SOURCE,
    )];
    Run {
        samples: out,
        world: w,
    }
}

// ---- the item states that need a scenario of their own -------------------------

fn fetched_drive_file(w: &World, path: &str) -> std::path::PathBuf {
    let r =
        w.d.ok("unit.fetch", json!({ "unit": format!("@gdrive:{path}") }));
    std::path::PathBuf::from(r["path"].as_str().expect("a path"))
}

fn state_pending_upload() -> Run {
    let w = World::start();
    w.add_both();
    let file = fetched_drive_file(&w, "Plan.md");
    w.drive_down();
    save(&file, b"# Plan\n\nSee [[Roadmap]] and [[Budget]].\n");
    w.wait_state(DRIVE_SOURCE, "Plan.md", "pending_upload");
    let mut out = vec![
        entry(
            &w,
            "unit.list entry: pending_upload",
            DRIVE_SOURCE,
            "@gdrive:Plan.md",
        ),
        row(&w, "source.list row: drive, pending_upload", DRIVE_SOURCE),
    ];
    out.push(call(
        "block.ensure_id refused: an edit is waiting",
        w.call(
            "block.ensure_id",
            json!({ "unit": "@gdrive:Plan.md", "line": 1 }),
        ),
    ));
    out.push(call(
        "source.unregister refused: unsent_work",
        w.call("source.unregister", json!({ "name": DRIVE_SOURCE })),
    ));
    Run {
        samples: out,
        world: w,
    }
}

fn state_needs_attention() -> Run {
    let w = World::start();
    w.add_both();
    let file = fetched_drive_file(&w, "Roadmap.md");
    w.drive_down();
    save(&file, b"# Roadmap\n\nMy plan.\n");
    w.wait_state(DRIVE_SOURCE, "Roadmap.md", "pending_upload");
    // Somebody else saves the file on Drive while the edit waits.
    w.drive.update_file("r1", b"# Roadmap\n\nTheir plan.\n");
    w.drive_up();
    w.poll();
    w.wait_state(DRIVE_SOURCE, "Roadmap.md", "needs_attention");
    let mut out = vec![
        entry(
            &w,
            "unit.list entry: needs_attention",
            DRIVE_SOURCE,
            "@gdrive:Roadmap.md",
        ),
        row(&w, "source.list row: drive, needs_attention", DRIVE_SOURCE),
    ];
    out.push(call(
        "resolve",
        w.call(
            "resolve",
            json!({ "unit": "@gdrive:Roadmap.md", "keep": "theirs" }),
        ),
    ));
    out.push(call(
        "resolve refused: nothing_to_resolve",
        w.call(
            "resolve",
            json!({ "unit": "@gdrive:Roadmap.md", "keep": "theirs" }),
        ),
    ));
    Run {
        samples: out,
        world: w,
    }
}

fn state_downloading() -> Run {
    let w = World::start();
    w.add_both();
    w.drive.hold_content_after(0);
    w.d.ok("unit.pin", json!({ "unit": "@gdrive:Plan.md" }));
    w.wait_state(DRIVE_SOURCE, "Plan.md", "downloading");
    let out = vec![entry(
        &w,
        "unit.list entry: downloading",
        DRIVE_SOURCE,
        "@gdrive:Plan.md",
    )];
    w.drive.release_content();
    w.wait_state(DRIVE_SOURCE, "Plan.md", "pinned");
    Run {
        samples: out,
        world: w,
    }
}

/// Runs real git as Dan would, with an identity and no global settings.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn write(dir: &Path, rel: &str, bytes: &[u8]) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn state_not_pushed() -> Run {
    let w = World::start();
    w.d.ok(
        "source.add_github",
        json!({ "name": GITHUB_SOURCE, "repo": REPO }),
    );
    w.d.wait_active(GITHUB_SOURCE);

    // Dan makes a real clone where the daemon keeps GitHub's files; a bare
    // repository stands in for GitHub as its `origin`.
    let origin = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    git(origin.path(), &["init", "--bare", "-b", "main", "."]);
    git(other.path(), &["init", "-b", "main", "."]);
    write(
        other.path(),
        "README.md",
        b"# Atlas\n\nSee [[@vault:note]] and [[Guide]].\n\n## Setup\n",
    );
    write(
        other.path(),
        "docs/Guide.md",
        b"# Guide\n\nBack to [[README]].\n",
    );
    write(
        other.path(),
        "src/lib.rs",
        b"pub fn atlas() -> u32 {\n    1\n}\n",
    );
    write(
        other.path(),
        "assets/logo.png",
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    git(other.path(), &["add", "-A"]);
    git(other.path(), &["commit", "-m", "first"]);
    git(
        other.path(),
        &[
            "remote",
            "add",
            "origin",
            &origin.path().display().to_string(),
        ],
    );
    git(other.path(), &["push", "origin", "main"]);
    let clone = w.clone_root();
    std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
    git(
        &w.d.data_dir,
        &[
            "clone",
            "-b",
            "main",
            &origin.path().display().to_string(),
            &clone.display().to_string(),
        ],
    );
    // The first sync after the clone appeared finds it, the second watches it.
    w.poll();
    w.poll();

    write(&clone, "README.md", b"# Atlas\n\nEdited by Dan.\n");
    w.d.wait_for_clone_save(&clone, "a change not pushed", || {
        (w.row(GITHUB_SOURCE)["not_pushed"] == json!(1)).then_some(())
    });
    w.wait_state(GITHUB_SOURCE, "README.md", "not_pushed");
    let mut out = vec![
        entry(
            &w,
            "unit.list entry: not_pushed",
            GITHUB_SOURCE,
            "@github-atlas:README.md",
        ),
        row(&w, "source.list row: github, not_pushed", GITHUB_SOURCE),
    ];

    // Upstream rewrites history: the clone is never pulled, and the source
    // says so.
    write(other.path(), "README.md", b"# Rewritten\n");
    git(other.path(), &["add", "-A"]);
    git(other.path(), &["commit", "--amend", "-m", "rewritten"]);
    git(other.path(), &["push", "--force", "origin", "main"]);
    w.poll();
    w.wait_status(GITHUB_SOURCE, "needs_attention");
    out.push(row(
        &w,
        "source.list row: github, needs_attention",
        GITHUB_SOURCE,
    ));
    Run {
        samples: out,
        world: w,
    }
}

fn state_missing() -> Run {
    let w = World::start();
    w.d.ok(
        "source.add_github",
        json!({ "name": GITHUB_SOURCE, "repo": REPO }),
    );
    w.d.wait_active(GITHUB_SOURCE);
    // Nothing in the daemon sets this state today: the cache accepts it and
    // `unit.list` shows it, so the row is written the way the cache writes it.
    exec_sql(
        &w.d.cache_path,
        "UPDATE remote_items SET state = 'missing' \
         WHERE source = 'github-atlas' AND path = 'assets/logo.png'",
    );
    let out = vec![entry(
        &w,
        "unit.list entry: missing",
        GITHUB_SOURCE,
        "@github-atlas:assets/logo.png",
    )];
    Run {
        samples: out,
        world: w,
    }
}
