//! The folder of a repo a promoted source is limited to (ticket tephra-3,
//! PR-10): `source.promote` of `@gh:danrfletcher/atlas/docs` makes a GitHub
//! source whose target is `danrfletcher/atlas` and whose `subpath` is `docs`.
//!
//! Everything that is specific to such a source is a path rule, and the
//! rules are here, pure, so one test table covers them:
//!
//! - [`split`]: the text of a promote, `owner/repo[/folder]`, into its
//!   parts;
//! - [`strip`]: a path of the repo's tree, as the source's relative path
//!   (the poll keeps only what is under the folder, whole segments only:
//!   `docs-old/x.md` is not under `docs`);
//! - [`join`]: a relative path of the source, as the path in the repo's tree
//!   (`api/x.md` is `docs/api/x.md`), refused before it is joined when it
//!   could leave the folder.
//!
//! A source with a subpath has no clone slot (E8): [`content_root`] is where
//! its cached files are, and clone sync never looks there.

use std::path::PathBuf;

use tephra_cache::RemoteSourceRow;

use crate::remote_github::{RemoteHub, TreeItem, GITHUB_KIND};

/// What the text of a promote names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Split {
    /// `owner` and nothing else.
    Owner(String),
    /// `owner/repo`: a whole repo.
    Repo { owner: String, repo: String },
    /// `owner/repo/folder`: the folder, in forward slashes, no trailing
    /// slash (`docs/api`).
    Folder {
        owner: String,
        repo: String,
        folder: String,
    },
}

/// Why the text of a promote is no path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadText {
    /// Empty, or a control character in it (a NUL included).
    Empty,
    /// An empty, `.` or `..` name between two slashes.
    BadName,
}

/// The names of a path text: leading and trailing `/` are dropped; no empty
/// name, no `.` or `..`, no control character.
pub fn names(text: &str) -> Result<Vec<String>, BadText> {
    let trimmed = text.trim().trim_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(BadText::Empty);
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(BadText::BadName);
        }
        parts.push(part.to_string());
    }
    Ok(parts)
}

/// Splits `owner/repo/rest` into the owner, the repo and the folder.
/// `docs` and `docs/` are one folder; an empty rest is a whole repo.
pub fn split(text: &str) -> Result<Split, BadText> {
    let parts = names(text)?;
    Ok(match parts.as_slice() {
        [owner] => Split::Owner(owner.clone()),
        [owner, repo] => Split::Repo {
            owner: owner.clone(),
            repo: repo.clone(),
        },
        [owner, repo, rest @ ..] => Split::Folder {
            owner: owner.clone(),
            repo: repo.clone(),
            folder: rest.join("/"),
        },
        [] => return Err(BadText::Empty),
    })
}

/// `path` of the repo's tree as the relative path of a source limited to
/// `subpath`: `None` when it is not under it. Whole segments only, so
/// `docs-old/x.md` and `docs` itself (a file) are not under `docs`.
pub fn strip<'a>(subpath: &str, path: &'a str) -> Option<&'a str> {
    let rest = path.strip_prefix(subpath)?.strip_prefix('/')?;
    (!rest.is_empty()).then_some(rest)
}

/// The items of a repo's tree that a source limited to `subpath` keeps, with
/// the folder taken off their paths. Whole segments only; the folder's own
/// name is no file. With no subpath the items are returned as they are.
pub(crate) fn limit_items(items: Vec<TreeItem>, subpath: Option<&str>) -> Vec<TreeItem> {
    let Some(subpath) = subpath else {
        return items;
    };
    items
        .into_iter()
        .filter_map(|mut item| {
            item.path = strip(subpath, &item.path)?.to_string();
            Some(item)
        })
        .collect()
}

/// Why a relative path was not joined to a subpath.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadRel {
    /// Empty.
    Empty,
    /// Starts with `/`.
    Absolute,
    /// A NUL or a backslash in it.
    Forbidden,
    /// An empty, `.` or `..` name in it.
    BadName,
}

impl std::fmt::Display for BadRel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BadRel::Empty => "the path is empty",
            BadRel::Absolute => "the path starts with a slash",
            BadRel::Forbidden => "the path has a NUL or a backslash in it",
            BadRel::BadName => "the path has an empty, \".\" or \"..\" name in it",
        })
    }
}

/// The relative path `rel` of a source limited to `subpath`, as its path in
/// the repo's tree: `docs` and `api/x.md` give `docs/api/x.md`. A path that
/// could leave the folder is refused BEFORE it is joined.
pub fn join(subpath: &str, rel: &str) -> Result<String, BadRel> {
    if rel.is_empty() {
        return Err(BadRel::Empty);
    }
    if rel.starts_with('/') {
        return Err(BadRel::Absolute);
    }
    if rel.contains(['\0', '\\']) {
        return Err(BadRel::Forbidden);
    }
    if rel
        .split('/')
        .any(|name| name.is_empty() || name == "." || name == "..")
    {
        return Err(BadRel::BadName);
    }
    Ok(format!("{}/{rel}", subpath.trim_end_matches('/')))
}

/// `rel` of a source as its path in the repo's tree: joined to the subpath
/// when the source has one, as it is when it has not.
pub fn repo_path(subpath: Option<&str>, rel: &str) -> Result<String, BadRel> {
    match subpath {
        Some(sub) => join(sub, rel),
        None => Ok(rel.to_string()),
    }
}

/// Whether `source` is a GitHub source limited to a folder of its repo.
pub fn is_subfolder(source: &RemoteSourceRow) -> bool {
    source.kind == GITHUB_KIND && source.subpath.is_some()
}

/// Where the cached files of `source` are: `<cache dir>/clone` for a GitHub
/// source that is a whole repo (the folder a git clone can be put in), the
/// cache dir itself for a Drive source and for a folder of a repo, which has
/// no clone slot.
pub fn content_root(hub: &RemoteHub, source: &RemoteSourceRow) -> PathBuf {
    let dir = hub.cache_dir(&source.name);
    if source.kind == GITHUB_KIND && source.subpath.is_none() {
        dir.join("clone")
    } else {
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(owner: &str, repo: &str, folder: &str) -> Split {
        Split::Folder {
            owner: owner.into(),
            repo: repo.into(),
            folder: folder.into(),
        }
    }

    #[test]
    fn the_text_is_split_into_owner_repo_and_folder() {
        let table = [
            ("danrfletcher", Split::Owner("danrfletcher".into())),
            (
                "danrfletcher/atlas",
                Split::Repo {
                    owner: "danrfletcher".into(),
                    repo: "atlas".into(),
                },
            ),
            (
                "danrfletcher/atlas/docs",
                folder("danrfletcher", "atlas", "docs"),
            ),
            (
                "danrfletcher/atlas/docs/",
                folder("danrfletcher", "atlas", "docs"),
            ),
            (
                "/danrfletcher/atlas/docs",
                folder("danrfletcher", "atlas", "docs"),
            ),
            (
                "danrfletcher/atlas/docs/api",
                folder("danrfletcher", "atlas", "docs/api"),
            ),
            // An empty rest is a whole repo, with or without the slash.
            (
                "danrfletcher/atlas/",
                Split::Repo {
                    owner: "danrfletcher".into(),
                    repo: "atlas".into(),
                },
            ),
            (
                "danrfletcher/atlas/Ünï cödé/日本",
                folder("danrfletcher", "atlas", "Ünï cödé/日本"),
            ),
            (
                "danrfletcher/atlas/my docs",
                folder("danrfletcher", "atlas", "my docs"),
            ),
        ];
        for (text, want) in table {
            assert_eq!(split(text), Ok(want), "{text:?}");
        }
    }

    #[test]
    fn text_that_is_no_path_is_refused() {
        for (text, want) in [
            ("", BadText::Empty),
            ("/", BadText::Empty),
            ("   ", BadText::Empty),
            ("a/b\0/c", BadText::Empty),
            ("a/b\n/c", BadText::Empty),
            ("a/b/../c", BadText::BadName),
            ("a/b/./c", BadText::BadName),
            ("a//b", BadText::BadName),
            ("../a/b", BadText::BadName),
            ("a/b/c/..", BadText::BadName),
        ] {
            assert_eq!(split(text), Err(want), "{text:?}");
        }
    }

    #[test]
    fn strip_keeps_whole_segments_only() {
        assert_eq!(strip("docs", "docs/api/x.md"), Some("api/x.md"));
        assert_eq!(strip("docs", "docs/x.md"), Some("x.md"));
        assert_eq!(strip("docs/api", "docs/api/x.md"), Some("x.md"));
        assert_eq!(strip("docs", "docs-old/x.md"), None);
        assert_eq!(strip("docs", "docsx/y"), None);
        assert_eq!(strip("docs", "docs"), None);
        assert_eq!(strip("docs", "docs/"), None);
        assert_eq!(strip("docs", "README.md"), None);
        assert_eq!(strip("docs", "other/docs/x.md"), None);
        assert_eq!(strip("api", "docs/api/x.md"), None);
        assert_eq!(strip("Ünï", "Ünï/日本.md"), Some("日本.md"));
        assert_eq!(strip("docs", "Docs/x.md"), None, "a path is case-exact");
    }

    #[test]
    fn join_maps_a_relative_path_into_the_folder() {
        assert_eq!(join("docs", "api/x.md").unwrap(), "docs/api/x.md");
        assert_eq!(join("docs", "x.md").unwrap(), "docs/x.md");
        assert_eq!(join("docs/", "x.md").unwrap(), "docs/x.md");
        assert_eq!(join("docs/api", "x.md").unwrap(), "docs/api/x.md");
        assert_eq!(join("my docs", "a b.md").unwrap(), "my docs/a b.md");
        assert_eq!(join("Ünï cödé", "日本/é.md").unwrap(), "Ünï cödé/日本/é.md");
        assert_eq!(repo_path(None, "x.md").unwrap(), "x.md");
        assert_eq!(repo_path(Some("docs"), "x.md").unwrap(), "docs/x.md");
    }

    #[test]
    fn join_refuses_a_path_that_could_leave_the_folder() {
        for (rel, want) in [
            ("", BadRel::Empty),
            ("/etc/passwd", BadRel::Absolute),
            ("..", BadRel::BadName),
            ("../README.md", BadRel::BadName),
            ("api/../../README.md", BadRel::BadName),
            ("api/..", BadRel::BadName),
            ("./x.md", BadRel::BadName),
            ("api//x.md", BadRel::BadName),
            ("api/", BadRel::BadName),
            ("a\0b.md", BadRel::Forbidden),
            ("a\\b.md", BadRel::Forbidden),
            ("..\\x.md", BadRel::Forbidden),
        ] {
            assert_eq!(join("docs", rel), Err(want), "{rel:?}");
            assert!(repo_path(Some("docs"), rel).is_err(), "{rel:?}");
        }
    }

    #[test]
    fn a_name_that_only_contains_dots_is_a_name() {
        assert_eq!(join("docs", "..x/y").unwrap(), "docs/..x/y");
        assert_eq!(join("docs", "a..b.md").unwrap(), "docs/a..b.md");
        assert_eq!(join("docs", "...").unwrap(), "docs/...");
    }

    #[test]
    fn limit_items_keeps_the_folder_and_strips_it() {
        let item = |path: &str| TreeItem {
            path: path.to_string(),
            kind: "file",
            sha: "a".repeat(40),
            size: Some(1),
        };
        let tree = vec![
            item("README.md"),
            item("docs/index.md"),
            item("docs/api/x.md"),
            item("docs-old/y.md"),
            item("src/docs/z.md"),
        ];
        let kept: Vec<String> = limit_items(tree.clone(), Some("docs"))
            .into_iter()
            .map(|i| i.path)
            .collect();
        assert_eq!(kept, ["index.md", "api/x.md"]);
        assert_eq!(limit_items(tree.clone(), None), tree);
        assert!(limit_items(tree, Some("do")).is_empty());
    }

    #[test]
    fn strip_and_join_are_inverse() {
        for rel in ["x.md", "api/x.md", "a b/日本.md"] {
            let joined = join("docs", rel).unwrap();
            assert_eq!(strip("docs", &joined), Some(rel));
        }
    }
}
