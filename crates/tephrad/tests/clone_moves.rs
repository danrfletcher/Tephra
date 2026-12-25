//! A file or a clone folder of a local source that is renamed, moved,
//! promoted or unpromoted (tephra-6): the clone's row follows, and a link
//! that names the GitHub copy keeps that form and opens the local file. A
//! real daemon on a `FakeClock` against the fake GitHub; clones are
//! temporary folders with a hand-written `.git/config`, except in the
//! branch-checkout test, which runs the real `git` in one.

mod remote_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use remote_support::{Daemon, Fake, MemStore, Tuning, QUIET};
use serde_json::{json, Value};
use tephra_cache::Cache;
use tephra_remote::{AdapterOptions, FakeClock};
use tephrad::fixes::ManualClock;

const REPO: &str = "danrfletcher/Tephra";
/// A repo of the account with no local clone, whose note is fixed on GitHub.
const NOTES_REPO: &str = "danrfletcher/journal";
const README: &str = "# Readme\n\nzebrafinch, the local copy of the readme\n";
const LINK: &str = "[[@gh:danrfletcher/Tephra/README]]";

struct World {
    fake: Arc<Fake>,
    clock: Arc<FakeClock>,
    fix_clock: &'static ManualClock,
    d: Daemon,
    home: tempfile::TempDir,
}

impl World {
    /// The account source `gh` over the two repos, `journal`'s note
    /// holding `remote_note`, and no local source yet.
    fn new(remote_note: &str) -> World {
        let w = World::without_github(remote_note);
        w.d.ok("source.add_github", json!({ "name": "gh" }));
        w.d.wait_active("gh");
        w
    }

    /// The same two repos, and no source at all.
    fn without_github(remote_note: &str) -> World {
        let clock = Arc::new(FakeClock::at_epoch_2026());
        let fix_clock: &'static ManualClock = Box::leak(Box::new(ManualClock::new(1_800_000_000)));
        let fake = Fake::start_gated(clock.clone());
        fake.gh.set_login("danrfletcher");
        fake.gh.add_repo(REPO, "main");
        fake.gh
            .put_file(REPO, "main", "README.md", README.as_bytes());
        fake.gh.add_repo(NOTES_REPO, "main");
        fake.gh
            .put_file(NOTES_REPO, "main", "log.md", remote_note.as_bytes());
        let d = Daemon::start_tuned(
            &fake,
            MemStore::signed_in(),
            None,
            clock.clone(),
            AdapterOptions::default(),
            None,
            None,
            // Wired as `main.rs` wires it: the watcher's renames are
            // fixed, and a GitHub file is fixed by a commit.
            Tuning {
                fixes: true,
                fix_clock: Some(fix_clock),
                ..Tuning::default()
            },
        );
        World {
            fake,
            clock,
            fix_clock,
            d,
            home: tempfile::tempdir().expect("home"),
        }
    }

    /// Brings GitHub back and moves both clocks, so waiting fixes are
    /// retried, until the remote note reads `content`.
    fn reconnect_until_remote_reads(&self, content: &str) {
        self.fake.network_up();
        for _ in 0..400 {
            if self.remote_note() == content {
                return;
            }
            self.fix_clock.advance(7200);
            self.clock.advance(Duration::from_secs(61));
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "remote note {:?}\nfixes {}",
            self.remote_note(),
            self.d.ok("fix.list", json!({}))
        );
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.home.path().canonicalize().unwrap().join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        let file = self.path(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }

    /// Makes `rel` a clone of the repo.
    fn git_dir(&self, rel: &str) {
        self.write(
            &format!("{rel}/.git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/danrfletcher/tephra.git\n",
        );
    }

    /// Writes the files and registers the folder as the source `name`.
    fn local(&self, name: &str, files: &[(&str, &str)]) {
        for (path, content) in files {
            self.write(&format!("{name}/{path}"), content);
        }
        fs::create_dir_all(self.path(name)).unwrap();
        self.d
            .registry
            .register_and_wait(name, self.path(name))
            .expect("register");
    }

    /// Looks for clones, waits until `link` opens `unit`, and lets the
    /// pushes go quiet.
    fn ready(&self, link: &str, unit: &str) {
        self.d.registry.check_clones_now(false);
        self.wait_resolves(link, unit);
        self.d.connect().drain_graph_changed(QUIET);
    }

    fn wait_resolves(&self, link: &str, unit: &str) {
        self.d.wait_for(&format!("{link} to reach {unit}"), || {
            let reply = self.d.rpc("unit.resolve_link", json!({ "link": link }));
            (reply["result"]["unit"]["id"] == json!(unit)).then_some(())
        });
    }

    fn wait_reads(&self, rel: &str, content: &str) {
        self.d.wait_for(&format!("{rel} to read {content:?}"), || {
            (fs::read_to_string(self.path(rel)).ok()?.as_str() == content).then_some(())
        });
    }

    fn rename(&self, from: &str, to: &str) {
        fs::create_dir_all(self.path(to).parent().unwrap()).unwrap();
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    /// The rename on disk, then `link.rename_event` for it.
    fn rename_event(&self, from: &str, to: &str) {
        let (old, new) = (self.path(from), self.path(to));
        self.rename(from, to);
        self.d.ok(
            "link.rename_event",
            json!({ "old_path": old, "new_path": new }),
        );
    }

    /// The stored clones as `source:folder`.
    fn rows(&self) -> Vec<String> {
        Cache::open_read_only(&self.d.cache_path)
            .expect("cache")
            .local_clones()
            .expect("clones")
            .into_iter()
            .map(|c| format!("{}:{}", c.source, c.rel_path))
            .collect()
    }

    fn remote_note(&self) -> String {
        String::from_utf8(self.fake.gh.file(NOTES_REPO, "main", "log.md").unwrap()).unwrap()
    }

    fn wait_remote_reads(&self, content: &str) {
        for _ in 0..200 {
            if self.remote_note() == content {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "remote note {:?}\nfixes {}\nrequests {:?}",
            self.remote_note(),
            self.d.ok("fix.list", json!({})),
            self.fake.non_get_requests()
        );
    }

    fn assert_no_write_to_the_clone_repo(&self) {
        let writes = self.fake.non_get_requests();
        assert!(!writes.iter().any(|r| r.contains(REPO)), "{writes:?}");
    }

    /// Marks the repo pushed (as GitHub does for the daemon's own
    /// commit, and the fake does not) and moves the clock, so the account is polled, until both linking
    /// files' cached links name `target`.
    fn wait_indexed(&self, target: &str, links: usize) {
        self.fake.gh.bump_pushed_at(NOTES_REPO);
        self.d.wait_for("the remote note to be indexed again", || {
            self.clock.advance(Duration::from_secs(61));
            let back = self.d.ok(
                "graph.get_forward_links",
                json!({ "id": "@gh:danrfletcher/journal/log.md" }),
            );
            let note = self
                .d
                .ok("graph.get_forward_links", json!({ "id": "@notes:note.md" }));
            let raw = format!("@gh:danrfletcher/{target}\"");
            ([back, note]
                .iter()
                .filter(|v| v.to_string().contains(&raw))
                .count()
                == links)
                .then_some(())
        });
    }

    fn commits(&self) -> usize {
        self.fake.gh.commits(NOTES_REPO, "main").len()
    }
}

/// `dev` holding the clone `Tephra`, and `notes` linking into it.
fn cloned(files: &[(&str, &str)], note: &str, remote_note: &str) -> World {
    let w = World::new(remote_note);
    w.git_dir("dev/Tephra");
    w.local("dev", files);
    w.local("notes", &[("note.md", note)]);
    w.ready(LINK, "@dev:Tephra/README.md");
    w
}

#[test]
fn a_renamed_file_is_named_in_github_form() {
    let note =
        "[[@gh:danrfletcher/Tephra/README]] [[@gh:danrfletcher/Tephra/README#Readme|the readme]]\n\
                [[@gh:danrfletcher/Tephra/README.md]] `[[@gh:danrfletcher/Tephra/README]]`\n";
    let remote = "see [[@gh:danrfletcher/Tephra/README]]\n";
    let readme = format!("{README}[[@gh:danrfletcher/Tephra/README]]\n");
    let w = cloned(&[("Tephra/README.md", &readme)], note, remote);
    let before = w.commits();
    w.rename_event("dev/Tephra/README.md", "dev/Tephra/GUIDE.md");

    w.wait_reads(
        "notes/note.md",
        "[[@gh:danrfletcher/Tephra/GUIDE]] [[@gh:danrfletcher/Tephra/GUIDE#Readme|the readme]]\n\
         [[@gh:danrfletcher/Tephra/GUIDE.md]] `[[@gh:danrfletcher/Tephra/README]]`\n",
    );
    // The moved file's own link to itself.
    w.wait_reads(
        "dev/Tephra/GUIDE.md",
        &format!("{README}[[@gh:danrfletcher/Tephra/GUIDE]]\n"),
    );
    w.wait_remote_reads("see [[@gh:danrfletcher/Tephra/GUIDE]]\n");
    assert_eq!(w.commits(), before + 1);
    w.assert_no_write_to_the_clone_repo();
    w.wait_resolves("[[@gh:danrfletcher/Tephra/GUIDE]]", "@dev:Tephra/GUIDE.md");
    assert_eq!(w.rows(), ["dev:Tephra"]);
}

#[test]
fn a_renamed_clone_folder_with_one_file_keeps_the_github_link() {
    let note = format!("{LINK} [[@dev:Tephra/README]]\n");
    let w = cloned(&[("Tephra/README.md", README)], &note, "nothing\n");

    w.rename_event("dev/Tephra", "dev/Tephra2");

    w.wait_reads(
        "notes/note.md",
        &format!("{LINK} [[@dev:Tephra2/README]]\n"),
    );
    assert_eq!(w.rows(), ["dev:Tephra2"]);
    w.wait_resolves(LINK, "@dev:Tephra2/README.md");
}

#[test]
fn a_renamed_folder_takes_its_clones_and_the_graph_follows_with_nothing_to_write() {
    let w = World::new("nothing\n");
    w.git_dir("dev/é x/Tephra");
    for (folder, repo) in [("é x/Tephra-old", "old"), ("é x-old/Tephra", "beside")] {
        w.write(
            &format!("dev/{folder}/.git/config"),
            &format!("[remote \"origin\"]\n\turl = https://github.com/me/{repo}.git\n"),
        );
    }
    w.local(
        "dev",
        &[
            ("é x/Tephra/README.md", README),
            ("é x/Tephra/two.md", "two, a second file of the clone\n"),
            ("é x/Tephra-old/old.md", "old, a file of the second clone\n"),
            ("é x-old/Tephra/other.md", "other, beside the folder\n"),
        ],
    );
    w.local("notes", &[("note.md", &format!("{LINK}\n"))]);
    w.ready(LINK, "@dev:é x/Tephra/README.md");

    w.rename("dev/é x", "dev/new place");

    w.d.wait_for("the rows to follow", || {
        (w.rows()
            == [
                "dev:new place/Tephra",
                "dev:new place/Tephra-old",
                "dev:é x-old/Tephra",
            ])
        .then_some(())
    });
    w.wait_resolves(LINK, "@dev:new place/Tephra/README.md");
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));
}

#[test]
fn a_clone_folder_renamed_only_in_letter_case_moves_its_row() {
    let w = cloned(
        &[("Tephra/README.md", README)],
        &format!("{LINK}\n"),
        "nothing\n",
    );
    w.rename_event("dev/Tephra", "dev/tephra");
    assert_eq!(w.rows(), ["dev:tephra"]);
    w.wait_resolves(LINK, "@dev:tephra/README.md");
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));
}

#[test]
fn a_clone_moved_to_another_source_takes_its_row() {
    let w = World::new("nothing\n");
    w.git_dir("dev/Tephra");
    w.local(
        "dev",
        &[
            ("Tephra/README.md", README),
            ("keep.md", "a file that stays\n"),
        ],
    );
    w.local("spare", &[("s.md", "spare\n")]);
    let readme = format!("{LINK}\n");
    w.local("notes", &[("note.md", &readme)]);
    w.ready(LINK, "@dev:Tephra/README.md");

    w.rename_event("dev/Tephra", "spare/Tephra");

    w.d.wait_for("the row to follow", || {
        (w.rows() == ["spare:Tephra"]).then_some(())
    });
    w.wait_resolves(LINK, "@spare:Tephra/README.md");
    assert_eq!(w.read("notes/note.md"), readme);
}

#[test]
fn a_file_moved_out_of_the_clone_is_named_in_its_local_source() {
    let w = cloned(
        &[
            ("Tephra/README.md", README),
            ("Tephra/two.md", "two\n"),
            ("near.md", "[[@gh:danrfletcher/Tephra/README]]\n"),
        ],
        &format!("{LINK}\n"),
        &format!("{LINK}\n"),
    );
    w.rename_event("dev/Tephra/README.md", "dev/out/README.md");
    w.wait_reads("notes/note.md", "[[@dev:out/README]]\n");
    w.wait_reads("dev/near.md", "[[@dev:out/README]]\n");
    w.wait_remote_reads("[[@dev:out/README]]\n");
    assert_eq!(w.rows(), ["dev:Tephra"]);
    w.assert_no_write_to_the_clone_repo();
}

#[test]
fn a_file_moved_into_a_second_clone_is_named_in_its_local_source() {
    for second in ["dev", "spare"] {
        let w = World::new("nothing\n");
        w.git_dir("dev/Tephra");
        w.git_dir(&format!("{second}/zz/Tephra"));
        w.local("dev", &[("Tephra/README.md", README), ("k.md", "k\n")]);
        if second == "dev" {
            w.write("dev/zz/Tephra/b.md", "second clone\n");
        } else {
            w.local(second, &[("zz/Tephra/b.md", "second clone\n")]);
        }
        w.local("notes", &[("note.md", &format!("{LINK}\n"))]);
        w.ready(LINK, "@dev:Tephra/README.md");

        w.rename_event(
            "dev/Tephra/README.md",
            &format!("{second}/zz/Tephra/README.md"),
        );

        w.wait_reads(
            "notes/note.md",
            &format!("[[@{second}:zz/Tephra/README]]\n"),
        );
        assert!(w.rows().contains(&"dev:Tephra".to_string()), "{second}");
    }
}

#[test]
fn a_clone_at_the_source_root_keeps_its_row_when_a_file_moves_down() {
    let w = World::new("nothing\n");
    w.git_dir("dev");
    w.local("dev", &[("README.md", README)]);
    w.local("notes", &[("note.md", &format!("{LINK}\n"))]);
    w.ready(LINK, "@dev:README.md");

    w.rename_event("dev/README.md", "dev/docs/README.md");

    w.wait_reads("notes/note.md", "[[@gh:danrfletcher/Tephra/docs/README]]\n");
    assert_eq!(w.rows(), ["dev:"]);
}

#[test]
fn preview_proposes_what_apply_writes() {
    let w = cloned(
        &[("Tephra/README.md", README)],
        &format!("{LINK}\n"),
        "nothing\n",
    );
    let params = json!({
        "source": "dev",
        "old_path": "Tephra/README.md",
        "new_path": "Tephra/GUIDE.md",
    });
    let preview = w.d.ok("link.preview_refactor", params.clone()).to_string();
    assert!(
        preview.contains("[[@gh:danrfletcher/Tephra/GUIDE]]"),
        "{preview}"
    );
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));
    w.d.ok("link.apply_refactor", params);
    assert_eq!(
        w.read("notes/note.md"),
        "[[@gh:danrfletcher/Tephra/GUIDE]]\n"
    );
    w.assert_no_write_to_the_clone_repo();
}

#[test]
fn promote_and_unpromote_move_the_clone_row() {
    let w = cloned(
        &[("Tephra/README.md", README), ("k.md", "k\n")],
        &format!("{LINK}\n"),
        "nothing\n",
    );
    w.d.ok(
        "source.promote",
        json!({ "name": "tool", "root": w.path("dev/Tephra") }),
    );
    assert_eq!(w.rows(), ["tool:"]);
    w.wait_resolves(LINK, "@tool:README.md");
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));

    w.d.ok("source.unpromote", json!({ "name": "tool" }));
    assert_eq!(w.rows(), ["dev:Tephra"]);
    w.wait_resolves(LINK, "@dev:Tephra/README.md");
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));
}

#[test]
fn promoting_a_folder_inside_the_clone_names_its_files_in_the_new_source() {
    let link = "[[@gh:danrfletcher/Tephra/sub/inner]]";
    let w = cloned(
        &[
            ("Tephra/README.md", README),
            ("Tephra/sub/inner.md", "inner\n"),
        ],
        &format!("{LINK} {link}\n"),
        "nothing\n",
    );
    w.wait_resolves(link, "@dev:Tephra/sub/inner.md");
    w.d.ok(
        "source.promote",
        json!({ "name": "sub", "root": w.path("dev/Tephra/sub") }),
    );
    w.wait_reads("notes/note.md", &format!("{LINK} [[@sub:inner]]\n"));
    assert_eq!(w.rows(), ["dev:Tephra"]);
}

/// The real `git`, with no user or system configuration.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A clone with `main` holding `README.md` and the branch `other` holding
/// it as `GUIDE.md`, with `guide` in it.
fn two_branches(guide: &str) -> World {
    let w = World::new(&format!("{LINK}\n"));
    w.write("dev/Tephra/README.md", README);
    w.write("dev/Tephra/keep.md", "kept on both branches\n");
    let repo = w.path("dev/Tephra");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/danrfletcher/tephra.git",
        ],
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "one"]);
    git(&repo, &["checkout", "-qb", "other"]);
    git(&repo, &["mv", "README.md", "GUIDE.md"]);
    w.write("dev/Tephra/GUIDE.md", guide);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "two"]);
    git(&repo, &["checkout", "-q", "main"]);
    w.local("dev", &[]);
    w.local("notes", &[("note.md", &format!("{LINK}\n"))]);
    w.ready(LINK, "@dev:Tephra/README.md");
    w
}

#[test]
fn a_branch_checkout_that_renames_a_file_rewrites_and_restores_the_link() {
    let w = two_branches(README);
    let before = w.commits();
    let repo = w.path("dev/Tephra");

    git(&repo, &["checkout", "-q", "other"]);
    w.wait_reads("notes/note.md", "[[@gh:danrfletcher/Tephra/GUIDE]]\n");
    w.wait_remote_reads("[[@gh:danrfletcher/Tephra/GUIDE]]\n");
    assert_eq!(w.commits(), before + 1);
    // The commit is indexed before the next switch.
    w.wait_indexed("Tephra/GUIDE", 2);
    w.d.connect().drain_graph_changed(QUIET);

    git(&repo, &["checkout", "-q", "main"]);
    w.wait_reads("notes/note.md", &format!("{LINK}\n"));
    w.wait_remote_reads(&format!("{LINK}\n"));
    assert_eq!(w.commits(), before + 2);
    w.assert_no_write_to_the_clone_repo();
}

#[test]
fn a_checkout_that_also_changes_the_content_is_only_logged_as_uncertain() {
    let w = two_branches("# Guide\n\nsomething else entirely, written anew\n");
    git(&w.path("dev/Tephra"), &["checkout", "-q", "other"]);
    w.d.wait_for("an uncertain entry", || {
        let fixes: Value = w.d.ok("fix.list", json!({}));
        fixes.to_string().contains("uncertain").then_some(())
    });
    assert_eq!(w.read("notes/note.md"), format!("{LINK}\n"));
}

#[test]
fn a_move_to_another_source_names_the_file_by_where_it_lands() {
    let w = World::new("nothing\n");
    w.git_dir("dev/Tephra");
    w.write(
        "spare/journal/.git/config",
        "[remote \"origin\"]\n\turl = https://github.com/danrfletcher/journal.git\n",
    );
    let readme = format!("{README}{LINK}\n");
    w.local("dev", &[("Tephra/README.md", &readme), ("k.md", "k\n")]);
    w.local("spare", &[("journal/j.md", "j\n")]);
    w.local("notes", &[("note.md", &format!("{LINK}\n"))]);
    w.ready(LINK, "@dev:Tephra/README.md");

    // Into the primary of another repo the account covers, its own link
    // to itself included.
    w.rename_event("dev/Tephra/README.md", "spare/journal/moved.md");

    w.wait_reads("notes/note.md", "[[@gh:danrfletcher/journal/moved]]\n");
    w.wait_reads(
        "spare/journal/moved.md",
        &format!("{README}[[@gh:danrfletcher/journal/moved]]\n"),
    );
    w.assert_no_write_to_the_clone_repo();
}

/// A link in a GitHub repo and one in a local note, both waiting for or
/// reached by the same renames, made while GitHub is away. Each step is one
/// `link.rename_event`; a folder of a one-file clone that was renamed
/// arrives as a rename of that file.
fn renamed_while_offline(steps: &[(&str, &str)], name: &str, unit: &str) {
    let note = format!("{LINK}\n");
    let w = cloned(&[("Tephra/README.md", README)], &note, &note);
    w.fake.network_down();
    for (from, to) in steps {
        let (old, new) = (w.path(from), w.path(to));
        let (folder, moved) = (old.parent().unwrap(), new.parent().unwrap());
        if folder == moved {
            w.rename(from, to);
        } else {
            fs::rename(folder, moved).unwrap();
        }
        w.d.ok(
            "link.rename_event",
            json!({ "old_path": old, "new_path": new }),
        );
    }
    let want = format!("[[@gh:danrfletcher/Tephra/{name}]]\n");
    w.reconnect_until_remote_reads(&want);
    w.wait_reads("notes/note.md", &want);
    w.wait_resolves(want.trim_end(), unit);
    w.assert_no_write_to_the_clone_repo();
}

#[test]
fn a_waiting_fix_names_the_last_of_two_renames() {
    renamed_while_offline(
        &[
            ("dev/Tephra/README.md", "dev/Tephra/MID.md"),
            ("dev/Tephra/MID.md", "dev/Tephra/GUIDE.md"),
        ],
        "GUIDE",
        "@dev:Tephra/GUIDE.md",
    );
}

#[test]
fn a_waiting_fix_survives_its_one_file_clone_folder_being_renamed() {
    renamed_while_offline(
        &[
            ("dev/Tephra/README.md", "dev/Tephra/GUIDE.md"),
            ("dev/Tephra/GUIDE.md", "dev/Tephra2/GUIDE.md"),
        ],
        "GUIDE",
        "@dev:Tephra2/GUIDE.md",
    );
}

#[test]
fn a_waiting_fix_follows_folder_and_file_renames_in_turn() {
    renamed_while_offline(
        &[
            ("dev/Tephra/README.md", "dev/Tephra/MID.md"),
            ("dev/Tephra/MID.md", "dev/Tephra2/MID.md"),
            ("dev/Tephra2/MID.md", "dev/Tephra3/MID.md"),
            ("dev/Tephra3/MID.md", "dev/Tephra3/GUIDE.md"),
        ],
        "GUIDE",
        "@dev:Tephra3/GUIDE.md",
    );
}

#[test]
fn a_clone_folder_moved_on_disk_is_followed_by_the_watcher() {
    let w = cloned(
        &[
            ("Tephra/README.md", README),
            ("Tephra/two.md", "two, a second file of the clone\n"),
        ],
        &format!("{LINK} [[@dev:Tephra/README]]\n"),
        "nothing\n",
    );

    w.rename("dev/Tephra", "dev/sub/Tephra2");

    w.wait_reads(
        "notes/note.md",
        &format!("{LINK} [[@dev:sub/Tephra2/README]]\n"),
    );
    assert_eq!(w.rows(), ["dev:sub/Tephra2"]);
    w.wait_resolves(LINK, "@dev:sub/Tephra2/README.md");
    assert_eq!(w.fake.non_get_requests(), Vec::<String>::new());
}

/// `dev/Tephra` holding `docs/README.md`, linked from `notes` through the
/// GitHub source `name`: the file is renamed, and the link keeps the path
/// it has in that source.
fn renamed_under_a_github_source(w: &World, name: &str, old: &str, new: &str) {
    let link = format!("[[@{name}:{old}]]");
    w.git_dir("dev/Tephra");
    w.local("dev", &[("Tephra/docs/README.md", README)]);
    w.local("notes", &[("note.md", &format!("{link}\n"))]);
    w.ready(&link, "@dev:Tephra/docs/README.md");

    w.rename_event("dev/Tephra/docs/README.md", "dev/Tephra/docs/GUIDE.md");

    w.wait_reads("notes/note.md", &format!("[[@{name}:{new}]]\n"));
    w.wait_resolves(&format!("[[@{name}:{new}]]"), "@dev:Tephra/docs/GUIDE.md");
    w.assert_no_write_to_the_clone_repo();
}

#[test]
fn a_one_repo_source_gets_the_path_in_the_repo() {
    let w = World::without_github("nothing\n");
    w.fake
        .gh
        .put_file(REPO, "main", "docs/README.md", README.as_bytes());
    w.d.ok("source.add_github", json!({ "name": "solo", "repo": REPO }));
    w.d.wait_active("solo");
    renamed_under_a_github_source(&w, "solo", "docs/README", "docs/GUIDE");
}

#[test]
fn a_repo_folder_source_gets_the_path_below_the_folder() {
    let w = World::new("nothing\n");
    w.fake
        .gh
        .put_file(REPO, "main", "docs/README.md", README.as_bytes());
    w.fake.gh.bump_pushed_at(REPO);
    w.d.wait_for("the folder to be indexed", || {
        w.clock.advance(Duration::from_secs(61));
        let reply = w.d.rpc(
            "unit.resolve_link",
            json!({ "link": "[[@gh:danrfletcher/Tephra/docs/README]]" }),
        );
        reply["result"]["unit"]["id"].is_string().then_some(())
    });
    w.d.ok(
        "source.promote",
        json!({ "name": "part", "source": "gh", "folder": "danrfletcher/Tephra/docs" }),
    );
    w.d.wait_active("part");
    renamed_under_a_github_source(&w, "part", "README", "GUIDE");
}
