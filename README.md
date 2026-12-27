# Tephra

A federated graph and link engine for plain-text notes and code folders, written in Rust: a background daemon (`tephrad`) that indexes any number of folders into one link graph, and a command-line client (`tephractl`).

## Status

Everything described here is on `main`: the daemon with config and bearer-token auth; parsers for Markdown notes, code in 13 languages (tree-sitter) and the text of `.docx`, `.pptx` and PDF files; a SQLite cache (schema version 2); a source registry with a filesystem watcher; a link graph and resolver; block links (`[[path#^id]]`); an authenticated JSON-RPC server over HTTP and WebSocket; link refactoring on disk; search by name, heading, block and full text; and `tephractl` for all of it, including running the daemon as a macOS launchd agent.

Remote sources are built too: one GitHub repository on one branch and one Google Drive folder of My Drive can be added as sources (`tephractl source add github` and `source add drive`), listed and indexed for links without writing a file, fetched or pinned one file or folder at a time, kept current by a poll, and written to in the narrow ways the reference lists (block IDs, link fixes, Drive edits sent as new revisions). Credentials live only in the macOS Keychain. The calls, answers, refusals and states are in the [Remote sources reference](docs/ARCHITECTURE.md#remote-sources); every sample in it is checked against a real daemon by a test. Tephra has no window: the client that shows these sources to a person is Atlas, a separate app that uses the same RPC.

**Not built yet:** rename detection and automatic link fixes, links to a code symbol by name, OCR for scanned documents, and clients for Obsidian, VSCode and Chrome. No benchmark has been published. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#not-built-yet) has the list.

## Build and test

```sh
git clone https://github.com/danrfletcher/Tephra.git && cd Tephra
cargo build --release
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Every pull request had to pass those last three before it was opened.

## Try it

```sh
./target/release/tephrad &                                   # writes a config and auth token on first run
./target/release/tephractl source add notes /path/to/notes
./target/release/tephractl status
./target/release/tephractl link resolve "[[@notes:Some Note]]"
```

On a Mac, `tephractl daemon install` runs `tephrad` as a launchd agent instead (see [the daemon section](docs/ARCHITECTURE.md#running-the-daemon-on-macos)).

## Deploying from `dev`

The build pipeline keeps a checkout on the Mac up to date with `dev` and runs `.vector/deploy/deploy` there, then `.vector/deploy/health`.

**Before the first deploy**, the Mac needs the "Tephra Local" signing identity. Without it the deploy hook does nothing and fails, because creating it asks for your approval. Run `tephractl daemon install` once by hand in Terminal (`cargo build --release --locked`, then `./target/release/tephractl daemon install`). If that was interrupted while creating the identity, run `security delete-identity -c "Tephra Local"` and delete any `$TMPDIR/tephra-identity-*` folder (it can hold the unencrypted key) before trying again.

A deploy:

1. builds with `cargo build --release --locked` (a failed build touches nothing installed, and a build that leaves more than 900 s used installs nothing);
2. if the installed daemon passes the check below, copies the installed binary and plist to `tephrad.previous` and `plist.previous` in `~/Library/Application Support/tephra/bin/` (one generation);
3. runs `target/release/tephractl daemon install`, stopped after 120 s;
4. checks the result: `daemon status` shows the agent installed, running, signed by "Tephra Local" and able to read `~/Documents`; every local source that was active before is still active (if there was no healthy daemon before: none is `permission_denied`); and the pid is the same 15 s later.

`health` runs the same check without changing anything, and fails if any local source is `permission_denied`. Remote sources are not judged.

**Every deploy restarts the daemon**, a docs-only merge included. `daemon install` stops every `tephrad` this user runs, not only the agent's, so it can also stop one started by hand or by a `cargo test` running at the same time.

If the install or the check fails, and the installed files changed or the daemon no longer works, the hook restores the backup it took in this run, reloads the agent and checks again. Its last line says `restored and healthy` or `restore failed`, and the deploy still fails. With no backup from this run it restores nothing and prints the path of any older one. If `daemon install` was waiting on a signing prompt, unlock the keychain and queue a new deploy (`deploy.py request`).

If the **first** deploy with these hooks fails, the previous commit has no hook, so the pipeline records the deploy as `failed` with a rollback-failed item. A failure inside the deploy hook is still restored as above; a failure only in the health hook is not repaired.

Known limit: the check does not wait for indexing, so after an index schema bump the deploy passes while the sources are still being re-indexed.

### Recovering by hand

Put the backup back (check its date first: it is from the last deploy that found a healthy daemon):

```sh
launchctl bootout gui/$(id -u)/com.danrfletcher.tephrad
cd ~/Library/Application\ Support/tephra/bin
cp -p tephrad.previous tephrad.new && mv -f tephrad.new tephrad
cp -p plist.previous ~/Library/LaunchAgents/com.danrfletcher.tephrad.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.danrfletcher.tephrad.plist
```

Or install an older commit from a separate worktree (leave the deploy checkout alone), then revert the bad change on `dev`, or the next deploy installs it again:

```sh
git worktree add ../tephra-recover <good commit>
cd ../tephra-recover
cargo build --release --locked
./target/release/tephractl daemon install
```

## Local clones of GitHub repos

If a local source holds a git clone of a repo (its `origin` is on GitHub), the local clone wins: GitHub's copy of that repo is not indexed, and links written to the GitHub name open the local file. `tephractl source list` and `tephractl status` say what was skipped and where the local copy is.

- With two clones of one repo, the one with the shortest path is the primary (a full clone before a worktree). To choose the other, list the first one's folder in the `.tephraignore` at its source root, then restart `tephrad` (or call `source.rescan` for that source over RPC): a running daemon does not pick up the edit by itself. An ignored clone does not count, and is dropped after two clone checks, about two minutes later.
- A repo renamed or moved on GitHub is not matched until the clone's origin is updated: `git remote set-url origin <new url>`.
- A block ID that Tephra committed on GitHub does not resolve locally until you `git pull`.
- Google Drive's own folder (`Library/CloudStorage/GoogleDrive…`) is refused as a local source, and left out of a bigger source that contains it. Add it with `tephractl source add drive`.

## Linux `tephrad` for Atlas's tests

Atlas's tests run against the real `tephrad` inside the Linux `desktop-<slug>` webtop container (aarch64 on an Apple-silicon Mac), where `inotify` is the file watcher. `scripts/linux-tephrad.sh` builds and runs it there. It needs Docker and nothing else on the Mac, and it changes nothing in the Atlas repo.

```sh
scripts/linux-tephrad.sh build               # cargo build --release in the official rust image -> target/linux/ (gitignored)
scripts/linux-tephrad.sh start <slug>        # copy into desktop-<slug>, write a config, start tephrad in the background
scripts/linux-tephrad.sh status <slug>       # up (exit 0) or down (exit 3)
scripts/linux-tephrad.sh stop <slug>         # stops only that run's tephrad
scripts/linux-tephrad.sh test [<slug>] [--repeat 50] [--all]   # the rename race tests, in the container
```

- `build` uses a named volume for the cargo cache (`tephra-linux-cargo`) and one for the build output (`tephra-linux-target`). The image is `rust:1-bookworm`; `TEPHRA_RUST_IMAGE` names another.
- `start` keeps everything in `/tmp/tephra-linux/<slug>` on the container's own filesystem: its own config, `XDG_DATA_HOME` (so its own token and cache), `HOME`, log and pid file. The container user's real `~/.local/share/tephra` is never touched. `tephrad` listens on a free loopback port it picks itself (`--port <n>` asks for one; a port in use is reported, never reused). Run twice, it stops its own daemon by pid and starts one new one: there are never two. By default it seeds a vault with the golden-path notes and registers it as source `notes`; `--source <dir>` registers another folder instead (refused on a bind mount of the host, where inotify misses host-made changes) and `--no-source` registers none.
- Before anything is replaced `start` runs `tephrad --help` in the container, so a binary that needs a newer glibc than the container has fails with the glibc message. It also refuses a container whose `fs.inotify.max_user_watches` is below 8192 and names that setting.
- What Atlas's tests use to reach it: `start` prints it. From the host, with the address it printed:

  ```sh
  docker exec -e XDG_DATA_HOME=/tmp/tephra-linux/<slug>/xdg-data desktop-<slug> \
    /tmp/tephra-linux/<slug>/bin/tephractl --addr 127.0.0.1:<port> source list
  ```

  The JSON-RPC address is `127.0.0.1:<port>` inside the container (HTTP `POST /rpc` or WebSocket `/rpc`), the bearer token is the file `/tmp/tephra-linux/<slug>/xdg-data/tephra/token`, and a raw call is `docker exec desktop-<slug> sh -c 'curl -s -H "Authorization: Bearer $(cat <token file>)" -d <json-rpc> http://127.0.0.1:<port>/rpc'`.

The race tests are `crates/tephrad/tests/rename_races.rs`, six tests that start the real `tephrad` binary and race its watcher against the real `link.rename_event` RPC: event first, watcher first, both at once, event after the fix, event queued while down, and a conflicting event against a hash guess. They use real `rename(2)` calls, so the watcher side is real inotify; no test-only method exists. The file is Linux-only: on macOS `cargo test -p tephrad --test rename_races` compiles it and runs zero tests. The pairing and dedupe rules themselves (`rename_detect`) are OS-independent and their unit tests run the same on the Mac; only the adapter that turns inotify events into marks is Linux-specific. `test --repeat 50` runs every test fifty times over, each on a new daemon and vault (the flake check); `test --all` adds the edge and fence tests (E24, F5, F12). A FSEvents rename on a real Mac, a Finder rename and a `git pull` rename cannot be proved on Linux and are checked by hand.

### Remote sources against a fake server (no account, no network)

To try `source add github` and `source add drive` in the same container without a GitHub or Google account, run Tephra against the fake servers of the tests. `scripts/verify/remote-pr-17.sh` does all of the following and checks what it sees against the reference; by hand:

1. Build `tephrad` and `tephractl` with the test file store, and the fake. The plain `scripts/linux-tephrad.sh build` has no test file store, and `test_credential_file` is a startup error without it. In the rust image: `cargo build --release --locked -p tephrad -p tephractl -p tephra-remote --features tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support --bins --example remote_reference_fake`. Copy the three files to one folder and give that folder to `start`: `LINUX_TEPHRAD_OUT=<folder> scripts/linux-tephrad.sh start <slug> --no-source` (`start` also needs `remote_reference_fake` only for step 2, so copy it to `/tmp/tephra-linux/<slug>/bin/` yourself).
2. Start the fake inside the container: `remote_reference_fake <url file>`. It serves the repo `danrfletcher/atlas` and the Drive folder `Notes` on two loopback ports the system picks, writes `github <url>` and `drive <url>` to the file, and reads `down`, `up` and `quit` on stdin.
3. Add the test-only keys to the run's `config.toml` (`/tmp/tephra-linux/<slug>/xdg-config/tephra/config.toml`) and restart that run's `tephrad` with the command line `start` used: `github_api_url = "<github url>"`, `drive_api_url = "<drive url>"` and `test_credential_file = "credentials.json"`.
4. Sign in with the test file store. `printf '%s\n' anything | tephractl auth github -` stores a made-up token in `<data dir>/credentials.json`; the fake accepts any token. `auth google` opens a browser, so write the file instead: `{"google": "anything", "github": "anything"}`. `tephractl auth status` then says `signed in` twice and prints no token.
5. `tephractl source add github hello danrfletcher/atlas`, `tephractl source add drive notes Notes`, `tephractl source list --json`. Every file is `remote` with 0 bytes cached and nothing is under `<data dir>/remote/`. `tephractl fetch @hello:README.md` prints the one path it wrote. A raw call is `curl -s -H "Authorization: Bearer $(cat <data dir>/token)" -d '{"jsonrpc":"2.0","id":1,"method":"unit.list","params":{"source":"hello"}}' http://<addr>/rpc`.

The fake and the credential file never leave `127.0.0.1` and the run's own folder. Atlas, the separate client, talks to the same address with the same bearer token.

## `tephractl` commands

Every command takes `--json` (raw structured output) and `--addr <addr>` (daemon address, default `127.0.0.1:4812`).

| Command | What it does |
|---|---|
| `source add <name> <path> [--no-wait]`, `source add --local <name> <path> [--no-wait]`, `source remove <name> [--force]`, `source list` | Register, unregister and list sources. `source add` returns as soon as the daemon has registered the source and indexes it in the background; in all its forms (local, `github` and `drive`, one source or a whole account), on an interactive terminal without `--no-wait` or `--json`, it then follows the index: a `Counting files…` spinner while the files are counted, then a progress bar with a percentage and `done/total` (it asks `source.list` about every 250 ms, and shows a `Ctrl-C` hint). `Ctrl-C` stops watching and exits 0, prints one line saying indexing continues in the background, and leaves the daemon scanning (nothing is unregistered or rescanned). `--no-wait`, `--json` (the daemon's answer, unchanged) and a stdout that is not a terminal return right after the add call: `--no-wait` prints `Registered source "<name>" at <path> — indexing in background (run tephractl source list)`. `--no-wait` is accepted by the `source add` forms only. It exits 1 when `tephrad` becomes unreachable while watching (the source stays registered: run `tephractl status`), when the source turns `offline` or `permission_denied` (the status and the reason are printed), or when another client removes it. `source list` and `status` show `indexing done/total` for a local source that is still being indexed (its wire `status` stays `active`), then `active`. `source remove` of a GitHub or Drive source deletes everything Tephra keeps for it (its clone, cached files, upload buffer, pins, cursor, index rows and the source itself) and makes no request to GitHub or Drive; it never touches the remote or your credentials. It is refused, with nothing changed, while the source holds work the remote does not have: `N not pushed` (GitHub), `N pending upload` or `N needs attention` for a held conflict (Drive) or an edited cached copy (GitHub). A GitHub clone that is in the middle of a merge or rebase (or holds `index.lock`) cannot be counted and is refused too. The refusal exits 1 and prints those counts; `--force` discards that work and the cache anyway (the remote is never touched). Once your work has reached the remote, a plain `source remove` succeeds. `--force` does nothing for a local source. Over RPC `source.unregister` takes `force` as the JSON boolean `true` (anything else is refused as invalid params, with nothing removed); the refusal is a `SOURCE_ERROR` with `data: {reason: "unsent_work", not_pushed, pending_upload, needs_attention}`. Adding or removing a source sends connected WebSocket clients a `graph:changed` push with a `sources_changed` list (`[{kind: "added"|"removed", name}]`), so a client need not wait for its next check. |
| `source add github <name> [<owner/repo> [--branch <b>]] [--no-orgs] [--no-forks] [--no-wait]` | With `<owner/repo>`: register ONE GitHub repository on ONE branch (default: the repo's default branch; `source.add_github`). With no repo it is a whole-GitHub-account add: every repo the token can reach (yours, your organisations', the ones you collaborate on and forks) becomes ONE source with paths `<owner>/<repo>/...`, each on its default branch; an empty repo shows as an empty folder and an archived one is listed. `--no-orgs` keeps only the repos your login owns and `--no-forks` leaves out forks; both are refused with a repo, and `--branch` is refused without one (each before any call). A repo GitHub will not show (403 SAML, 404, 451, a tree too large to list) is skipped as `needs_attention` with its reason, and the add still succeeds. A second whole-account source for the same login is refused (`already_covered`). The source reports `indexing` while its text files are read in the background (one tarball per repo), then `active`, and is kept current by a poll of the account list about every 60 s. A repo that has a local clone is skipped (see [Local clones](#local-clones-of-github-repos)). `source remove` deletes it with every row it owns. `source list` shows a whole-account source as `github (all repos · forks off · orgs off)` with its repo count, no branch. Needs `tephractl auth github` first. The whole file list shows within seconds, every file `remote` with 0 bytes cached and nothing written to disk; text files are then read once through the API in the background (`source list` shows `indexing done/total`, then `active`) for links, headings, blocks and symbols, and the bytes are dropped. Only `owner/repo` is accepted: an owner alone, `owner/*`, `*/*`, a URL or a path inside the repo is refused ("pick one repo"). Refused with nothing registered when there is no token, the token is rejected, the repo is not found (no access looks the same), the branch does not exist or the repo has moved. A vault note can link `[[@<name>:README.md]]`; backlinks work both ways. Once indexed, a GitHub source is kept current: about every 60 s the daemon makes ONE conditional request per source (`If-None-Match` with the stored ETag; a 304 writes nothing but the last-sync time). A changed branch is read as a whole tree and applied in one step: added, changed and removed files reach the index and `ls`, changed text files are re-read through the API and re-indexed (bytes dropped, nothing written under `remote/`), and connected clients get exactly one `graph:changed` push. A file deleted on GitHub leaves the index (links to it become unresolved, as for a deleted local file); an unmodified cached copy under `remote/<source>/clone/` is deleted, a modified one is kept as `needs_attention` with the reason `deleted on GitHub`. A rename on GitHub is a removal plus an addition (no link is rewritten). `source list` shows `offline` (cannot reach GitHub: the index, links and `ls` keep answering, nothing downloads, and the next good poll returns the source to `active` with no re-index), `syncing` with the retry time (a rate limit), `auth_required` (GitHub rejected the token: run `tephractl auth github`; nothing is removed) or `needs_attention` (the repo or branch is gone, or the repo moved: the new location is shown, nothing is followed and no item is removed), each with a `note:` line. A first index that loses the network part-way shows `offline` and carries on from the files it has not read when GitHub is reachable again (no restart needed). Each file is written in one step, so a daemon killed mid-index leaves no half-written file, and the next start indexes the source again from scratch (every text file is read again; the file list is kept). A completed index survives a restart: the daemon reads no tree and no file, and the first poll sends the stored ETag. A local source literally named `github` is added with `source add --local github <path>`; `source add github ...` is always the GitHub form. |
| `source add drive <name> [<folder>] [--no-shared-drives] [--no-shared-with-me] [--no-wait]` | With `<folder>`: register ONE Google Drive folder: of My Drive, of a Shared Drive, or one shared with you (`source.add_drive`). With no folder it is a whole-Drive add: one source that lists `My Drive/`, `Shared Drives/<drive name>/` and `Shared with me/`; `--no-shared-drives` and `--no-shared-with-me` leave a root out and are refused with a folder (before any call). A second whole-Drive source for one Google account is refused (`already_covered`). `source list` shows a whole-Drive source as `drive (all of Drive · shared drives off · shared with me off)` with its folder count. `<folder>` is a path from My Drive, a folder id or a `drive.google.com` URL (quote it when it has spaces). Needs `tephractl auth google` first. The whole file list shows within seconds, every file `remote` with 0 bytes cached and nothing written to disk; Markdown, text, code and Google Docs are then read once in the background (`source list` shows `indexing done/total`, then `active`) for links, headings and blocks, and the bytes are dropped. Sheets, Slides, Forms, Drawings, shortcuts, binaries and files over 20 MB are listed by name only. Refused with nothing registered when there is no token, the token is rejected or the folder is not found. Two files with one name: the later one is `name (2)`. The changes feed is polled about every 60 s: added, edited, renamed, moved, trashed and deleted files are applied once. A local source literally named `drive` is added with `source add --local drive <path>`. |
| `fetch <id>` | Download one file of a remote source into Tephra's cache (`unit.fetch`) and print its path, and nothing else. `<id>` is `@source:path/to/file`. Nothing is fetched until you run this. A file already fetched is not downloaded again; a file with edits waiting to be pushed is printed as it is. Exits 1 with the reason on stderr when there is no file (offline, sign-in needed, failed download, full disk, or an item that is never fetched: Docs, Sheets, Slides, Forms, Drawings, shortcuts, symlinks, submodules and Git LFS pointers). |
| `resolve <id> --mine\|--theirs` | Settle a Google Drive file you edited that was also changed on Drive (`resolve`; `ls` shows `needs_attention` and `changed on Drive`). A saved edit of a fetched Drive file goes back to Drive on its own, as a new revision, within seconds (the state is `pending_upload` until it has); if Drive's copy changed since you fetched it, nothing is sent and the file waits for you, with your edits still on disk. `--mine` sends your version as a new revision on top of Drive's current one (the other change stays in Drive's history). `--theirs` keeps your edits beside the file as `<name>.mine` and refreshes the file from Drive. `<id>` is `@source:path` (the `@` may be left off). An id that is not a file of a Drive source, or a file with nothing to settle, exits 1 with the reason and changes nothing. A failed upload (network, rate limit, Drive busy) is retried with a wait of 1, 2, 4 … up to 60 s for as long as it takes, and survives a restart. |
| `pin <id> [--yes]`, `unpin <id>` | Keep a remote file or folder downloaded, or stop (`unit.pin`, `unit.unpin`). `<id>` is `@source:path/to/file` or `@source:path/to/folder/`; a folder pin covers its files now and the ones added later. `pin` prints the file count and the total bytes first, and what is skipped because it is never downloaded (Google Docs, Sheets, Slides and Forms, symlinks, submodules, Git LFS pointers); a pin larger than a fifth of the cache limit asks `[y/N]` on a terminal (`--yes` skips it; with no terminal and no `--yes` it exits 1 and pins nothing). The files then download in the background and the cache never drops them. Pinning what is pinned, and unpinning what is not, exit 0 and say nothing changed; `unpin` leaves the files cached but droppable. Nothing is written to the remote. |
| `cache status`, `cache set-limit <limit>`, `cache on <source>`, `cache off <source>` | The content cache of remote files (`cache.status`, `cache.set_limit`, `source.set_cache`). `cache status` prints the bytes cached, the limit, `over limit` while it is true, the bytes pinned files take, a warning when pinned files alone are over the limit, and the `.git` bytes on a line of their own (not counted toward the limit, never dropped), then one line per source with its cache flag. `cache set-limit 10GB` (or `500 MiB`; units `MB`, `GB`, `MiB`, `GiB`; `0` is allowed) changes the limit now, saves it as `cache_limit` in `config.toml` and runs a pass; a value that does not parse is refused with the reason and the old limit is kept. Over the limit, the least recently used files go back to `remote` (still listed, links intact, `fetch` brings them back) once they have been unused for 10 minutes; pinned files, edits not yet pushed and files being downloaded are never dropped, so the limit is soft and a fetch never fails because of it. `cache off <source>` drops a fetched file about 10 minutes after its last use even under the limit (pinned files stay); `cache on <source>` is the default and ends that. The flag shows in `source list` (`cache on` or `cache off`, with the bytes cached) and as `cache` in the `unit.list` answer (`ls --json`). Dropping a file only removes the local copy, and nothing is sent to GitHub or Drive by it; a file with an edit that has not gone up yet is never dropped. An unknown source or a local one is refused with a plain message. |
| `source promote <name> <path>` | Make a folder of a registered source its own source (`source.promote`). The folder's files leave the parent, links that must change to keep resolving are rewritten for you (`@source:` prefixes), and connected clients get one `graph:changed` push with `sources_changed: [{kind: "promoted", name}]`. Refused, with nothing changed, when the folder is a source root or in no source, is a file, its source is offline, or the name is invalid or taken. `source promote <name> @<parent>:<folder>` does the same for a repo (`@gh:owner/repo`) or a Drive folder (`@gdrive:My Drive/Notes/2026`) of a whole-account source (see ARCHITECTURE.md, "Promoting a repo or a Drive folder"): the parent never lists it again, and links in files that may not be written are listed as skipped and kept pending. `source add` still refuses a root nested in another. |
| `source unpromote <name>` | Fold a promoted source back into the source it was promoted out of (`source.unpromote`). Its files return to the parent, the links the promote rewrote are rewritten back, and connected clients get one `graph:changed` push with `sources_changed: [{kind: "unpromoted", name}]`. `source remove` of a promoted source does the same thing. It is not an undo: the promote stays in `fixes`, with the unpromote above it. Refused, with nothing changed, when the source is unknown, was not promoted (or its parent was removed), or its parent is offline. A repo or Drive folder that `source promote` made a source of its own folds back the same way (also refused while the parent is still indexing, while edits are queued for upload, and while a source was promoted out of it): its clone, if it has one, is moved untouched to `remote/<parent>/kept-clones/<repo>` and the path is printed, and when it followed another branch than the parent's default the parent's wins and a note says so. |
| `source rename <old> <new>` | Rename a source (`source.rename`). Every `@old:` link in every source is rewritten to `@new:` (anchors and aliases kept; code files change in comment text only; plain Markdown links are never touched; a link in a PDF or Office document is logged `needs_manual_fix` and not written), the registry row, the cache and the watcher move to the new name, `fixes` shows one `source_rename` entry, and connected clients get one `graph:changed` push with `sources_changed: [{kind: "renamed", name, old_name}]`. Renaming to the same name does nothing and succeeds. Refused, with nothing changed and the reason in `error.data.reason` (`invalid_name`, `name_taken`, `unknown_source` or `source_offline`; the same strings, with `not_inside_a_source`, `is_a_source_root`, `not_a_folder`, `nested_source` and `not_promoted`, are what `source add`, `source promote` and `source unpromote` refuse with), when the new name is empty, has a space, `/`, `@`, `:` or `*`, or is taken (compared without regard to case). |
| `status` | Daemon and source status. |
| `ls <source> [folder] [-r]` | List one folder of a source (works for an offline source, from the cache). |
| `search <query> [--limit n]` | Find files by name, title or path across every source. |
| `search --in <id> "#<query>"` | Find headings in one file. A bare `#` lists them all. |
| `search --in <id> "^<query>"` | Find blocks in one file. A bare `^` lists them all. |
| `search "^^<query>"` | Full-text search of the blocks of every file of every source. |
| `link resolve [--source <name>] <target>` | Resolve a link. A block link prints the block's ID and line, and `moved` if it was found in another file. |
| `link refactor --source <name> --old <path> --new <path> [--apply] [--yes]` | Preview or apply the link rewrites a file move needs. |
| `block-id <unit-id> --line <n>` or `--symbol <name>` | Give a block an ID and print the link to it. |
| `backlinks <id>` | The links to one file (`@s:path`) or one block (`@s:path#^id`), one row per link with its line. |
| `fixes [--since <30m\|2h\|7d\|date>] [--json]` | The log of automatic link fixes (`fix.list`), newest first: `time kind old -> new (n files) status`; an `uncertain` line ends with ` - why`. It only reads. |
| `daemon install`, `daemon uninstall`, `daemon status` | Run `tephrad` as a launchd agent (macOS only). |
| `auth github [-]` | Sign in to GitHub. It reads a token with echo off (or one line from stdin with `-`; a token is never an argument, so it cannot reach shell history or `ps`), checks it with `GET /user`, and only on a 200 stores it in the macOS Keychain and prints `signed in as <login>`. A rejected, empty or whitespace-containing token, a rate limit or a network error exits 1 and stores nothing. Use a fine-grained read-only token. |
| `auth google` | Sign in to Google Drive in your browser (loopback redirect on `127.0.0.1`, PKCE). It prints the consent URL, opens it, waits up to 5 minutes, and stores the token set, refresh token included, in the Keychain. It needs `google_client_json` in `config.toml`: the path to the JSON of your own Google Cloud OAuth client of type Desktop app, with the consent screen published In production (a client left in Testing mode gets refresh tokens that expire after 7 days). |
| `auth status` | One line per provider, `signed in` or `auth_required`, read from the Keychain only (nothing is sent; a credential the provider has since revoked still reads `signed in`). `--json` gives `{"github":{"state":...},"google":{"state":...}}`. It never prints a token. |
| `auth logout github` or `auth logout google` | Delete that provider's Keychain item and leave the other alone. Local only: the token is not revoked at the provider. Not signed in is not an error. |

The `auth` commands need neither the daemon nor the bearer-token file, and add no RPC method. Credentials live only in the macOS Keychain, one item per provider; if the Keychain cannot be used the command exits 1 with `Keychain unavailable` and nothing is written anywhere else. `config.toml` keys read by `tephractl`: `google_client_json`, and, for tests only, `github_api_url` (a loopback URL) and `test_credential_file` (honoured only by a build with the `test-credential-store` feature).

Keys of `config.toml` that matter to remote sources: `cache_limit` (a number and a unit, default `10 GB`; `tephractl cache set-limit` writes it) and `google_client_json` (the path to the JSON of your own Google OAuth client, needed by `tephractl auth google`). Four keys exist for tests only and are marked TEST ONLY in the config `tephrad` writes: `github_api_url` and `drive_api_url` (replace the GitHub and Google Drive API addresses; each must be `https://`, or `http://` on a loopback address, and anything else is a startup error), `test_credential_file` (a file in place of the Keychain; a startup error in a build without the `test-credential-store` feature) and `cache_idle_seconds` (shortens the ten minutes before a cache-off file is dropped). The adapters read their base URLs from these keys, so a test can point the daemon at a fake server on `127.0.0.1`; nothing else reaches the network.

Searches never change how a link resolves: an unprefixed `[[Name]]` resolves only inside its own source.

## What Tephra writes to your files

Tephra reads your files and never changes them, except in three places. Each writes a temp file, syncs it and renames it over the original, and writes nothing if the file changed since it was read.

1. `link.apply_refactor` (`tephractl link refactor --apply`): rewrites the links that a moved file breaks.
2. `block.ensure_id` (`tephractl block-id`): adds a block ID to the one block you pick, and nothing else.
3. The duplicate block ID rename: when an edit makes an ID that a file already had appear a second time, the new copy is renamed (`^summary` to `^summary-1`, a Tephra-format ID to a fresh one) and the original keeps its ID, so links stay on it. Only the ID token changes. A file that already had duplicates when Tephra first scanned it is never written, and the same ID in two different files is allowed.

## How it was built

Tephra is a proof-of-concept test for, and was built by Dan's autonomous build pipeline: a Python state machine hands each pull request to a coder agent, then to a separate reviewer agent, then to a tester agent that runs the real daemon in a container. A pull request only opens after both pass. Dan wrote no Rust for this project. From the first commit (12 Oct 2026, 21:59 BST) to the opening of pull request 7 (14 Oct, 13:12 BST) took 39 hours of wall-clock time. For 24 of those hours the pipeline sat blocked overnight awaiting a human to resume it. Legitimate build time was about 15 hours, fully active and autonomous. Pull requests 1 to 7 went through 38 reviewer runs and 10 tester runs. What those gates caught is in [docs/FINDINGS.md](docs/FINDINGS.md).

## Docs

- [Architecture](docs/ARCHITECTURE.md)
- [What the review and test gates caught](docs/FINDINGS.md)
- Docs site: https://danrfletcher.github.io/Tephra/ (goes live once GitHub Pages is enabled)
