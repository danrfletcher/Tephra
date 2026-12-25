//! `tephrad::clones::read_origin` on real clones, worktrees and submodules
//! made by git in temporary folders, on hand-written broken ones, and the
//! fences around it: no request, no process, nothing written, and no part
//! of a remote URL but `owner/repo` anywhere. No network.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use tephra_cache::{Cache, LocalCloneRow, SourceStatus};
use tephrad::clones::{read_origin, GithubOrigin, OriginUnreadable};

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

/// One process-wide TRACE sink; a test finds its own lines by its folder.
fn logs() -> Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(Sink(buf.clone()))
                .finish(),
        )
        .expect("the only subscriber of this binary");
        buf
    })
    .clone()
}

fn log_lines_with(needle: &str) -> Vec<String> {
    String::from_utf8_lossy(&logs().lock().unwrap())
        .lines()
        .filter(|l| l.contains(needle))
        .map(str::to_string)
        .collect()
}

/// Runs real git with an identity and no global or system settings.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=Dan", "-c", "user.email=dan@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init(dir: &Path, origin: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
    if let Some(url) = origin {
        git(dir, &["remote", "add", "origin", url]);
    }
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// A hand-written `.git` folder with this config.
fn hand_made(dir: &Path, config: impl AsRef<[u8]>) {
    write(&dir.join(".git/config"), config);
}

fn origin_config(url: &str) -> String {
    format!("[remote \"origin\"]\n\turl = {url}\n")
}

fn github(owner: &str, repo: &str, is_worktree: bool) -> Option<GithubOrigin> {
    Some(GithubOrigin {
        owner: owner.to_string(),
        repo: repo.to_string(),
        is_worktree,
    })
}

fn read(dir: &Path) -> Option<GithubOrigin> {
    read_origin(dir).expect("readable")
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

/// An outer clone holding an inner clone, a plain subfolder and a
/// submodule, and a worktree of it beside it.
struct Real {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    outer: PathBuf,
    worktree: PathBuf,
}

fn real() -> Real {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let outer = root.join("outer");
    init(&outer, Some("git@github.com:Me/Outer.git"));
    init(&outer.join("inner"), Some("https://github.com/me/inner"));
    write(&outer.join("plain/note.md"), "note\n");
    let lib = root.join("lib");
    init(&lib, None);
    git(
        &outer,
        &["submodule", "add", "-q", lib.to_str().unwrap(), "sub"],
    );
    git(
        &outer.join("sub"),
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://git@ssh.github.com:443/me/lib.git",
        ],
    );
    let worktree = root.join("worktree");
    git(
        &outer,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            worktree.to_str().unwrap(),
        ],
    );
    Real {
        _tmp: tmp,
        root,
        outer,
        worktree,
    }
}

#[test]
fn a_clone_a_worktree_a_submodule_and_a_nested_clone_each_give_their_own_origin() {
    let r = real();
    assert_eq!(read(&r.outer), github("me", "outer", false));
    assert_eq!(read(&r.outer.join("inner")), github("me", "inner", false));
    assert!(r.outer.join("sub/.git").is_file());
    assert_eq!(read(&r.outer.join("sub")), github("me", "lib", true));
    assert!(r.worktree.join(".git").is_file());
    assert_eq!(read(&r.worktree), github("me", "outer", true));
    // Nothing above the folder is looked at.
    assert_eq!(read(&r.outer.join("plain")), None);
    assert_eq!(read(&r.root), None);
    assert_eq!(read(&r.root.join("lib")), None, "no origin");
    assert_eq!(read(&r.root.join("not-there")), None);
    assert_eq!(read(&r.outer.join("plain/note.md")), None, "not a folder");
}

#[test]
fn a_relative_gitdir_and_commondir_are_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(&root.join("d/.git"), "gitdir: ../store/worktrees/d\r\n");
    write(&root.join("store/worktrees/d/commondir"), "../..\n");
    write(
        &root.join("store/config"),
        origin_config("https://github.com/o/r"),
    );
    assert_eq!(read(&root.join("d")), github("o", "r", true));

    // An absolute `commondir`, and none at all.
    write(
        &root.join("store/worktrees/d/commondir"),
        format!("{}\n", root.join("store").display()),
    );
    assert_eq!(read(&root.join("d")), github("o", "r", true));
    std::fs::remove_file(root.join("store/worktrees/d/commondir")).unwrap();
    write(
        &root.join("store/worktrees/d/config"),
        origin_config("https://github.com/o/own"),
    );
    assert_eq!(read(&root.join("d")), github("o", "own", true));
}

type Make = fn(&Path);

#[test]
fn a_broken_git_file_or_config_is_not_a_clone_and_logs_one_debug_line() {
    logs();
    let cases: [(&str, Make); 11] = [
        ("target-missing", |d| {
            write(&d.join(".git"), "gitdir: ../nowhere\n")
        }),
        ("no-gitdir-line", |d| {
            write(&d.join(".git"), "something else\n")
        }),
        ("empty-gitdir", |d| write(&d.join(".git"), "gitdir: \n")),
        ("empty-file", |d| write(&d.join(".git"), "")),
        ("commondir-nowhere", |d| {
            write(&d.join(".git"), "gitdir: store\n");
            write(&d.join("store/commondir"), "../nowhere\n");
            write(
                &d.join("store/config"),
                origin_config("https://github.com/o/r"),
            );
        }),
        ("commondir-empty", |d| {
            write(&d.join(".git"), "gitdir: store\n");
            write(&d.join("store/commondir"), "");
            write(
                &d.join("store/config"),
                origin_config("https://github.com/o/r"),
            );
        }),
        ("no-config", |d| {
            std::fs::create_dir_all(d.join(".git")).unwrap()
        }),
        ("empty-config", |d| hand_made(d, "")),
        ("config-is-a-folder", |d| {
            std::fs::create_dir_all(d.join(".git/config")).unwrap()
        }),
        ("origin-without-url", |d| {
            hand_made(d, "[remote \"origin\"]\n\tfetch = +a:b\n")
        }),
        ("oversized-config", |d| {
            let mut config = origin_config("https://github.com/o/r").into_bytes();
            config.resize(2 * 1024 * 1024, b'\n');
            hand_made(d, config);
        }),
    ];
    let tmp = tempfile::tempdir().unwrap();
    for (name, make) in cases {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        make(&dir);
        assert_eq!(read(&dir), None, "{name}");
        let lines = log_lines_with(&dir.display().to_string());
        assert_eq!(lines.len(), 1, "{name}: {lines:?}");
        assert!(lines[0].contains("DEBUG"), "{name}: {lines:?}");
    }
}

#[test]
fn renamed_hosts_rewrites_and_included_files_are_not_matched() {
    let tmp = tempfile::tempdir().unwrap();
    let alias = tmp.path().join("alias");
    init(&alias, Some("work-alias:o/r"));
    assert_eq!(read(&alias), None);

    let rewritten = tmp.path().join("insteadof");
    init(&rewritten, Some("gh:o/r"));
    git(
        &rewritten,
        &["config", "url.https://github.com/.insteadOf", "gh:"],
    );
    assert_eq!(read(&rewritten), None);

    let included = tmp.path().join("included");
    init(&included, None);
    write(
        &included.join(".git/extra"),
        origin_config("https://github.com/o/r"),
    );
    git(&included, &["config", "include.path", "extra"]);
    assert_eq!(read(&included), None);
}

#[test]
fn a_fork_skips_its_own_name_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("src/tool");
    init(&dir, None);
    git(
        &dir,
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/them/tool.git",
        ],
    );
    git(
        &dir,
        &["remote", "add", "origin", "https://github.com/me/tool.git"],
    );
    git(
        &dir,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:them/tool.git",
        ],
    );
    let found = read(&dir).expect("a clone");
    assert_eq!(found, github("me", "tool", false).unwrap());

    let cache = Cache::open(tmp.path().join("cache.db")).unwrap();
    let root = tmp.path().join("src");
    cache
        .register_source("src", root.to_str().unwrap(), SourceStatus::Active)
        .unwrap();
    cache.insert_local_clone(&row("tool", &found)).unwrap();
    assert!(cache.is_skipped("me", "tool").unwrap());
    assert!(!cache.is_skipped("them", "tool").unwrap());
}

fn row(rel_path: &str, found: &GithubOrigin) -> LocalCloneRow {
    LocalCloneRow {
        source: "src".to_string(),
        rel_path: rel_path.to_string(),
        owner: found.owner.clone(),
        repo: found.repo.clone(),
        is_worktree: found.is_worktree,
    }
}

#[test]
fn a_fifo_is_not_opened() {
    for place in [".git", ".git/config", "linked-commondir"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let fifo = match place {
            "linked-commondir" => {
                write(&dir.join(".git"), "gitdir: store\n");
                std::fs::create_dir_all(dir.join("store")).unwrap();
                dir.join("store/commondir")
            }
            other => {
                std::fs::create_dir_all(dir.join(other).parent().unwrap()).unwrap();
                dir.join(other)
            }
        };
        mkfifo(&fifo);

        // A writer's open returns only once somebody opens to read.
        let (opened, was_opened) = mpsc::channel();
        let at = fifo.clone();
        let writer = std::thread::spawn(move || {
            let file = std::fs::File::options().write(true).open(at).unwrap();
            opened.send(()).unwrap();
            drop(file);
        });
        std::thread::sleep(Duration::from_millis(100));

        let (done, result) = mpsc::channel();
        let at = dir.clone();
        std::thread::spawn(move || done.send(read(&at)));
        let found = result
            .recv_timeout(Duration::from_secs(5))
            .expect("returns promptly");
        assert_eq!(found, None, "{place}");
        assert!(
            was_opened.recv_timeout(Duration::from_millis(200)).is_err(),
            "{place} was opened for reading"
        );

        // Let the writer go.
        let reader = std::fs::File::open(&fifo).unwrap();
        writer.join().unwrap();
        drop(reader);
    }
}

/// Restores a mode on drop, so the temporary folder can be removed.
struct Locked(PathBuf);

impl Locked {
    fn new(path: PathBuf) -> Self {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        Locked(path)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

fn unreadable(dir: &Path) -> OriginUnreadable {
    read_origin(dir).expect_err("cannot be read")
}

#[test]
fn a_disk_that_cannot_be_read_is_its_own_answer() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, locked) in [
        ("folder", ""),
        ("git-folder", ".git"),
        ("config", ".git/config"),
    ] {
        let dir = tmp.path().join(name);
        hand_made(&dir, origin_config("https://github.com/o/r"));
        let _lock = Locked::new(dir.join(locked));
        assert_eq!(
            unreadable(&dir).kind(),
            std::io::ErrorKind::PermissionDenied,
            "{name}"
        );
    }
}

/// Words that stand for the parts of a remote URL that must not get out.
const MARKERS: [&str; 7] = [
    "markuser",
    "markpass",
    "77777000111",
    "markhost",
    "markquery",
    "markextra",
    "markport",
];

fn assert_no_marker(what: &str, text: &str) {
    let text = text.to_ascii_lowercase();
    for marker in MARKERS {
        assert!(!text.contains(marker), "{marker} in {what}: {text}");
    }
}

#[test]
fn only_owner_and_repo_of_a_url_are_ever_logged_stored_or_returned() {
    logs();
    let tmp = tempfile::tempdir().unwrap();
    let accepted = [
        "https://markuser:markpass@github.com:77777000111/o/r.git",
        "ssh://markuser@ssh.github.com:77777000111/o/r",
        "markuser@github.com:o/r.git",
    ]
    .map(origin_config);
    let refused = [
        "https://markuser:markpass@markhost.test:77777000111/o/r",
        "https://markuser:markpass@github.com:markport/o/r",
        "https://github.com/o/r/markextra",
        "https://github.com/o/r?token=markquery",
        // Quoted, as git writes a value holding `#`.
        "\"https://github.com/o/r#markquery\"",
        "https://markhost.test?@github.com/o/r",
        "markuser:markpass@github.com:o/r",
        "markuser@markhost:o/r",
        "file:///markextra/o/r",
    ]
    .map(origin_config);
    let malformed = [
        "[remote \"origin\"]\n url = \"https://markuser:markpass@github.com/o/r\n",
        "[remote \"origin\"]\n url = https://markuser\\q@github.com/o/r\n",
        "[remote \"markextra\n url = https://markuser@github.com/o/r\n",
        "[remote \"origin\"]\n !markpass https://markhost.test\n",
    ]
    .map(str::to_string);

    let cache = Cache::open(tmp.path().join("cache.db")).unwrap();
    let cases = accepted
        .iter()
        .map(|c| (c, true))
        .chain(refused.iter().chain(&malformed).map(|c| (c, false)));
    let mut debug_lines = 0;
    for (i, (config, is_clone)) in cases.enumerate() {
        let dir = tmp.path().join(format!("case-{i}"));
        hand_made(&dir, config);
        let found = read_origin(&dir);
        assert_no_marker("the result", &format!("{found:?}"));
        let found = found.expect("readable");
        assert_eq!(found.is_some(), is_clone, "case {i}");
        if let Some(found) = found {
            cache
                .insert_local_clone(&row(&format!("case-{i}"), &found))
                .unwrap();
        }
        let lines = log_lines_with(&dir.display().to_string());
        debug_lines += lines.len();

        let _lock = Locked::new(dir.join(".git/config"));
        let error = unreadable(&dir);
        assert_no_marker("the error", &format!("{error} {error:?}"));
    }
    assert_eq!(debug_lines, refused.len() + malformed.len());
    assert_eq!(cache.local_clones().unwrap().len(), accepted.len());
    assert_no_marker("a row", &format!("{:?}", cache.local_clones().unwrap()));
    assert_no_marker("the log", &String::from_utf8_lossy(&logs().lock().unwrap()));
}

/// Every file, folder and link under `root`: its bytes and modification
/// time.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut out = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let bytes = if meta.is_dir() {
            pending.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            Vec::new()
        } else if meta.is_file() {
            std::fs::read(&path).unwrap()
        } else {
            std::fs::read_link(&path)
                .unwrap()
                .into_os_string()
                .into_encoded_bytes()
        };
        out.insert(path, (bytes, meta.modified().unwrap()));
    }
    out
}

#[test]
fn reading_writes_nothing() {
    let r = real();
    let before = snapshot(&r.root);
    assert!(before
        .keys()
        .any(|p| p.ends_with(".git/modules/sub/config")));
    for dir in [&r.outer, &r.worktree, &r.outer.join("sub")] {
        assert!(read(dir).is_some());
    }
    assert!(snapshot(&r.root) == before, "something under .git changed");
}

#[test]
fn the_clones_module_starts_no_process_and_sends_no_request() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/clones");
    let mut scanned = 0;
    for entry in std::fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let code = text.split("#[cfg(test)]").next().unwrap();
        for banned in [
            "Command",
            "std::process",
            "tokio::process",
            "tephra_remote",
            "reqwest",
            "hyper",
            "std::net",
            "tokio::net",
            "TcpStream",
            "remote_github",
            "crate::remote",
        ] {
            assert!(!code.contains(banned), "{banned} in {}", path.display());
        }
        scanned += 1;
    }
    assert!(scanned >= 2);
}
