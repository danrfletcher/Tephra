//! Every name a unit is found under: its path in its own source and, for a
//! file of a primary local clone, its GitHub name in every GitHub source
//! that covers the repo (tephra-6).
//!
//! The GitHub name is `owner/repo/<path in clone>` for a whole account,
//! `<path in clone>` for a source of one repo and `<path below the folder>`
//! for a source of a repo folder. A file belongs to the innermost stored
//! clone that contains it; only the primary clone of a repo gives names.
//! GitHub's own units of a repo with a stored clone have no name at all.
//!
//! The facts are read once, by [`GithubNames::load`] in a full build of the
//! graph, so a unit's names do not change for as long as that graph lives.
//! A change to `local_clones` needs a new build.

use std::borrow::Cow;
use std::collections::HashMap;

use tephra_cache::{Cache, CacheError};

/// A repo as `(owner, repo)` in lower case.
type RepoKey = (String, String);

/// `remote_sources.kind` of a GitHub source, and the `target` of one that is
/// a whole account (`tephrad`'s constants, which this crate cannot see).
const GITHUB_KIND: &str = "github";
const WHOLE_ACCOUNT_TARGET: &str = "@account";

/// What a GitHub source holds.
enum Holds {
    Account,
    Repo(RepoKey),
}

/// How one GitHub source spells the files of one repo.
struct Cover {
    source: String,
    spelling: Spelling,
}

enum Spelling {
    /// GitHub's own `owner/repo`, and the folders of the repo that are
    /// sources of their own, which the account leaves out.
    Account {
        prefix: String,
        promoted: Vec<String>,
    },
    Repo,
    /// The folder of the repo the source is limited to.
    Folder(String),
}

/// The default has no clone, so every unit has its own path and no other.
#[derive(Default)]
pub(crate) struct GithubNames {
    github: HashMap<String, Holds>,
    /// Local source, then clone folder (`""` for the source root).
    clones: HashMap<String, HashMap<String, RepoKey>>,
    /// The repos with a stored clone, with the primary's `(source,
    /// rel_path)`.
    primaries: HashMap<RepoKey, (String, String)>,
    covers: HashMap<RepoKey, Vec<Cover>>,
}

fn key_of(owner: &str, repo: &str) -> RepoKey {
    (owner.to_ascii_lowercase(), repo.to_ascii_lowercase())
}

/// `path` below the folder `dir` (`""`: the root), by whole path parts.
fn below<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(dir)?.strip_prefix('/')
    }
}

impl GithubNames {
    /// Reads the stored clones and the GitHub sources among `registered`
    /// (source names). Call it inside the read snapshot the units are read
    /// in.
    pub(crate) fn load<'a>(
        cache: &Cache,
        registered: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, CacheError> {
        let mut names = GithubNames::default();
        for clone in cache.local_clones()? {
            let key = key_of(&clone.owner, &clone.repo);
            if !names.primaries.contains_key(&key) && cache.is_skipped(&key.0, &key.1)? {
                if let Some(primary) = cache.primary_of(&key.0, &key.1)? {
                    names
                        .primaries
                        .insert(key.clone(), (primary.source, primary.rel_path));
                }
            }
            names
                .clones
                .entry(clone.source)
                .or_default()
                .insert(clone.rel_path, key);
        }
        if names.primaries.is_empty() {
            return Ok(names);
        }

        let registered: std::collections::HashSet<&str> = registered.into_iter().collect();
        for source in cache.remote_sources()? {
            if source.kind != GITHUB_KIND || !registered.contains(source.name.as_str()) {
                continue;
            }
            if source.target == WHOLE_ACCOUNT_TARGET {
                for row in cache.remote_account_repos(&source.name)? {
                    let key = key_of(&row.owner, &row.repo);
                    // A repo promoted whole is its own source's.
                    if !names.primaries.contains_key(&key)
                        || cache.remote_repo_promoted(&source.name, &row.owner, &row.repo)?
                    {
                        continue;
                    }
                    let promoted = cache
                        .remote_promoted_folders(&source.name, &row.owner, &row.repo)?
                        .iter()
                        .filter_map(|prefix| prefix.splitn(3, '/').nth(2))
                        .map(|folder| folder.trim_end_matches('/').to_string())
                        .collect();
                    names.covers.entry(key).or_default().push(Cover {
                        source: source.name.clone(),
                        spelling: Spelling::Account {
                            prefix: format!("{}/{}", row.owner, row.repo),
                            promoted,
                        },
                    });
                }
                names.github.insert(source.name, Holds::Account);
            } else {
                let Some((owner, repo)) = source.target.split_once('/') else {
                    continue;
                };
                let key = key_of(owner, repo);
                if names.primaries.contains_key(&key) {
                    let spelling = match source.subpath.as_deref() {
                        Some(folder) => Spelling::Folder(folder.trim_end_matches('/').to_string()),
                        None => Spelling::Repo,
                    };
                    names.covers.entry(key.clone()).or_default().push(Cover {
                        source: source.name.clone(),
                        spelling,
                    });
                }
                names.github.insert(source.name, Holds::Repo(key));
            }
        }
        Ok(names)
    }

    /// Every `(source, path)` the unit at `rel_path` of `source` is found
    /// under: its own first, then its GitHub names. Empty for a GitHub
    /// source's own unit of a repo with a local clone. A pure function of
    /// what was loaded, so it answers for a unit that is gone too.
    pub(crate) fn of<'a>(
        &'a self,
        source: &'a str,
        rel_path: &'a str,
    ) -> Vec<(&'a str, Cow<'a, str>)> {
        let own = (source, Cow::Borrowed(rel_path));
        if self.primaries.is_empty() {
            return vec![own];
        }
        if let Some(holds) = self.github.get(source) {
            let hidden = match holds {
                Holds::Repo(key) => self.primaries.contains_key(key),
                Holds::Account => {
                    let mut parts = rel_path.splitn(3, '/');
                    match (parts.next(), parts.next()) {
                        (Some(owner), Some(repo)) => {
                            self.primaries.contains_key(&key_of(owner, repo))
                        }
                        _ => false,
                    }
                }
            };
            return if hidden { Vec::new() } else { vec![own] };
        }

        let mut names = vec![own];
        let Some((folder, key)) = self.clone_holding(source, rel_path) else {
            return names;
        };
        let primary = self
            .primaries
            .get(key)
            .is_some_and(|(s, f)| s == source && f == folder);
        if !primary {
            return names;
        }
        let Some(path) = below(rel_path, folder) else {
            return names;
        };
        for cover in self.covers.get(key).into_iter().flatten() {
            let name = match &cover.spelling {
                Spelling::Account { prefix, promoted } => {
                    if promoted.iter().any(|f| below(path, f).is_some()) {
                        continue;
                    }
                    Cow::Owned(format!("{prefix}/{path}"))
                }
                Spelling::Repo => Cow::Borrowed(path),
                Spelling::Folder(folder) => match below(path, folder) {
                    Some(inside) => Cow::Borrowed(inside),
                    None => continue,
                },
            };
            names.push((cover.source.as_str(), name));
        }
        names
    }

    /// Whether `source` is a GitHub source. Only known while some clone
    /// is primary, which is the only time a file has a GitHub name.
    pub(crate) fn is_github(&self, source: &str) -> bool {
        self.github.contains_key(source)
    }

    /// The unit's path in `scope`, if it has a name there.
    pub(crate) fn in_source<'a>(
        &'a self,
        scope: &str,
        source: &'a str,
        rel_path: &'a str,
    ) -> Option<Cow<'a, str>> {
        self.of(source, rel_path)
            .into_iter()
            .find(|(s, _)| *s == scope)
            .map(|(_, path)| path)
    }

    /// The innermost stored clone of `source` that contains the file at
    /// `rel_path`: its folder and repo.
    fn clone_holding<'a>(
        &'a self,
        source: &str,
        rel_path: &'a str,
    ) -> Option<(&'a str, &'a RepoKey)> {
        let folders = self.clones.get(source)?;
        let mut rest = rel_path;
        loop {
            let folder = rest.rsplit_once('/').map_or("", |(dir, _)| dir);
            if let Some(key) = folders.get(folder) {
                return Some((folder, key));
            }
            if folder.is_empty() {
                return None;
            }
            rest = folder;
        }
    }
}
