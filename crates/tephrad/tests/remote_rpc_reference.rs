//! atlas-27 PR-17: the "Remote sources" reference of `docs/ARCHITECTURE.md`
//! against the real daemon. Every sample block of the reference is what a
//! daemon in front of the fake GitHub and Drive servers answered (times,
//! commit ids and a clone's `.git` size compare by type; every other key
//! and string exactly), the same calls over WebSocket answer the same, and
//! a source in each state and each status shows it in `unit.list` and
//! `source.list`.
#![allow(dead_code)]

mod remote_support;

use remote_support::catalog::{scenarios, Sample};
use remote_support::compare::{differences, samples_in, write_captures, ARCHITECTURE};

fn run_all() -> Vec<Sample> {
    let mut all = Vec::new();
    for scenario in scenarios() {
        let run = (scenario.run)();
        all.extend(run.samples);
        run.world.close();
    }
    all
}

#[test]
fn every_sample_of_the_reference_is_what_the_daemon_answers() {
    let captured = run_all();
    write_captures(&captured);
    let doc = samples_in(ARCHITECTURE);

    let mut problems = Vec::new();
    for sample in &captured {
        match doc.get(&sample.name) {
            None => problems.push(format!("the reference has no sample `{}`", sample.name)),
            Some(block) => problems.extend(differences(block, sample)),
        }
    }
    for name in doc.keys() {
        if !captured.iter().any(|s| &s.name == name) {
            problems.push(format!(
                "the reference has `{name}`, which no test captures"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "the reference and the daemon differ:\n{}",
        problems.join("\n")
    );
}

/// The reference has a sample for each of the eight item states, each of
/// the five statuses and the sixth a clone can set, and its prose names
/// them all, taken from the cache's own list so a ninth state cannot be
/// added without the reference.
#[test]
fn the_reference_shows_every_item_state_and_every_status() {
    let doc = samples_in(ARCHITECTURE);
    for state in tephra_cache::REMOTE_ITEM_STATES {
        let name = format!("unit.list entry: {state}");
        // `remote` and `cached` are shown by the listing and the fetch.
        assert!(doc.contains_key(&name), "no sample for the state `{state}`");
        assert!(
            ARCHITECTURE.contains(&format!("- `{state}`:")),
            "the state `{state}` is not explained"
        );
        assert_eq!(
            doc[&name]["entry"]["state"],
            serde_json::json!(state),
            "the sample for `{state}` shows another state"
        );
    }
    for status in [
        "indexing",
        "active",
        "syncing",
        "offline",
        "auth_required",
        "needs_attention",
    ] {
        let shown = doc.iter().any(|(name, block)| {
            name.starts_with("source.list row:")
                && block["row"]["status"] == serde_json::json!(status)
        });
        assert!(shown, "no source.list sample with the status `{status}`");
    }
    let syncing = &doc["source.list row: github, syncing"]["row"];
    assert!(
        syncing["status_reason"]
            .as_str()
            .is_some_and(|r| r.contains("polling resumes at") && r.contains(':')),
        "syncing shows its retry time: {syncing}"
    );
}

/// The same calls over a WebSocket answer exactly what they answer over
/// HTTP: same `result`, same `error` with the same `code` and `data`.
#[test]
fn the_calls_answer_the_same_over_http_and_websocket() {
    use remote_support::world::{World, DRIVE_FOLDER, DRIVE_SOURCE, GITHUB_SOURCE};
    use serde_json::json;

    let w = World::start();
    w.d.ok(
        "source.add_github",
        json!({ "name": GITHUB_SOURCE, "repo": "danrfletcher/atlas" }),
    );
    w.d.ok(
        "source.add_drive",
        json!({ "name": DRIVE_SOURCE, "folder": DRIVE_FOLDER }),
    );
    w.d.wait_active(GITHUB_SOURCE);
    w.d.wait_active(DRIVE_SOURCE);

    let calls = [
        (
            "unit.list",
            json!({ "source": GITHUB_SOURCE, "folder": "docs" }),
        ),
        ("unit.fetch", json!({ "unit": "@gdrive:Budget" })),
        ("unit.fetch", json!({ "unit": "@github-atlas:nothing.md" })),
        ("cache.status", json!({})),
        ("cache.set_limit", json!({ "limit": "abc" })),
        ("source.list", json!({})),
        (
            "source.add_github",
            json!({ "name": "everything", "repo": "danrfletcher" }),
        ),
        (
            "resolve",
            json!({ "unit": "@gdrive:Plan.md", "keep": "mine" }),
        ),
        ("unit.pin", json!({ "unit": "@gdrive:nothing/" })),
        ("source.unpromote", json!({ "name": GITHUB_SOURCE })),
    ];
    let mut ws = w.d.connect();
    for (method, params) in calls {
        let mut http = w.d.rpc(method, params.clone());
        let mut socket = ws.reply(method, params);
        for reply in [&mut http, &mut socket] {
            reply.as_object_mut().unwrap().remove("id");
        }
        assert_eq!(http, socket, "{method} differs between HTTP and WebSocket");
    }
    w.close();
}

/// The fake servers listen on 127.0.0.1 only, and the daemon is pointed at
/// them through the config keys that refuse anything but `https://` or a
/// loopback `http://` (that refusal is `startup.rs`'s
/// `bad_cache_limit_and_bad_api_urls_fail_startup_naming_the_key`).
#[test]
fn the_fake_servers_are_on_loopback_and_nothing_else() {
    use remote_support::world::World;

    let w = World::start();
    for url in [
        w.fake.gh.base_url().to_string(),
        w.drive.base_url().to_string(),
    ] {
        assert!(
            url.starts_with("http://127.0.0.1:"),
            "a fake server is not on 127.0.0.1: {url}"
        );
    }
    w.close();
}

/// Two runs at once have their own data dirs, daemon ports and fake-server
/// ports, and what one does is not seen by the other.
#[test]
fn two_runs_at_once_do_not_touch_each_other() {
    use remote_support::world::{World, GITHUB_SOURCE};
    use serde_json::json;

    let a = World::start();
    let b = World::start();
    assert_ne!(a.d.data_dir, b.d.data_dir);
    assert_ne!(a.d.addr, b.d.addr);
    assert_ne!(a.fake.gh.base_url(), b.fake.gh.base_url());
    assert_ne!(a.drive.base_url(), b.drive.base_url());

    a.d.ok(
        "source.add_github",
        json!({ "name": GITHUB_SOURCE, "repo": "danrfletcher/atlas" }),
    );
    a.d.wait_active(GITHUB_SOURCE);
    a.d.ok("unit.fetch", json!({ "unit": "@github-atlas:README.md" }));

    let sources = b.d.ok("source.list", json!({}));
    assert_eq!(sources, json!([]), "the other run has no source");
    assert!(
        remote_support::files_under(&b.d.data_dir.join("remote")).is_empty(),
        "the other run's data dir has no file"
    );
    assert_eq!(
        b.fake.gh.request_log().count(),
        0,
        "its fake saw no request"
    );
    a.close();
    b.close();
}

/// The "Adding a source" refusal paragraph of the reference: from the line
/// that starts `A call is refused, with nothing registered` to the blank
/// line after it.
fn adding_a_source_refusal_paragraph() -> String {
    let start = ARCHITECTURE
        .find("\nA call is refused, with nothing registered")
        .expect("ARCHITECTURE has the \"Adding a source\" refusal paragraph");
    let rest = &ARCHITECTURE[start + 1..];
    let end = rest.find("\n\n").unwrap_or(rest.len());
    rest[..end].to_string()
}

/// Every reason of `tephrad::remote::reasons::ALL` is named, in backticks,
/// in that paragraph, so the list in the code and the one in the reference
/// cannot drift.
#[test]
fn every_reason_of_the_code_is_named_in_backticks_in_the_refusal_paragraph() {
    let paragraph = adding_a_source_refusal_paragraph();
    assert!(
        ARCHITECTURE[..ARCHITECTURE.find(&paragraph).unwrap()]
            .rfind("### Adding a source")
            .is_some(),
        "the paragraph sits under `### Adding a source`"
    );
    for reason in tephrad::remote::reasons::ALL {
        assert!(
            paragraph.contains(&format!("`{reason}`")),
            "the refusal paragraph does not name `{reason}`"
        );
    }
}

/// The dropped reason word for a taken name is nowhere in `crates/` or
/// `docs/`. Matched as a whole word, so a test whose name merely contains
/// the letters (`..._to_an_already_registered_root`) is not a use of it.
#[test]
fn the_dropped_reason_word_appears_nowhere_in_crates_or_docs() {
    let word = ["already", "registered"].join("_");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let is_word_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut files_read = 0;
    for dir in ["crates", "docs"] {
        for rel in remote_support::files_under(&root.join(dir)) {
            let path = root.join(dir).join(&rel);
            if rel.components().any(|c| c.as_os_str() == "target") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue; // a binary fixture
            };
            files_read += 1;
            for (at, _) in text.match_indices(&word) {
                let before = text[..at].chars().next_back();
                let after = text[at + word.len()..].chars().next();
                let standalone =
                    !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char);
                assert!(
                    !standalone,
                    "{} uses the dropped reason word `{word}`",
                    path.display()
                );
            }
        }
    }
    assert!(files_read > 100, "the scan read {files_read} files only");
}

/// Every reason of `tephrad::remote::reasons::UNPROMOTE_ALL` is named, in
/// backticks and in the order the code lists them, in the refusal paragraph
/// of "Folding a repo or a Drive folder back".
#[test]
fn every_unpromote_reason_is_named_in_order_in_the_folding_back_paragraph() {
    let start = ARCHITECTURE
        .find("### Folding a repo or a Drive folder back")
        .expect("the reference has the folding-back section");
    let section = &ARCHITECTURE[start..];
    let section = &section[..section.find("\n### Pushes").expect("the next section")];
    let paragraph = section
        .split("\n\n")
        .find(|p| p.starts_with("A refusal changes nothing"))
        .expect("the refusal paragraph");
    let mut last = 0;
    for reason in tephrad::remote::reasons::UNPROMOTE_ALL {
        let at = paragraph
            .find(&format!("`{reason}`"))
            .unwrap_or_else(|| panic!("the paragraph does not name `{reason}`"));
        assert!(at >= last, "`{reason}` is out of order");
        last = at;
    }
}
