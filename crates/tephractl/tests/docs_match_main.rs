//! The docs describe `main` as it is (G18): every RPC method, every
//! `tephractl` subcommand and every workspace crate is named, and the
//! stale wording the old docs carried is gone.
//!
//! This lives in `tephractl`'s tests rather than `tephrad`'s because it
//! reads both crates' public surfaces (`tephrad`'s closed method list and
//! `tephractl`'s usage text) and `tephractl` already depends on
//! `tephrad`. `tephractl` has no argument-parsing crate (see
//! `cli.rs`), so its command tree is the usage text that `--help` prints,
//! checked below against what `parse_args` accepts.

use std::fs;
use std::path::{Path, PathBuf};

use tephractl::cli::{parse_args, Action, USAGE};
use tephrad::rpc::dispatch::METHOD_NAMES;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn doc(rel: &str) -> String {
    fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The words of every `tephractl ...` usage line up to its first
/// argument or flag: `["source", "add"]`, `["search"]`, ...
fn subcommands() -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    for line in USAGE.lines() {
        let Some(rest) = line.trim_start().strip_prefix("tephractl ") else {
            continue;
        };
        let words: Vec<String> = rest
            .split_whitespace()
            .take_while(|w| {
                w.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !w.starts_with('-')
            })
            .map(str::to_string)
            .collect();
        if !words.is_empty() && !out.contains(&words) {
            out.push(words);
        }
    }
    out
}

#[test]
fn the_dispatch_closed_list_is_twenty_seven_and_every_method_is_in_architecture() {
    // 18 before `source.add_github` (atlas-27 PR-5), 19 before `unit.fetch`
    // (PR-7), 20 before the three cache verbs (PR-8), 23 before
    // `source.add_drive` (PR-10), 24 before `resolve` (PR-11), 25 before `unit.pin` and
    // `unit.unpin` (PR-12).
    assert_eq!(METHOD_NAMES.len(), 27);
    let architecture = doc("docs/ARCHITECTURE.md");
    for method in METHOD_NAMES {
        assert!(
            architecture.contains(&format!("`{method}`")),
            "docs/ARCHITECTURE.md never names `{method}`"
        );
    }
}

#[test]
fn every_tephractl_subcommand_is_in_the_readme() {
    let subs = subcommands();
    // The tree has what the spec lists, so a parse failure of USAGE
    // cannot make this test vacuous.
    for want in [
        vec!["source", "add"],
        vec!["status"],
        vec!["link", "resolve"],
        vec!["link", "refactor"],
        vec!["ls"],
        vec!["search"],
        vec!["block-id"],
        vec!["backlinks"],
        vec!["fetch"],
        vec!["resolve"],
        vec!["pin"],
        vec!["unpin"],
        vec!["cache", "status"],
        vec!["cache", "set-limit"],
        vec!["cache", "on"],
        vec!["cache", "off"],
        vec!["fixes"],
        vec!["daemon", "install"],
        vec!["daemon", "uninstall"],
        vec!["daemon", "status"],
    ] {
        assert!(subs.iter().any(|s| s == &want), "{want:?} not in {subs:?}");
    }
    let readme = doc("README.md");
    for words in subs {
        let name = words.join(" ");
        assert!(
            readme.contains(&format!("`{name}")),
            "README.md never names `{name}`"
        );
    }
    // The search forms the spec names.
    for form in ["#<query>", "^<query>", "^^<query>"] {
        assert!(readme.contains(form), "README.md never shows {form}");
    }
}

/// atlas-25 PR-5 (G18): the fix log verb and its command are named in
/// both docs, and the README says the command only reads (F9).
#[test]
fn fix_list_and_tephractl_fixes_are_named_in_the_readme_and_architecture() {
    let readme = doc("README.md");
    let architecture = doc("docs/ARCHITECTURE.md");
    assert!(readme.contains("`fixes ") && readme.contains("fix.list"));
    assert!(readme.contains("only reads"));
    assert!(architecture.contains("`fix.list`") && architecture.contains("`tephractl fixes`"));
    assert!(architecture.contains("record only"));
}

#[test]
fn the_usage_text_commands_are_ones_the_parser_accepts() {
    // `--help` is not a command the docs need; every other bare word the
    // usage text lists must be a head the parser knows (an unknown one is
    // `Err`, a known one with no arguments is `Err` too but a different
    // one than "unrecognized command").
    for words in subcommands() {
        let err = match parse_args(words.iter().map(String::as_str)) {
            Ok(Action::Help) => continue,
            Ok(Action::Run(_)) => continue,
            Err(e) => e.0,
        };
        assert!(
            !err.contains("unrecognized command"),
            "{words:?} is in the usage text but not accepted: {err}"
        );
    }
}

#[test]
fn the_docs_carry_none_of_the_stale_wording() {
    for rel in ["README.md", "docs/ARCHITECTURE.md", "docs/index.md"] {
        let text = doc(rel);
        for stale in [
            "vector/atlas-3/pr-7",
            "not yet merged",
            "Only Markdown files",
            "only Markdown files",
            "link refactoring not built",
        ] {
            assert!(!text.contains(stale), "{rel} still says {stale:?}");
        }
    }
}

#[test]
fn every_workspace_crate_is_in_the_architecture_crate_table() {
    let manifest = doc("Cargo.toml");
    let members: Vec<&str> = manifest
        .lines()
        .skip_while(|l| !l.starts_with("members"))
        .skip(1)
        .take_while(|l| !l.trim_start().starts_with(']'))
        .filter_map(|l| {
            l.trim()
                .trim_end_matches(',')
                .trim_matches('"')
                .strip_prefix("crates/")
        })
        .collect();
    assert!(members.len() >= 5, "{members:?}");
    let architecture = doc("docs/ARCHITECTURE.md");
    let table: Vec<&str> = architecture
        .lines()
        .skip_while(|l| !l.starts_with("## Crates"))
        .take_while(|l| !l.starts_with("## How a source plugs in"))
        .collect();
    for krate in &members {
        assert!(
            table
                .iter()
                .any(|row| row.starts_with(&format!("| `{krate}` |"))),
            "the crate table has no row for {krate}"
        );
    }
    // And no row for a crate that is not a member.
    for row in table.iter().filter(|r| r.starts_with("| `")) {
        let name = row.trim_start_matches("| `").split('`').next().unwrap();
        assert!(members.contains(&name), "the crate table lists {name}");
    }
}

#[test]
fn the_docs_say_what_they_must_about_writes_and_resolution() {
    let architecture = doc("docs/ARCHITECTURE.md");
    assert!(architecture.contains("## What Tephra writes"));
    for writer in [
        "link.apply_refactor",
        "block.ensure_id",
        "duplicate block ID rename",
    ] {
        assert!(architecture.contains(writer), "no writer named {writer}");
    }
    // F7: an unprefixed link resolves only in its own source; search never
    // changes resolution.
    assert!(architecture.contains("resolves within the note's own source"));
    assert!(architecture.contains("does not feed link resolution"));
    // F2: these stay under "Not built yet" (remote sources left it in
    // atlas-27 PR-17, checked below and in the stale-wording test).
    let not_built = architecture
        .split("## Not built yet")
        .nth(1)
        .expect("a Not built yet section");
    for item in ["Rename detection", "OCR"] {
        assert!(not_built.contains(item), "Not built yet lacks {item}");
    }
    assert!(
        !not_built.contains("Remote sources"),
        "Remote sources are built and must not be under Not built yet"
    );
}

/// atlas-25 PR-14 (G13, G14): the rename verb and its command are named in
/// both docs, the refusal reasons are listed, and it is no longer under
/// "Not built yet".
#[test]
fn rename_is_named_and_its_refusal_reasons_are_listed() {
    let readme = doc("README.md");
    let architecture = doc("docs/ARCHITECTURE.md");
    assert!(readme.contains("`source.rename`"));
    assert!(readme.contains("`source rename <old> <new>`"));
    assert!(architecture.contains("`source.rename`"));
    assert!(architecture.contains("`tephractl source rename <old> <new>`"));
    for reason in [
        "invalid_name",
        "name_taken",
        "not_inside_a_source",
        "is_a_source_root",
        "not_a_folder",
        "source_offline",
        "nested_source",
        "unknown_source",
        "not_promoted",
        "google_drive_folder",
    ] {
        assert!(
            architecture.contains(&format!("`{reason}`")),
            "docs/ARCHITECTURE.md never lists `{reason}`"
        );
    }
    assert!(!readme.contains("**Not built yet:** remote sources, `source.rename`"));
    let not_built = architecture
        .split("## Not built yet")
        .nth(1)
        .expect("a Not built yet section");
    assert!(!not_built.contains("`source.rename`, rename detection"));
}

#[test]
fn unpromote_is_named_and_the_docs_say_it_is_not_an_undo() {
    let readme = doc("README.md");
    let architecture = doc("docs/ARCHITECTURE.md");
    assert!(readme.contains("`source.unpromote`"));
    assert!(readme.contains("`source unpromote <name>`"));
    assert!(architecture.contains("`source.unpromote`"));
    assert!(architecture.contains("`tephractl source unpromote <name>`"));
    for (name, text) in [
        ("README.md", &readme),
        ("docs/ARCHITECTURE.md", &architecture),
    ] {
        assert!(
            text.contains("not an undo"),
            "{name} never says it is not an undo"
        );
    }
    assert!(
        !readme.contains("**Not built yet:** remote sources, `source.unpromote`"),
        "unpromote is built"
    );
}

#[test]
fn the_docs_say_source_remove_takes_force_and_how_a_refusal_looks() {
    let readme = doc("README.md");
    let architecture = doc("docs/ARCHITECTURE.md");
    assert!(readme.contains("`source remove <name> [--force]`"));
    assert!(architecture.contains("`tephractl source remove <name> [--force]`"));
    for (name, text) in [
        ("README.md", &readme),
        ("docs/ARCHITECTURE.md", &architecture),
    ] {
        for needle in [
            "unsent_work",
            "not_pushed",
            "pending_upload",
            "needs_attention",
        ] {
            assert!(text.contains(needle), "{name} never mentions {needle}");
        }
    }
    assert!(
        !readme.contains("cannot be removed yet")
            && !architecture.contains("cannot be removed yet"),
        "removal is built"
    );
}

// ---- atlas-27 PR-17: the Remote sources reference ------------------------------

/// The text of the "Remote sources" section of `docs/ARCHITECTURE.md`, up to
/// the next `## ` heading.
fn remote_reference() -> String {
    let architecture = doc("docs/ARCHITECTURE.md");
    let start = architecture
        .find("\n## Remote sources\n")
        .expect("docs/ARCHITECTURE.md has a `## Remote sources` section");
    let rest = &architecture[start + 1..];
    let end = rest[3..].find("\n## ").map_or(rest.len(), |i| i + 3);
    rest[..end].to_string()
}

/// The body of every ```json fence of `text`, with the line it starts on.
fn json_blocks(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (n, line) in text.lines().enumerate() {
        match (&mut open, line.trim_end()) {
            (None, "```json") => open = Some((n + 1, String::new())),
            (Some(_), "```") => out.push(open.take().unwrap()),
            (Some((_, body)), _) => {
                body.push_str(line);
                body.push('\n');
            }
            _ => {}
        }
    }
    assert!(open.is_none(), "a ```json fence is never closed");
    out
}

/// Every ```json block of the reference parses as strict JSON (so a trailing
/// comma or a stray comment fails), and says which sample it is.
#[test]
fn every_json_block_of_the_remote_reference_parses_and_names_its_sample() {
    let blocks = json_blocks(&remote_reference());
    assert!(blocks.len() >= 40, "only {} json blocks", blocks.len());
    let mut names = std::collections::BTreeSet::new();
    for (line, body) in &blocks {
        let value: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| {
            panic!("the json block at line {line} of the section: {e}\n{body}")
        });
        let name = value["sample"]
            .as_str()
            .unwrap_or_else(|| panic!("the json block at line {line} has no `sample`"));
        assert!(
            names.insert(name.to_string()),
            "two samples are called {name:?}"
        );
    }
    // The parser really is strict.
    for bad in ["{\"a\": 1,}", "{\"a\": 1 // x\n}", "{\"a\": 1} {\"b\": 2}"] {
        assert!(
            serde_json::from_str::<serde_json::Value>(bad).is_err(),
            "{bad}"
        );
    }
}

/// Every remote method has a sample request in the reference, and a sample
/// answer for it, so a method with no example fails.
#[test]
fn every_remote_method_has_a_sample_request_in_the_reference() {
    let samples: Vec<serde_json::Value> = json_blocks(&remote_reference())
        .iter()
        .map(|(_, b)| serde_json::from_str(b).unwrap())
        .collect();
    for method in [
        "source.add_github",
        "source.add_drive",
        "source.set_cache",
        "source.unregister",
        "unit.list",
        "source.list",
        "unit.fetch",
        "unit.pin",
        "unit.unpin",
        "cache.status",
        "cache.set_limit",
        "resolve",
        "block.ensure_id",
    ] {
        assert!(METHOD_NAMES.contains(&method), "{method} is not a method");
        assert!(
            samples.iter().any(|s| s["request"]["method"] == method),
            "the reference has no sample request for `{method}`"
        );
    }
    assert!(
        samples.iter().any(|s| s["sample"]
            .as_str()
            .is_some_and(|n| n.starts_with("graph:changed"))),
        "the reference has no `graph:changed` sample"
    );
}

/// The fixtures of the `tephractl` `--json` goldens are the doc's samples:
/// each `fixtures/ref_*.json` is the `result` of the sample of that name.
#[test]
fn the_tephractl_reference_fixtures_are_the_samples_of_the_reference() {
    let samples: Vec<serde_json::Value> = json_blocks(&remote_reference())
        .iter()
        .map(|(_, b)| serde_json::from_str(b).unwrap())
        .collect();
    let dir = repo_root().join("crates/tephractl/tests/fixtures");
    let mut checked = 0;
    for (fixture, sample) in [
        ("ref_source_add_github", "source.add_github"),
        ("ref_source_add_drive", "source.add_drive"),
        ("ref_unit_list", "unit.list"),
        ("ref_unit_fetch", "unit.fetch"),
        ("ref_unit_pin", "unit.pin"),
        ("ref_unit_unpin", "unit.unpin"),
        ("ref_cache_status", "cache.status"),
        ("ref_cache_set_limit", "cache.set_limit"),
        ("ref_source_set_cache", "source.set_cache"),
        ("ref_source_unregister", "source.unregister"),
        ("ref_resolve", "resolve"),
    ] {
        let raw = fs::read_to_string(dir.join(format!("{fixture}.json"))).expect(fixture);
        let envelope: serde_json::Value = serde_json::from_str(&raw).expect(fixture);
        let doc_sample = samples
            .iter()
            .find(|s| s["sample"] == sample)
            .unwrap_or_else(|| panic!("the reference has no sample {sample:?}"));
        assert_eq!(
            envelope["result"], doc_sample["response"]["result"],
            "{fixture} is not the `{sample}` sample of the reference"
        );
        assert!(
            dir.join(format!("expected/{fixture}_json.txt")).exists(),
            "{fixture} has no expected/*_json.txt"
        );
        checked += 1;
    }
    assert_eq!(checked, 11);
}

/// G19: the README lists the remote commands and the config keys, and names
/// the base-URL keys as test-only; ARCHITECTURE names the credential store.
#[test]
fn the_readme_lists_the_remote_commands_and_keys_and_marks_the_test_only_ones() {
    let readme = doc("README.md");
    for command in [
        "auth github",
        "auth google",
        "auth status",
        "auth logout",
        "source add github",
        "source add drive",
        "source remove <name> [--force]",
        "fetch",
        "pin",
        "unpin",
        "cache status",
        "cache set-limit",
        "cache on",
        "cache off",
        "resolve",
    ] {
        assert!(
            readme.contains(&format!("`{command}")),
            "README.md never names `{command}`"
        );
    }
    for key in ["cache_limit", "google_client_json"] {
        assert!(
            readme.contains(&format!("`{key}`")),
            "README.md never names {key}"
        );
    }
    let lower = readme
        .to_ascii_lowercase()
        .replace("test-only", "test only");
    for key in ["github_api_url", "drive_api_url", "test_credential_file"] {
        let marked = lower.match_indices(key).any(|(at, _)| {
            let start = lower.floor_char_boundary(at.saturating_sub(300));
            let end = lower.ceil_char_boundary((at + 300).min(lower.len()));
            let around = &lower[start..end];
            around.contains("test only")
                || around.contains("tests only")
                || around.contains("for tests")
        });
        assert!(marked, "README.md never says {key} is for tests only");
    }

    let architecture = doc("docs/ARCHITECTURE.md");
    for needle in [
        "CredentialStore",
        "github_api_url",
        "drive_api_url",
        "test_credential_file",
    ] {
        assert!(
            architecture.contains(needle),
            "ARCHITECTURE.md never names {needle}"
        );
    }
    assert!(
        architecture
            .contains("never in `config.toml`, the cache database, a log line, an RPC answer"),
        "ARCHITECTURE.md does not say where a credential is never"
    );
}

/// G19: "Remote sources" is gone from "Not built yet" in both docs, and the
/// docs no longer say remote sources are unbuilt, read-only, or that Tephra
/// stores no credentials.
#[test]
fn neither_doc_says_remote_sources_are_unbuilt_read_only_or_credential_free() {
    for rel in ["README.md", "docs/ARCHITECTURE.md"] {
        let text = doc(rel);
        let lower = text.to_ascii_lowercase();
        for stale in [
            "remote sources are not built",
            "remote sources are not yet built",
            "remote sources are read-only",
            "remote sources are not built yet",
            "not built yet:** remote sources",
            "not built yet: remote sources",
            "stores no credentials",
            "tephra stores no credential",
            "no credentials are stored",
            "github and google drive are not built",
        ] {
            assert!(!lower.contains(stale), "{rel} still says {stale:?}");
        }
    }
    // The "Not built yet" list of each doc.
    let architecture = doc("docs/ARCHITECTURE.md");
    let at = architecture
        .find("\n## Not built yet")
        .expect("Not built yet");
    let list = &architecture[at..];
    assert!(
        !list.to_ascii_lowercase().contains("remote source"),
        "ARCHITECTURE.md lists remote sources under Not built yet"
    );
    let readme = doc("README.md");
    let status = readme
        .lines()
        .find(|l| l.starts_with("**Not built yet:**"))
        .expect("README.md Status has a Not built yet line");
    assert!(
        !status.to_ascii_lowercase().contains("remote"),
        "README.md Status lists remote sources as unbuilt: {status}"
    );
}

// ---- tephra-3 PR-1: the whole-account foundation lines -------------------------

/// The `source.unregister` bullet of ARCHITECTURE's method list: from its
/// start to the end of that line.
fn unregister_bullet(architecture: &str) -> &str {
    let start = architecture
        .find("\n- `source.unregister` (`{name, force?}`)")
        .expect("ARCHITECTURE has the source.unregister bullet of the remote sources");
    let rest = &architecture[start + 1..];
    &rest[..rest.find('\n').unwrap_or(rest.len())]
}

#[test]
fn architecture_no_longer_says_no_list_all_repos_call_exists_or_calls_a_source_one() {
    let architecture = doc("docs/ARCHITECTURE.md");
    let lower = architecture.to_ascii_lowercase();
    assert!(
        !lower.contains("no list-all-repos call exists"),
        "ARCHITECTURE.md still says no list-all-repos call exists"
    );
    for stale in [
        "register ONE GitHub repository",
        "register ONE Google Drive folder",
        "ONE GitHub repository on ONE branch",
    ] {
        assert!(
            !architecture.contains(stale),
            "ARCHITECTURE.md still says {stale:?}"
        );
    }
    // What is true today stays: the refusal and its reason are still there.
    assert!(architecture.contains("`pick_one_repo`"));
}

#[test]
fn architecture_lists_the_two_new_reasons_and_the_three_new_tables() {
    let architecture = doc("docs/ARCHITECTURE.md");
    for reason in ["read_only", "already_covered"] {
        assert!(
            architecture.contains(&format!("`{reason}`")),
            "ARCHITECTURE.md never lists `{reason}`"
        );
    }
    let bullet = unregister_bullet(&architecture);
    for table in [
        "remote_sources",
        "remote_items",
        "upload_queue",
        "remote_pins",
        "remote_cursors",
        "remote_copy_stamps",
        "remote_copy_revisions",
        "remote_clone_state",
        "remote_clone_fixes",
        "remote_source_options",
        "remote_account_repos",
        "remote_promoted_roots",
    ] {
        assert!(
            bullet.contains(&format!("`{table}`")),
            "the source.unregister bullet does not list `{table}`"
        );
    }
}

#[test]
fn what_stays_out_names_the_three_things_not_in_the_first_whole_account_version() {
    let architecture = doc("docs/ARCHITECTURE.md");
    let start = architecture
        .find("\n### What stays out\n")
        .expect("ARCHITECTURE has `### What stays out`");
    let rest = &architecture[start + 1..];
    let section = &rest[..rest[3..].find("\n## ").map_or(rest.len(), |i| i + 3)];
    for (what, words) in [
        ("rename or transfer auto-fix", "renamed or transferred repo"),
        (
            "a changes feed per Shared Drive",
            "changes feed for each Shared Drive",
        ),
        (
            "adopting into another account",
            "a different signed-in account",
        ),
    ] {
        assert!(section.contains(words), "`What stays out` lacks {what}");
    }
}

#[test]
fn no_wait_is_in_the_usage_text_and_the_readme_for_every_add_form() {
    let readme = doc("README.md");
    for form in [
        "source add <name> <path> [--no-wait]",
        "source add --local <name> <path> [--no-wait]",
    ] {
        assert!(tephractl::cli::USAGE.contains(form), "USAGE lacks {form}");
        assert!(readme.contains(form), "README.md lacks {form}");
    }
    // The remote forms: USAGE and README write the optional repo differently.
    for (usage, readme_form) in [
        (
            "source add github <name> [<owner/repo>] [--branch <b>] [--no-orgs] [--no-forks] [--no-wait]",
            "source add github <name> [<owner/repo> [--branch <b>]] [--no-orgs] [--no-forks] [--no-wait]",
        ),
        (
            "source add drive <name> [<folder>] [--no-shared-drives] [--no-shared-with-me] [--no-wait]",
            "source add drive <name> [<folder>] [--no-shared-drives] [--no-shared-with-me] [--no-wait]",
        ),
    ] {
        assert!(tephractl::cli::USAGE.contains(usage), "USAGE lacks {usage}");
        assert!(readme.contains(readme_form), "README.md lacks {readme_form}");
    }
    assert!(readme.contains("indexing done/total"));
    assert!(readme.contains("Ctrl-C"));
}

// ---- tephra-6: local clones (G19) ----------------------------------------

#[test]
fn architecture_describes_local_clones_skipping_and_github_names() {
    let architecture = doc("docs/ARCHITECTURE.md");
    for want in [
        "## Local clones",
        "**The `local_clones` table**",
        "**The clone checker**",
        "**Skip and release.**",
        "`skipped_repos`",
        "`skipped_local_primary`",
        "`google_drive_folder`",
        "**GitHub names in the graph.**",
        "which is left out of that source's index",
    ] {
        assert!(
            architecture.contains(want),
            "ARCHITECTURE.md lacks {want:?}"
        );
    }
    assert!(unregister_bullet(&architecture).contains("`local_clones`"));
}

#[test]
fn the_readme_says_what_a_local_clone_changes() {
    let readme = doc("README.md");
    for want in [
        "the local clone wins",
        "To choose the other, list the first one's folder in the `.tephraignore`",
        "then restart `tephrad` (or call `source.rescan` for that source over RPC)",
        "dropped after two clone checks, about two minutes later",
        "`git remote set-url origin <new url>`",
        "until you `git pull`",
        "Google Drive's own folder (`Library/CloudStorage/GoogleDrive…`) is refused",
        "With no folder it is a whole-Drive add: one source that lists `My Drive/`",
    ] {
        assert!(readme.contains(want), "README.md lacks {want:?}");
    }
    assert!(!readme.contains("not available yet"));
    assert!(!readme.contains("listed but not read, and it is not polled"));
}
