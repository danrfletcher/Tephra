//! A link that names the GitHub copy of a skipped repo opens the file in
//! the local clone (tephra-6). A real daemon on a `FakeClock` against the
//! fake GitHub, asked over its RPC server; clones are temporary folders
//! with a hand-written `.git/config`, and passes are run with
//! `check_clones_now`.

mod remote_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use remote_support::{Daemon, Fake, MemStore, Tuning, QUIET};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::{AdapterOptions, FakeClock};

const REPO: &str = "danrfletcher/Tephra";
const BLOCK: &str = "abc123";
const README_LINK: &str = "[[@gh:danrfletcher/Tephra/README]]";

struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    d: Daemon,
    home: tempfile::TempDir,
}

impl World {
    /// The account source `gh` with the repo indexed, and the local source
    /// `notes` with these links in one note.
    fn new(links: &str) -> World {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fake = Fake::start_with_clock(clock.clone());
        fake.gh.set_login("danrfletcher");
        fake.gh.add_repo(REPO, "main");
        let readme = format!("# Readme\n\nzebrafinch ^{BLOCK}\n");
        fake.gh
            .put_file(REPO, "main", "README.md", readme.as_bytes());
        fake.gh
            .put_file(REPO, "main", "docs/Guide.md", b"# Guide\n");
        let d = Daemon::start_tuned(
            &fake,
            MemStore::signed_in(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            Tuning::default(),
        );
        let w = World {
            fake,
            clock,
            d,
            home: tempfile::tempdir().expect("home"),
        };
        w.d.ok("source.add_github", json!({ "name": "gh" }));
        w.d.wait_active("gh");
        w.local("notes", &[("note.md", links)]);
        w.d.connect().drain_graph_changed(QUIET);
        w
    }

    /// Writes the files and registers the folder as the source `name`.
    fn local(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.home.path().join(name);
        for (path, content) in files {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
        }
        self.d
            .registry
            .register_and_wait(name, dir.clone())
            .expect("register");
        dir
    }

    /// Makes `rel` of the source `dev` a clone of the repo.
    fn git_dir(&self, rel: &str) {
        let git = self.home.path().join("dev").join(rel).join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(
            git.join("config"),
            format!(
                "[remote \"origin\"]\n\turl = https://github.com/{}.git\n",
                REPO.to_lowercase()
            ),
        )
        .unwrap();
    }

    /// Takes the clone at `rel` away, its files left, and runs the two
    /// counting passes that drop its row.
    fn unclone(&self, rel: &str) {
        fs::remove_dir_all(self.home.path().join("dev").join(rel).join(".git")).unwrap();
        self.d.registry.check_clones_now(true);
        self.d.registry.check_clones_now(true);
    }

    fn resolve(&self, link: &str) -> Value {
        self.d.rpc("unit.resolve_link", json!({ "link": link }))
    }

    /// Waits (bounded) until `link` resolves to `unit`.
    fn wait_resolves(&self, link: &str, unit: &str) {
        self.d.wait_for(&format!("{link} to reach {unit}"), || {
            (self.resolve(link)["result"]["unit"]["id"] == json!(unit)).then_some(())
        });
    }

    fn assert_unresolved(&self, link: &str) {
        let reply = self.resolve(link);
        assert!(
            reply.to_string().to_lowercase().contains("unresolved"),
            "{link}: {reply}"
        );
    }

    fn cache(&self) -> Cache {
        Cache::open_read_only(&self.d.cache_path).expect("cache")
    }

    /// Every file of the local sources, `.git` folders aside, by path.
    fn local_bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n != ".git") {
                        walk(&path, out);
                    }
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.home.path(), &mut out);
        out
    }
}

#[test]
fn a_github_link_opens_the_clone_and_goes_back_on_release() {
    let links = format!(
        "{README_LINK}\n[[@dev:Tephra/README]]\n[[@gh:danrfletcher/Tephra/Draft]]\n\
         [[@gh:danrfletcher/Tephra/README#^{BLOCK}]]\n"
    );
    let w = World::new(&links);
    let github = "@gh:danrfletcher/Tephra/README.md";
    let local = "@dev:Tephra/README.md";
    // GP3
    w.wait_resolves(README_LINK, github);
    let block_link = format!("[[@gh:danrfletcher/Tephra/README#^{BLOCK}]]");
    w.wait_resolves(&block_link, github);
    w.git_dir("Tephra");
    w.local(
        "dev",
        &[
            ("Tephra/README.md", "# Readme\n\nzebrafinch, local\n"),
            ("Tephra/Draft.md", "never pushed\n"),
        ],
    );
    let before = w.local_bytes();

    // GP4
    w.d.registry.check_clones_now(false);
    w.wait_resolves(README_LINK, local);
    assert_eq!(w.local_bytes(), before, "F6 after the skip");

    // E5: on GitHub only. E17: the clone's file lacks the block.
    w.assert_unresolved("[[@gh:danrfletcher/Tephra/docs/Guide]]");
    w.assert_unresolved(&block_link);

    // G14: both forms are backlinks, and search finds the local file only.
    let back =
        w.d.ok("graph.get_backlinks", json!({ "id": local }))
            .to_string();
    assert!(back.contains("@notes:note.md"), "{back}");
    for written in [README_LINK, "[[@dev:Tephra/README]]"] {
        let target = written.trim_matches(['[', ']']);
        assert!(back.contains(target), "{target}: {back}");
    }
    let found =
        w.d.ok(
            "unit.search",
            json!({ "query": "zebrafinch", "scope": "all_blocks", "limit": 10 }),
        )
        .to_string();
    assert!(
        found.contains("@dev:") && !found.contains("@gh:"),
        "{found}"
    );

    // E18
    w.unclone("Tephra");
    w.d.wait_for("the never-pushed link to dangle", || {
        w.resolve("[[@gh:danrfletcher/Tephra/Draft]]")
            .to_string()
            .to_lowercase()
            .contains("unresolved")
            .then_some(())
    });
    assert_eq!(w.local_bytes(), before, "F6 after the release");
    w.fake
        .gh
        .put_file(REPO, "main", "Draft.md", b"now pushed\n");
    w.clock.advance(Duration::from_secs(61));
    w.wait_resolves(
        "[[@gh:danrfletcher/Tephra/Draft]]",
        "@gh:danrfletcher/Tephra/Draft.md",
    );
    w.wait_resolves(README_LINK, github);
    assert_eq!(w.local_bytes(), before, "F6 at the end");
    assert_eq!(w.fake.non_get_requests(), Vec::<String>::new());
}

#[test]
fn a_second_clone_takes_the_name_when_the_primarys_row_goes() {
    let w = World::new(README_LINK);
    w.git_dir("Tephra");
    w.git_dir("old/Tephra");
    w.local(
        "dev",
        &[
            ("Tephra/README.md", "first\n"),
            ("old/Tephra/README.md", "second\n"),
        ],
    );
    w.d.registry.check_clones_now(false);
    w.wait_resolves(README_LINK, "@dev:Tephra/README.md");

    w.unclone("Tephra");
    w.wait_resolves(README_LINK, "@dev:old/Tephra/README.md");
    assert!(w.cache().is_skipped("danrfletcher", "tephra").unwrap());
}
