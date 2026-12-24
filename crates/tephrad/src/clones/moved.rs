//! A clone folder that was renamed or moved (tephra-6): its `local_clones`
//! row follows before any link is worked out, so a GitHub-form link keeps
//! finding the file. The rename fix says where one file went; the folder
//! that moved is what its old and new paths differ by. Only `.git` is
//! read: nothing is written to disk and `git` is never run.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use tephra_cache::{Cache, CacheError, LocalCloneRow};

use super::origin::read_origin;

/// The row at `(from_source, from_rel)` is to become `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloneMove {
    pub(crate) from_source: String,
    pub(crate) from_rel: String,
    pub(crate) to: LocalCloneRow,
}

/// The `(source, folder)` pairs already looked at, old then new: a folder
/// of many files is checked once.
pub(crate) type Checked = HashSet<(String, String, String, String)>;

/// Moves the row of the innermost stored clone holding `old_path` of
/// `old_source`, now at `new_path` of `new_source` (each a file or a
/// folder), if the clone folder itself moved:
///
/// - `new_path` ends with the path `old_path` had inside the clone,
/// - the old folder, looked up by its exact spelling, has no `.git`,
/// - the folder at the new place has one, with the same `owner/repo`.
///
/// Anything else, a folder that cannot be read included, writes nothing.
/// `write` stores the move; `Ok(true)` when a row moved.
pub(crate) fn follow_moved_clone<E: From<CacheError>>(
    cache: &Cache,
    old_source: &str,
    old_path: &str,
    new_source: &str,
    new_path: &str,
    checked: &mut Checked,
    write: impl FnOnce(&CloneMove) -> Result<bool, E>,
) -> Result<bool, E> {
    let holding = cache
        .local_clones()?
        .into_iter()
        .filter(|c| c.source == old_source && below(old_path, &c.rel_path).is_some())
        .max_by_key(|c| c.rel_path.len());
    let Some(row) = holding else {
        return Ok(false);
    };
    let Some(inside) = below(old_path, &row.rel_path) else {
        return Ok(false);
    };
    let Some(new_folder) = folder_of(new_path, inside) else {
        return Ok(false);
    };
    if (old_source, row.rel_path.as_str()) == (new_source, new_folder)
        || !checked.insert((
            old_source.to_string(),
            row.rel_path.clone(),
            new_source.to_string(),
            new_folder.to_string(),
        ))
    {
        return Ok(false);
    }
    let root = |name: &str| -> Result<Option<String>, CacheError> {
        Ok(cache
            .get_source(name)?
            .filter(|s| !s.is_remote())
            .map(|s| s.path))
    };
    let (Some(old_root), Some(new_root)) = (root(old_source)?, root(new_source)?) else {
        return Ok(false);
    };
    match has_git(Path::new(&old_root), &row.rel_path) {
        Ok(false) => {}
        Ok(true) => return Ok(false),
        Err(e) => {
            tracing::debug!(source = %old_source, folder = %row.rel_path, error = %e, "clone row not moved: the old folder cannot be read");
            return Ok(false);
        }
    }
    let dir = if new_folder.is_empty() {
        Path::new(&new_root).to_path_buf()
    } else {
        Path::new(&new_root).join(new_folder)
    };
    let origin = match read_origin(&dir) {
        Ok(Some(origin)) => origin,
        Ok(None) => return Ok(false),
        Err(e) => {
            tracing::debug!(source = %new_source, folder = %new_folder, error = %e, "clone row not moved: the new folder cannot be read");
            return Ok(false);
        }
    };
    if !origin.owner.eq_ignore_ascii_case(&row.owner)
        || !origin.repo.eq_ignore_ascii_case(&row.repo)
    {
        return Ok(false);
    }
    let moved = write(&CloneMove {
        from_source: old_source.to_string(),
        from_rel: row.rel_path.clone(),
        to: LocalCloneRow {
            source: new_source.to_string(),
            rel_path: new_folder.to_string(),
            owner: row.owner.clone(),
            repo: row.repo.clone(),
            is_worktree: origin.is_worktree,
        },
    })?;
    if moved {
        tracing::info!(source = %old_source, folder = %row.rel_path, new_source = %new_source, new_folder = %new_folder, owner = %row.owner, repo = %row.repo, "local clone moved");
    }
    Ok(moved)
}

/// One logged rename of a file, `(source, path)` before and after.
pub(crate) type Hop = ((String, String), (String, String));

/// Where the first path of `hops` (a file's renames, oldest first) is
/// today, when the clone folder it was in has moved since: the stored row
/// is at the new folder, so only there does that old path still have the
/// GitHub name a link wrote. `None` when no clone folder moved.
///
/// Worked back from the clone holding the last path: a hop moved the folder
/// when both its paths end alike and the folder before it is gone (by
/// exact spelling). A hop from anywhere else came from outside the clone.
/// Only the log, the rows and folder listings are read, so it holds after
/// a restart too.
pub(crate) fn path_before_clone_moved(
    cache: &Cache,
    hops: &[Hop],
) -> Result<Option<(String, String)>, CacheError> {
    let (Some((old, _)), Some((_, end))) = (hops.first(), hops.last()) else {
        return Ok(None);
    };
    let holding = cache
        .local_clones()?
        .into_iter()
        .filter(|c| c.source == end.0 && below(&end.1, &c.rel_path).is_some())
        .max_by_key(|c| c.rel_path.len());
    let Some(row) = holding else {
        return Ok(None);
    };
    let (mut source, mut folder) = (row.source.clone(), row.rel_path.clone());
    for (from, to) in hops.iter().rev() {
        let Some(inside) = below(&to.1, &folder).filter(|_| to.0 == source) else {
            return Ok(None);
        };
        if from.0 == source && below(&from.1, &folder).is_some() {
            continue;
        }
        let Some(before) = folder_of(&from.1, inside) else {
            return Ok(None);
        };
        let Some(root) = cache.get_source(&from.0)?.filter(|s| !s.is_remote()) else {
            return Ok(None);
        };
        if !matches!(folder_exists(Path::new(&root.path), before), Ok(false)) {
            return Ok(None);
        }
        (source, folder) = (from.0.clone(), before.to_string());
    }
    let Some(inside) = below(&old.1, &folder).filter(|_| old.0 == source) else {
        return Ok(None);
    };
    let now = if row.rel_path.is_empty() {
        inside.to_string()
    } else {
        format!("{}/{inside}", row.rel_path)
    };
    let now = (row.source, now);
    Ok((now != *old).then_some(now))
}

/// The folder of `path` that holds `inside`, the path's last parts.
fn folder_of<'a>(path: &'a str, inside: &str) -> Option<&'a str> {
    if inside.is_empty() {
        Some(path)
    } else if path == inside {
        Some("")
    } else {
        path.strip_suffix(inside)?.strip_suffix('/')
    }
}

/// `path` below the folder `dir` (`""`: the root), by whole path parts;
/// empty when it is the folder.
fn below<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(dir)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

/// Whether `root` has the folder `rel`. Each part is looked for by its
/// exact spelling in its parent's listing, so a folder renamed only in
/// letter case counts as gone on a case-insensitive disk too.
fn folder_exists(root: &Path, rel: &str) -> io::Result<bool> {
    let mut dir = root.to_path_buf();
    // A root that cannot be listed says nothing about what was in it.
    fs::read_dir(&dir)?;
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        let mut found = false;
        for entry in fs::read_dir(&dir)? {
            if entry?.file_name() == part {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
        dir.push(part);
    }
    Ok(true)
}

/// Whether the folder `rel` of `root` has a `.git`.
fn has_git(root: &Path, rel: &str) -> io::Result<bool> {
    if !folder_exists(root, rel)? {
        return Ok(false);
    }
    match fs::symlink_metadata(root.join(rel).join(".git")) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tephra_cache::SourceStatus;

    struct World {
        dir: tempfile::TempDir,
        cache: Cache,
    }

    impl World {
        /// The local sources `dev` and `other`, and a clone row for each
        /// of `clones` in `dev`.
        fn new(clones: &[&str]) -> World {
            let dir = tempfile::tempdir().unwrap();
            let cache = Cache::open(dir.path().join("cache.db")).unwrap();
            for name in ["dev", "other"] {
                let root = dir.path().join(name);
                fs::create_dir_all(&root).unwrap();
                cache
                    .register_source(name, root.to_str().unwrap(), SourceStatus::Active)
                    .unwrap();
            }
            for rel in clones {
                cache.insert_local_clone(&row("dev", rel, false)).unwrap();
            }
            World { dir, cache }
        }

        fn git(&self, folder: &str, repo: &str) {
            let git = self.dir.path().join(folder).join(".git");
            fs::create_dir_all(&git).unwrap();
            fs::write(
                git.join("config"),
                format!("[remote \"origin\"]\n\turl = https://github.com/me/{repo}.git\n"),
            )
            .unwrap();
        }

        fn follow(&self, old: &str, new: (&str, &str)) -> bool {
            follow_moved_clone::<CacheError>(
                &self.cache,
                "dev",
                old,
                new.0,
                new.1,
                &mut Checked::new(),
                |m| {
                    self.cache
                        .move_local_clone(&m.from_source, &m.from_rel, &m.to)
                },
            )
            .unwrap()
        }

        fn rows(&self) -> Vec<LocalCloneRow> {
            self.cache.local_clones().unwrap()
        }
    }

    fn row(source: &str, rel_path: &str, is_worktree: bool) -> LocalCloneRow {
        LocalCloneRow {
            source: source.into(),
            rel_path: rel_path.into(),
            owner: "me".into(),
            repo: "tool".into(),
            is_worktree,
        }
    }

    #[test]
    fn a_row_moves_only_when_every_condition_holds() {
        // (case, folders with a `.git` and its repo, old path, new source
        // and path, where the row ends up)
        type Case = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
            (&'static str, &'static str),
            (&'static str, &'static str),
        );
        let stays = ("dev", "Tool");
        let cases: &[Case] = &[
            (
                "a file of a renamed folder",
                &[("dev/Tool2", "tool")],
                "Tool/a/b.md",
                ("dev", "Tool2/a/b.md"),
                ("dev", "Tool2"),
            ),
            (
                "the folder itself, to another source",
                &[("other/x y/é", "Tool")],
                "Tool",
                ("other", "x y/é"),
                ("other", "x y/é"),
            ),
            (
                "the new path ends otherwise",
                &[("dev/Tool2", "tool")],
                "Tool/a/b.md",
                ("dev", "Tool2/a/c.md"),
                stays,
            ),
            (
                "it ends with the same letters, not the same parts",
                &[("dev/Tool2", "tool")],
                "Tool/a/b.md",
                ("dev", "Tool2/xa/b.md"),
                stays,
            ),
            (
                "the old folder still has a `.git`: a copy",
                &[("dev/Tool", "tool"), ("dev/Tool2", "tool")],
                "Tool/a.md",
                ("dev", "Tool2/a.md"),
                stays,
            ),
            (
                "the new folder has no `.git`",
                &[],
                "Tool/a.md",
                ("dev", "Tool2/a.md"),
                stays,
            ),
            (
                "the new folder is of another repo",
                &[("dev/Tool2", "else")],
                "Tool/a.md",
                ("dev", "Tool2/a.md"),
                stays,
            ),
            (
                "the file is in no clone: a sibling sharing the prefix",
                &[("dev/Tool2", "tool")],
                "Tool-old/a.md",
                ("dev", "Tool2/a.md"),
                stays,
            ),
        ];
        for (case, gits, old, new, want) in cases {
            let w = World::new(&["Tool"]);
            for (folder, repo) in *gits {
                w.git(folder, repo);
            }
            let moved = w.follow(old, *new);
            assert_eq!(moved, *want != stays, "{case}");
            assert_eq!(w.rows(), vec![row(want.0, want.1, false)], "{case}");
        }
    }

    #[test]
    fn a_row_already_at_the_new_place_is_replaced_and_the_worktree_flag_read_again() {
        let w = World::new(&["Tool", "Tool2"]);
        fs::create_dir_all(w.dir.path().join("elsewhere")).unwrap();
        w.git("elsewhere", "tool");
        fs::create_dir_all(w.dir.path().join("dev/Tool2")).unwrap();
        fs::write(
            w.dir.path().join("dev/Tool2/.git"),
            format!(
                "gitdir: {}\n",
                w.dir.path().join("elsewhere/.git").display()
            ),
        )
        .unwrap();
        assert!(w.follow("Tool/a.md", ("dev", "Tool2/a.md")));
        assert_eq!(w.rows(), vec![row("dev", "Tool2", true)]);
    }

    #[test]
    fn an_old_path_is_found_where_its_clone_is_now() {
        let at = |path: &str| ("dev".to_string(), path.to_string());
        let hops = |paths: &[&str]| -> Vec<Hop> {
            paths.windows(2).map(|p| (at(p[0]), at(p[1]))).collect()
        };
        // (case, folders on disk, renames, where the first path is now)
        type Case = (
            &'static str,
            &'static [&'static str],
            &'static [&'static str],
            Option<&'static str>,
        );
        let cases: &[Case] = &[
            (
                "renamed in the clone, then the folder twice",
                &["Tool3"],
                &["Tool/a.md", "Tool/b.md", "Tool2/b.md", "Tool3/b.md"],
                Some("Tool3/a.md"),
            ),
            (
                "the folder, then renamed in the clone",
                &["Tool3"],
                &["Tool/a.md", "Tool3/a.md", "Tool3/b.md"],
                Some("Tool3/a.md"),
            ),
            (
                "the clone did not move",
                &["Tool3"],
                &["Tool3/a.md", "Tool3/b.md"],
                None,
            ),
            (
                "a file moved in from a folder that is still there",
                &["Tool3", "notes"],
                &["notes/a.md", "notes/b.md", "Tool3/b.md"],
                None,
            ),
            (
                "a file moved in under another name",
                &["Tool3"],
                &["notes/a.md", "Tool3/b.md"],
                None,
            ),
        ];
        for (case, folders, paths, want) in cases {
            let w = World::new(&["Tool3"]);
            for folder in *folders {
                fs::create_dir_all(w.dir.path().join("dev").join(folder)).unwrap();
            }
            let found = path_before_clone_moved(&w.cache, &hops(paths)).unwrap();
            assert_eq!(found, want.map(at), "{case}");
        }
    }

    #[test]
    fn a_clone_at_the_root_stays_when_a_file_moves_down() {
        let w = World::new(&[""]);
        w.git("dev", "tool");
        assert!(!w.follow("README.md", ("dev", "docs/README.md")));
        assert_eq!(w.rows(), vec![row("dev", "", false)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_leaves_the_row() {
        use std::os::unix::fs::PermissionsExt;
        for locked in ["dev/Tool", "dev/Tool2"] {
            let w = World::new(&["Tool"]);
            fs::create_dir_all(w.dir.path().join("dev/Tool")).unwrap();
            w.git("dev/Tool2", "tool");
            let path = w.dir.path().join(locked);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            let moved = w.follow("Tool/a.md", ("dev", "Tool2/a.md"));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!moved, "{locked}");
            assert_eq!(w.rows(), vec![row("dev", "Tool", false)], "{locked}");
        }
    }
}
