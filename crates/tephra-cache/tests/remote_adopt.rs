//! `Cache::add_whole_github_source_adopting` (tephra-3 PR-12): the adopted
//! `remote_promoted_roots` rows are written by the transaction that stores the
//! whole source, so a source is stored with every adoption or not at all.

mod common;

use tephra_cache::{
    AccountRepoRow, AdoptedRoot, NewRemoteItem, NewRemoteSource, RemoteSourceOptions,
};

fn repo(name: &str) -> AccountRepoRow {
    AccountRepoRow {
        owner: "acme".into(),
        repo: name.into(),
        default_branch: Some("main".into()),
        head_sha: Some(format!("head-{name}")),
        pushed_at: None,
        can_push: true,
        archived: false,
        fork: false,
    }
}

fn options() -> RemoteSourceOptions {
    RemoteSourceOptions {
        account: Some("acme".into()),
        include_orgs: true,
        include_forks: true,
        include_shared_drives: true,
        include_shared_with_me: true,
        subpath: None,
    }
}

fn new_gh() -> NewRemoteSource<'static> {
    NewRemoteSource {
        name: "gh",
        kind: "github",
        target: "@account",
        branch: None,
        cursor: "tok",
        now: 1,
    }
}

fn root() -> AdoptedRoot {
    AdoptedRoot {
        source: "notes".into(),
        prefix: "acme/notes".into(),
        drive_folder_id: None,
    }
}

fn count(cache: &tephra_cache::Cache, sql: &str) -> i64 {
    cache.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn the_roots_are_written_with_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    let items = [NewRemoteItem {
        path: "acme/other/a.md",
        kind: "prose",
        sha: "abc",
        size: Some(3),
        file_id: None,
        revision: None,
    }];
    cache
        .add_whole_github_source_adopting(
            &new_gh(),
            &options(),
            &items,
            &[repo("other")],
            &[root()],
            u64::MAX,
        )
        .unwrap();
    let roots = cache.remote_promoted_roots().unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(
        (
            &*roots[0].source,
            &*roots[0].parent_source,
            &*roots[0].prefix
        ),
        ("notes", "gh", "acme/notes")
    );
    assert_eq!(
        count(
            &cache,
            "SELECT count(*) FROM remote_items WHERE source='gh'"
        ),
        1
    );
}

#[test]
fn a_failed_add_leaves_no_source_and_no_root() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    // The same repo twice: the second row breaks the primary key, after the
    // source row was written and the root was queued.
    let err = cache.add_whole_github_source_adopting(
        &new_gh(),
        &options(),
        &[],
        &[repo("dup"), repo("dup")],
        &[root()],
        u64::MAX,
    );
    assert!(err.is_err(), "the duplicate repo is refused");
    for table in [
        "remote_sources",
        "remote_source_options",
        "remote_account_repos",
        "remote_promoted_roots",
    ] {
        assert_eq!(
            count(&cache, &format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
}

#[test]
fn adding_without_roots_is_the_old_call() {
    let dir = tempfile::tempdir().unwrap();
    let cache = common::open_temp_cache(&dir);
    cache
        .add_whole_github_source(&new_gh(), &options(), &[], &[repo("a")], u64::MAX)
        .unwrap();
    assert!(cache.remote_promoted_roots().unwrap().is_empty());
}
