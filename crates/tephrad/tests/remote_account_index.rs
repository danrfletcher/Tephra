//! tephra-3 PR-4 (G2, GP2, E2, E12): the first index of a whole-account
//! GitHub source reads ONE tarball per repo, at the commit the listing was
//! taken at, parses each file through the code a local file goes through
//! and drops the bytes. Real registry and RPC server against the fake
//! GitHub and its download host.
#![allow(dead_code)]

mod remote_support;

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use remote_support::{archives_under, files_under, item_rows, Daemon, Fake, TOKEN};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::testing::{GithubLimit, CODELOAD_MARKER};

/// The account: `danrfletcher` with three repos (one of them empty), and
/// one repo in each of two organisations.
fn account() -> std::sync::Arc<Fake> {
    let fake = Fake::start();
    let gh = &fake.gh;
    gh.set_login("danrfletcher");
    gh.set_org_owner("northcoders", true);
    gh.set_org_owner("nueral-dev", true);
    for (full, term) in [
        ("danrfletcher/alpha", "zebrafinch"),
        ("danrfletcher/beta", "yellowhammer"),
        ("northcoders/course", "xenops"),
        ("nueral-dev/service", "wagtail"),
    ] {
        gh.add_repo(full, "main");
        gh.put_file(
            full,
            "main",
            "README.md",
            format!("# {full}\n\nA paragraph about the {term} and [[guide]].\n").as_bytes(),
        );
        gh.put_file(
            full,
            "main",
            "docs/guide.md",
            format!("# Guide\n\nBack to [[README]]. Also {term}guide.\n").as_bytes(),
        );
        gh.put_file(
            full,
            "main",
            "src/lib.rs",
            b"pub fn one() -> u32 {\n    1\n}\n",
        );
    }
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "assets/logo.png",
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    gh.put_file(
        "danrfletcher/alpha",
        "main",
        "notes/model.md",
        b"version https://git-lfs.github.com/spec/v1\noid sha256:abc123\nsize 12345\n",
    );
    gh.put_symlink("danrfletcher/alpha", "main", "link.md", "README.md");
    gh.put_file("danrfletcher/alpha", "main", "empty.md", b"");
    gh.add_repo("danrfletcher/void", "main");
    gh.set_empty("danrfletcher/void", true);
    fake
}

fn items(d: &Daemon) -> Vec<tephra_cache::RemoteItemRow> {
    item_rows(&d.cache_path, "gh")
}

fn item<'a>(
    rows: &'a [tephra_cache::RemoteItemRow],
    path: &str,
) -> &'a tephra_cache::RemoteItemRow {
    rows.iter()
        .find(|r| r.path == path)
        .unwrap_or_else(|| panic!("{path} is listed"))
}

fn tarball_paths(fake: &Fake) -> Vec<String> {
    fake.gh
        .tarball_requests()
        .iter()
        .map(|r| r.path.clone())
        .collect()
}

fn hashed_units(d: &Daemon) -> BTreeSet<String> {
    let cache = Cache::open_read_only(&d.cache_path).unwrap();
    let mut stmt = cache
        .connection()
        .prepare("SELECT rel_path FROM units WHERE hash IS NOT NULL")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn gp2_one_tarball_per_non_empty_repo_at_the_listed_commit_then_the_source_is_active() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let row = d.wait_active("gh");
    assert_eq!(row["index_done"], row["index_total"], "{row}");
    assert_eq!(row["scope"], json!("all repos"), "{row}");

    // One request per repo that has a commit, none for `void`, at the
    // head the listing stored (never a branch name).
    let mut got = tarball_paths(&fake);
    got.sort();
    let mut want: Vec<String> = [
        "danrfletcher/alpha",
        "danrfletcher/beta",
        "northcoders/course",
        "nueral-dev/service",
    ]
    .iter()
    .map(|r| format!("/repos/{r}/tarball/{}", fake.gh.head_sha(r, "main")))
    .collect();
    want.sort();
    assert_eq!(got, want);

    // No blob and no contents read for any file of any repo.
    assert!(fake.reads().is_empty(), "{:?}", fake.reads());
    assert!(fake.non_get_requests().is_empty());

    // The three owners are folders; a block of each owner is found.
    let entries = d.entries("gh");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["rel_path"].as_str().unwrap())
        .collect();
    for owner in ["danrfletcher", "northcoders", "nueral-dev"] {
        assert!(paths.contains(&owner), "{owner} in {paths:?}");
    }
    for (term, repo) in [
        ("zebrafinch", "danrfletcher/alpha"),
        ("xenops", "northcoders/course"),
        ("wagtail", "nueral-dev/service"),
    ] {
        let hits = d.ok_when(
            "unit.search",
            json!({"query": term, "scope": "all_blocks", "limit": 10}),
            |h| h.as_array().is_some_and(|a| !a.is_empty()),
        );
        assert!(
            hits.to_string().contains(&format!("{repo}/README.md")),
            "{term}: {hits}"
        );
    }
    d.close();
}

#[test]
fn nothing_touches_the_disk_and_no_token_reaches_the_download_host() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_active("gh");
    assert!(files_under(&d.data_dir.join("remote")).is_empty());
    assert!(
        archives_under(&d.data_dir).is_empty(),
        "{:?}",
        archives_under(&d.data_dir)
    );

    // The token went to the API and to nothing else.
    let hosted = fake.gh.codeload_log().all();
    assert_eq!(hosted.len(), 4, "one download per repo with a commit");
    for r in &hosted {
        assert!(r.header("authorization").is_none(), "{}", r.path);
        for (name, value) in &r.headers {
            assert!(!value.contains(TOKEN), "token in {name}");
        }
    }
    for r in fake.gh.tarball_requests() {
        assert!(r.header("authorization").is_some_and(|a| a.contains(TOKEN)));
    }
    let row = d.source_row("gh").unwrap().to_string();
    assert!(!row.contains(TOKEN));
    d.close();
}

#[test]
fn the_files_are_written_as_a_local_file_is_and_the_rest_stay_listed_by_name() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_active("gh");

    let units = hashed_units(&d);
    for path in [
        "danrfletcher/alpha/README.md",
        "danrfletcher/alpha/docs/guide.md",
        "danrfletcher/alpha/src/lib.rs",
        "danrfletcher/alpha/empty.md",
        "northcoders/course/README.md",
        "nueral-dev/service/src/lib.rs",
    ] {
        assert!(units.contains(path), "{path} not written: {units:?}");
    }
    for path in [
        "danrfletcher/alpha/assets/logo.png",
        "danrfletcher/alpha/link.md",
        "danrfletcher/alpha/notes/model.md",
    ] {
        assert!(!units.contains(path), "{path} must not be written");
    }
    let rows = items(&d);
    assert_eq!(
        item(&rows, "danrfletcher/alpha/notes/model.md")
            .reason
            .as_deref(),
        Some("lfs_pointer")
    );
    // Listed by name, still there.
    item(&rows, "danrfletcher/alpha/assets/logo.png");
    item(&rows, "danrfletcher/alpha/link.md");
    // The empty repo is an empty folder and got no request.
    assert!(d
        .entries("gh")
        .iter()
        .any(|e| e["rel_path"] == json!("danrfletcher/void")));
    assert!(!tarball_paths(&fake).iter().any(|p| p.contains("/void/")));
    d.close();
}

#[test]
fn a_repo_whose_tarball_is_refused_is_needs_attention_and_the_rest_are_read() {
    let fake = account();
    fake.gh.refuse_tarball("danrfletcher/beta", Some(403));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let row = d.wait_active("gh");
    assert_eq!(row["status"], json!("active"), "{row}");

    let units = hashed_units(&d);
    assert!(units.contains("danrfletcher/alpha/README.md"));
    assert!(units.contains("nueral-dev/service/README.md"));
    assert!(!units.iter().any(|u| u.starts_with("danrfletcher/beta/")));
    let rows = items(&d);
    let beta = item(&rows, "danrfletcher/beta/README.md");
    assert_eq!(beta.state, "needs_attention");
    assert!(beta.reason.is_some());
    // The other repos were not marked.
    assert_ne!(
        item(&rows, "danrfletcher/alpha/README.md").state,
        "needs_attention"
    );
    d.close();
}

#[test]
fn a_download_cut_part_way_stops_the_pass_and_a_restart_reads_that_repo_again_from_scratch() {
    let fake = account();
    // Repos are read in name order: alpha whole, then beta cut after one
    // entry. northcoders and nueral-dev are never asked for.
    fake.gh.cut_next_tarball_after(usize::MAX);
    fake.gh.cut_next_tarball_after(1);
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let row = d.wait_for("gh offline", || {
        d.source_row("gh")
            .filter(|r| r["status"] == json!("offline"))
    });
    assert!(row["status"] == json!("offline"), "{row}");
    assert_eq!(tarball_paths(&fake).len(), 2, "{:?}", tarball_paths(&fake));
    let kept = d.close_keeping_data();

    fake.gh.request_log().clear();
    let d2 = Daemon::restart(&fake, kept.path());
    let row = d2.wait_active("gh");
    assert_eq!(row["index_done"], row["index_total"], "{row}");

    // alpha was finished: no request. beta was cut: asked for again, whole.
    let mut again = tarball_paths(&fake);
    again.sort();
    let mut want: Vec<String> = [
        "danrfletcher/beta",
        "northcoders/course",
        "nueral-dev/service",
    ]
    .iter()
    .map(|r| format!("/repos/{r}/tarball/{}", fake.gh.head_sha(r, "main")))
    .collect();
    want.sort();
    assert_eq!(again, want);
    let units = hashed_units(&d2);
    for path in [
        "danrfletcher/beta/README.md",
        "danrfletcher/beta/docs/guide.md",
        "danrfletcher/beta/src/lib.rs",
        "northcoders/course/README.md",
    ] {
        assert!(units.contains(path), "{path}: {units:?}");
    }
    d2.close();
}

#[test]
fn a_finished_source_asks_for_nothing_on_a_restart() {
    let fake = account();
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_active("gh");
    let kept = d.close_keeping_data();
    fake.gh.request_log().clear();
    let d2 = Daemon::restart(&fake, kept.path());
    std::thread::sleep(remote_support::QUIET);
    assert_eq!(fake.requests(), 0, "{:?}", tarball_paths(&fake));
    assert_eq!(d2.source_row("gh").unwrap()["status"], json!("active"));
    d2.close();
}

#[test]
fn a_rejected_token_stops_the_pass_with_auth_required_and_keeps_what_finished() {
    let fake = account();
    fake.gh.refuse_tarball("danrfletcher/beta", Some(401));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    let row = d.wait_for("gh auth_required", || {
        d.source_row("gh")
            .filter(|r| r["status"] == json!("auth_required"))
    });
    assert_eq!(row["status"], json!("auth_required"), "{row}");
    assert!(hashed_units(&d).contains("danrfletcher/alpha/README.md"));
    d.close();
}

#[test]
fn repos_are_read_one_at_a_time() {
    let fake = account();
    fake.gh
        .set_tarball_delay(std::time::Duration::from_millis(40));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_active("gh");
    assert_eq!(fake.gh.max_tarballs_in_flight(), 1);
    d.close();
}

#[test]
fn a_single_repo_source_still_reads_one_blob_per_file_and_no_tarball() {
    let fake = Fake::start();
    fake.atlas();
    let d = Daemon::start(&fake);
    d.add_github("g", remote_support::REPO);
    d.wait_active("g");
    assert!(tarball_paths(&fake).is_empty());
    assert_eq!(fake.reads().len(), 3);
    d.close();
}

// ---- a small account: an archived repo, a branch that moves, a limit -----------

fn two_repos() -> std::sync::Arc<Fake> {
    let fake = Fake::start();
    let gh = &fake.gh;
    gh.set_login("danrfletcher");
    for (full, term) in [
        ("danrfletcher/alpha", "zebrafinch"),
        ("danrfletcher/beta", "yellowhammer"),
        ("danrfletcher/old", "wryneck"),
    ] {
        gh.add_repo(full, "main");
        gh.put_file(
            full,
            "main",
            "README.md",
            format!("# {full}\n\nA paragraph about the {term}.\n").as_bytes(),
        );
    }
    gh.set_archived("danrfletcher/old", true);
    gh.set_can_push("danrfletcher/old", false);
    fake
}

fn search_hits(d: &Daemon, term: &str) -> String {
    d.ok(
        "unit.search",
        json!({"query": term, "scope": "all_blocks", "limit": 10}),
    )
    .to_string()
}

#[test]
fn an_archived_repo_is_read_like_any_other_and_a_repo_that_moves_on_is_read_at_the_listed_commit() {
    let fake = two_repos();
    let listed_beta = fake.gh.head_sha("danrfletcher/beta", "main");
    // The first download is slow: beta moves on after it was listed and
    // before it is read.
    fake.gh
        .set_tarball_delay(std::time::Duration::from_millis(400));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    fake.gh.put_file(
        "danrfletcher/beta",
        "main",
        "README.md",
        b"# beta\n\nA paragraph about the nightjar.\n",
    );
    assert_ne!(fake.gh.head_sha("danrfletcher/beta", "main"), listed_beta);
    d.wait_active("gh");

    assert!(
        tarball_paths(&fake).contains(&format!("/repos/danrfletcher/beta/tarball/{listed_beta}")),
        "{:?}",
        tarball_paths(&fake)
    );
    assert!(search_hits(&d, "yellowhammer").contains("danrfletcher/beta/README.md"));
    assert!(!search_hits(&d, "nightjar").contains("danrfletcher/beta"));
    // The archived repo was indexed like the others.
    assert!(search_hits(&d, "wryneck").contains("danrfletcher/old/README.md"));
    d.close();
}

#[test]
fn a_rate_limit_during_the_pass_is_waited_out_and_the_request_is_made_again() {
    let fake = two_repos();
    fake.gh
        .set_tarball_delay(std::time::Duration::from_millis(400));
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    // Lands during the first download: the next API request is limited.
    fake.gh.rate_limit_requests(1, GithubLimit::RetryAfter429);
    let row = d.wait_active("gh");
    assert_eq!(row["index_done"], row["index_total"], "{row}");
    assert_eq!(
        tarball_paths(&fake).len(),
        4,
        "three repos and one that was asked for again: {:?}",
        tarball_paths(&fake)
    );
    assert!(hashed_units(&d).contains("danrfletcher/old/README.md"));
    d.close();
}

// ---- F2: the signed URL is nowhere ------------------------------------------------

#[derive(Clone)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

fn logs() -> Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        // Events a dependency writes through the `log` crate (reqwest,
        // hyper, ...) go to the same sink: the bridge is installed first.
        tracing_log::LogTracer::init().expect("the log bridge");
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(Sink(buf.clone()))
                .finish(),
        )
        .expect("the TRACE subscriber");
        buf
    })
    .clone()
}

/// Everything that is said about a pass, read as one text each: the
/// RPC replies, the status row, the listed entries, the item rows, the
/// captured TRACE log. None may hold the signed URL, the download host or
/// the token, nor may any file of the data dir.
fn assert_the_signed_url_is_nowhere(d: &Daemon, fake: &Fake, logs: &Mutex<Vec<u8>>) {
    let mut seen = vec![
        d.ok("source.list", json!({})).to_string(),
        serde_json::to_string(&d.entries("gh")).unwrap(),
        format!("{:?}", items(d)),
        String::from_utf8_lossy(&logs.lock().unwrap()).into_owned(),
    ];
    if let Some(row) = d.source_row("gh") {
        seen.push(row.to_string());
    }
    for text in &seen {
        assert!(!text.contains(CODELOAD_MARKER), "the signed URL leaked");
        assert!(
            !text.contains(&fake.gh.codeload_url()),
            "the download host leaked"
        );
        assert!(!text.contains(TOKEN));
    }
    for rel in files_under(&d.data_dir) {
        let bytes = std::fs::read(d.data_dir.join(&rel)).unwrap_or_default();
        assert!(
            !bytes
                .windows(CODELOAD_MARKER.len())
                .any(|w| w == CODELOAD_MARKER.as_bytes()),
            "{} holds the signed URL",
            rel.display()
        );
    }
}

#[test]
fn the_log_bridge_is_in_place_so_a_dependency_that_logs_is_captured() {
    let logs = logs();
    tracing_log::log::trace!(target: "dependency_probe", "log-crate-probe-line");
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    assert!(text.contains("log-crate-probe-line"), "{text}");
}

#[test]
fn the_signed_url_is_in_no_log_reply_status_reason_or_file_even_when_a_download_is_refused() {
    let logs = logs();
    let fake = two_repos();
    // The first download is refused (an expired signature), the rest work.
    fake.gh.fail_next_codeload(1, 403);
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_active("gh");
    assert_eq!(
        fake.gh.codeload_log().all().len(),
        3,
        "the signed URL was used for every repo and the refused one"
    );
    assert_the_signed_url_is_nowhere(&d, &fake, &logs);
    // The failed repo is what the refusal says, not a failed source.
    let rows = items(&d);
    assert!(
        rows.iter().any(|r| r.state == "needs_attention"),
        "{rows:?}"
    );
    d.close();
}

#[test]
fn the_signed_url_is_in_no_log_reply_status_reason_or_file_when_the_url_has_expired() {
    let logs = logs();
    let fake = two_repos();
    // Every download is answered `410 Gone`, as a link that has run out.
    fake.gh.fail_next_codeload(3, 410);
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_for("every repo asked for", || {
        (fake.gh.codeload_log().all().len() >= 3).then_some(())
    });
    d.wait_active("gh");
    assert_the_signed_url_is_nowhere(&d, &fake, &logs);
    let rows = items(&d);
    assert!(
        rows.iter().all(|r| r.state == "needs_attention"),
        "{rows:?}"
    );
    d.close();
}

#[test]
fn the_signed_url_is_in_no_log_reply_status_reason_or_file_when_the_connection_is_cut() {
    let logs = logs();
    let fake = two_repos();
    // alpha is read whole; beta's body is cut after one entry.
    fake.gh.cut_next_tarball_after(usize::MAX);
    fake.gh.cut_next_tarball_after(1);
    let d = Daemon::start(&fake);
    d.ok("source.add_github", json!({"name": "gh"}));
    d.wait_for("gh offline", || {
        d.source_row("gh")
            .filter(|r| r["status"] == json!("offline"))
    });
    assert_eq!(fake.gh.codeload_log().all().len(), 2);
    assert_the_signed_url_is_nowhere(&d, &fake, &logs);
    d.close();
}

fn _unused(_: Value) {}
