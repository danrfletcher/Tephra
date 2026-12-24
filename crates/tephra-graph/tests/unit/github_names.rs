//! The GitHub names of the files of local clones (tephra-6). Every graph
//! is built by `UnitGraph::build_from_cache` from a temporary cache file,
//! with the clone, source and account rows written through `tephra-cache`.

use tephra_cache::{
    AccountRepoRow, Cache, LocalCloneRow, NewRemoteItem, NewRemotePromote, NewRemoteSource,
    RemoteSourceOptions,
};
use tephra_graph::{ChangeNotification, EdgeTarget, ResolveError, ResolveResult, UnitGraph};

use crate::fixtures::{load_files_into_cache, open_temp_cache, write_file_into_cache};

const ACCOUNT: &str = "gh";
const ONE: &str = "one";
const FOLDER: &str = "docs";

struct World {
    dir: tempfile::TempDir,
    cache: Cache,
}

fn new_remote<'a>(name: &'a str, target: &'a str) -> NewRemoteSource<'a> {
    NewRemoteSource {
        name,
        kind: "github",
        target,
        branch: Some("main"),
        cursor: "c0",
        now: 1,
    }
}

fn account_row(owner: &str, repo: &str) -> AccountRepoRow {
    AccountRepoRow {
        owner: owner.to_string(),
        repo: repo.to_string(),
        default_branch: Some("main".to_string()),
        head_sha: None,
        pushed_at: None,
        can_push: true,
        archived: false,
        fork: false,
    }
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = open_temp_cache(&dir);
        World { dir, cache }
    }

    /// A local source with these files.
    fn local(&self, name: &str, files: &[(&str, &str)]) -> i64 {
        load_files_into_cache(&self.cache, name, files)
    }

    fn clone_at(&self, source: &str, rel_path: &str, repo: &str) {
        self.cache
            .insert_local_clone(&LocalCloneRow {
                source: source.to_string(),
                rel_path: rel_path.to_string(),
                owner: "danrfletcher".to_string(),
                repo: repo.to_string(),
                is_worktree: false,
            })
            .expect("clone row");
    }

    fn github_files(&self, id: i64, files: &[(&str, &str)]) {
        for (path, content) in files {
            write_file_into_cache(&self.cache, id, path, content);
        }
    }

    /// The whole-account source `gh` with a row for each repo of
    /// `danrfletcher`, spelled as given.
    fn account(&self, repos: &[&str], files: &[(&str, &str)]) {
        let id = self
            .cache
            .begin_remote_source(&new_remote(ACCOUNT, "@account"))
            .expect("account");
        for repo in repos {
            self.cache
                .upsert_account_repo(ACCOUNT, &account_row("danrfletcher", repo))
                .expect("account row");
        }
        self.github_files(id, files);
    }

    /// The source `one` of the whole repo.
    fn one_repo(&self, repo: &str, files: &[(&str, &str)]) {
        let target = format!("danrfletcher/{repo}");
        let id = self
            .cache
            .begin_remote_source(&new_remote(ONE, &target))
            .expect("one repo");
        self.github_files(id, files);
    }

    /// The source `docs` of the folder `docs` of the repo.
    fn repo_folder(&self, repo: &str, files: &[(&str, &str)]) {
        let target = format!("danrfletcher/{repo}");
        let id = self
            .cache
            .begin_whole_drive_source(
                &new_remote(FOLDER, &target),
                &RemoteSourceOptions {
                    account: None,
                    include_orgs: true,
                    include_forks: true,
                    include_shared_drives: true,
                    include_shared_with_me: true,
                    subpath: Some("docs".to_string()),
                },
            )
            .expect("repo folder");
        self.github_files(id, files);
    }

    fn graph(&self) -> UnitGraph {
        UnitGraph::build_from_cache(&self.cache).expect("build_from_cache")
    }
}

fn link(graph: &UnitGraph, raw: &str) -> Result<ResolveResult, ResolveError> {
    graph.resolve_link(raw, None)
}

fn unit_of(graph: &UnitGraph, raw: &str) -> String {
    link(graph, raw)
        .unwrap_or_else(|e| panic!("{raw}: {e:?}"))
        .unit
        .id
}

fn assert_unresolved(graph: &UnitGraph, raw: &str) {
    let got = link(graph, raw);
    assert!(
        matches!(got, Err(ResolveError::Unresolved { .. })),
        "{raw}: {got:?}"
    );
}

fn from_of(edges: Vec<tephra_graph::Edge>) -> Vec<String> {
    let mut from: Vec<String> = edges.into_iter().map(|e| e.from).collect();
    from.sort();
    from.dedup();
    from
}

const BLOCK: &str = "^aaaaaa";
const MOVED: &str = "^bbbbbb";

/// The files of a clone of the repo: `Guide` under `docs` holds one block,
/// `Other` the one that "moved" out of it.
const CLONE_FILES: &[(&str, &str)] = &[
    ("Tephra/README.md", "# readme\n"),
    ("Tephra/docs/Guide.md", "kept ^aaaaaa\n"),
    ("Tephra/docs/Other.md", "moved ^bbbbbb\n"),
    ("Tephra2/Far.md", "far\n"),
];

#[test]
fn every_source_kind_reaches_the_local_file_by_every_link_form() {
    let w = World::new();
    w.local("dev", CLONE_FILES);
    w.clone_at("dev", "Tephra", "tephra");
    let cached = &[("docs/Guide.md", "kept ^aaaaaa\n")];
    w.account(&["Tephra"], &[("danrfletcher/Tephra/docs/Guide.md", "x\n")]);
    w.one_repo("Tephra", cached);
    w.repo_folder("Tephra", &[("Guide.md", "kept ^aaaaaa\n")]);
    let graph = w.graph();
    let guide = "@dev:Tephra/docs/Guide.md";
    let other = "@dev:Tephra/docs/Other.md";

    // (source, the guide's path there without extension)
    let kinds = [
        (ACCOUNT, "danrfletcher/Tephra/docs/Guide"),
        (ONE, "docs/Guide"),
        (FOLDER, "Guide"),
    ];
    for (source, full) in kinds {
        for name in [full, "Guide"] {
            let plain = format!("[[@{source}:{name}]]");
            assert_eq!(unit_of(&graph, &plain), guide, "{plain}");

            let block = format!("[[@{source}:{name}#{BLOCK}]]");
            let got = link(&graph, &block).unwrap_or_else(|e| panic!("{block}: {e:?}"));
            assert_eq!(got.unit.id, guide, "{block}");
            assert!(!got.block.expect("block").moved, "{block}");

            let moved = format!("[[@{source}:{name}#{MOVED}]]");
            let got = link(&graph, &moved).unwrap_or_else(|e| panic!("{moved}: {e:?}"));
            assert_eq!(got.unit.id, other, "{moved}");
            assert!(got.block.expect("block").moved, "{moved}");
        }
        assert_eq!(
            graph.name_in_source(source, guide),
            Some(format!("{full}.md")),
            "{source}"
        );
    }
    assert_eq!(
        graph.name_in_source("dev", guide),
        Some("Tephra/docs/Guide.md".to_string())
    );

    // Outside the source's folder there is no name in the folder source.
    let readme = "@dev:Tephra/README.md";
    assert_eq!(unit_of(&graph, "[[@one:README]]"), readme);
    assert_unresolved(&graph, "[[@docs:README]]");
    assert_eq!(graph.name_in_source(FOLDER, readme), None);
    assert_eq!(graph.name_in_source("nowhere", readme), None);
    assert_eq!(graph.name_in_source(ONE, "@dev:no/such.md"), None);
    // `Tephra2` is not in the clone at `Tephra`.
    assert_unresolved(&graph, "[[@one:Far]]");
    assert_eq!(graph.name_in_source(ONE, "@dev:Tephra2/Far.md"), None);
}

#[test]
fn githubs_units_of_a_skipped_repo_have_no_name() {
    let w = World::new();
    w.local("dev", CLONE_FILES);
    w.account(
        &["Tephra", "Kept"],
        &[
            ("danrfletcher/Tephra/README.md", "# github\n"),
            ("danrfletcher/Tephra/OnlyGitHub.md", "o\n"),
            (
                "danrfletcher/Kept/K.md",
                "[[@gh:danrfletcher/Tephra/README]]\n",
            ),
        ],
    );
    w.one_repo("Tephra", &[("README.md", "# github\n")]);
    let github = "@gh:danrfletcher/Tephra/README.md";
    let before = w.graph();
    assert_eq!(
        unit_of(&before, "[[@gh:danrfletcher/Tephra/README]]"),
        github
    );

    w.clone_at("dev", "Tephra", "tephra");
    let graph = w.graph();
    let local = "@dev:Tephra/README.md";
    for raw in [
        "[[@gh:danrfletcher/Tephra/README]]",
        "[[@gh:README]]",
        "[[@one:README]]",
    ] {
        assert_eq!(unit_of(&graph, raw), local, "{raw}");
    }
    assert_unresolved(&graph, "[[@gh:OnlyGitHub]]");
    assert_eq!(graph.name_in_source(ACCOUNT, github), None);
    assert_eq!(graph.name_in_source(ONE, "@one:README.md"), None);
    // A repo with no clone keeps its own names.
    assert_eq!(unit_of(&graph, "[[@gh:K]]"), "@gh:danrfletcher/Kept/K.md");
}

#[test]
fn a_block_the_clone_lacks_is_unresolved() {
    let w = World::new();
    w.local("dev", &[("Tephra/README.md", "no block\n")]);
    w.clone_at("dev", "Tephra", "tephra");
    w.one_repo("Tephra", &[("README.md", "gh ^aaaaaa\n")]);
    let graph = w.graph();
    assert_unresolved(&graph, "[[@one:README#^aaaaaa]]");
    assert_eq!(unit_of(&graph, "[[@one:README]]"), "@dev:Tephra/README.md");
}

#[test]
fn a_file_belongs_to_its_innermost_clone_and_only_a_primary_names_it() {
    let w = World::new();
    // `dev/a` holds a clone of another repo inside it; `dev/b/copy` is a
    // second, deeper clone of Tephra.
    w.local(
        "dev",
        &[
            ("a/Top.md", "top\n"),
            ("a/inner/In.md", "in\n"),
            ("b/copy/Top.md", "copy\n"),
            ("b/copy/Extra.md", "extra ^bbbbbb\n"),
        ],
    );
    w.clone_at("dev", "a", "tephra");
    w.clone_at("dev", "a/inner", "lib");
    w.clone_at("dev", "b/copy", "tephra");
    // A second clone of the inner repo, which is that repo's primary.
    w.local("aaa", &[("In.md", "primary in\n")]);
    w.clone_at("aaa", "", "lib");
    w.account(&["Tephra"], &[]);
    w.one_repo("Tephra", &[]);
    let graph = w.graph();

    assert_eq!(unit_of(&graph, "[[@one:Top]]"), "@dev:a/Top.md");
    assert_unresolved(&graph, "[[@one:In]]");
    assert_unresolved(&graph, "[[@one:inner/In]]");
    assert_unresolved(&graph, "[[@gh:danrfletcher/Tephra/inner/In]]");
    assert_unresolved(&graph, "[[@one:Extra]]");
    // The moved block is only in the second clone.
    assert_unresolved(&graph, "[[@one:Top#^bbbbbb]]");
    assert_eq!(graph.name_in_source(ONE, "@dev:a/inner/In.md"), None);
    assert_eq!(graph.name_in_source(ONE, "@dev:b/copy/Top.md"), None);
}

#[test]
fn a_root_clone_names_its_files_in_githubs_spelling() {
    let w = World::new();
    w.local("tree", &[("Read/Me.md", "me\n")]);
    w.clone_at("tree", "", "mixedcase");
    w.account(&["MixedCase"], &[]);
    let graph = w.graph();
    assert_eq!(
        unit_of(&graph, "[[@gh:danrfletcher/MixedCase/Read/Me]]"),
        "@tree:Read/Me.md"
    );
    assert_unresolved(&graph, "[[@gh:danrfletcher/mixedcase/Read/Me]]");
    assert_eq!(
        graph.name_in_source(ACCOUNT, "@tree:Read/Me.md"),
        Some("danrfletcher/MixedCase/Read/Me.md".to_string())
    );
}

#[test]
fn a_clone_no_github_source_covers_adds_no_name() {
    let w = World::new();
    w.local("dev", &[("Tephra/README.md", "r\n")]);
    w.clone_at("dev", "Tephra", "tephra");
    w.account(&["Else"], &[]);
    let graph = w.graph();
    assert_unresolved(&graph, "[[@gh:README]]");
    assert_eq!(graph.name_in_source(ACCOUNT, "@dev:Tephra/README.md"), None);
}

#[test]
fn a_bare_name_tie_over_the_combined_names_is_ambiguous() {
    let w = World::new();
    w.local("dev", &[("Tephra/README.md", "r\n")]);
    w.clone_at("dev", "Tephra", "tephra");
    w.account(
        &["Tephra", "Kept"],
        &[("danrfletcher/Kept/README.md", "k\n")],
    );
    // `danrfletcher/Kept/README` is shorter than the clone's name.
    assert_eq!(
        unit_of(&w.graph(), "[[@gh:README]]"),
        "@gh:danrfletcher/Kept/README.md"
    );

    let w = World::new();
    w.local("dev", &[("Tephra/README.md", "r\n")]);
    w.clone_at("dev", "Tephra", "tephra");
    w.account(
        &["Tephra", "Kept12"],
        &[("danrfletcher/Kept12/README.md", "k\n")],
    );
    assert!(matches!(
        link(&w.graph(), "[[@gh:README]]"),
        Err(ResolveError::Ambiguous { .. })
    ));
}

#[test]
fn a_promoted_folder_has_no_name_in_the_account() {
    let w = World::new();
    w.local(
        "dev",
        &[("Tephra/README.md", "r\n"), ("Tephra/docs/Guide.md", "g\n")],
    );
    w.account(&["Tephra"], &[]);
    // The promote needs an item of the account under the folder.
    let item = NewRemoteItem {
        path: "danrfletcher/Tephra/docs/Guide.md",
        kind: "prose",
        sha: "s",
        size: Some(1),
        file_id: None,
        revision: None,
    };
    w.cache
        .fill_remote_source(ACCOUNT, &[item], 1 << 20)
        .expect("listing");
    w.cache
        .begin_remote_promote(&NewRemotePromote {
            parent: ACCOUNT,
            name: FOLDER,
            prefix: "danrfletcher/Tephra/docs",
            target: "danrfletcher/Tephra",
            drive_folder_id: None,
            shared_drive: None,
            created_at: 1,
            log: &tephra_cache::NewFixLog {
                created_at: 1,
                kind: "promote".to_string(),
                status: "applied".to_string(),
                old_source: None,
                old_path: None,
                new_source: None,
                new_path: None,
                files_changed: 0,
                detail_json: None,
            },
            pending: &[],
            fail_after: None,
        })
        .expect("promote");
    w.clone_at("dev", "Tephra", "tephra");
    let graph = w.graph();
    assert_unresolved(&graph, "[[@gh:Guide]]");
    assert_eq!(
        unit_of(&graph, "[[@docs:Guide]]"),
        "@dev:Tephra/docs/Guide.md"
    );
    assert_eq!(unit_of(&graph, "[[@gh:README]]"), "@dev:Tephra/README.md");
}

#[test]
fn backlinks_list_both_forms_and_own_github_names_are_not_another_file() {
    let w = World::new();
    w.local(
        "dev",
        &[
            ("Tephra/README.md", "r\n"),
            ("Tephra/Local.md", "[[README]]\n"),
        ],
    );
    w.local(
        "notes",
        &[(
            "n.md",
            "[[@gh:danrfletcher/Tephra/README]] [[@one:README]]\n",
        )],
    );
    w.clone_at("dev", "Tephra", "tephra");
    w.account(&["Tephra"], &[]);
    w.one_repo("Tephra", &[]);
    let readme = "@dev:Tephra/README.md";
    let graph = w.graph();
    assert_eq!(
        from_of(graph.get_backlinks(readme)),
        ["@dev:Tephra/Local.md", "@notes:n.md"]
    );
    assert!(!graph.name_in_other_source(readme));

    w.local("vault", &[("README.md", "other\n")]);
    assert!(w.graph().name_in_other_source(readme));
}

#[test]
fn edits_removals_and_additions_leave_no_stale_or_doubled_name() {
    let w = World::new();
    let dev = w.local("dev", &[("Tephra/A.md", "one ^aaaaaa\n")]);
    w.local(
        "notes",
        &[(
            "n.md",
            "[[@one:A]] [[@dev:A]] [[@one:B]] [[@one:A#^aaaaaa]]\n",
        )],
    );
    w.clone_at("dev", "Tephra", "tephra");
    w.one_repo("Tephra", &[]);
    let mut graph = w.graph();
    let a = "@dev:Tephra/A.md";
    let b = "@dev:Tephra/B.md";

    let change = |w: &World, graph: &mut UnitGraph, path: &str| {
        graph
            .apply_change_notification(
                &w.cache,
                &ChangeNotification {
                    source: "dev".to_string(),
                    rel_paths: vec![path.to_string()],
                },
            )
            .expect("apply");
    };
    let replace = |w: &World, path: &str, content: Option<&str>| {
        let unit = w.cache.get_unit_by_rel_path(dev, path).expect("lookup");
        if let Some(unit) = unit {
            w.cache.delete_unit(unit.id).expect("delete");
        }
        if let Some(content) = content {
            write_file_into_cache(&w.cache, dev, path, content);
        }
    };

    // An edit that drops the block and keeps the file.
    replace(&w, "Tephra/A.md", Some("two\n"));
    change(&w, &mut graph, "Tephra/A.md");
    assert_eq!(unit_of(&graph, "[[@one:A]]"), a);
    assert_unresolved(&graph, "[[@one:A#^aaaaaa]]");
    assert_unresolved(&graph, "[[@dev:A#^aaaaaa]]");

    replace(&w, "Tephra/A.md", None);
    change(&w, &mut graph, "Tephra/A.md");
    assert_unresolved(&graph, "[[@one:A]]");
    assert_unresolved(&graph, "[[@dev:A]]");
    assert!(graph
        .get_forward_links("@notes:n.md")
        .iter()
        .all(|e| e.to == EdgeTarget::Dangling));
    assert_eq!(from_of(graph.get_backlinks(a)), ["@notes:n.md"]);

    replace(&w, "Tephra/B.md", Some("b\n"));
    change(&w, &mut graph, "Tephra/B.md");
    assert_eq!(unit_of(&graph, "[[@one:B]]"), b);
    assert_eq!(from_of(graph.get_backlinks(b)), ["@notes:n.md"]);

    replace(&w, "Tephra/A.md", Some("three\n"));
    change(&w, &mut graph, "Tephra/A.md");
    assert_eq!(unit_of(&graph, "[[@one:A]]"), a);
    assert_eq!(unit_of(&graph, "[[@dev:A]]"), a);
}

#[test]
fn rename_backlinks_include_the_github_form() {
    let w = World::new();
    let dev = w.local("dev", &[("Tephra/docs/Old.md", "o\n")]);
    w.local("full", &[("f.md", "[[@one:docs/Old]]\n")]);
    w.local("bare", &[("b.md", "[[@one:Old]]\n")]);
    w.clone_at("dev", "Tephra", "tephra");
    w.one_repo("Tephra", &[]);
    let mut graph = w.graph();
    let old = "@dev:Tephra/docs/Old.md";
    let new = "@dev:Tephra/docs/New.md";

    let unit = w
        .cache
        .get_unit_by_rel_path(dev, "Tephra/docs/Old.md")
        .expect("lookup")
        .expect("unit");
    w.cache.delete_unit(unit.id).expect("delete");
    write_file_into_cache(&w.cache, dev, "Tephra/docs/New.md", "o\n");
    graph
        .apply_change_notification(
            &w.cache,
            &ChangeNotification {
                source: "dev".to_string(),
                rel_paths: vec![
                    "Tephra/docs/Old.md".to_string(),
                    "Tephra/docs/New.md".to_string(),
                ],
            },
        )
        .expect("apply");

    assert_eq!(
        from_of(graph.get_rename_backlinks(old, new)),
        ["@bare:b.md", "@full:f.md"]
    );
    // The dir is kept so the cache file outlives the graph's reads.
    assert!(w.dir.path().exists());
}

#[test]
fn a_path_that_is_not_indexed_yet_has_its_name_and_its_bare_check() {
    let w = World::new();
    w.local("dev", CLONE_FILES);
    w.clone_at("dev", "Tephra", "tephra");
    w.account(&["Tephra"], &[]);
    w.one_repo("Tephra", &[]);
    w.repo_folder("Tephra", &[]);
    let graph = w.graph();
    let old = "@dev:Tephra/docs/Guide.md";
    let new = "@dev:Tephra/docs/Manual.md";

    for (source, name) in [
        (ACCOUNT, "danrfletcher/Tephra/docs/Manual.md"),
        (ONE, "docs/Manual.md"),
        (FOLDER, "Manual.md"),
        ("dev", "Tephra/docs/Manual.md"),
    ] {
        assert_eq!(graph.name_in_source(source, new), Some(name.to_string()));
        assert!(graph.bare_name_reaches(source, new, old), "{source}");
    }
    assert!(graph.is_github_source(ONE));
    assert!(!graph.is_github_source("dev"));

    // A shorter file of the same bare name wins; a longer one does not,
    // and the unit that is moving does not count.
    let deeper = "@dev:Tephra/a/b/c/README.md";
    assert!(!graph.bare_name_reaches(ONE, deeper, old));
    assert!(graph.bare_name_reaches(ONE, deeper, "@dev:Tephra/README.md"));
    assert!(graph.bare_name_reaches(ONE, "@dev:Tephra/Guide.md", old));
    // Outside the clone, or the folder of the source, there is no name.
    let outside = "@dev:Tephra2/Manual.md";
    assert_eq!(graph.name_in_source(ONE, outside), None);
    assert!(!graph.bare_name_reaches(ONE, outside, old));
    let above = "@dev:Tephra/Manual.md";
    assert_eq!(graph.name_in_source(FOLDER, above), None);
    assert_eq!(graph.name_in_source(ONE, "@nowhere:Manual.md"), None);
}
