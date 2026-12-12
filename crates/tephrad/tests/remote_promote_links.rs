//! tephra-3 PR-9 (G7, F7, E13): a link in a file that may not be written is
//! skipped by a promote, never forced. Real registry, RPC server and fix
//! engine against the fake GitHub and the fake Drive.
//!
//! A linking file in a repo with no push right or an archived one, a
//! view-only Drive file and a file of an offline source are not written and
//! no request is made for them. The promote still succeeds; the reply lists
//! each one in `skipped: [{source, path, reason}]`; the fix engine keeps the
//! row pending and a later retry writes it once it may.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::{DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};
use tephra_cache::Cache;

const CHILD: &str = "alpha-src";
const BETA_REF: &str = "notes/setup-ref.md";

fn promote(a: &Acct, folder: &str) -> Value {
    a.d.rpc(
        "source.promote",
        json!({"name": CHILD, "source": SRC, "folder": folder}),
    )
}

fn skipped(reply: &Value) -> Vec<Value> {
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"]["skipped"].as_array().unwrap().clone()
}

/// The promote made the entry and rewrote what it could: alpha's own link
/// file (alpha may be written) names the new source; the skipped one does
/// not yet.
fn assert_alpha_rewritten(a: &Acct) {
    let inner = a.file(ALPHA, "docs/links.md");
    assert!(!inner.contains("@gh:"), "{inner}");
}

fn writes_since(a: &Acct, before: &[String]) -> Vec<String> {
    a.writes()
        .into_iter()
        .filter(|w| !before.contains(w))
        .collect()
}

#[test]
fn a_repo_with_no_push_right_is_skipped_kept_pending_and_written_later() {
    let a = Acct::start_with(|gh| gh.set_can_push(BETA, false));
    let before = a.writes();
    let beta_text = a.file(BETA, BETA_REF);

    let reply = promote(&a, ALPHA);
    let list = skipped(&reply);
    assert_eq!(list.len(), 1, "{reply}");
    assert_eq!(list[0]["source"], SRC, "{reply}");
    assert_eq!(list[0]["path"], format!("{BETA}/{BETA_REF}"), "{reply}");
    let why = list[0]["reason"].as_str().unwrap();
    assert!(why.starts_with("read_only"), "{why}");
    assert!(why.contains(BETA), "{why}");
    assert!(!why.contains(remote_support::TOKEN), "{why}");

    // Not written, and no write request went to beta; alpha's was written.
    assert_eq!(a.file(BETA, BETA_REF), beta_text);
    assert_eq!(
        a.writes_to(BETA),
        before.iter().filter(|w| w.contains(BETA)).count()
    );
    assert!(!writes_since(&a, &before).is_empty(), "alpha's link file");
    assert_alpha_rewritten(&a);

    // The promote is ONE entry; its row for beta is pending, not lost.
    let entries: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(entries.len(), 1, "{:?}", a.fixes());
    assert_eq!(entries[0]["status"], "partial", "{entries:?}");
    let pending = a.pending();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].file_path, format!("{BETA}/{BETA_REF}"));
    assert_eq!(pending[0].state, tephra_cache::STATE_PENDING);

    // A later retry (a sync) writes it once the account may push.
    a.fake.gh.set_can_push(BETA, true);
    a.fake.gh.bump_pushed_at(BETA);
    a.sync();
    a.d.wait_for("beta rewritten", || {
        a.file(BETA, BETA_REF)
            .contains(&format!("[[@{CHILD}:{OLD}]]"))
            .then_some(())
    });
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    // Anchors, aliases and the prose around the link are as they were.
    assert!(a.file(BETA, BETA_REF).contains(" for the setup."));
    a.d.close();
}

#[test]
fn an_archived_repo_is_skipped_the_same_way() {
    let a = Acct::start_with(|gh| gh.set_archived(BETA, true));
    let reply = promote(&a, ALPHA);
    let list = skipped(&reply);
    assert_eq!(list.len(), 1, "{reply}");
    let why = list[0]["reason"].as_str().unwrap();
    assert!(why.starts_with("read_only"), "{why}");
    assert!(why.contains("archived"), "{why}");
    assert_eq!(a.pending().len(), 1, "{:?}", a.pending());
    a.d.close();
}

#[test]
fn a_promoted_repo_the_account_may_not_push_to_keeps_its_own_links_pending() {
    // Alpha itself has no push right: its own link file cannot be written
    // either, under the rule it had as part of the account.
    let a = Acct::start_with(|gh| gh.set_can_push(ALPHA, false));
    let reply = promote(&a, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    // The promote itself moved the rows; only links are skipped.
    assert!(reply["result"]["units_moved"].as_u64().unwrap() >= 4);
    let list = skipped(&reply);
    assert!(
        list.iter()
            .any(|s| s["path"].as_str().unwrap().ends_with("docs/links.md")
                || s["path"] == "docs/links.md"),
        "{reply}"
    );
    assert!(list
        .iter()
        .all(|s| s["reason"].as_str().unwrap().starts_with("read_only")));
    assert_eq!(a.writes_to(ALPHA), 0, "{:?}", a.writes());
    a.d.close();
}

#[test]
fn a_link_in_an_offline_source_is_skipped_with_no_request() {
    let a = Acct::start_with(|gh| {
        gh.add_repo("someone/else", "main");
        // Hidden from the account listing until `gh` has been indexed, so
        // that only `solo` holds it.
        gh.set_hidden("someone/else", true);
        gh.put_file(
            "someone/else",
            "main",
            "ref.md",
            format!("# Ref\n\nSee {} here.\n", setup_link()).as_bytes(),
        );
    });
    a.fake.gh.set_hidden("someone/else", false);
    a.d.ok(
        "source.add_github",
        json!({"name": "solo", "repo": "someone/else"}),
    );
    a.d.wait_active("solo");
    a.d.connect().drain_graph_changed(remote_support::QUIET);
    let before = a.fake.gh.request_log().all().len();
    Cache::open(&a.d.cache_path)
        .unwrap()
        .set_remote_status("solo", "offline", None, None)
        .unwrap();

    let reply = promote(&a, ALPHA);
    let list = skipped(&reply);
    assert_eq!(list.len(), 1, "{reply}");
    assert_eq!(list[0]["source"], "solo", "{reply}");
    assert_eq!(list[0]["path"], "ref.md", "{reply}");
    assert!(
        list[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("source_offline"),
        "{reply}"
    );
    assert!(
        a.fake
            .gh
            .request_log()
            .all()
            .iter()
            .skip(before)
            .all(|r| !r.target().contains("someone/else")),
        "no request was made for the offline source: {:?}",
        a.fake
            .gh
            .request_log()
            .all()
            .iter()
            .skip(before)
            .map(|r| format!("{} {}", r.method, r.target()))
            .collect::<Vec<_>>()
    );
    let row = Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .pending_fixes(Some("solo"), None)
        .unwrap();
    assert_eq!(row.len(), 1, "{row:?}");
    a.d.close();
}

// ---- Drive ----------------------------------------------------------------

fn world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_file(
        "m1",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\nA note.\n",
    );
    d.add_file(
        "r1",
        "Ref.md",
        "text/markdown",
        Some("f-notes"),
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]] for it.\n",
    );
    d.add_file(
        "r2",
        "Locked.md",
        "text/markdown",
        Some("f-notes"),
        b"# Locked\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#^k3f9a2|the note]].\n",
    );
    d.set_view_only("r2", true);
}

fn start_drive() -> DriveDaemon {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        world,
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

#[test]
fn a_view_only_drive_file_is_skipped_and_the_other_links_are_written() {
    let rig = start_drive();
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let r = &reply["result"];
    assert_eq!(r["kind"], "drive", "{reply}");
    let list = r["skipped"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{reply}");
    assert_eq!(list[0]["path"], "My Drive/Notes/Locked.md", "{reply}");
    assert!(list[0]["reason"].as_str().unwrap().starts_with("read_only"));
    // The view-only file got no bytes; the other one is a new revision.
    assert_eq!(rig.drive.upload_count("r2"), 0);
    assert_eq!(rig.drive.upload_count("r1"), 1);
    let text = String::from_utf8(rig.drive.content("r1")).unwrap();
    assert!(text.contains("[[@notes:x.md]]"), "{text}");
    assert_eq!(
        String::from_utf8(rig.drive.content("r2")).unwrap(),
        "# Locked\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#^k3f9a2|the note]].\n"
    );
    // The row stays pending, and the entry is partial.
    let pending = Cache::open_read_only(&rig.d.cache_path)
        .unwrap()
        .pending_fixes(Some("gdrive"), None)
        .unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    rig.d.close();
}

// ---- The table: every spelling across the border ---------------------------
//
// The data-damage path: a link is rewritten in a file Tephra does not own, so
// the test holds the WHOLE file and compares every byte, not the link alone.
// Each linking file has front matter, CRLF line ends, tabs, trailing spaces,
// multibyte text, a crossing link spelled in a code fence (which is not a
// link) and no final newline. After the promote the file is exactly the same
// text with the link text swapped, and nothing else.

/// One spelling of a link: as written, and as it must read afterwards.
struct Spelling {
    label: &'static str,
    from: String,
    to: String,
}

fn spell(label: &'static str, from: impl Into<String>, to: impl Into<String>) -> Spelling {
    Spelling {
        label,
        from: from.into(),
        to: to.into(),
    }
}

/// Written in a code fence of every linking file: never a link, never touched.
const FENCED: &str =
    "[[@gdrive:My Drive/Notes/2026/x.md#Top]] and [[@gh:danrfletcher/alpha/docs/setup.md]]";

fn linking_file(title: &str, link: &str) -> String {
    format!(
        "---\ntags: [t]\n---\n# {title} \u{fc}n\u{ef} \u{2713}\r\n\r\nBefore\t{link} \u{2014} after  \r\n\r\n```\n{FENCED}\n```\n\nlast line, no newline"
    )
}

const DRIVE_P: &str = "My Drive/Notes/2026";

/// A file outside the folder (a vault note or a Drive file elsewhere) links
/// into it: every spelling the prefix, anchor, alias, block ID and embed
/// give, a multibyte path, and links that do not cross.
fn drive_outside_spellings() -> Vec<Spelling> {
    let p = DRIVE_P;
    vec![
        spell(
            "plain",
            format!("[[@gdrive:{p}/x.md]]"),
            "[[@notes:x.md]]",
        ),
        spell(
            "anchor",
            format!("[[@gdrive:{p}/x.md#Top]]"),
            "[[@notes:x.md#Top]]",
        ),
        spell(
            "alias",
            format!("[[@gdrive:{p}/x.md|the note]]"),
            "[[@notes:x.md|the note]]",
        ),
        spell(
            "anchor and alias",
            format!("[[@gdrive:{p}/x.md#Top|the note]]"),
            "[[@notes:x.md#Top|the note]]",
        ),
        spell(
            "block id",
            format!("[[@gdrive:{p}/x.md#^k3f9a2]]"),
            "[[@notes:x.md#^k3f9a2]]",
        ),
        spell(
            "block id and alias",
            format!("[[@gdrive:{p}/x.md#^k3f9a2|the block]]"),
            "[[@notes:x.md#^k3f9a2|the block]]",
        ),
        spell(
            "embed",
            format!("![[@gdrive:{p}/x.md#Top|the note]]"),
            "![[@notes:x.md#Top|the note]]",
        ),
        spell(
            "no extension",
            format!("[[@gdrive:{p}/x]]"),
            "[[@notes:x]]",
        ),
        spell(
            "nested folder",
            format!("[[@gdrive:{p}/Deep/y.md]]"),
            "[[@notes:Deep/y.md]]",
        ),
        spell(
            "multibyte and spaces",
            format!("[[@gdrive:{p}/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]"),
            "[[@notes:caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]",
        ),
        spell(
            "outside to outside, anchor and alias",
            "[[@gdrive:My Drive/Notes/Other.md#A|b]]",
            "[[@gdrive:My Drive/Notes/Other.md#A|b]]",
        ),
        spell("a link to nothing", "[[@gdrive:My Drive/Notes/Nope]]", "[[@gdrive:My Drive/Notes/Nope]]"),
        spell(
            "a sibling folder that starts with the same letters",
            "[[@gdrive:My Drive/Notes/2026-old/Old.md]]",
            "[[@gdrive:My Drive/Notes/2026-old/Old.md]]",
        ),
    ]
}

/// A file inside the folder: links to its own folder lose the parent's
/// prefix, links out of it keep working.
fn drive_inside_spellings() -> Vec<Spelling> {
    let p = DRIVE_P;
    vec![
        spell(
            "inside to inside, parent prefix, anchor and alias",
            format!("[[@gdrive:{p}/x.md#Top|the note]]"),
            "[[x#Top|the note]]",
        ),
        spell(
            "inside to inside, unprefixed",
            "[[x#Top|the note]]",
            "[[x#Top|the note]]",
        ),
        spell(
            "inside to inside, block id",
            format!("[[@gdrive:{p}/x.md#^k3f9a2]]"),
            "[[x#^k3f9a2]]",
        ),
        spell(
            "inside to inside, multibyte and spaces",
            format!("[[@gdrive:{p}/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]"),
            "[[\u{dc}n\u{ef} c\u{f8}de#\u{c7}\u{e0}|\u{fc}n\u{ef}]]",
        ),
        spell(
            "inside to outside, parent prefix",
            "[[@gdrive:My Drive/Notes/Other.md#A|b]]",
            "[[@gdrive:My Drive/Notes/Other.md#A|b]]",
        ),
        spell(
            "inside to outside, unprefixed",
            "[[Other#A|b]]",
            "[[@gdrive:Other#A|b]]",
        ),
    ]
}

fn drive_table_world(
    d: &tephra_remote::testing::FakeDrive,
    outside: &[Spelling],
    inside: &[Spelling],
) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_folder("f-deep", "Deep", Some("f-2026"));
    d.add_folder("f-cafe", "caf\u{e9} notes", Some("f-2026"));
    d.add_folder("f-old", "2026-old", Some("f-notes"));
    d.add_file(
        "m-x",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\n## Top\n\nA note ^k3f9a2\n",
    );
    d.add_file(
        "m-y",
        "y.md",
        "text/markdown",
        Some("f-deep"),
        b"# Y\n\nNo links.\n",
    );
    d.add_file(
        "m-u",
        "\u{dc}n\u{ef} c\u{f8}de.md",
        "text/markdown",
        Some("f-cafe"),
        "# \u{dc}n\u{ef}\n\n## \u{c7}\u{e0}\n".as_bytes(),
    );
    d.add_file(
        "m-o",
        "Other.md",
        "text/markdown",
        Some("f-notes"),
        b"# Other\n\n## A\n",
    );
    d.add_file(
        "m-old",
        "Old.md",
        "text/markdown",
        Some("f-old"),
        b"# Old\n",
    );
    d.add_file(
        "m-q",
        "Quiet.md",
        "text/markdown",
        Some("f-notes"),
        linking_file("Quiet", "[[@gdrive:My Drive/Notes/Other.md]]").as_bytes(),
    );
    for (n, s) in outside.iter().enumerate() {
        d.add_file(
            &format!("o{n}"),
            &format!("L{n}.md"),
            "text/markdown",
            Some("f-notes"),
            linking_file(s.label, &s.from).as_bytes(),
        );
    }
    for (n, s) in inside.iter().enumerate() {
        d.add_file(
            &format!("i{n}"),
            &format!("I{n}.md"),
            "text/markdown",
            Some("f-deep"),
            linking_file(s.label, &s.from).as_bytes(),
        );
    }
}

fn drive_text(rig: &DriveDaemon, id: &str) -> String {
    String::from_utf8(rig.drive.content(id)).expect("utf-8")
}

#[test]
fn drive_every_spelling_across_the_border_is_rewritten_and_no_other_byte_changes() {
    let outside = drive_outside_spellings();
    let inside = drive_inside_spellings();
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        |d| drive_table_world(d, &outside, &inside),
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    // A vault note per spelling: the local linking files.
    let vault = fixtures::empty_source();
    for (n, s) in outside.iter().enumerate() {
        vault.write(&format!("V{n}.md"), &linking_file(s.label, &s.from));
    }
    rig.d.ok(
        "source.register",
        json!({"name": "vault", "root": vault.root().to_string_lossy()}),
    );
    rig.d.connect().drain_graph_changed(remote_support::QUIET);

    let ids: Vec<String> = (0..outside.len())
        .map(|n| format!("o{n}"))
        .chain((0..inside.len()).map(|n| format!("i{n}")))
        .chain(["m-q".to_string(), "m-x".to_string(), "m-o".to_string()])
        .collect();
    let uploads_before: Vec<u64> = ids.iter().map(|i| rig.drive.upload_count(i)).collect();

    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": DRIVE_P}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["skipped"], json!([]), "{reply}");
    assert_eq!(reply["result"]["status"], "applied", "{reply}");

    // Every outside Drive file, every vault note and every inside file reads
    // exactly as the table says, byte for byte.
    eprintln!("FIXES {}", rig.d.ok("fix.list", json!({})));
    let mut changed = 0;
    for (n, s) in outside.iter().enumerate() {
        let want = linking_file(s.label, &s.to);
        let crossing = s.to != s.from;
        assert_eq!(
            drive_text(&rig, &format!("o{n}")),
            want,
            "drive outside, {}",
            s.label
        );
        let on_disk = std::fs::read_to_string(vault.root().join(format!("V{n}.md"))).unwrap();
        assert_eq!(on_disk, want, "vault, {}", s.label);
        changed += 2 * usize::from(crossing);
    }
    for (n, s) in inside.iter().enumerate() {
        assert_eq!(
            drive_text(&rig, &format!("i{n}")),
            linking_file(s.label, &s.to),
            "drive inside, {}",
            s.label
        );
        changed += usize::from(s.to != s.from);
    }
    assert_eq!(
        reply["result"]["files_changed"].as_u64().unwrap() as usize,
        changed,
        "{reply}"
    );

    // A file that crosses nothing, and the folder's own targets, were not
    // written at all: no new revision.
    assert_eq!(
        drive_text(&rig, "m-q"),
        linking_file("Quiet", "[[@gdrive:My Drive/Notes/Other.md]]")
    );
    let uploads_after: Vec<u64> = ids.iter().map(|i| rig.drive.upload_count(i)).collect();
    for (k, id) in ids.iter().enumerate() {
        let moved = id.starts_with('o') || id.starts_with('i');
        let expect_new = if moved {
            let n: usize = id[1..].parse().unwrap();
            let s = if id.starts_with('o') {
                &outside[n]
            } else {
                &inside[n]
            };
            u64::from(s.to != s.from)
        } else {
            0
        };
        assert_eq!(
            uploads_after[k] - uploads_before[k],
            expect_new,
            "{id}: one new revision for a changed file, none for the rest"
        );
    }

    // The spellings the engine chose still reach the same files.
    for (link, unit) in [
        ("[[@gdrive:Other]]", "@gdrive:My Drive/Notes/Other.md"),
        ("[[@notes:x.md]]", "@notes:x.md"),
        ("[[@notes:Deep/y.md]]", "@notes:Deep/y.md"),
    ] {
        let resolved = rig
            .d
            .ok_when("unit.resolve_link", json!({ "link": link }), |r| {
                r["unit"]["id"] == unit
            });
        assert_eq!(resolved["unit"]["id"], unit, "{link}: {resolved}");
    }

    // ONE entry of kind promote; nothing left pending.
    let entries = rig.d.ok("fix.list", json!({}));
    let promoted = entries
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "promote")
        .count();
    assert_eq!(promoted, 1, "{entries}");
    let pending = Cache::open_read_only(&rig.d.cache_path)
        .unwrap()
        .pending_fixes(None, None)
        .unwrap();
    assert!(pending.is_empty(), "{pending:?}");

    // A second run of the rewrite over the finished promote writes nothing:
    // by hand, through the polls, and after a restart.
    let snapshot = |rig: &DriveDaemon| -> (Vec<String>, Vec<u64>, Vec<String>, usize) {
        (
            ids.iter().map(|i| drive_text(rig, i)).collect(),
            ids.iter().map(|i| rig.drive.upload_count(i)).collect(),
            (0..outside.len())
                .map(|n| std::fs::read_to_string(vault.root().join(format!("V{n}.md"))).unwrap())
                .collect(),
            rig.d.ok("fix.list", json!({})).as_array().unwrap().len(),
        )
    };
    let done = snapshot(&rig);
    rig.d.engine.resume().expect("resume");
    rig.poll();
    rig.poll();
    assert_eq!(snapshot(&rig), done, "a retry pass wrote something");
    let rig = rig.restart_tuned(
        |_| {},
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
    );
    rig.d.wait_active("gdrive");
    rig.d.wait_active("notes");
    rig.poll();
    assert_eq!(snapshot(&rig), done, "a restart wrote something");
    rig.d.close();
}

// ---- GitHub: the same table -------------------------------------------------

const GH_P: &str = "danrfletcher/alpha";

/// A file of another repo (or a vault note) links into alpha.
fn gh_outside_spellings() -> Vec<Spelling> {
    let p = GH_P;
    vec![
        spell(
            "plain",
            format!("[[@gh:{p}/docs/setup.md]]"),
            format!("[[@{CHILD}:docs/setup.md]]"),
        ),
        spell(
            "anchor",
            format!("[[@gh:{p}/docs/setup.md#Setup]]"),
            format!("[[@{CHILD}:docs/setup.md#Setup]]"),
        ),
        spell(
            "alias",
            format!("[[@gh:{p}/docs/setup.md|the setup]]"),
            format!("[[@{CHILD}:docs/setup.md|the setup]]"),
        ),
        spell(
            "anchor and alias",
            format!("[[@gh:{p}/docs/setup.md#Setup|the setup]]"),
            format!("[[@{CHILD}:docs/setup.md#Setup|the setup]]"),
        ),
        spell(
            "block id and alias",
            format!("[[@gh:{p}/README.md#^k3f9a2|the block]]"),
            format!("[[@{CHILD}:README.md#^k3f9a2|the block]]"),
        ),
        spell(
            "embed",
            format!("![[@gh:{p}/docs/setup.md#Setup|the setup]]"),
            format!("![[@{CHILD}:docs/setup.md#Setup|the setup]]"),
        ),
        spell(
            "no extension",
            format!("[[@gh:{p}/docs/setup]]"),
            format!("[[@{CHILD}:docs/setup]]"),
        ),
        spell(
            "a code file",
            format!("[[@gh:{p}/src/lib.rs#^k3f9a2]]"),
            format!("[[@{CHILD}:src/lib.rs#^k3f9a2]]"),
        ),
        spell(
            "multibyte and spaces",
            format!("[[@gh:{p}/docs/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]"),
            format!("[[@{CHILD}:docs/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]"),
        ),
        spell(
            "another repo, anchor and alias",
            format!("[[@gh:{BETA}/README.md#B|b]]"),
            format!("[[@gh:{BETA}/README.md#B|b]]"),
        ),
        spell(
            "a repo whose name starts the same",
            "[[@gh:danrfletcher/alpha-two/README.md]]",
            "[[@gh:danrfletcher/alpha-two/README.md]]",
        ),
    ]
}

/// A file of alpha itself.
fn gh_inside_spellings() -> Vec<Spelling> {
    let p = GH_P;
    vec![
        spell(
            "inside to inside, parent prefix, anchor and alias",
            format!("[[@gh:{p}/docs/setup.md#Setup|the setup]]"),
            "[[setup#Setup|the setup]]",
        ),
        spell(
            "inside to inside, multibyte and spaces",
            format!("[[@gh:{p}/docs/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md#\u{c7}\u{e0}|\u{fc}n\u{ef}]]"),
            "[[\u{dc}n\u{ef} c\u{f8}de#\u{c7}\u{e0}|\u{fc}n\u{ef}]]",
        ),
        spell(
            "inside to outside, another repo",
            format!("[[@gh:{BETA}/README.md#B|b]]"),
            format!("[[@gh:{BETA}/README.md#B|b]]"),
        ),
    ]
}

#[test]
fn github_every_spelling_across_the_border_is_rewritten_and_no_other_byte_changes() {
    let outside = gh_outside_spellings();
    let inside = gh_inside_spellings();
    let vault = fixtures::empty_source();
    for (n, s) in outside.iter().enumerate() {
        vault.write(&format!("V{n}.md"), &linking_file(s.label, &s.from));
    }
    let a = Acct::start_with(|gh| {
        gh.put_file(
            ALPHA,
            "main",
            "docs/caf\u{e9} notes/\u{dc}n\u{ef} c\u{f8}de.md",
            "# \u{dc}n\u{ef}\n\n## \u{c7}\u{e0}\n".as_bytes(),
        );
        gh.add_repo("danrfletcher/alpha-two", "main");
        gh.put_file("danrfletcher/alpha-two", "main", "README.md", b"# Two\n");
        for (n, s) in outside.iter().enumerate() {
            gh.put_file(
                BETA,
                "main",
                &format!("notes/L{n}.md"),
                linking_file(s.label, &s.from).as_bytes(),
            );
        }
        for (n, s) in inside.iter().enumerate() {
            gh.put_file(
                ALPHA,
                "main",
                &format!("docs/I{n}.md"),
                linking_file(s.label, &s.from).as_bytes(),
            );
        }
        gh.put_file(
            BETA,
            "main",
            "notes/Quiet.md",
            linking_file("Quiet", &format!("[[@gh:{BETA}/README.md]]")).as_bytes(),
        );
    });
    a.d.ok(
        "source.register",
        json!({"name": "vault", "root": vault.root().to_string_lossy()}),
    );
    a.d.connect().drain_graph_changed(remote_support::QUIET);
    let commits_before = (a.commits(ALPHA).len(), a.commits(BETA).len());

    let reply = promote(&a, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["skipped"], json!([]), "{reply}");

    for (n, s) in outside.iter().enumerate() {
        let want = linking_file(s.label, &s.to);
        assert_eq!(
            a.file(BETA, &format!("notes/L{n}.md")),
            want,
            "github outside, {}",
            s.label
        );
        let on_disk = std::fs::read_to_string(vault.root().join(format!("V{n}.md"))).unwrap();
        assert_eq!(on_disk, want, "vault, {}", s.label);
    }
    for (n, s) in inside.iter().enumerate() {
        assert_eq!(
            a.file(ALPHA, &format!("docs/I{n}.md")),
            linking_file(s.label, &s.to),
            "github inside, {}",
            s.label
        );
    }
    assert_eq!(
        a.file(BETA, "notes/Quiet.md"),
        linking_file("Quiet", &format!("[[@gh:{BETA}/README.md]]"))
    );
    // The only writes are commits to the two repos that have a link to
    // rewrite, and one per repo (no commit for a repo with nothing to fix).
    let after = (a.commits(ALPHA).len(), a.commits(BETA).len());
    assert_eq!(after.0 - commits_before.0, 1, "one commit to alpha");
    assert_eq!(after.1 - commits_before.1, 1, "one commit to beta");
    assert_eq!(a.writes_to(COURSE), 0, "{:?}", a.writes());
    assert!(a.pending().is_empty(), "{:?}", a.pending());

    // The spellings still reach the same files.
    for (link, unit) in [
        ("[[@alpha-src:docs/setup.md]]", "@alpha-src:docs/setup.md"),
        ("[[@alpha-src:src/lib.rs]]", "@alpha-src:src/lib.rs"),
    ] {
        let resolved =
            a.d.ok_when("unit.resolve_link", json!({ "link": link }), |r| {
                r["unit"]["id"] == unit
            });
        assert_eq!(resolved["unit"]["id"], unit, "{link}: {resolved}");
    }

    // A second run over the finished promote writes nothing: by hand, by the
    // polls, and after a restart.
    let files = |a: &Acct| -> Vec<String> {
        let mut v: Vec<String> = (0..outside.len())
            .map(|n| a.file(BETA, &format!("notes/L{n}.md")))
            .chain((0..inside.len()).map(|n| a.file(ALPHA, &format!("docs/I{n}.md"))))
            .collect();
        v.extend(
            (0..outside.len())
                .map(|n| std::fs::read_to_string(vault.root().join(format!("V{n}.md"))).unwrap()),
        );
        v
    };
    let snapshot = |a: &Acct| (files(a), a.writes(), a.fixes().len());
    let done = snapshot(&a);
    a.d.engine.resume().expect("resume");
    a.sync();
    a.sync();
    assert_eq!(snapshot(&a), done, "a retry pass wrote something");
    a.d.close();
}

// ---- A write that fails halfway: partial, then the retry finishes it -------

/// A promote whose link writes are refused (`break_it` runs right before) is
/// still a promote: the child exists, no linking file was touched, the entry
/// is `partial` and its rows are pending. After `mend` a retry writes every
/// file once, byte for byte, and a further run writes nothing.
fn github_partial_then_retry(break_it: impl FnOnce(&Acct), mend: impl FnOnce(&Acct)) {
    let a = Acct::start();
    let beta_before = a.file(BETA, BETA_REF);
    let alpha_before = a.file(ALPHA, "docs/links.md");
    let commits_before = (a.commits(ALPHA).len(), a.commits(BETA).len());
    break_it(&a);

    let reply = promote(&a, ALPHA);
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(a.d.source_row(CHILD).is_some(), "the child exists");
    assert_eq!(a.file(BETA, BETA_REF), beta_before);
    assert_eq!(a.file(ALPHA, "docs/links.md"), alpha_before);
    assert_eq!(
        (a.commits(ALPHA).len(), a.commits(BETA).len()),
        commits_before,
        "nothing was committed"
    );
    let entries: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(entries.len(), 1, "{:?}", a.fixes());
    assert_eq!(entries[0]["status"], "partial", "{entries:?}");
    assert!(!a.pending().is_empty(), "the rows are kept");

    mend(&a);
    // A retry is due when the account is next read and a repo has moved.
    for _ in 0..4 {
        a.fake.gh.bump_pushed_at(ALPHA);
        a.fake.gh.bump_pushed_at(BETA);
        a.sync();
        let done = a.file(BETA, BETA_REF).contains(CHILD)
            && !a.file(ALPHA, "docs/links.md").contains("@gh:");
        if done && a.pending().is_empty() {
            break;
        }
    }
    assert_eq!(
        a.file(BETA, BETA_REF),
        beta_before.replace(&setup_link(), &format!("[[@{CHILD}:{OLD}]]"))
    );
    // alpha's own file links its own setup page: inside to inside.
    assert_eq!(
        a.file(ALPHA, "docs/links.md"),
        alpha_before.replace(&setup_link(), "[[setup]]")
    );
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    let entries: Vec<Value> = a
        .fixes()
        .into_iter()
        .filter(|f| f["kind"] == "promote")
        .collect();
    assert_eq!(entries.len(), 1, "{:?}", a.fixes());
    assert_eq!(entries[0]["status"], "applied", "{entries:?}");
    // One commit per repo, however many tries it took; a further run is a
    // no-op.
    assert_eq!(a.commits(BETA).len() - commits_before.1, 1);
    let done = (a.writes(), a.file(BETA, BETA_REF), a.fixes().len());
    a.d.engine.resume().expect("resume");
    a.fake.gh.bump_pushed_at(BETA);
    a.sync();
    assert_eq!(
        (a.writes(), a.file(BETA, BETA_REF), a.fixes().len()),
        done,
        "a retry pass over the finished promote wrote something"
    );
    a.d.close();
}

#[test]
fn github_a_rate_limit_on_the_writes_leaves_the_promote_partial_and_the_retry_finishes_it() {
    github_partial_then_retry(
        |a| {
            a.fake
                .gh
                .rate_limit_writes_for(s(1000), tephra_remote::testing::GithubLimit::RetryAfter429)
        },
        |a| {
            a.fake.gh.clear_rate_limit();
            // The daemon keeps off the account until the window it was told.
            a.clock.advance(s(1100));
        },
    );
}

#[test]
fn github_a_dropped_connection_on_the_writes_leaves_the_promote_partial_and_the_retry_finishes_it()
{
    // The server answers the writes with a 502 (what a cut connection to a
    // proxy looks like): nothing is applied.
    github_partial_then_retry(
        |a| a.fake.gh.fail_next_writes(40, 502),
        |a| a.fake.gh.clear_write_failures(),
    );
}

fn drive_partial_then_retry(break_it: impl FnOnce(&DriveDaemon), mend: impl FnOnce(&DriveDaemon)) {
    let fix_clock: &'static tephrad::fixes::ManualClock =
        Box::leak(Box::new(tephrad::fixes::ManualClock::new(1_800_000_000)));
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            fix_clock: Some(fix_clock),
            ..Tuning::default()
        },
        None,
        world,
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    let before = drive_text(&rig, "r1");
    let uploads = rig.drive.upload_count("r1");
    break_it(&rig);

    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": DRIVE_P}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(drive_text(&rig, "r1"), before, "nothing was written");
    assert_eq!(rig.drive.upload_count("r1"), uploads);
    let entries: Vec<Value> = rig
        .d
        .ok("fix.list", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "promote")
        .cloned()
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["status"], "partial", "{entries:?}");

    mend(&rig);
    for _ in 0..4 {
        fix_clock.advance(120);
        rig.poll();
        if drive_text(&rig, "r1") != before {
            break;
        }
    }
    assert_eq!(
        drive_text(&rig, "r1"),
        before.replace("[[@gdrive:My Drive/Notes/2026/x.md]]", "[[@notes:x.md]]")
    );
    assert_eq!(rig.drive.upload_count("r1"), uploads + 1, "written once");
    rig.d.close();
}

#[test]
fn drive_a_rate_limit_on_the_writes_leaves_the_promote_partial_and_the_retry_finishes_it() {
    drive_partial_then_retry(
        |rig| {
            rig.drive.rate_limit_writes_for(
                std::time::Duration::from_secs(120),
                tephra_remote::testing::DriveLimit::Status429 { retry_after: true },
            )
        },
        |rig| rig.clock.advance(std::time::Duration::from_secs(600)),
    );
}

#[test]
fn drive_a_failed_upload_leaves_the_promote_partial_and_the_retry_finishes_it() {
    drive_partial_then_retry(
        |rig| rig.drive.fail_uploads(40, 503),
        |rig| rig.drive.fail_uploads(0, 503),
    );
}

// ---- An empty folder --------------------------------------------------------

#[test]
fn an_empty_drive_folder_promotes_with_nothing_moved_and_nothing_rewritten() {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        |d| {
            world(d);
            d.add_folder("f-empty", "Empty", Some("f-notes"));
        },
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    let before = drive_text(&rig, "r1");
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "empty", "source": "gdrive", "folder": "My Drive/Notes/Empty"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["units_moved"], 0, "{reply}");
    assert_eq!(reply["result"]["skipped"], json!([]), "{reply}");
    assert_eq!(drive_text(&rig, "r1"), before);
    assert_eq!(rig.drive.upload_count("r1"), 0);
    assert_eq!(rig.d.source_row("empty").unwrap()["kind"], "drive");
    rig.d.close();
}

#[test]
fn an_empty_github_repo_promotes_with_nothing_moved_and_nothing_rewritten() {
    let a = Acct::start_with(|gh| {
        gh.add_repo("danrfletcher/hollow", "main");
    });
    let writes = a.writes();
    let reply = promote(&a, "danrfletcher/hollow");
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["units_moved"], 0, "{reply}");
    assert_eq!(a.writes(), writes, "no write was made");
    a.d.close();
}

#[test]
fn a_drive_folder_with_spaces_and_multibyte_characters_promotes_and_its_links_follow() {
    let folder = "My Drive/Notes/Caf\u{e9} \u{dc}n\u{ef} 2026";
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        |d| {
            d.add_folder("f-notes", "Notes", None);
            d.add_folder("f-cafe", "Caf\u{e9} \u{dc}n\u{ef} 2026", Some("f-notes"));
            d.add_file(
                "m1",
                "\u{c7}a va.md",
                "text/markdown",
                Some("f-cafe"),
                b"# \xc3\x87a\n",
            );
            d.add_file(
                "r1",
                "Ref.md",
                "text/markdown",
                Some("f-notes"),
                linking_file(
                    "Ref",
                    &format!("[[@gdrive:{folder}/\u{c7}a va.md#\u{c7}a|\u{fc}n\u{ef}]]"),
                )
                .as_bytes(),
            );
        },
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "cafe", "source": "gdrive", "folder": folder}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["units_moved"], 1, "{reply}");
    assert_eq!(
        drive_text(&rig, "r1"),
        linking_file("Ref", "[[@cafe:\u{c7}a va.md#\u{c7}a|\u{fc}n\u{ef}]]")
    );
    rig.d.close();
}
