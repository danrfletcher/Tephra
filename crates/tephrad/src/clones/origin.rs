//! Which GitHub repo a folder is a clone of, read from git's files. git
//! itself is never run, nothing is written and no request is made.
//!
//! No part of a remote URL except `owner/repo` leaves this module: it is
//! not logged, returned or put in an error.
//!
//! Only the clone's own `config` is read, so `include`d files and
//! `url.<base>.insteadOf` rewrites are not followed, and an SSH host alias
//! is just another host.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The most read of a `.git`, `commondir` or `config` file. A larger one
/// is not a clone's.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

const GITHUB_HOSTS: [&str; 3] = ["github.com", "www.github.com", "ssh.github.com"];

const URL_SCHEMES: [&str; 5] = ["http", "https", "ssh", "git", "git+ssh"];

/// The GitHub repo a clone's `origin` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubOrigin {
    /// Lower case.
    pub owner: String,
    /// Lower case, without a trailing `.git`.
    pub repo: String,
    /// Whether `.git` is a file (a worktree or a submodule).
    pub is_worktree: bool,
}

/// The disk could not be read (permission denied, say), so whether the
/// folder is a clone is not known.
#[derive(Debug)]
pub struct OriginUnreadable(io::Error);

impl OriginUnreadable {
    pub fn kind(&self) -> io::ErrorKind {
        self.0.kind()
    }
}

impl fmt::Display for OriginUnreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot read the git files: {}", self.0)
    }
}

impl std::error::Error for OriginUnreadable {}

/// Which GitHub repo the folder `dir` is a clone of, by `dir/.git` alone:
/// no folder above `dir` is looked at.
///
/// - `Ok(Some(_))`: a clone whose `origin` is a GitHub repo.
/// - `Ok(None)`: not a clone, or one with no GitHub origin. A normal
///   answer; a `.git` that gives it is logged at debug level, once.
/// - `Err(_)`: the disk could not be read.
pub fn read_origin(dir: &Path) -> Result<Option<GithubOrigin>, OriginUnreadable> {
    let dot_git = dir.join(".git");
    let Some(meta) = present(fs::metadata(&dot_git))? else {
        return Ok(None);
    };
    let found = origin_of(dir, &dot_git, &meta)?;
    if found.is_none() {
        tracing::debug!(dir = %dir.display(), "no GitHub origin for this .git");
    }
    Ok(found)
}

fn origin_of(
    dir: &Path,
    dot_git: &Path,
    meta: &fs::Metadata,
) -> Result<Option<GithubOrigin>, OriginUnreadable> {
    let is_worktree = !meta.is_dir();
    let config_dir = if is_worktree {
        let Some(found) = linked_config_dir(dir, dot_git)? else {
            return Ok(None);
        };
        found
    } else {
        dot_git.to_path_buf()
    };
    let Some(config) = read_regular(&config_dir.join("config"))? else {
        return Ok(None);
    };
    let repo = origin_url(&config).and_then(|url| github_repo(&url));
    Ok(repo.map(|(owner, repo)| GithubOrigin {
        owner,
        repo,
        is_worktree,
    }))
}

/// The folder holding the `config` of a clone whose `.git` is a file: the
/// `gitdir:` it names (relative to `dir`), or the folder that git dir's
/// `commondir` names (relative to the git dir). `None` when `.git` or
/// `commondir` is not what git writes.
fn linked_config_dir(dir: &Path, dot_git: &Path) -> Result<Option<PathBuf>, OriginUnreadable> {
    let Some(text) = read_regular(dot_git)? else {
        return Ok(None);
    };
    let Some(git_dir) = text.strip_prefix(b"gitdir:").and_then(one_path) else {
        return Ok(None);
    };
    let git_dir = dir.join(git_dir);
    let common = git_dir.join("commondir");
    if present(fs::metadata(&common))?.is_none() {
        return Ok(Some(git_dir));
    }
    let Some(text) = read_regular(&common)? else {
        return Ok(None);
    };
    Ok(one_path(&text).map(|p| git_dir.join(p)))
}

/// The path on the first line of `bytes`, or `None` if that line is empty.
fn one_path(bytes: &[u8]) -> Option<&Path> {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_prefix(b" ").unwrap_or(line);
    (!line.is_empty()).then(|| Path::new(OsStr::from_bytes(line)))
}

/// `Ok(None)` for a path that names nothing: missing, through a file, or
/// one the system cannot even look up (a name too long, a NUL byte).
fn present<T>(result: io::Result<T>) -> Result<Option<T>, OriginUnreadable> {
    use io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory, NotFound};
    match result {
        Ok(found) => Ok(Some(found)),
        Err(e)
            if matches!(
                e.kind(),
                NotFound | NotADirectory | InvalidFilename | InvalidInput
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(OriginUnreadable(e)),
    }
}

/// The bytes of the regular file at `path`. `None` if there is none, or if
/// it is something else (a FIFO is not opened) or over [`MAX_FILE_BYTES`].
fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, OriginUnreadable> {
    let Some(meta) = present(fs::metadata(path))? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    // Non-blocking, in case a FIFO took the file's place since the check.
    let opened = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
    let Some(file) = present(opened)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(OriginUnreadable)?;
    Ok((bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes))
}

/// The first `url` of `[remote "origin"]` in a git config file, unquoted.
/// Section and key names are matched in any case, the subsection in exact
/// case (the old `[remote.origin]` form is lower-cased, as git does). A
/// line that is not git config is skipped; `None` if the first `url` is
/// itself malformed or there is none. `pushurl` and other remotes are
/// other keys and sections, wherever they stand.
fn origin_url(config: &[u8]) -> Option<Vec<u8>> {
    let mut rest = config.strip_prefix(b"\xef\xbb\xbf").unwrap_or(config);
    let mut in_origin = false;
    while let Some(&first) = rest.first() {
        match first {
            b'[' => match section_header(&rest[1..]) {
                Some((is_origin, after)) => {
                    in_origin = is_origin;
                    rest = after;
                }
                None => {
                    in_origin = false;
                    rest = next_line(rest);
                }
            },
            b if b.is_ascii_whitespace() => rest = &rest[1..],
            b if b.is_ascii_alphabetic() => {
                let end = rest
                    .iter()
                    .position(|b| !b.is_ascii_alphanumeric() && *b != b'-')
                    .unwrap_or(rest.len());
                let (key, after) = rest.split_at(end);
                let after = skip_blanks(after);
                match after.strip_prefix(b"=") {
                    Some(after) => {
                        let (value, after) = value(after);
                        if in_origin && key.eq_ignore_ascii_case(b"url") {
                            return value;
                        }
                        rest = after;
                    }
                    // A key with no value, or not a key at all.
                    None => rest = next_line(after),
                }
            }
            // A comment, or a line that is not git config.
            _ => rest = next_line(rest),
        }
    }
    None
}

fn next_line(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(at) => &bytes[at + 1..],
        None => &[],
    }
}

fn skip_blanks(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// Reads a section header from just after its `[`: whether it is the
/// `origin` remote, and what follows the `]`.
fn section_header(bytes: &[u8]) -> Option<(bool, &[u8])> {
    let end = bytes
        .iter()
        .position(|b| !b.is_ascii_alphanumeric() && *b != b'-' && *b != b'.')?;
    let (name, rest) = bytes.split_at(end);
    if let Some(after) = rest.strip_prefix(b"]") {
        let is_origin = name.eq_ignore_ascii_case(b"remote.origin");
        return Some((is_origin, after));
    }
    let mut rest = skip_blanks(rest).strip_prefix(b"\"")?;
    let mut subsection = Vec::new();
    loop {
        let (&b, after) = rest.split_first()?;
        rest = after;
        match b {
            b'"' => break,
            b'\n' => return None,
            b'\\' => {
                let (&escaped, after) = rest.split_first()?;
                if escaped == b'\n' {
                    return None;
                }
                subsection.push(escaped);
                rest = after;
            }
            b => subsection.push(b),
        }
    }
    let after = rest.strip_prefix(b"]")?;
    let is_origin = name.eq_ignore_ascii_case(b"remote") && subsection == b"origin";
    Some((is_origin, after))
}

/// Reads a value from just after its `=`, through the end of its line (or
/// lines, joined by a trailing backslash): quotes and escapes undone,
/// comment and surrounding blanks dropped. `None` for an unclosed quote or
/// an unknown escape.
fn value(bytes: &[u8]) -> (Option<Vec<u8>>, &[u8]) {
    let mut rest = skip_blanks(bytes);
    let mut out = Vec::new();
    // The length of `out` without its unquoted trailing blanks.
    let mut keep = 0;
    let mut quoted = false;
    while let Some((&b, after)) = rest.split_first() {
        rest = after;
        match b {
            b'\n' => break,
            b'\r' if rest.first() == Some(&b'\n') => {}
            b'#' | b';' if !quoted => {
                rest = next_line(rest);
                break;
            }
            b'"' => {
                quoted = !quoted;
                keep = out.len();
            }
            b'\\' => {
                if let Some(joined) = rest
                    .strip_prefix(b"\n")
                    .or_else(|| rest.strip_prefix(b"\r\n"))
                {
                    rest = joined;
                    continue;
                }
                let escaped = match rest.first() {
                    Some(b'n') => b'\n',
                    Some(b't') => b'\t',
                    Some(b'b') => 8,
                    Some(&c @ (b'"' | b'\\')) => c,
                    _ => return (None, next_line(rest)),
                };
                rest = &rest[1..];
                out.push(escaped);
                keep = out.len();
            }
            b => {
                out.push(b);
                if quoted || (b != b' ' && b != b'\t') {
                    keep = out.len();
                }
            }
        }
    }
    out.truncate(keep);
    ((!quoted).then_some(out), rest)
}

/// `owner` and `repo`, lower-cased, if `url` names a repo on GitHub:
/// `scheme://[user[:password]@]host[:port]/owner/repo[.git]` or
/// `[user@]host:owner/repo[.git]`.
fn github_repo(url: &[u8]) -> Option<(String, String)> {
    let url = std::str::from_utf8(url).ok()?;
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !URL_SCHEMES.contains(&scheme) {
                return None;
            }
            let (authority, path) = rest.split_at(rest.find('/')?);
            // Over http a `?` or `#` ends the host, so what follows one is
            // not to be taken for the host.
            if authority.contains(['?', '#']) {
                return None;
            }
            let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            let host = match host_port.split_once(':') {
                Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
                Some(_) => return None,
                None => host_port,
            };
            (host, path)
        }
        // git reads it as `host:path` only when no `/` comes before the
        // `:`; anything else is a local path.
        None => {
            let (user_host, path) = url.split_once(':')?;
            if user_host.contains('/') {
                return None;
            }
            let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
            (host, path)
        }
    };
    if !GITHUB_HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h)) {
        return None;
    }
    let (owner, repo) = path.trim_matches('/').split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    // GitHub's own characters for names. A third part, a query or a
    // fragment has others, so none of it can be taken for a name.
    let is_name = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (is_name(owner) && is_name(repo))
        .then(|| (owner.to_ascii_lowercase(), repo.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rule() {
        let ok = Some(("own-er", "my.repo_1"));
        let mut cases: Vec<(String, Option<(&str, &str)>)> = Vec::new();
        for host in [
            "github.com",
            "www.github.com",
            "ssh.github.com",
            "GitHub.COM",
        ] {
            for suffix in ["", ".git", "/", ".git/"] {
                for user in ["", "git@", "me:secret@"] {
                    for scheme in URL_SCHEMES {
                        for port in ["", ":22", ":"] {
                            cases.push((
                                format!("{scheme}://{user}{host}{port}/Own-Er/My.Repo_1{suffix}"),
                                ok,
                            ));
                        }
                    }
                }
                for user in ["", "git@"] {
                    for slash in ["", "/"] {
                        cases.push((format!("{user}{host}:{slash}Own-Er/My.Repo_1{suffix}"), ok));
                    }
                }
            }
        }
        cases.push((
            "https://github.com/o/r.git.git".into(),
            Some(("o", "r.git")),
        ));
        cases.push(("https://a@b@github.com/o/r".into(), Some(("o", "r"))));
        for refused in [
            // Hosts that only look like GitHub's.
            "https://github.com.evil.test/o/r",
            "https://evilgithub.com/o/r",
            "git@github.com.evil.test:o/r",
            "git@mygithub.com:o/r",
            "https://gist.github.com/o/r",
            "https://api.github.com/o/r",
            "https://github.com./o/r",
            // `github.com` in the user part or the path of another host.
            "https://github.com@evil.test/o/r",
            "https://github.com:x@evil.test/o/r",
            "github.com@evil.test:o/r",
            "https://evil.test/github.com/o/r",
            "evil.test:github.com/o/r",
            "https://evil.test/@github.com/o/r",
            "ssh://evil.test?@github.com/o/r",
            // Not a URL git would send to GitHub.
            "file:///github.com/o/r",
            "file://github.com/o/r",
            "file:o/r",
            "ftp://github.com/o/r",
            "HTTPS://github.com/o/r",
            "/srv/github.com/o/r",
            "../o/r",
            "o/r",
            "./github.com:o/r",
            "work-alias:o/r",
            "gh:o/r",
            "github.com/o/r",
            "https://github.com:abc/o/r",
            // Not exactly two parts.
            "https://github.com",
            "https://github.com/",
            "https://github.com/o",
            "https://github.com/o/",
            "https://github.com/o/r/x",
            "https://github.com/o//r",
            "git@github.com:o//r",
            "git@github.com:o",
            "git@github.com:22/o/r",
            "https://github.com/o/.git",
            "https://github.com/o/..",
            "https://github.com/../r",
            "https://github.com/o/r?tab=readme",
            "https://github.com/o/r#top",
            "https://github.com/o/r%2Fx",
            "https://github.com/o/r ",
            "",
        ] {
            cases.push((refused.into(), None));
        }
        for (url, expected) in cases {
            let got = github_repo(url.as_bytes());
            let got = got.as_ref().map(|(o, r)| (o.as_str(), r.as_str()));
            assert_eq!(got, expected, "{url:?}");
        }
        assert_eq!(github_repo(b"https://github.com/o/\xff"), None);
    }

    #[test]
    fn config_parsing() {
        let cases: [(&[u8], Option<&[u8]>); 30] = [
            (b"[remote \"origin\"]\n\turl = a\n", Some(b"a")),
            (b"[ReMoTe \"origin\"]\n\tUrL=a", Some(b"a")),
            (b"[remote \"Origin\"]\n url = a\n", None),
            (b"[remote.Origin]\n url = a\n", Some(b"a")),
            (b"[remote \"origin\"] url = a\n", Some(b"a")),
            (b"\xef\xbb\xbf[remote \"origin\"]\nurl = a\n", Some(b"a")),
            (
                b"[remote \"origin\"]\r\n\turl = a\r\n\tfetch = x\r\n",
                Some(b"a"),
            ),
            (
                b"# [remote \"origin\"]\n; url = no\n[remote \"origin\"] # c\n url = a # c\n",
                Some(b"a"),
            ),
            (b"[remote \"origin\"]\n url = a;c\n", Some(b"a")),
            (b"[remote \"origin\"]\n url = \"a#b;c\" ; d\n", Some(b"a#b;c")),
            (b"[remote \"origin\"]\n url = \"a \"  \n", Some(b"a ")),
            (b"[remote \"origin\"]\n url = a\"b\"\\\\\\\"\n", Some(b"ab\\\"")),
            (b"[remote \"origin\"]\n url = a\\\nb\n", Some(b"ab")),
            (b"[remote \"origin\"]\n url = a\\\r\nb\r\n", Some(b"ab")),
            // A continued line of another value is not a key or a header.
            (
                b"[a]\n x = y \\\n[remote \"origin\"]\n url = no\n",
                None,
            ),
            (b"[user]\n name = \xff\xfe\n[remote \"origin\"]\n url = a\n", Some(b"a")),
            // `pushurl`, other remotes, and order.
            (
                b"[remote \"upstream\"]\n url = u\n[remote \"origin\"]\n pushurl = p\n url = a\n url = b\n",
                Some(b"a"),
            ),
            (
                b"[remote \"origin\"]\n pushurl = p\n[remote \"upstream\"]\n url = u\n",
                None,
            ),
            (b"[remote \"origin\"]\n url = a\n[remote \"upstream\"]\n url = u\n", Some(b"a")),
            (b"[remote \"origin\"]\n fetch = x\n[remote \"origin\"]\n url = a\n", Some(b"a")),
            // Included files and rewrites are not followed.
            (b"[include]\n path = other\n", None),
            (b"[url \"https://github.com/\"]\n insteadOf = gh:\n", None),
            // No value, or a malformed one.
            (b"[remote \"origin\"]\n url\n", None),
            (b"[remote \"origin\"]\n url =\n", Some(b"")),
            (b"[remote \"origin\"]\n url = \"a\n url = b\n", None),
            (b"[remote \"origin\"]\n url = a\\q\n url = b\n", None),
            // Malformed lines elsewhere are skipped; a bad header ends the section.
            (b"[remote \"origin\"]\n !!\n url = a\n", Some(b"a")),
            (b"[remote \"origin\"]\n[remote \"broken]\n url = a\n", None),
            (b"url = a\n", None),
            (b"", None),
        ];
        for (config, expected) in cases {
            assert_eq!(
                origin_url(config).as_deref(),
                expected,
                "{:?}",
                String::from_utf8_lossy(config)
            );
        }
    }
}
