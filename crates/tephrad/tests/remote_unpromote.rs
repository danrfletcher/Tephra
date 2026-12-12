//! tephra-3 PR-11 (G8, E6, GP7): `source.unpromote {name}` of a repo of a
//! whole-account GitHub source and of a folder of a whole Google Drive source
//! that `source.promote` made a source of its own. Real registry, RPC server
//! and fix engine against the fake servers.
//!
//! What goes back: items, units (ids kept), pins and cached files, under the
//! parent's prefix; links in every source are spelled the parent's way again;
//! the child's rows go; ONE push. What refuses (parent gone, offline,
//! indexing, queued uploads, promoted children of the child) changes nothing
//! and sends nothing.
#![allow(dead_code)]

mod account_rw_rig;
mod fixtures;
mod remote_support;

use account_rw_rig::*;
use remote_support::{exec_sql, index_snapshot, seed_queued_upload, DriveDaemon, MemStore, Tuning};
use serde_json::{json, Value};

const CHILD: &str = "alpha-src";

fn promote(a: &Acct, name: &str, folder: &str) -> Value {
    a.d.rpc(
        "source.promote",
        json!({"name": name, "source": SRC, "folder": folder}),
    )
}

/// The poll reads what the promote's commits changed, so the index has the
/// links as they are on GitHub now.
fn read_rewritten_files(a: &Acct) {
    a.fake.gh.bump_pushed_at(ALPHA);
    a.fake.gh.bump_pushed_at(BETA);
    a.sync();
}

fn unpromote(d: &remote_support::Daemon, name: &str) -> Value {
    d.rpc("source.unpromote", json!({"name": name}))
}

fn ok(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
}

fn refusal_reason(reply: &Value) -> String {
    reply["error"]["data"]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal with a reason: {reply}"))
        .to_string()
}

fn paths(cache_path: &std::path::Path, source: &str) -> Vec<String> {
    tephra_cache::Cache::open_read_only(cache_path)
        .unwrap()
        .remote_items(source)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect()
}

/// `(rel_path, id)` of every unit of `source`, by id.
fn unit_ids(cache_path: &std::path::Path, source: &str) -> Vec<(String, i64)> {
    let cache = tephra_cache::Cache::open_read_only(cache_path).unwrap();
    let mut stmt = cache
        .connection()
        .prepare(
            "SELECT u.rel_path, u.id FROM units u JOIN sources s ON s.id = u.source_id \
             WHERE s.name = ?1 ORDER BY u.id",
        )
        .unwrap();
    let rows = stmt
        .query_map([source], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    rows
}

fn count(cache_path: &std::path::Path, sql: &str) -> i64 {
    tephra_cache::Cache::open_read_only(cache_path)
        .unwrap()
        .connection()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn kept_clones(a: &Acct) -> std::path::PathBuf {
    a.d.data_dir.join("remote").join(SRC).join("kept-clones")
}

// ---- G8: the fold-back -----------------------------------------------------

#[test]
fn a_repo_folds_back_under_its_prefix_with_ids_pins_files_and_links() {
    let a = Acct::start();
    let before_beta = a.file(BETA, "notes/setup-ref.md");
    let fetched = a.fetched_path(&format!("{ALPHA}/{OLD}"));
    let bytes = std::fs::read(&fetched).unwrap();

    ok(&promote(&a, CHILD, ALPHA));
    assert_ne!(a.file(BETA, "notes/setup-ref.md"), before_beta);
    // The poll reads the rewritten files, so the index has the new links.
    read_rewritten_files(&a);
    exec_sql(
        &a.d.cache_path,
        &format!(
            "INSERT INTO remote_pins (source, path, is_folder, created_at) VALUES ('{CHILD}', '{OLD}', 0, 1795132000)"
        ),
    );
    // The child's units, by the path they will have under the parent.
    let before_units: Vec<(String, i64)> = unit_ids(&a.d.cache_path, CHILD)
        .into_iter()
        .map(|(p, id)| (format!("{ALPHA}/{p}"), id))
        .collect();
    assert!(before_units.len() >= 4, "{before_units:?}");

    let reply = unpromote(&a.d, CHILD);
    let r = ok(&reply);
    assert_eq!(r["name"], CHILD, "{reply}");
    assert_eq!(r["parent"], SRC, "{reply}");
    assert_eq!(r["folder"], ALPHA, "{reply}");
    assert_eq!(r["kept_clone_path"], Value::Null, "{reply}");
    assert_eq!(r["skipped"], json!([]), "{reply}");
    assert!(r["notices"].as_array().unwrap().is_empty(), "{reply}");
    assert!(r["units_moved"].as_u64().unwrap() >= 4, "{reply}");

    // Ids kept: the same units, the same ids, back under the prefix.
    let mut after: Vec<(String, i64)> = unit_ids(&a.d.cache_path, SRC)
        .into_iter()
        .filter(|(p, _)| p.starts_with(ALPHA))
        .collect();
    after.sort();
    let mut expected = before_units.clone();
    expected.sort();
    assert_eq!(after, expected);
    assert!(unit_ids(&a.d.cache_path, CHILD).is_empty());

    // Items back, the child's rows gone from every child table.
    assert!(paths(&a.d.cache_path, SRC).contains(&format!("{ALPHA}/{OLD}")));
    assert!(paths(&a.d.cache_path, CHILD).is_empty());
    for (table, column) in [
        ("remote_sources", "name"),
        ("remote_promoted_roots", "source"),
        ("remote_cursors", "source"),
    ] {
        let n = count(
            &a.d.cache_path,
            &format!("SELECT count(*) FROM {table} WHERE {column} = '{CHILD}'"),
        );
        assert_eq!(n, 0, "{table}");
    }
    assert!(a.d.source_row(CHILD).is_none());
    // The pin came along, under the prefix.
    let pin = count(
        &a.d.cache_path,
        &format!(
            "SELECT count(*) FROM remote_pins WHERE source = '{SRC}' AND path = '{ALPHA}/{OLD}'"
        ),
    );
    assert_eq!(pin, 1);

    // The fetched copy is where the parent keeps it, byte for byte.
    assert_eq!(std::fs::read(&fetched).unwrap(), bytes);
    assert!(!a.d.data_dir.join("remote").join(CHILD).exists());

    // Links: the note of beta is as it was before the promote.
    assert_eq!(
        a.file(BETA, "notes/setup-ref.md"),
        before_beta,
        "{reply} {:?} {:?}",
        a.pending(),
        a.fixes()
    );
    assert!(a.pending().is_empty(), "{:?}", a.pending());
    // One entry of kind unpromote.
    let n = a
        .fixes()
        .iter()
        .filter(|f| f["kind"] == "unpromote")
        .count();
    assert_eq!(n, 1, "{:?}", a.fixes());
    a.assert_no_token();
    a.d.close();
}

#[test]
fn the_parent_lists_the_repo_again_at_its_next_poll() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    ok(&unpromote(&a.d, CHILD));
    a.fake.gh.put_file(ALPHA, "main", "new.md", b"# New\n");
    a.sync();
    a.sync();
    let p = paths(&a.d.cache_path, SRC);
    assert!(p.contains(&format!("{ALPHA}/new.md")), "{p:?}");
    let listed =
        a.d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    a.d.close();
}

#[test]
fn a_restart_keeps_the_repo_in_the_parent() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    ok(&unpromote(&a.d, CHILD));
    let Acct { fake, d, .. } = a;
    let dir = d.close_keeping_data();
    let d = remote_support::Daemon::restart(&fake, dir.path());
    d.wait_active(SRC);
    assert!(d.source_row(CHILD).is_none());
    let listed = d.ok("unit.list", json!({"source": SRC, "recursive": true}));
    assert!(
        listed.to_string().contains("danrfletcher/alpha"),
        "{listed}"
    );
    d.close();
}

#[test]
fn the_parents_default_branch_wins_and_a_notice_says_so() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    exec_sql(
        &a.d.cache_path,
        &format!("UPDATE remote_sources SET branch = 'dev' WHERE name = '{CHILD}'"),
    );
    let reply = unpromote(&a.d, CHILD);
    let r = ok(&reply);
    let notices = r["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1, "{reply}");
    let text = notices[0].as_str().unwrap();
    assert!(text.contains("dev") && text.contains("main"), "{text}");
    // The parent's row for the repo is on the default branch.
    let branch: String = tephra_cache::Cache::open_read_only(&a.d.cache_path)
        .unwrap()
        .connection()
        .query_row(
            "SELECT default_branch FROM remote_account_repos WHERE source = ?1 AND owner = 'danrfletcher' AND repo = ?2",
            [SRC, "alpha"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(branch, "main");
    a.d.close();
}

#[test]
fn a_promote_then_an_unpromote_changes_only_link_spans() {
    let a = Acct::start();
    let files = [
        (ALPHA, "README.md"),
        (ALPHA, "docs/links.md"),
        (BETA, "notes/setup-ref.md"),
    ];
    let before: Vec<String> = files.iter().map(|(r, p)| a.file(r, p)).collect();
    ok(&promote(&a, CHILD, ALPHA));
    read_rewritten_files(&a);
    ok(&unpromote(&a.d, CHILD));
    for ((repo, path), old) in files.iter().zip(&before) {
        let now = a.file(repo, path);
        // Whatever differs is inside `[[...]]`.
        let strip = |s: &str| {
            let mut out = String::new();
            let mut rest = s;
            while let Some(i) = rest.find("[[") {
                out.push_str(&rest[..i]);
                match rest[i..].find("]]") {
                    Some(j) => rest = &rest[i + j + 2..],
                    None => {
                        rest = "";
                    }
                }
            }
            out.push_str(rest);
            out
        };
        assert_eq!(strip(&now), strip(old), "{repo}/{path}");
    }
    a.d.close();
}

/// G8 / C3: a note of a local source (a vault) that links into the promoted
/// repo is spelled `@child:x` by the promote and goes back to the parent's
/// `@parent:<prefix>/x` by the unpromote, anchor and alias kept.
#[test]
fn a_local_note_linking_into_the_child_is_spelled_the_parents_way_again() {
    let a = Acct::start();
    let vault = fixtures::empty_source();
    let original = format!(
        "# O\n\nSee [[@{SRC}:{ALPHA}/{OLD}]] and [[@{SRC}:{ALPHA}/{OLD}#Heading|alias]].\n"
    );
    vault.write("Outside.md", &original);
    let reply = a.d.rpc(
        "source.register",
        json!({"name": "vault", "root": vault.root().to_string_lossy()}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    // A local register answers before the folder is indexed: the promote
    // can only rewrite a link the index already holds.
    a.d.wait_indexed("vault");
    a.d.connect().drain_graph_changed(remote_support::QUIET);
    let note = vault.root().join("Outside.md");

    ok(&promote(&a, CHILD, ALPHA));
    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        format!("# O\n\nSee [[@{CHILD}:{OLD}]] and [[@{CHILD}:{OLD}#Heading|alias]].\n")
    );
    read_rewritten_files(&a);
    // The note was indexed again after the rewrite: the graph has the link
    // as the note says it now, resolved into the child.
    let edges = a.d.rpc(
        "graph.get_forward_links",
        json!({"id": "@vault:Outside.md"}),
    );
    assert_eq!(
        edges["result"][0]["to"]["resolved"],
        format!("@{CHILD}:{OLD}"),
        "{edges}"
    );
    let reply = unpromote(&a.d, CHILD);
    ok(&reply);
    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        original,
        "{reply} {:?} {:?}",
        a.pending(),
        a.fixes()
    );
    a.d.close();
}

#[test]
fn one_push_carries_the_unpromote_and_its_fixes() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    let mut client = a.d.connect();
    client.drain_graph_changed(remote_support::QUIET);
    ok(&unpromote(&a.d, CHILD));
    let pushed = client
        .next_sources_changed(std::time::Duration::from_secs(10))
        .expect("a push with sources_changed");
    assert_eq!(pushed[0]["kind"], "unpromoted", "{pushed}");
    assert_eq!(pushed[0]["name"], CHILD, "{pushed}");
    // And no second one of the same kind.
    let again = client.next_sources_changed(remote_support::QUIET);
    assert!(again.is_none(), "{again:?}");
    a.d.close();
}

// ---- E6: every blocker is refused before anything moves --------------------

/// What a refusal must leave as it was.
struct Frozen {
    index: String,
    fixes: Vec<Value>,
    files: Vec<std::path::PathBuf>,
    sources: Value,
}

fn freeze(a: &Acct) -> Frozen {
    Frozen {
        index: index_snapshot(&a.d.cache_path),
        fixes: a.fixes(),
        files: remote_support::files_under(&a.d.data_dir.join("remote")),
        sources: a.d.ok("source.list", json!({})),
    }
}

fn assert_unchanged(a: &Acct, before: &Frozen) {
    assert_eq!(index_snapshot(&a.d.cache_path), before.index);
    assert_eq!(a.fixes(), before.fixes);
    assert_eq!(
        remote_support::files_under(&a.d.data_dir.join("remote")),
        before.files
    );
    assert_eq!(a.d.ok("source.list", json!({})), before.sources);
    assert!(!kept_clones(a).exists());
}

fn set_parent_status(a: &Acct, status: &str) {
    tephra_cache::Cache::open(&a.d.cache_path)
        .unwrap()
        .set_remote_status(SRC, status, None, None)
        .unwrap();
}

fn refused_with(a: &Acct, reason: &str, needle: &str) {
    let before = freeze(a);
    let mut client = a.d.connect();
    client.drain_graph_changed(remote_support::QUIET);
    let reply = unpromote(&a.d, CHILD);
    assert_eq!(reply["error"]["code"], -32011, "{reply}");
    assert_eq!(refusal_reason(&reply), reason, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains(needle), "{message}");
    assert_unchanged(a, &before);
    assert!(
        client.next_sources_changed(remote_support::QUIET).is_none(),
        "a refusal sends no push"
    );
}

#[test]
fn an_offline_parent_refuses_and_changes_nothing() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    set_parent_status(&a, "offline");
    refused_with(&a, "source_offline", "offline");
    a.d.close();
}

#[test]
fn an_indexing_parent_refuses_and_changes_nothing() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    set_parent_status(&a, "indexing");
    refused_with(&a, "parent_indexing", "index");
    a.d.close();
}

#[test]
fn queued_uploads_refuse_with_their_count_and_change_nothing() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    seed_queued_upload(&a.d.cache_path, CHILD, "README.md");
    seed_queued_upload(&a.d.cache_path, CHILD, OLD);
    refused_with(&a, "queued_uploads", "2 edit");
    a.d.close();
}

#[test]
fn a_child_that_holds_promoted_sources_refuses_and_names_each() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    // A promoted source whose parent is the child (nothing but a whole-account
    // source can be promoted out of today, so the row is seeded).
    exec_sql(
        &a.d.cache_path,
        &format!(
            "INSERT INTO remote_sources (name, kind, target, status, created_at) \
             VALUES ('grand', 'github', '{ALPHA}/docs', 'active', 1795132000); \
             INSERT INTO remote_promoted_roots (source, parent_source, prefix) \
             VALUES ('grand', '{CHILD}', 'docs')"
        ),
    );
    refused_with(&a, "has_promoted_children", "\"grand\"");
    a.d.close();
}

#[test]
fn a_parent_that_is_gone_is_not_promoted() {
    let a = Acct::start();
    ok(&promote(&a, CHILD, ALPHA));
    let removed = a.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(removed.get("error").is_none(), "{removed}");
    let reply = unpromote(&a.d, CHILD);
    assert_eq!(refusal_reason(&reply), "not_promoted", "{reply}");
    // The child went on as a source of its own.
    assert!(a.d.source_row(CHILD).is_some());
    a.d.close();
}

/// E9 / G8: removing the parent leaves the child a standalone source with
/// its items, units and links, and no row says it was ever promoted out of
/// anything. A source added under the parent's name later is a new source:
/// it adopts the child afresh (PR-12) and nothing moves.
#[test]
fn a_child_of_a_removed_parent_is_standalone_even_when_the_name_is_used_again() {
    let a = Acct::start();
    let beta_before = a.file(BETA, "notes/setup-ref.md");
    ok(&promote(&a, CHILD, ALPHA));
    read_rewritten_files(&a);
    let beta_promoted = a.file(BETA, "notes/setup-ref.md");
    assert_ne!(beta_promoted, beta_before);
    assert!(
        beta_promoted.contains(&format!("@{CHILD}:")),
        "{beta_promoted}"
    );
    let items = paths(&a.d.cache_path, CHILD);
    let units = unit_ids(&a.d.cache_path, CHILD);
    assert!(items.len() >= 4 && units.len() >= 4, "{items:?} {units:?}");

    let removed = a.d.rpc("source.unregister", json!({"name": SRC}));
    assert!(removed.get("error").is_none(), "{removed}");

    // Nothing says the child came out of `gh` any more.
    let roots = |sql: &str| count(&a.d.cache_path, sql);
    assert_eq!(
        roots(&format!(
            "SELECT count(*) FROM remote_promoted_roots WHERE parent_source = '{SRC}'"
        )),
        0
    );
    assert_eq!(
        roots(&format!(
            "SELECT count(*) FROM remote_promoted_roots WHERE source = '{CHILD}'"
        )),
        0,
        "the child is top-level: no promoted-root row of its own either"
    );
    // The child as it was: items, units (ids kept), the links to it.
    assert!(a.d.source_row(CHILD).is_some());
    assert_eq!(paths(&a.d.cache_path, CHILD), items);
    assert_eq!(unit_ids(&a.d.cache_path, CHILD), units);
    assert_eq!(a.file(BETA, "notes/setup-ref.md"), beta_promoted);

    // A source added under the name `gh` again is a new source (PR-12): the
    // child stands inside its scope, so it takes the child in as a promoted
    // child of its own, nothing moved and no link rewritten. It does not list
    // the repo, and no row of the old parent comes back.
    let writes = a.fixes().len();
    let reply = a.d.ok("source.add_github", json!({"name": SRC}));
    assert_eq!(reply["adopted"][0]["source"], CHILD, "{reply}");
    a.d.wait_active(SRC);
    a.sync();
    a.sync();
    let listed = paths(&a.d.cache_path, SRC);
    assert!(
        listed.iter().all(|p| !p.starts_with(&format!("{ALPHA}/"))),
        "the new `gh` does not list the child's repo: {listed:?}"
    );
    assert_eq!(
        roots(&format!(
            "SELECT count(*) FROM remote_promoted_roots WHERE source = '{CHILD}' \
             AND parent_source = '{SRC}' AND prefix = '{ALPHA}'"
        )),
        1
    );
    assert_eq!(paths(&a.d.cache_path, CHILD), items);
    assert_eq!(unit_ids(&a.d.cache_path, CHILD), units);
    assert_eq!(a.file(BETA, "notes/setup-ref.md"), beta_promoted);
    assert_eq!(a.fixes().len(), writes, "the adoption wrote no entry");
    a.d.close();
}

#[test]
fn a_source_that_was_never_promoted_is_refused_as_before() {
    let a = Acct::start();
    let reply = unpromote(&a.d, SRC);
    assert_eq!(refusal_reason(&reply), "not_promoted", "{reply}");
    let unknown = unpromote(&a.d, "nobody");
    assert!(unknown.get("error").is_some(), "{unknown}");
    a.d.close();
}

// ---- GP7 / Drive -----------------------------------------------------------

fn drive_world(d: &tephra_remote::testing::FakeDrive) {
    d.add_folder("f-notes", "Notes", None);
    d.add_folder("f-2026", "2026", Some("f-notes"));
    d.add_folder("f-deep", "Deep", Some("f-2026"));
    d.add_folder("f-archive", "Archive", None);
    d.add_file(
        "m1",
        "x.md",
        "text/markdown",
        Some("f-2026"),
        b"# X\n\n## Top\n\nA note.\n",
    );
    d.add_file(
        "m2",
        "y.md",
        "text/markdown",
        Some("f-deep"),
        b"# Y\n\nSee [[@gdrive:My Drive/Notes/2026/x.md]].\n",
    );
    d.add_file(
        "r1",
        "Ref.md",
        "text/markdown",
        Some("f-notes"),
        b"# Ref\n\nSee [[@gdrive:My Drive/Notes/2026/x.md#Top|the note]].\n",
    );
}

fn start_drive() -> DriveDaemon {
    let rig = DriveDaemon::start_custom(
        MemStore::signed_in(),
        Tuning {
            fixes: true,
            ..Tuning::default()
        },
        None,
        drive_world,
    );
    rig.d.ok("source.add_drive", json!({"name": "gdrive"}));
    rig.d.wait_active("gdrive");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
    rig
}

fn promote_folder(rig: &DriveDaemon) {
    let reply = rig.d.rpc(
        "source.promote",
        json!({"name": "notes", "source": "gdrive", "folder": "My Drive/Notes/2026"}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    rig.d.connect().drain_graph_changed(remote_support::QUIET);
}

#[test]
fn a_drive_folder_folds_back_under_its_path_and_the_links_follow() {
    let rig = start_drive();
    let before = String::from_utf8(rig.drive.content("r1")).unwrap();
    promote_folder(&rig);
    assert!(String::from_utf8(rig.drive.content("r1"))
        .unwrap()
        .contains("@notes:"));

    let reply = unpromote(&rig.d, "notes");
    let r = ok(&reply);
    assert_eq!(r["folder"], "My Drive/Notes/2026", "{reply}");
    assert_eq!(r["kept_clone_path"], Value::Null, "{reply}");
    let paths = rig.paths("gdrive");
    assert!(
        paths.contains(&"My Drive/Notes/2026/x.md".to_string()),
        "{paths:?}"
    );
    assert!(
        paths.contains(&"My Drive/Notes/2026/Deep/y.md".to_string()),
        "{paths:?}"
    );
    assert!(rig.paths("notes").is_empty());
    assert!(rig.d.source_row("notes").is_none());
    // GP7: no kept-clones folder is made for a Drive folder.
    assert!(!rig
        .d
        .data_dir
        .join("remote")
        .join("gdrive")
        .join("kept-clones")
        .exists());
    // Links are the parent's again, anchor and alias kept.
    assert_eq!(String::from_utf8(rig.drive.content("r1")).unwrap(), before);
    let m2 = String::from_utf8(rig.drive.content("m2")).unwrap();
    // A link inside the folder keeps the spelling it has (the folder is the
    // same source as the file again).
    assert!(m2.contains("[[x]]") && !m2.contains("@notes"), "{m2}");
    rig.d.close();
}

#[test]
fn a_drive_folder_renamed_since_the_promote_folds_back_under_its_current_path() {
    let rig = start_drive();
    promote_folder(&rig);
    rig.drive.rename_file("f-2026", "2027");
    rig.poll();
    let reply = unpromote(&rig.d, "notes");
    let r = ok(&reply);
    assert_eq!(r["folder"], "My Drive/Notes/2027", "{reply}");
    let paths = rig.paths("gdrive");
    assert!(
        paths.contains(&"My Drive/Notes/2027/x.md".to_string()),
        "{paths:?}"
    );
    assert!(paths.iter().all(|p| !p.contains("/2026/")), "{paths:?}");
    let r1 = String::from_utf8(rig.drive.content("r1")).unwrap();
    assert!(
        r1.contains("@gdrive:My Drive/Notes/2027/x.md#Top|the note"),
        "{r1}"
    );
    rig.d.close();
}

#[test]
fn a_drive_folder_moved_since_the_promote_folds_back_under_its_new_parent() {
    let rig = start_drive();
    promote_folder(&rig);
    rig.drive.move_file("f-2026", "f-archive");
    rig.poll();
    let reply = unpromote(&rig.d, "notes");
    let r = ok(&reply);
    assert_eq!(r["folder"], "My Drive/Archive/2026", "{reply}");
    assert!(rig
        .paths("gdrive")
        .contains(&"My Drive/Archive/2026/x.md".to_string()));
    rig.d.close();
}

#[test]
fn a_drive_folder_with_queued_uploads_is_refused_and_nothing_changes() {
    let rig = start_drive();
    promote_folder(&rig);
    seed_queued_upload(&rig.d.cache_path, "notes", "x.md");
    let before = index_snapshot(&rig.d.cache_path);
    let reply = unpromote(&rig.d, "notes");
    assert_eq!(refusal_reason(&reply), "queued_uploads", "{reply}");
    assert_eq!(index_snapshot(&rig.d.cache_path), before);
    assert!(rig.d.source_row("notes").is_some());
    rig.d.close();
}
