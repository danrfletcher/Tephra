# Architecture

Tephra is a federated link and graph engine for plain-text knowledge: a background daemon (`tephrad`) that indexes any number of folders ("sources") into one link graph, and a command-line client (`tephractl`) that talks to it. Obsidian vaults, code repositories and plain folders are treated as equal siblings in one namespace.

This page describes `main`. What is not built yet is listed in [Not built yet](#not-built-yet).

```
 tephractl  ──┐                          ┌─ source "notes"      (a folder of notes)
 (CLI)        │  JSON-RPC 2.0            ├─ source "atlas-repo" (a code repository)
 future       ├─ HTTP + WebSocket ──►  tephrad ──► watcher ─► parser ─► SQLite cache ─► in-memory graph
 clients      │  127.0.0.1:4812,        (daemon)        ▲                                   │
              │  bearer token                           └──────── graph:changed (push) ◄────┘
              ┘
```

## Crates

| Crate | Job |
|---|---|
| `tephrad` | The daemon: config and auth token, source registry, filesystem watcher, JSON-RPC server. Headless by design: no UI of any kind. |
| `tephra-parser` | Pure parsing, no I/O and no resolving. Markdown (`pulldown-cmark`): frontmatter, headings, `[[wikilinks]]` (including `[[@source:path]]` and `[[path#^id]]`), `[markdown](links)`, `#tags` and `^block` ids, with every occurrence of an ID kept. Code (tree-sitter, 13 languages): symbols, comment blocks and `// ^id`, `# ^id` and `-- ^id` block IDs. Text of `.docx`, `.pptx` and PDF documents by paragraph, slide or page. |
| `tephra-cache` | The SQLite database (WAL mode): sources, units (each with a kind, size and `too_large` flag), links, tags, blocks, headings, symbols, a trigram full-text table and per-source scan state. Schema version 2. A source can be removed logically (`tombstone_source`, one short transaction; the `deleting_sources` table, which is not part of the rebuilt schema, so no version bump): it vanishes from every reader and its name is free at once, and its rows are then deleted in batches of at most 250 units per transaction (`delete_source_batch`, then `finalize_tombstoned_source`; `list_tombstoned_sources` lists what a restart has to finish). Writes of many units can be committed in bounded chunks (`write_in_chunks`, `upsert_units_chunked`). Versioned: on a schema change it drops and rebuilds rather than migrating, and tries to keep the rows of offline sources. |
| `tephra-graph` | The in-memory link graph built from the cache: forward links, backlinks, tags, and the link resolver. |
| `tephra-remote` | Adapters for GitHub and Google Drive (read side, plus the one Drive upload of PR-11), and what they stand on: the credential-store trait (macOS Keychain; a file store only behind the `test-credential-store` feature) and the API-URL rule, both re-exported by `tephrad`. The adapters read one named repo or one Drive folder; the only write there is is `DriveUploader::replace_media` (new content for a Drive file that exists, one `PATCH` of the media route; nothing creates, deletes, trashes, renames or moves, and the GitHub adapter never writes, enforced by `tests/fence_adapter_surface.rs`). They never follow a redirect and never sleep: a rate limit (E1) is answered as `RateLimited { retry_at }` and a rejected token (E2) as `AuthRejected`, latched until the stored token changes. A non-default base URL is accepted only for a loopback host. In-process fake GitHub and Drive servers (feature `test-support`, loopback only) back the tests. Depends on neither `tephrad` nor `tephra-cache`. |
| `tephractl` | The CLI client: `source add/remove/list` (GitHub and Drive too), `status`, `ls`, `search`, `fetch`, `pin`/`unpin`, `resolve`, `cache status/set-limit/on/off`, `fixes`, `link resolve`, `link refactor`, `block-id`, `backlinks`, `daemon install/uninstall/status` and `auth github/google/status/logout`. Holds no state (the `auth` commands keep the GitHub and Google credentials in the macOS Keychain through `tephra-remote`, need no daemon and open a socket only for `auth google`'s loopback redirect on `127.0.0.1`); every change to your files is made by the daemon (see [What Tephra writes](#what-tephra-writes)). |

## How a source plugs in

1. `tephractl source add notes /path/to/notes` calls `source.register`. The name becomes a namespace: every note in it is addressed as `@notes:path/to/note`.
2. `tephrad` walks the folder. Ignored names (`.git`, `node_modules`, `target`, `.venv`, `venv`, `__pycache__`, `.DS_Store`, `Library` and `.Trash` directly under `$HOME`, plus anything listed in a `.tephraignore` at the source root, and Google Drive's own folder (`Library/CloudStorage/GoogleDrive…`) when a bigger source contains it, which is left out of that source's index) are pruned before the walk descends into them, and the walk streams rather than collecting every path first. Every other file becomes a unit with one of five kinds: `prose` (Markdown and other text notes), `code` (13 languages, read with tree-sitter), `document` (`.docx`, `.pptx` and PDF, read for their text), `text-other` or `binary`; a folder is listed as a `folder`. Files over 20 MiB (the 20 MB cap) are indexed by name only.
3. Each `prose` and `code` file is parsed to a unit and written to the cache with its links, tags, headings, symbols and blocks; a document is written with its text by page, slide or paragraph; a `text-other` file is searchable by blank-line-separated block; a binary or too-large file is written as a unit with its name, kind, size and mtime only. The cache is SQLite schema version 2: a cache from an older version is rebuilt, and every source is rescanned as if it were new. A scan records when it starts and finishes, and the daemon rescans any source whose scan never finished (for example after a `kill -9`) on its next start. A `notify` watcher keeps it current: filesystem events are debounced (250 ms) and coalesced, the file is re-parsed, and the graph is updated. Connected WebSocket clients get a `graph:changed` notification: `{source, paths}`, the source and the files that changed, after the in-memory graph is refreshed. When Tephra's own link fix has something to report, the same notification also carries `fixes`, a list with one entry per rename fixed: `{kind, source, old, new, files_changed, status, deferred}` (and `new_source`, only when a move crosses sources). `kind` is `rename` (a folder rename is one entry with the folder's old and new path); `status` is `applied`, `partial` or `needs_manual_fix`, as in the fix log; `files_changed` counts only the files actually rewritten and `deferred` the linking files left for a retry or a person (0 when every file was written). Then `paths` are the files the fix rewrote. A fix batch makes ONE notification, however many renames, files or sources it holds (a move across sources writes in both: `source` is the entry's source, and `paths` lists every file written, in either source, as absolute paths); the log entry is written and the graph refreshed before it is sent, so a client that re-queries on receipt sees the new links and `fix.list` already holds the entry. A retry that finishes leftover work sends its own entry (`applied`, `deferred` 0). A push with no fixes (an ordinary edit) has no `fixes` key and is unchanged, so a client that ignores `fixes` is unaffected. The push is data only and is never waited on: with no client, an HTTP-only client or a lagging one it is dropped and the fix and its log entry stand. The fix's own writes are recorded (path, size, mtime) as Tephra's own, so the watcher drops their events and they start no second push and no further fix; an edit made to a file after the fix wrote it is not dropped. A change to the list of sources sends ONE `graph:changed` of its own, with the same `source` and `paths` (`paths` empty: the whole source) and a `sources_changed` list, `[{kind, name}]`: `source.register` sends `added`, `source.unregister` of a registered source sends `removed`, and a rename sends `renamed` with the new name in `name` and the old one in `old_name`; `source.promote` sends `promoted` and `source.unpromote` sends `unpromoted` (and so does `source.unregister` of a promoted source). It is sent by the registry after the change is made, so every caller of `register` and `unregister` pushes (`tephractl source add` and `remove` included, with no client involved), and it goes out after the in-memory graph is refreshed, so a client that re-queries `source.list` or `unit.resolve_link` on receipt already sees the change. A register that fails or is rolled back, an `unregister` of a name that is not registered, a restart, a rescan, a file change and a fix send no `sources_changed`. The push is dropped when no client is listening. A client that ignores `sources_changed` re-queries as before.
4. If a source's folder goes missing (an unmounted drive), the source is marked offline. Its cached index is kept, and links into it resolve with an `(offline)` marker until it returns.

Sources are independent: a missing or broken source does not corrupt another.

## How links resolve

- `[[Note]]` (no prefix) resolves within the note's own source, by file name or path, shortest path first. If two files tie, the resolver returns an error listing every candidate rather than guessing.
- `[[@atlas-repo:README]]` resolves in the named source. Reaching across sources needs the explicit `@source:` prefix; there is no search across all sources for an unprefixed link.
- A target that matches nothing is reported as unresolved, which is a different result from ambiguous.
- `[[@source:path#^id]]` links to a block (write block links as `[[path#^id]]`, or with the `@source:` prefix to reach another source). The named file is looked at first (`block {id, line, moved: false}`; for a code file `line` is the definition's first line, the one that carries the ID comment). If the ID is not there and is a Tephra ID (exactly 6 characters of `a-z0-9`), the one other file of the same source that has it is the answer, with `moved: true`; two or more files, or one file with the ID twice, is an ambiguity error that lists every file and line, never a guess. A typed ID such as `^summary` missing from its file is unresolved, whatever other files hold, and the search for a moved ID never leaves the source. `#Heading` and `#symbol_name` anchors resolve to the file and carry `block: null`. `[[path^id]]` (no `#`) is never a block link.
- **Duplicate block IDs.** Within one file, a duplicate is renamed (see [What Tephra writes](#what-tephra-writes)); across files it is allowed, and resolving it gives the ambiguity error above. A file that already held a duplicate when it was first scanned is left as it is, and resolving that ID lists every line.
- `graph.get_backlinks` takes a unit id (`@s:path`, every link to the file, anchored or not) or a block id (`@s:path#^id`, only links to that block, including links written to the block's old file that find it here as `moved`). Each row has the `line` of the link (1-based; `null` for a link in a document, which has pages, not lines), and there is one row per `(from, line)`. The cache keeps the line in `links.line`; a cache without it is rebuilt, and an offline source's links come back with `line` null until its next scan. `tephractl backlinks <id>` prints it.

## The RPC surface

JSON-RPC 2.0 over HTTP (`POST /rpc`) and WebSocket (`GET /rpc`) on `127.0.0.1:4812`. Every call needs the local bearer token (a file in the daemon's data directory, mode 0600); it is re-read and checked on every HTTP request and every WebSocket message. The method set is a closed list of 27 (`METHOD_NAMES` in `crates/tephrad/src/rpc/dispatch.rs`, with a test that the dispatch table is exactly that set). The calls of a GitHub or Drive source, with a captured sample of each answer and refusal, are in [Remote sources](#remote-sources):

- `source.register`, `source.unregister`, `source.list`, `source.rescan`
- `source.add_github` (`{name, repo?, branch?, include_orgs?, include_forks?}`): with `repo`, register a GitHub repository on one branch (default: the repo's default branch); a source is one repo. `repo` must be exactly `owner/repo`: an owner alone, `owner/*`, `*/*`, a URL or `owner/repo/extra` is refused with `data.reason` `pick_one_repo` and no request is made to GitHub. With `repo` left out the call is a whole-account add (every repo the token can see); `include_orgs` and `include_forks` are JSON booleans that default to `true` and are sent by `tephractl` only when `false`. A branch needs a repo, and the two switches only mean something without one: `branch` without `repo`, or `include_orgs` / `include_forks` with `repo`, is refused as invalid params (-32602) naming the key, and so is a switch or a `repo` / `branch` of the wrong type (a `repo` that is an empty string included), with nothing stored and no request to GitHub. A whole-account add that passes those checks and the name rules lists the account (see the whole-account paragraph below); its indexing and polling are described in the whole-account paragraphs below. `source.list` shows a whole-account row with `branch` null, `head_sha` null, `scope` (`all repos`, then ` · forks off` and ` · orgs off` when a switch is off) and `repo_count`; the row of a single repo is unchanged and has none of those keys. The name follows the local rules (same checks, same case-insensitive collisions, across local and remote sources). Before anything is stored the daemon checks, with plain reasons in `data.reason` (`auth_required` for no token and for a rejected one, `permission_denied`, `not_found` (no access looks the same as not found, and the message says so), `unknown_branch`, `repo_moved`, `rate_limited`, `invalid_name`, `name_taken`; any other failure is `could not reach GitHub`): the token, the repo, the branch, then lists the WHOLE tree at the branch's head commit (a truncated recursive listing is finished level by level, so no file is lost or doubled; an empty repo, which GitHub answers with 409, registers with 0 files). A refusal changes nothing. The listing is stored as units in state `remote` (kind from the file name alone; size from the tree; 0 bytes cached; no path on disk; symlinks and submodules listed by name, never followed or fetched) and the call returns `{name, kind: "github", repo, branch, commit, files, status, index_done, index_total}` within seconds. A background job then reads each text file once through the API by the blob sha taken at listing (so a branch that moves mid-index never mixes commits), parses it with the same parsers as a local file into links, headings, blocks and symbols, and drops the bytes: no file is created under the data dir. A file over the index cap, a known-binary extension, an LFS pointer and a submodule are listed by name only and never read. `source.list` shows the row with `kind`, `repo`, `branch`, `cache`, `cache_bytes`, `git_bytes`, `status` (`indexing` with `index_done`/`index_total`, then `active`) and `last_scanned_at`; `unit.list` shows `state`, `cache_bytes` and `reason` per entry and never calls GitHub. A rate-limit answer during indexing backs off and the index goes on; a token that goes bad sets `auth_required`. At the next start the daemon answers `source.list` and `unit.list` from the cache with no GitHub call, and a first index that was interrupted is finished then (polling and offline handling come later). A remote source is not renamed, removed, rescanned or watched in this version, and no remote file is ever written, moved or renamed. A vault link `[[@<name>:README.md]]` resolves like any other, and backlinks work both ways. `tephractl source add github <name> <owner/repo> [--branch <b>]` calls it.
- `source.add_drive` (`{name, folder?, include_shared_drives?, include_shared_with_me?}`): with `folder`, register one Google Drive folder: a folder of My Drive, of a Shared Drive the account is in, or one shared with the account (its paths stay relative to that folder). With `folder` left out the call is the whole-Drive add: one source, target `@drive`, that lists three roots, `My Drive/`, `Shared Drives/<drive name>/` and `Shared with me/`, and every item is under exactly one of them. `include_shared_drives` and `include_shared_with_me` are JSON booleans that default to `true` and are sent by `tephractl` only when `false`; a root whose switch is off is not listed and no request for it is sent (no `/drives` call, no `sharedWithMe` query), so with both off only `My Drive/` is listed. The switches and the signed-in Google user id are stored in the source's options row. `folder` with a switch, a switch or `folder` of the wrong type, or an empty `folder`, is invalid params naming the key, with nothing stored and no request to Google. A whole-Drive add answers like a folder add (`folder` is `@drive`, `folder_name` says which roots); its `source.list` row has `branch` null, `head_sha` null, `scope` (`all of Drive`, then ` · shared drives off` and ` · shared with me off`) and `folder_count`. `folder` is a path from My Drive (`Notes/2026`), a file id or a `drive.google.com` folder URL; the name follows the local rules. Before anything is stored the daemon checks, with plain reasons in `data.reason` (`auth_required` for no token and for a rejected one, `permission_denied`, `not_found`, `rate_limited`, `invalid_name`, `name_taken`, `not_a_folder`, `invalid_folder`, `ambiguous_folder` (two folders answer to that path), `whole_drive` (`root`, `/` or the id of the root of My Drive named as a folder: omit `folder` to add the whole Drive)): the token, then the folder (one metadata read of the picked folder only), then takes the changes feed's start position (for a whole Drive, or a folder of a Shared Drive, with `supportsAllDrives=true`), THEN lists the whole folder (breadth first, every page; a shortcut is listed and never followed; a file with two parents is listed once, under the first parent inside the folder; trashed files are left out). The call returns `{name, kind: "drive", folder, folder_name, files, status, index_done, index_total}` within seconds with every entry `remote`, 0 bytes cached, no `alt=media` and no export made. The whole-Drive listing: My Drive is walked first, then every Shared Drive the account is in (all pages of `GET /drives`; each walked with `driveId` and `supportsAllDrives=true`), then what others shared directly with the account (all pages of the `sharedWithMe` query, each folder walked). A file reachable by several paths is listed once, by file id, under the first root that reaches it (My Drive, then Shared Drives, then Shared with me). Two Shared Drives with one name: the later one (created time, then id) is `Shared Drives/<name> (2)/`; two items of one name at the top of `Shared with me/` follow the same rule, and a clash inside a folder follows the rule of a folder add. A Shared Drive name with a `/`, `..`, a control character or more than 255 bytes gets a safe path segment that stays inside `Shared Drives/`. Shortcuts are listed by name and never followed, trashed items are left out, a folder cycle ends, and an empty Drive adds cleanly. A rate limit, a rejected token or a connection failure at any listing step refuses the whole add (`rate_limited`, `auth_required`, `could not reach`) and leaves no source, no item, no options row and no event. The changes feed's start position is taken and stored before the first listing page is asked for. The add itself reads no content. Right after it returns, a background job reads each text kind once, across all three roots (a file that is in two roots is read once): Markdown, text and code by media download, a Google Doc through the `text/markdown` export; each is parsed for links, headings and blocks and the bytes are dropped, and the source becomes `active` when every one is read; nothing is written under `remote/<name>/`. Sheets, Slides, Forms, Drawings, shortcuts, binaries and files over 20 MB are listed by name only (kinds `gdoc`, `gsheet`, `gslides`, `gform`, `gdrawing`, `gshortcut`, `document`, `binary`, `prose`, `code`). Two files with one name in a folder: the later (created time, then file id) is `name (2)` for good, the same string in its unit id; a link to the plain name is ambiguous and names both; `[[@src:Plan (2)]]` reaches the later one only. About every 60 s the changes feed is polled: every page is drained, every changed text file read, and the whole result is applied in one transaction together with the new position, so a failure part-way keeps the old position and the page replays. Added, edited, renamed (same file id; the parsed row moves with it and the rename is recorded in the fix log), moved, trashed and deleted files reach the index, and connected clients get one `graph:changed`. A position Drive no longer accepts, or an index cut short before it finished, indexes the folder again from scratch; a finished index survives a restart and resumes from its position. A rate limit shows `syncing` with the retry time; a rejected token shows `auth_required` (`tephractl auth google`); neither removes anything. A whole-Drive source is kept current from ONE changes feed, the account's, with the Shared Drives in it (`supportsAllDrives` and `includeItemsFromAllDrives`, never a feed per Shared Drive); its position is kept in the source's `remote_cursors` row like any Drive source's, and a position Drive no longer accepts lists every root again and reads every file again. A change to a folder (added, renamed, moved, trashed) can change the paths below it, so the root that holds it is listed again, metadata only, and no other root is asked for; what the poller knows of each root's folders is kept in memory only, so after a restart a root is listed once, at the first folder change that could concern it. The Shared Drives are listed again every ten minutes of the daemon's clock, not at each poll: a drive that is new is listed from scratch, a drive that is gone has its items, units and cached copies dropped, and a drive created since the last list is not in the index until the next one. A file that is reachable by several paths has one row, keyed by its file id, under the first root that reaches it (My Drive, then Shared Drives, then Shared with me), so a file moved from My Drive into a Shared Drive moves its row. A rate limit during the first index or a poll shows `syncing` with the reset time, resumes, and loses no root that was finished; the position is not advanced past a change that was not read. A file the account may only view (`capabilities.canEdit` false on the single-file read that precedes a write) is refused with `read_only` by an upload, `block.ensure_id` and a link fix before any write request is sent; browse, search, fetch and pin work on it. A source whose one folder is in a Shared Drive keeps that drive's id in its `branch` column (it is shown nowhere: `source.list` has `branch` null for a Drive) and is followed Shared Drive aware end to end: every listing, the re-list and the full re-index after a lost position use `supportsAllDrives`, `includeItemsFromAllDrives` and `driveId`, the start position is taken with `supportsAllDrives=true`, the poller reads the changes feed with `supportsAllDrives` and `includeItemsFromAllDrives` and ignores a change of another drive, and a media or export read that Drive answers with not found is asked once more with `supportsAllDrives=true` (a My Drive read costs the one request). A folder of My Drive, or one shared with the account from somebody's My Drive, sends none of these. The root of My Drive is told from a folder shared with the account by its id (`files/root` resolves to it), not by the folder having no parents: Drive shows a person only the parents they can see, so a shared folder often has none. `tephractl source add drive <name> <folder>` calls it.
- `unit.fetch` (`{unit}`; `unit` is `@source:path`): puts one file of a remote source in Tephra's content cache, `<data_dir>/remote/<source>/` (GitHub files under `clone/`), at the same relative path, and answers `{unit, path, state, size}` once it is there: `path` is absolute, `state` is `cached` (or the file's own state when it holds edits that are not pushed yet: such a file is returned as it is and never overwritten). It is the only call that downloads a file: nothing is fetched in the background. The body is streamed to a temporary file in the same directory, checked against the listing (size and git blob id), fsynced, renamed into place and the directory fsynced, so a reader never sees half a file; a failure leaves no file and no temporary file, the item `remote`, and the reason in `unit.list` (`reason`, starting `fetch failed:`). Fetches of one file at the same time share one download and one result. Every remote name is mapped to a safe path: `/`-separated parts only, `.`/`..`/empty/control characters/`\\` escaped as `%XX`, `%` itself as `%25`, a `.git` part as `%2Egit`, a name over 255 bytes cut with a hash tail, names that differ only by case kept apart; the mapping is deterministic and never leaves the cache root, and a symlink inside it is never followed. A refusal is a `SOURCE_ERROR` (-32011) with `data.reason`: `unknown_unit`, `not_remote` (a file of a local source), `not_fetchable` (a Google Doc, Sheet, Slides, Forms or Drawing, a shortcut, a symlink, a submodule or a Git LFS pointer; `data.url` is where to open a Google file, `data.kind` says what it is), or why a download failed (`auth_required`, `permission_denied`, `remote_missing`, `server_error`, `rate_limited`, `offline`, `connection_dropped`, `corrupt_body`, `disk_full`, `disk_error`, `unsafe_path`, `in_the_way`). No credential is in any of them.
- `resolve` (`{unit, keep}`; `unit` is `@source:path`, `keep` is `mine` or `theirs`; atlas-27 PR-11): settles a Drive file that is `needs_attention` with the reason `changed on Drive`. `mine` queues the edit again on the revision Drive has now and answers once it has gone up (up to 10 s; `state` is `cached`, or `pending_upload` when it is still waiting); `theirs` copies the edited file to `<name>.mine` first (`<name>.mine.2`, `.3` … when that name is taken), clears the hold, drops the queue entry and fetches the file from Drive, answering `{unit, keep, state, mine_path, path}` (`fetch_failed` instead of `path` when Drive could not be reached: the hold is cleared all the same and `fetch` brings the file). Refused, with nothing changed, as a `SOURCE_ERROR` with `data.reason` `unknown_unit`, `not_drive` (not a file of a Drive source) or `nothing_to_resolve` (no conflict held for that file, including a second `resolve` of the same one). `tephractl resolve <id> --mine|--theirs` calls it.
- `unit.pin` (`{unit, confirm?}`) and `unit.unpin` (`{unit}`; atlas-27 PR-12): keep a remote file or folder downloaded. `unit` is `@source:path`; a trailing `/` marks a folder, and the pin is stored as a path prefix (one row per pin in `remote_pins`, keyed by source name, not tied to the items, and kept across a cache schema rebuild), so a folder pin covers the files under it now and the ones a later sync adds, and a file under a pinned folder is never matched by a sibling that only shares the name's start (`Trip Plans` does not cover `Trip Plans-old`). `unit.pin` plans from the index alone, with no request to the remote, and answers `{unit, status, kind, files, total_bytes, skipped, cap_bytes, warning?}`: `files` and `total_bytes` count the files a fetch would download, and `skipped` counts by kind what it refuses (Google Docs, Sheets, Slides and Forms, shortcuts, symlinks, submodules, Git LFS pointers), which is never counted or requested. `status` is `needs_confirm` when `confirm` is not `true` and the total is more than a fifth of the cache limit (exactly a fifth does not ask): nothing is written and nothing is downloaded. Otherwise it stores the pin and answers `pinned` at once, or `already_pinned` with nothing changed; the files then go `remote`, `downloading`, `pinned` in the background, one source at a time through the same coalesced download as `unit.fetch`, and a file added or changed by a later sync is fetched after that sync with no new call. A download that fails leaves the file `remote` with the reason, the other files go on, the pin stays and the next sync tries again; pins and downloads cut off by a restart are finished at the next start. A pin that takes the pins past the cache limit only adds a `warning`: nothing is refused and a pinned file is never dropped (`cache.status` then shows `over_limit` and its own `warning`). A pinned file with edits not sent yet shows `pending_upload`, and `unit.list` marks a covered entry `pinned: true` as soon as the pin is stored. A file deleted on the remote takes its own pin row with it; a deleted file inside a pinned folder drops only that item and its edited copy is kept as `needs_attention`. A Drive file renamed or moved keeps its pin (the pin row gets the new path in the same transaction as the sync, and the file is fetched again under it), and a Drive folder renamed keeps its pin when every file that was under it moved to one other folder that held nothing else; a file that only left a pinned folder is not followed. A pinned GitHub path that is renamed is, for now, a delete plus an add, so its pin is lost. `unit.unpin` removes the pin and nothing else: the files stay cached, are evictable again (unless another pin still covers them), and stay listed with their backlinks; it answers `unpinned`, or `not_pinned` with nothing changed (and `covered_by`, the folder whose pin keeps a file). Both are idempotent, neither writes to the remote nor runs a git command, and a refusal writes no row: `unknown_unit`, `not_remote`, `not_found` (no such path in the source), `invalid_path` (`..`, an absolute or empty part, a path outside the source) and `not_fetchable` (a Google Doc, Sheet, Slide or Form, a symlink, a submodule or an LFS pointer, with `data.url` and `data.kind` as for `unit.fetch`). `tephractl pin <id> [--yes]` calls `unit.pin` and `tephractl unpin <id>` calls `unit.unpin`; neither is replayed after a lost reply.
- Drive edits (atlas-27 PR-11, G13 and G14). A save into a cached Drive file in `<data_dir>/remote/<source>/` (also a file that was dropped from the cache and is back on disk, E24) is seen by a watcher on that directory, with a scan at start and every 5 s as a net for a dropped event: a copy whose bytes differ from the hash noted when it was fetched becomes `pending_upload`, with one row in the `upload_queue` table (one per file; a second save leaves the row and its `base_revision`, the revision the copy was fetched at, as they are, and the newest bytes are read when they are sent). `pending_upload` outranks `downloading`, `pinned` and `cached` and is outranked only by `needs_attention`. The worker reads Drive's `headRevisionId` right before each upload: equal to the base, the bytes go (one `PATCH` of the media route, read from the cache file as they go out) and the new revision is stored as the item's own; different, no byte is sent and the item is `needs_attention` with `changed on Drive` (a file put back to Drive's own bytes sends nothing and makes no revision). A network error, a 5xx and a 429 retry with the wait 1, 2, 4 … s capped at 60 s and no limit on the tries (a 429's own retry time wins when it is later); the count and the next time are in the row, so the schedule survives a restart, and a rejected token (E2) keeps the entry and goes on after `tephractl auth google`. Drive saying no (404, 403, any other status) is `needs_attention` with `Drive refused the upload: …` and is not retried. The row carries `sending:<md5 of the bytes>` once a send began, so after a kill (E14) a head that moved to exactly those bytes is the upload that landed (the entry completes, no second revision) and a head that moved to anything else is a conflict. A file in `pending_upload` or `needs_attention` is never evicted; a poll never clears the hold. `unit.list` shows the state and the reason of each file; `source.list` gives a Drive source's `pending_upload` count, its `needs_attention` count and the first 20 held files with their reason (`attention`), each left out when there is none, and `tephractl source list` prints `<name>: N pending upload` and `<name>: <path>: needs attention: <reason>`. Neither reads a file body.
- `cache.status` (no params): what the content cache of remote sources takes, read-only: `{cache_bytes, limit, limit_bytes, over_limit, pinned_bytes, git_bytes, idle_seconds, warning?, sources: [{name, cache, cache_bytes, git_bytes}]}`. `cache_bytes` is the total of the files in state `cached` (the bytes the limit is measured against). `over_limit` is true while `cache_bytes` is above `limit_bytes` and says nothing else. `git_bytes` is what the `.git` folders of the clones take: it is NOT counted toward the limit, is shown on its own and is never evicted (a GitHub source holds plain downloaded files under `clone/`, so it reads 0, until Dan makes a real git clone there: then it is that clone's `.git`). `warning` appears when pinned files alone take more than the limit: nothing pinned is ever dropped, so the cache stays over the limit and the unpinned files go first.
- `cache.set_limit` (`{limit}`): changes the limit at once, saves it to `cache_limit` in `config.toml` (the whole file is checked and written through a temporary file and a rename, so a failed save leaves the old file and the old limit), and runs an eviction pass without waiting. `limit` is a number and a unit: `MB` and `GB` (1000-based), `MiB` and `GiB` (1024-based), case-sensitive, one optional space; `0` is accepted (it drops every file that is allowed to go; the same rule loads a `cache_limit = "0"` from the config file). `abc`, `-5MB`, `1.5.2GB`, an empty value, a number without a unit and a value above the largest `u64` are refused with a `SOURCE_ERROR` (-32011) whose `data.reason` is `bad_limit` and whose message says why and names the limit that stays; nothing changes. It answers what `cache.status` does plus `{previous, dropped, freed_bytes}` for the pass it ran. The default limit is 10 GB.
- `source.set_cache` (`{name, cache}`, `cache` a boolean): the per-source cache flag, default on, kept across restarts in the cache index. With it on, a fetched file stays until the limit needs the room. With it off, a fetched file is dropped about 10 minutes after it was last used, whether or not the cache is over the limit; turning it on again ends those drops. It answers `{name, cache, was, dropped}` and runs a pass at once. A name that is not a source is `unknown_source` and a source on a local folder is `not_remote`, both with a plain message and nothing changed. `source.list` and `unit.list` show the flag as `cache`, with `cache_bytes` and `git_bytes`. `tephractl cache on|off <source>` calls it.
- Eviction (G12, G20). A pass runs every 30 seconds and right after `cache.set_limit` and `source.set_cache`. It drops cached files, least recently used first (`last_used`, set by `unit.fetch`), until the total is at or under the limit; a source with its flag off has every idle file dropped whatever the total. A file is NEVER dropped when: it is pinned, or sits under a pinned folder (a pin wins over the limit and over the flag); it holds edits that are not pushed (`pending_upload`, `not_pushed`, or a queued edit); it is being downloaded; or it was used in the last 10 minutes. So the cap is soft: a fetch never fails or waits because of it, the cache can sit over the limit for up to 10 minutes, and a pass that finds nothing to drop writes nothing. Dropping a file means: check that the copy is still what Tephra wrote (a GitHub file by git blob id; a Drive file by a hash of its bytes noted in the cache index when it was downloaded, because a Drive listing has no checksum and a size alone misses an edit of the same length; a changed file, or a Drive file with no hash noted, is treated as a local edit and kept), claim the row with one conditional update (`cached` to `remote`; a fetch that touched `last_used` after the pick wins and the file stays), check again, delete the file through the same path rules as `unit.fetch` (never outside `<data_dir>/remote/<source>/`, a symlink is never followed), then remove the folders it left empty, up to but never including the cache root or a `.git`. The item goes back to `remote`: it stays in `unit.list`, keeps its size and its backlinks, and `unit.fetch` brings it back. A delete that fails (permission, I/O) puts the row back to `cached` and logs the reason; a crash between the delete and the row update is repaired at the next start (a `cached` row whose file is gone becomes `remote`; a `remote` row whose file is still there and is still what Tephra wrote becomes `cached` again, so it counts toward the limit and can be dropped again; a file that differs is left exactly as it is), with no byte counted twice or below zero. Eviction makes no request at all to the remote: it works with the source `offline` or `auth_required`, and it never deletes, moves or renames anything on GitHub or Drive. It writes no git data, and a clone that has a `.git` is never evicted from (its files are Dan's working tree, not a cache). The test-only config key `cache_idle_seconds` (1 to 86400) shortens the 10 minutes; it is not meant for use.
- A GitHub source's git clone (G13, G15, E12, E23). Tephra never creates a clone: when Dan has made one himself at `<data_dir>/remote/<source>/clone/` (a `.git` directly in it, not a link), the daemon looks after it; a `clone/` without a `.git` is the plain cache above and none of this applies. The numbers: `source.list` and `unit.list` carry `not_pushed` (the files that differ from the remote tip) and `behind` (commits of the tracked branch the clone lacks), both left out of `unit.list` and 0 in `source.list` for a source with no clone. `not_pushed` counts every file Dan changed since the merge base of his HEAD and the tip: edits (staged or not), new files, deleted files, and files that exist only in unpushed commits; a file edited and committed counts once, and an untracked file that is byte for byte the tip's own does not count (decided from one `git diff --raw` of HEAD and the tip: no git call per file, so 10,000 new files count in well under 5 s). Each counted file has item state `not_pushed` (precedence `needs_attention` > `not_pushed` > `downloading` > `pinned` > `cached` > `remote`; a `pending_upload`, `downloading` or other-reason `needs_attention` file keeps its own state), and goes back to `pinned`, `cached` or `remote` when its content is the tip's again. `tephractl source list` prints `<name>: N changes not pushed` (`1 change not pushed` for one, no line for 0) and `<name>: behind by N` under the source. The count is redone after every sync (the 60 s poll, whether or not the API poll found anything) and about 250 ms to 1 s after a save in the clone (the watcher's debounce; events under `.git` are dropped), and it survives a restart in the `remote_clone_state` table. The pull rules, on every sync: `git fetch` of the tracked branch (it writes only inside `.git`); then, ONLY when the clone is on the tracked branch, clean (no tracked edit, no untracked file) and strictly behind (behind, not ahead), `git merge --ff-only --no-overwrite-ignore` (git then also refuses to replace one of Dan's ignored files, such as a `.env` upstream starts tracking; the pass leaves it, and the clone stays behind), after which cached files hold the new content, the listing updates and `graph:changed` goes out. In every other state (local commits, edits, untracked files, ahead and behind, another branch) nothing in the clone moves: the working tree, index, HEAD, branch and reflog are exactly as they were, and `source list` shows `behind by N`. When both sides have commits the other lacks, the source stays `active` and carries the note `the clone and GitHub have diverged; ... run `git pull --rebase` in the clone yourself`: that note is the only guidance, Tephra merges and rebases nothing, and `git rev-list --merges` stays empty. A file changed on both sides since the merge base is `needs_attention` with the reason `changed locally and on GitHub; run `git pull --rebase` in the clone yourself ...`; a file changed on one side keeps its normal state. A force-push (the tip recorded at the last good pass is not an ancestor of the new tip, whether the branch was replaced or moved back so the new tip is an ancestor of the old one) is never pulled, whatever the clone's state: the source goes `needs_attention` with the reason `history rewritten on GitHub; ... run `git pull --rebase` yourself ...`, nothing in the clone is touched, and the old tip stays recorded so the flag stays until Dan's own git moves the clone off the old history (HEAD no longer holds the old tip and is the new tip or has it below his commits). A clone that is not on the tracked branch, a failed fetch (`offline` or `auth_required` with a reason starting `git fetch failed:`; the last counts are kept) and a clone in the middle of a rebase, merge, cherry-pick or revert (or holding `index.lock`: that pass is skipped) are told the same way or left alone. These statuses are written only over `active` or over a status this pass wrote, so the poller's own statuses and this pass never overwrite each other, and a poll that sees a file deleted on GitHub never deletes a file in a clone. Tephra never commits, pushes, rebases, resets, stashes, checks out or force-fetches: the only git commands the daemon runs are `fetch`, `rev-parse`, `rev-list`, `merge-base`, `diff`, `status`, `ls-files` and `merge --ff-only --no-overwrite-ignore <ref>`, checked against an allowlist before a process starts (`crates/tephrad/src/remote/clone_state.rs`), with no token on any command line (git uses the clone's own `origin` and credential helper). A `git` program other than the one on the path is a test hook only.
- `source.promote` (`{name, root}`): a folder strictly inside a registered source becomes the source `name`. `root` is made canonical like `source.register`'s (a symlink out of the parent is refused as `not_inside_a_source`). Ownership of a file is the deepest registered root containing it, so the folder's files leave the parent and the parent never scans, watches or lists the folder again (the `promoted_roots` table, which a cache rebuild never drops, says which folders a source gave up). It works at any depth and for a folder inside an Obsidian vault; a folder that already holds a promoted source is fine, and that source stays its own. The order is fixed: one transaction writes the registry row, the exclusion, the fix-log entry (kind `promote`: `old` is the folder's path in the parent, `new` is `@name:`) and the pending list of every link that has to change; then the cached units are re-owned in place (no file is ever in two sources); then each file is rewritten by the same write loop as any fix, with no approval step (a link that crosses the new border gains or changes its `@source:` prefix, and one inside the folder spelled from the parent's root becomes relative to the new root, shortest unique; anchors and aliases stay; only wikilinks change); then the new source is scanned and watched and ONE `graph:changed` goes out, with `sources_changed: [{kind: "promoted", name}]` and the entry in `fixes`. A kill after the transaction is finished at the next start (the rows are re-owned, then the pending list is retried). A refusal changes nothing and sends nothing; it is a `SOURCE_ERROR` whose `data.reason` is `is_a_source_root`, `not_inside_a_source`, `not_a_folder`, `not_readable`, `source_offline`, `invalid_name`, `name_taken` (compared without regard to case) or `google_drive_folder` (Google Drive's own folder, `Library/CloudStorage/GoogleDrive…` or anything in it, after symlinks are resolved; the message names `tephractl source add drive <name> <folder>`). `source.register` refuses that folder the same way, and a root nested in, or above, a registered one: promote is the only way to nest. The reply is `{name, root, parent, folder, units_moved, files_changed, deferred, status}`. `tephractl source promote <name> <path>` calls it. Given `{name, source, folder}` instead of `{name, root}` it promotes a repo or a Drive folder of a whole-account source: see [Promoting a repo or a Drive folder](#promoting-a-repo-or-a-drive-folder). Both shapes, neither, or only one of `source` and `folder` is `invalid_params`.
- `source.unregister` (`{name, force?}`) of a GitHub or Drive source (atlas-27 PR-13): the daemon decides. It looks at the clone (a pass that makes no request) or the Drive cache as they are on disk, and counts what the remote does not have, the same rows `source.list` shows: `not_pushed` (GitHub), `pending_upload` (a Drive item or a queued upload) and `needs_attention` (a Drive conflict holding the person's version, or a GitHub cached copy with edits, whether it was kept when the file was deleted on GitHub or the repo was skipped, or, in a source with no git clone, differs from both the listed blob and the one fetched). In a source with no git clone at `remote/<name>/clone/`, and in a source for a folder of a repo (git is not asked about its clone, so a `clone/` holding a `.git` counts as a clone made by hand), `needs_attention` also counts each file or link under `remote/<name>/` that is no listed file's copy (one the person saved there) and each folder below it that holds a `.git` (a clone made by hand) or cannot be read; with a git clone, in any other source, the same is counted for everything under `remote/<name>/` outside `clone/`, and `needs_attention` also counts each file, or wholly ignored folder, that git ignores in the clone (`.env`, `target/`: no remote has it), the first ten of which the message names; `kept-clones`, a download's temporary files and `.DS_Store` are not counted. For a git clone, `not_pushed` also covers what `git status` lists there, submodules included, asked at the removal itself (untracked files equal to the tracked branch's file excepted), the tracked files marked `skip-worktree` or `assume-unchanged` that are on disk and are not their index blob (compared byte for byte), and the commits no remote-tracking branch has (another branch, a tag, the stash): it is the largest of these counts, and a clone git cannot answer for is refused too, as is one git is in the middle of an operation in (a merge, rebase, cherry-pick or revert, or `index.lock`). A clone with a checked-out submodule, with anything but empty folders and leftovers in the folder of one that is not checked out (or a folder that cannot be read), or with a submodule's git data in `.git/modules`, is refused as well, because a submodule's commits, stashes and ignored files are not looked at. Without `force` a non-zero count is refused with nothing changed and no event: a `SOURCE_ERROR` whose `data` is `{reason: "unsent_work", not_pushed, pending_upload, needs_attention}`. `force` must be the JSON boolean `true` (or `false`, or absent); any other value is invalid params and nothing is removed. After the first look the source's workers are paused (no poll request, no upload, downloads stop at their next chunk, clone passes wait on the clone lock) and the count is taken again just before the delete, so an edit saved in between is refused and survives. Then, in order: `remote/<name>/` is deleted (a link in it is unlinked, never followed; a failure leaves the source whole so a retry finishes), the watchers stop, every row of the source goes in ONE transaction (`remote_sources`, `remote_items`, `upload_queue`, `remote_pins`, `remote_cursors`, `remote_copy_stamps`, `remote_copy_revisions`, `remote_clone_state`, `remote_clone_fixes`, and the whole-account tables `remote_source_options`, `remote_account_repos` and `remote_promoted_roots`; a whole-account GitHub source writes the first two, and `source.promote` of a repo or a Drive folder writes the third), the hub's in-memory state for the name is dropped (a source added again under it starts fresh and is served by a new poller), and ONE `graph:changed` carries `sources_changed: [{kind: "removed", name}]`. A removal makes no request to GitHub or Drive (offline or `auth_required` too), never runs a writing `git` command (a clone is discarded by deleting its directory), and never touches the credential store. At start-up a directory under `remote/` that no source owns (a removal cut short) is deleted. Local sources are unchanged; `force` does nothing for them (removing one drops its `local_clones` rows in the same transaction). `tephractl source remove <name> [--force]` calls it.
- `source.unpromote` (`{name}`): the reverse of `source.promote`. The promoted source `name` folds back into the source it was promoted out of, and the link rewrite goes the other way. The order is the promote's, with one difference: ONE transaction writes the fix-log entry (kind `unpromote`: `old` is `@name:`, `new` is the folder's path in the parent) and the pending list of every link that has to change, moves the cached files back to the parent under the folder, and removes the source's registry row, its `promoted_roots` row and the parent's exclusion of the folder (a file row cannot outlive its source, so the move is inside the transaction, not after it); then the promoted source's watcher stops and the parent's reads the folder again; then each file is rewritten by the same write loop as any fix, with no approval step (a link that crossed the border returns to `@parent:full/path` or to a shortest-unique name within one source; a link inside the folder loses the `@parent:` prefix, and one spelled from the folder's root becomes relative to the parent's root; anchors and aliases stay; only wikilinks change); then ONE `graph:changed` goes out, with `sources_changed: [{kind: "unpromoted", name}]` and the entry in `fixes`. A kill after the transaction is finished at the next start from the pending list. A source that was itself promoted out of `name` stays promoted and becomes a child of `name`'s parent. A refusal changes nothing and sends nothing; it is a `SOURCE_ERROR` whose `data.reason` is `unknown_source`, `not_promoted` (a normally registered source, or a promoted one whose parent was unregistered: it is top-level) or `source_offline` (the parent is offline). `source.unregister` of a promoted source does exactly this (same rewrites, same log entry, same push); of any other source it only deletes its rows, and an unregistered parent leaves the sources promoted out of it as independent top-level sources, with no rewrites. The reply is `{name, parent, folder, units_moved, files_changed, deferred, status}`. It is not an undo: the `promote` entry stays in the fix log, `unpromote` is a second entry above it, and there is no method that undoes or reverts a fix. `tephractl source unpromote <name>` calls it. A source promoted out of a whole-account GitHub or a whole-Drive source folds back as described under "Folding a repo or a Drive folder back" in the remote reference, and its reply has `kept_clone_path`, `notices` and `skipped` as well.
- `source.rename` (`{name, new_name}`): the source `name` is called `new_name` from now on, and every `@name:` link in every source is rewritten to `@new_name:`. It works for a normal source and for a promoted one. The order is the promote's: validate (a refusal changes nothing and sends nothing); pause the watchers; then ONE transaction renames the registry row and everything the cache holds by name (the `promoted_roots` rows and the pending list), writes the fix-log entry (kind `source_rename`: `old` is `@name:`, `new` is `@new_name:`) and stores the pending list of every file with a link to rewrite, so a kill after it is finished at the next start; the units and scan state belong to the source by id and do not move, so every `unit.list` and `source.list` id reads `@new_name:` at once and `@name:` no longer resolves; the source's watcher moves to the new name; then each file is rewritten by the same write loop as any fix, with no approval step; then ONE `graph:changed` goes out, with `sources_changed: [{kind: "renamed", name: new_name, old_name: name}]` and the entry in `fixes`. Only the prefix of a link changes: wikilinks, embeds (`![[@name:...]]`), frontmatter-property links and block links (`[[@name:path#^id]]`, anchor kept) are all rewritten, an alias is kept, a link in a code file changes in its comment text only, and a plain Markdown link or any prose around a link is never touched. A document (PDF, Word, PowerPoint) is never written: its links are logged `needs_manual_fix`. A file that is read-only, changed under the write loop, or in an unwritable folder is left (or retried, with bounded back-off) and the reply is `partial` with `deferred` set; the other files are rewritten. The rename's own writes are recorded as Tephra's own (path, size, mtime), so they start no watcher fix and no second log entry. `source.rename` to the source's own name is a success that does nothing: no rewrite, no log entry, no push. Rename, promote, unpromote and every other fix are serialised by one gate, never interleaved. The reply is `{name, new_name, files_changed, deferred, status}`. `tephractl source rename <old> <new>` calls it.
- Refusals (G14). Every refusal of `source.register`, `source.promote`, `source.unpromote` and `source.rename` is a `SOURCE_ERROR` (-32011) with a plain-English sentence in `error.message` and a stable string in `error.data.reason`, the same over HTTP and WebSocket. A client matches `data.reason`: `invalid_name`, `name_taken`, `not_inside_a_source`, `is_a_source_root`, `not_a_folder`, `source_offline`, `nested_source`, `unknown_source`, `not_promoted` or `google_drive_folder` (`source.register` and `source.promote` also answer `not_readable` for a root or folder they cannot read). `source.rename` can answer `invalid_name`, `name_taken`, `unknown_source` and `source_offline`; `source.promote` the path reasons and the name reasons; `source.unpromote` `unknown_source`, `not_promoted` and `source_offline`; only `source.register` answers `nested_source` (a root inside, or above, a registered one) or `is_a_source_root` (the same root). Both `source.register` and `source.promote` answer `google_drive_folder` for Google Drive's own folder or anything in it, checked after the path and before the name and the registered roots; a source rooted above that folder is accepted and leaves it out of its index. A new name is not empty, at most 64 characters, has no whitespace or control character, none of `/ \ @ : # ^ | [ ] *`, and is not `.` or `..`; it is compared without regard to case with every existing name, so `Notes` is taken when `notes` exists. The name rules apply to a new name only: a source registered under a name that breaks them is never re-checked, and can be renamed away. A refusal changes nothing: the registry, the cache, the files, the fix log and the pushes are as they were.
- `unit.resolve_link`, `graph.get_backlinks`, `graph.get_forward_links`, `graph.get_edges`
- `link.preview_refactor` and `link.apply_refactor` (`{source, old_path, new_path}`): the links a file move would break, and the rewrite that fixes them. See [What Tephra writes](#what-tephra-writes).
- `block.ensure_id` (`{unit, line}` or `{unit, symbol}`): gives a block an ID, or returns the one it has, as `{id, link, created}`; `unit` may be a file of a GitHub or Drive source, which is written by one commit or one new revision (see [Remote files](#remote-files-atlas-27-pr-15)). See [What Tephra writes](#what-tephra-writes).
- `fix.list` (`{since?, limit?}`): the fix log, newest first, as `[{id, time, kind, sources, old, new, files_changed, status}]`. `time` is epoch seconds; `kind` is `rename`, `move`, `promote`, `unpromote`, `source_rename` or `uncertain`; `new` is `null` for an `uncertain` entry, which also has a `message` saying why (for example `vanished, no certain pair: links broken`); no other kind has a `message`; `status` is `applied`, `partial`, `needs_manual_fix` or `uncertain`. `since` (epoch seconds, 0 or more) keeps the entries at or after it. `limit` is 1 or more, default 50, and anything over 1000 is cut to 1000; a `limit` of 0, a negative or fractional number, or a `since` that is not a non-negative integer is `invalid_params`. It only reads. `tephractl fixes` prints it. See [The fix log and pending fixes](#the-fix-log-and-pending-fixes).
- `link.rename_event` (`{old_path, new_path}`, two absolute paths): a client says a file or folder was renamed, and Tephra fixes the links to it now. It is exact: the two paths are the rename, and nothing is guessed from names or content. Each path is made canonical like `source.register`'s and placed in the source with the longest root (a symlinked or `..` route is the same source). The reply is exactly one of `{status: \"applied\", files_changed}`, `{status: \"partial\", files_changed, deferred: [{file, reason}]}`, `{status: \"already_applied\"}` or `{status: \"nothing_to_fix\"}`, never a bare acknowledgement. `files_changed` counts the linking files written (for a folder, the total over all its files). `partial` is sent only after the files left over are in `pending_fixes`; the reply is sent after the writes and the log entry and before any rescan, and the daemon's own `graph:changed` push (with the `fixes` entry) follows. The fix log decides what an event means: the same rename again, or an earlier one of a chain, is `already_applied`; a late `A to B` whose file has since moved to `C` is fixed to `C`; a rename back (`Plan` to `Training Plan` to `Plan`) is a new fix because its entry is newer; an event that disagrees with a hash-guess fix the watcher already made wins, and the links the guess wrote are re-pointed. A case-only rename (`Plan.md` to `plan.md`) is a rename on any disk: the old name counts as in use only when it is on disk spelled exactly so, which a case-insensitive disk's `stat` does not tell, and the last segment of each path keeps the case the client gave. A rename that no file links to is still logged (the entry is what makes a repeat `already_applied`) and is answered `{status: \"applied\", files_changed: 0}`, not `nothing_to_fix`: `files_changed: 0` is not an error. `nothing_to_fix` is an equal pair, an old name that is a file again, a new path that is neither on disk nor in the log, a path in an ignored directory or `.tephraignore`, and a file moved outside every source (that one is also logged `uncertain`, \"vanished, moved outside sources\"). A path in no source is a `SOURCE_ERROR` (-32011) with `data.reason` `not_inside_a_source`. A missing, empty, relative or non-string path is `INVALID_PARAMS`. The watcher's own pairing of the same rename asks the same log first, so the two signals fix a rename once whichever comes first.
- `unit.list`: one folder of a source (`{source, folder?, recursive?}`), each entry `{id, name, rel_path, kind, size, mtime, title?}`, folders first then by name. Files come from the cache through a read-only connection; folders of an online source come from the disk (so empty folders show), and an offline source is listed from the cache alone with `offline: true`. `tephractl ls <source> [folder] [-r]` prints it.
- `unit.search`: a name search across every source (`{query, scope?, limit?}`; `scope` is `names` (this bullet), `headings` or `blocks` (inside one file, with `in`), or `all_blocks` (the `^^` search, below), and `limit` is 1 to 100000, default 50). Each result is `{id, source, title, kind, score, offline}`, best first. A file matches on its name, its title (front-matter title, else first heading, else the name) or its path, case-insensitively and literally (a character of the query is that character, never a wildcard): an exact name scores 1.0, then a prefix of the name, then a looser match on the name or title, then a match on the path alone. Every kind of file is searchable, including ones too large to read and those of an offline source (`offline: true`). It runs on its own read-only connection in one pass, never takes the writer gate or the shared cache lock, and never writes. It does not feed link resolution: a tie in `[[Name]]` stays an error whatever a search would rank first (a test fences the resolver against importing the search). `tephractl search <query> [--limit n]` prints one row per result; a query starting with a single `#` or `^` is refused client-side unless `--in <id>` picks the file, and one starting with `^^` is the all-blocks search (a bare or blank `^^` is refused as an empty query, with no request). It prints one row per hit as `<unit>:<line>  <kind>  <snippet>` (`<unit>  <kind>  page N|slide N #i|paragraph N  <snippet>` for a document).
- `unit.search` with `scope: "all_blocks"` (`tephractl search "^^text"`): a full-text search of every block of every source. The `block_fts` table (an FTS5 trigram index, so part of a word matches) has one row per paragraph, heading and `^id` of a note, per symbol and comment block of a code file, per blank-line-separated block of a `text-other` file and per paragraph of a document (by page, slide or paragraph, never with a block ID). A binary, a too-large file or a document with no readable text has none. The scan writes a unit's rows in the same transaction as the unit, and every delete path removes them (a unit's rows are the rowid range `unit_id << 24 ..`). A symbol's text also carries its name split into words, so `conflict` finds `ConflictReason`. The query is never FTS5 syntax: it is sent as one quoted phrase, so `NEAR`, `AND`, `"` and `*` are plain text, and one under three characters uses a literal `LIKE`. Ranked: a symbol or heading named exactly like the query first (found through `block_names`, an indexed table of those names, not by scanning matches), then bm25, then shorter path, path, source and line. The work is bounded: bm25 is computed for at most the first 10,000 rows FTS5 matches (in index order), so a query matching more than that ranks those, and a 100k-file index answers a common word in tens of milliseconds, not seconds. A row over 16K characters is not cut off: a block over that is several rows of about 2K characters, each at the line it starts on. Each result is `{unit, source, kind, line | page | slide | paragraph, index?, snippet, block_id?, offline}`. It reads one snapshot on its own read-only connection and never takes the writer gate. A cache built before this index is flagged for a rescan on start. The daemon fails to start with a clear error if SQLite has no FTS5 or trigram tokenizer.

## The fix log and pending fixes

Every automatic link fix is recorded, and work that could not be finished is kept so it survives a crash. Both live in tables of the cache that a schema-version rebuild never drops (like `sources`): `fix_log` and `pending_fixes`.

- **One rename, one log entry**, however many files it touched or how often a file was retried. The entry has an id, a time, a kind (`rename`, or `uncertain` for a file that vanished with no certain pair: "vanished, no certain pair: links broken", with no work queued), the old and new path, the result for each linking file (source, path, status) and an overall status: `applied` (every file done), `partial` (some done, some still waiting or needing a person) or `needs_manual_fix` (nothing could be written). A retry that later succeeds updates the same entry in place (`partial` to `applied`); an edit the write loop had to recover from is counted on it. The log is a record only: nothing replays or undoes it, and `tephractl fixes` never writes.
- **The work list.** Before the first file is written, the entry and one `pending_fixes` row per linking file are stored in one transaction, so there is never a row without an entry or an entry without its rows. A row is intent (file, old target, new target), not a recorded edit: each retry re-reads the file and works out the edit again. When a file is done, its row is deleted and the entry updated in one transaction.
- **Re-checks before each retry.** A row whose old name now belongs to a new file is dropped as `nothing_to_fix` (never rewritten to the wrong file). A row for a later rename of the old name to somewhere else is cancelled. A target that was renamed again (a chain A to B to C) is followed to C; one renamed or deleted with no logged rename is dropped as `nothing_to_fix`. A target in another source is left as `needs_manual_fix`.
- **Failure classes.** A permanent failure (immutable flag, ACL deny, unwritable directory, symlink, read-only mode) goes to `needs_manual_fix` at once. A transient one (the file keeps changing) is retried on a bounded backoff (`ITEM_BACKOFF_BASE`, doubling to `ITEM_BACKOFF_MAX`), at most `MAX_ITEM_ROUNDS` times, then `needs_manual_fix`. A file whose owner-write bit is off is never rewritten and its mode is never changed.
- **When rows are retried.** There is no timer. A waiting row is retried after a later watcher batch in its source once its backoff has passed, at startup (after the unfinished scans are redone) and after `source.rescan`. A `needs_manual_fix` row is retried at startup, on `source.rescan`, and when a batch changes that very file; a later edit by the user re-queues it once, from a fresh attempt count. Rows of an offline source wait and use no attempts.

## What Tephra writes

Tephra reads your files and never changes them, except through exactly four writers (for a GitHub or Drive source see [Remote files](#remote-files-atlas-27-pr-15) below). Nothing else (a scan, a search, a resolve, `ls`) writes to a source. Each of the four writes a temp file beside the original, syncs it and renames it into place, and checks the file's size and mtime first: if the file changed since it was read, nothing is written.

1. **`link.apply_refactor`** rewrites the links in other files that a moved file would break. It never moves the file itself.
2. **`block.ensure_id`** adds an ID to one block: ` ^id` at the end of a note paragraph, or `// ^id`, `# ^id` or `-- ^id` at the end of a code symbol's definition line. It changes nothing else, and never creates a duplicate.
3. **The duplicate block ID rename.** When a changed file is re-parsed and an ID that the cache already held for that file once now appears more than once, the copies are renamed in one write and the original keeps its ID, so links stay on it. The original is the occurrence whose text equals the cached block's text, then the one on the cached line; if none is on that line, the nearest one below it (a copy pasted above the original pushes the original down, never up); then the first.
   - A typed ID gets a numeric suffix: `^summary` becomes `^summary-1`, then `-2`, skipping any suffix the file already uses. A Tephra-format ID (6 characters of `a-z0-9`) gets a fresh 6-character ID that is unique in the file. In a code file the ID in the copy's comment changes and nothing else on the line does.
   - The cache records the new ID straight away, and the watcher drops the file events of Tephra's own write, so a rename never starts another batch.
   - Each rename logs one line with the unit id, the old ID, the new ID and the line.
   - Only `prose` and `code` files are ever written. A `^id` inside a code fence, an inline code span, frontmatter or a string literal is not a block and is never renamed. Documents, `text-other` and binary files are never written.
   - **Not renamed:** a file that already held duplicates the first time it was scanned (including after a schema rebuild), an ID that was not in the file's cache and appears twice (a block pasted twice from elsewhere), and the same ID in two different files. Resolving such an ID gives the ambiguity error.
   - **When it runs.** A rename happens when a changed file is re-parsed, and a file is re-parsed in two ways: by a watcher batch for a source registered in the current `tephrad` run, and by a full rescan of a source whose files already have cached rows. A duplicate added while `tephrad` was stopped is therefore renamed only by the next full rescan: an interrupted scan that `tephrad` redoes when it starts, or `source.rescan`. After a clean stop and start nothing is rescanned, and `tephrad` starts no watcher for sources that are already registered, so an edit made after such a start is not renamed until the source is rescanned (or registered again).
   - If the write fails (read-only file, full disk), the file is left as it was, the reason is logged, the cache keeps the duplicate rows and the scan carries on. If another writer holds the file (`block.ensure_id`) or the file changed since it was read, nothing is written and the file is tried again, up to 8 times about 250 ms apart, reading it afresh each time; its cached rows stay as they were until then (in a rescan the file is indexed after those tries). If it is still not possible after the last try, the file is indexed as it is, with the duplicate, and `tephrad` keeps in memory the IDs the cache held for the file before that edit, so the file's next re-parse (an edit, or a full rescan) still renames the copy. That memory is dropped once the file is renamed, no longer has a duplicate or is deleted, and is lost when `tephrad` restarts: a file with a duplicate left like this then counts as one scanned with its duplicate, and is never renamed.

4. **The automatic link fix** (see [The fix log and pending fixes](#the-fix-log-and-pending-fixes)). After a rename, a move, a `source.promote`, a `source.unpromote` or a `source.rename`, it rewrites only the wikilinks that named the old target in the files that linked to it, and changes nothing else in them. Each fix is one log entry; a file it cannot write is kept in `pending_fixes`, never written half-way. A document (`.docx`, `.pptx`, PDF) is never opened for writing; it is kept as `needs_manual_fix`.

### Remote files (atlas-27 PR-15)

The writers above that rewrite a file also reach the text files of a GitHub or Google Drive source, but never through a file on disk and never through the clone or the content cache. A writer that reaches a remote file does the one thing the remote allows and nothing else.

- **`block.ensure_id` on a remote unit** (`@github-atlas:docs/setup.md`, `@gdrive:Notes/Plan.md`) takes the same arguments and gives the same `{id, link, created}` as for a local file, with the same placing rules (a paragraph gets ` ^id`, a code definition gets `// ^id`, `# ^id` or `-- ^id`; a heading, a blank line, frontmatter, a code fence and a table rule line are refused or answered with `id: null`; CRLF, a missing final newline and multibyte text are kept). It does the work in one attempt and queues nothing: a refusal changes nothing, and the same call made again later is the retry.
  - **GitHub:** the file is read at the tip of the tracked branch through the API, and ONE non-forced commit of that one file is made on that branch (git-data calls for the blob, tree and commit, then one `PATCH` of the branch's ref; the file's mode is kept). The clone is not written: its `HEAD`, index, working tree and reflog are as they were and `tephractl source list` shows it `behind by 1` until Dan's own pull. The call is refused, with nothing sent, when the clone holds an unsaved or unpushed change to that file. A branch that moved while the commit was made, a protected branch, a rate limit, a rejected token and an unreachable GitHub are each refused with the reason, and nothing is committed.
  - **Drive:** the file's head revision is read, and ONE new revision is made with `DriveUploader::replace_media` after a last check that the head has not moved (`file changed, try again` when it has). A file that has an edit waiting to be sent (`pending_upload` or `needs_attention`) is refused. A native Google Doc, Sheet, Slides, Form or shortcut, a file over 20 MB and a non-UTF-8 file are refused with no request made. A file named by its Drive id is written by that id, so two files with one name each get their own revision, and a name that is unsafe as a path is never used as one. The upload carries the ETag of the read just before it as `If-Match`, so a change that lands while the bytes are on their way is refused (412, `file changed, try again`). That header has been checked only against the in-process fake: whether Google Drive honours `If-Match` on `PATCH /upload/drive/v3/files/{id}?uploadType=media` is NOT confirmed against the real service (Drive v3 documents no ETag on the file resource and no precondition on media uploads), and a `files.get` that sends no ETag sends no precondition. So the write is also checked AFTER it: the file's revision list (`files.revisions.list`, ids only) must have the revision the write made right after the one it was planned on. If another revision came between, the write replaced that edit: the new text stays (it is not undone or sent again), the copy and the index follow it, and the answer says the other edit is in the file's version history in Google Drive (a block ID is refused with that message; a link fix's row becomes `needs_manual_fix` with it). A revision list that cannot be read, or has no such pair, claims nothing.
  - **Both:** a file that is not UTF-8 text, a Git LFS pointer, a symlink and a submodule are refused. The index, the file's revision or blob sha and the size are updated together with the new text, so the new ID is found by `graph.get_backlinks` and `search "^^"` at once. A cached copy is refreshed and stays `cached`; an uncached file stays `remote` with 0 bytes kept (the read drops its bytes). Two calls at once on one file are serialised by the per-file lock, and the second reads what the first wrote.
- **The link fix after a rename** (the second writer's remote side). A rename, a move or a folder rename seen by the poll of a Drive source is logged and fixed like a GitHub one (`fix.list`): each text file that links to the renamed file gets ONE new revision with its links changed and nothing else, and the renamed file and its folder are not touched. A linking file with an edit waiting to be sent, or one that changed since the index read it, waits and is fixed at a later sync; a Google Doc that links is left, with the reason in the entry. A fix that waits shows as `partial` until it is done.
- **What stays fenced.** Nothing is deleted, moved or renamed on a remote (Drive's only write is a `replace_media` upload to a file's own id; GitHub's only writes are the git-data calls of one commit and the `PATCH` of the tracked branch's ref, never forced). A native Google Doc is never read or written by these paths. A read for a block ID or a fix drops its bytes again. No credential is in an answer, a refusal or a file of the data directory.

## Local clones

A folder of a local source that is a git clone of a GitHub repo is the primary copy of that repo: GitHub's copy is left out of every GitHub source.

**The `local_clones` table** holds one row per clone: `source` (the local source), `rel_path` (the clone's folder in it, empty for the source's root), `owner` and `repo` (lower case) and `is_worktree` (`.git` is a file). It holds no URL: no part of a remote URL but `owner/repo` is stored, logged or returned. It survives a cache rebuild; removing a source drops its rows and renaming it renames them. The primary of a repo is, among its clones in registered sources, a `.git` folder before a `.git` file, then the fewest parts in the absolute path, then the path in byte order.

**The clone checker** (`crates/tephrad/src/clones/`) is one task for the whole daemon that makes no request. It looks for `.git` in the folders of each local source that hold indexed files, and reads the `url` of `[remote "origin"]` from git's `config` (git is never run). Only `github.com`, `www.github.com` and `ssh.github.com` with exactly `owner/repo` count. It runs every 60 s, once at start-up and inside `source.add_github`. A clone whose `.git`, origin or indexed files are gone is dropped at its second miss in a row; a source whose root is missing, unreadable or empty changes nothing. A clone that moves with a renamed folder keeps its row.

**Skip and release.** A skipped repo of a whole-account source keeps its account row with no head commit, and has no items, units or repo count. A one-repo or repo-folder source of it is suspended: it stays registered and `active`, holds nothing and sends no request. Cached copies without edits are deleted and edited ones are kept, with the reason on the item. When the last stored clone of a repo is gone, the repo is released and read from GitHub again. `block.ensure_id`, `unit.fetch`, `unit.pin`, `source.promote`, `source.unpromote` and a covered `source.add_github` of a skipped repo are refused with `skipped_local_primary`, and a link fix in it ends as `nothing_to_fix` with `skipped: the local copy is the primary`. Tephra commits nothing to a skipped repo, and no file's text changes when a repo is skipped or released. A commit already being sent when the skip lands can still arrive.

**What is shown.** `source.list` names the skipped repos of a GitHub source in `skipped_repos` (see [Listing](#listing)). `tephractl source list` adds `, N skipped (local copy)` to a whole account's line and `skipped (local copy)` to a suspended source's, and `tephractl status` prints `<github source>: <owner/repo> skipped: local copy at <path>`, with ` (offline)` when the clone's source cannot be read.

**GitHub names in the graph.** A file of a primary clone also has its GitHub name in every GitHub source that covers the repo: `owner/repo/<path>` for a whole account, `<path>` for a source of one repo, and the path below the folder for a repo-folder source. `[[@gh:owner/repo/notes/a]]` therefore resolves to the local file, and backlinks and search show the local file. GitHub's own units of a skipped repo have no name. A file belongs to the innermost clone that holds it; in a clone that is not the primary it has no GitHub name. A link fix after a rename writes the new path in the link's own scope, and uses `@<local source>:<path>` when the file no longer has a GitHub name.

**Google Drive's own folder** is never a local source: `source.register` and `source.promote` refuse it, or anything in it, with `google_drive_folder` (add it with `tephractl source add drive`).

## Remote sources

This is the reference for the calls, answers, refusals, states and pushes of a GitHub or Google Drive source (atlas-27). It is written for a client such as Atlas, the separate app that talks to the daemon over the RPC below; Tephra itself has no window, tray or file-system mount (see [What stays out](#what-stays-out)). Every JSON block in this section is what a real `tephrad` answered in `crates/tephrad/tests/remote_rpc_reference.rs`, which starts a daemon in front of a fake GitHub and a fake Drive and compares each block with the answer, key by key and string by string. The only values compared by type are the times, the commit id and the size of a clone's `.git`, which change from run to run. The data directory is shown as `/data/tephra`. If a block here and the daemon ever disagree, that test fails.

Each block names itself in `sample`. A call has a `request` (`method` and `params`) and a `response`: `result`, or `error` with `code`, `message` and, usually, `data.reason`. A refusal is `-32011` (`SOURCE_ERROR`) unless the sample shows another code. Refusals change nothing. The same calls over HTTP (`POST /rpc`) and WebSocket (`GET /rpc`) answer the same.

### Sign-in and where the daemon talks

- **No credential is ever in an answer.** A token lives only in the credential store (the macOS Keychain). It is never in `config.toml`, the cache database, a log line, an RPC answer, an error message or a file of the data directory. `crates/tephrad/tests/remote_reference_no_secrets.rs` runs every call of this section, and a refusal for each reason, with a token that is a known string, and searches every answer, the logs and the whole data directory for it.
- **The credential store is a trait.** `CredentialStore` in `crates/tephra-remote/src/credentials/mod.rs` has `get`, `set` and `delete` for one secret per provider (`github`, `google`). The macOS Keychain is the one the product uses. A file store exists only in a build with the `test-credential-store` feature, and `test_credential_file` in `config.toml` is a startup error in any other build. `tephractl auth status` reads the store and prints `signed in` or `auth_required` per provider; `tephractl auth github`, `auth google` and `auth logout` write it. No RPC method signs in.
- **The adapters read their base URLs from config.** Nothing is compiled in but the defaults, `https://api.github.com` and the Google endpoints. `github_api_url` and `drive_api_url` in `config.toml` replace them; each must be `https://`, or `http://` on a loopback address (`127.0.0.1`, `::1`, `localhost`), and anything else is a startup error. They exist so a test can point the daemon at a fake server, and are marked TEST ONLY in the config file `tephrad` writes. `google_client_json` (the path to your own Google OAuth client file) and `cache_limit` (a number and a unit, default `10 GB`) are the two keys a person sets.
- **Test-only keys:** `github_api_url`, `drive_api_url`, `test_credential_file` and `cache_idle_seconds`. The fake servers listen on `127.0.0.1` only, and every test picks its own ports and data directory, so tests run side by side.

### Adding a source

`source.add_github` takes `{name, repo, branch?}` and `source.add_drive` takes `{name, folder?, include_shared_drives?, include_shared_with_me?}`. Each answers within seconds, with every file listed and nothing on disk, and the text of the files is read once in the background (`status` `indexing`, then `active`). `index_done` and `index_total` count the text files read. The first call below is the GitHub answer (`commit` is the tip the listing was made at); the second is Drive's (`folder` is the folder's Drive id, `folder_name` its name).

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "github-atlas",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "result": {
      "branch": "main",
      "commit": "572b889ce77d41ddeddfe6d384e2b1f100e5f73d",
      "files": 4,
      "index_done": 0,
      "index_total": 3,
      "kind": "github",
      "name": "github-atlas",
      "repo": "danrfletcher/atlas",
      "status": "indexing"
    }
  },
  "sample": "source.add_github"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "folder": "Notes",
      "name": "gdrive"
    }
  },
  "response": {
    "result": {
      "files": 5,
      "folder": "fld",
      "folder_name": "Notes",
      "index_done": 0,
      "index_total": 3,
      "kind": "drive",
      "name": "gdrive",
      "status": "indexing"
    }
  },
  "sample": "source.add_drive"
}
```

A call is refused, with nothing registered, with one of these `data.reason` values. `auth_required` means no token is stored, or the provider rejected it. `permission_denied` and `not_found` are told apart where the provider tells them apart (GitHub answers the same for a missing repo and one the token cannot see). `unknown_branch` and `repo_moved` are GitHub's; `not_a_folder`, `invalid_folder`, `ambiguous_folder` and `whole_drive` are Drive's. `rate_limited`, `invalid_name` and `name_taken` apply to both, and `pick_one_repo` is the refusal of a `repo` that is not exactly `owner/repo`. A whole-Drive call (no `folder`) is refused like any other add (`auth_required` for no sign-in and `name_taken` for a taken name, both before any listing request), a `folder` of `root`, `/` or the root of My Drive is `whole_drive`, and a bad mix of keys is invalid params (-32602), with the samples below. `read_only` (a write to a repo or file the account may only read) and `already_covered` (a whole-account source for this account already exists, GitHub or Drive) are two more reasons, for the whole-account sources (tephra-3): a second whole-account GitHub add for one login returns `already_covered`, `block.ensure_id` and a link fix on a repo the account may not write to are refused with `read_only` (the whole-account paragraphs below), and `permission_denied` keeps the meaning above. `skipped_local_primary` is the refusal of an add of a repo that has a local clone and that a whole-account source covers: nothing is promoted, no request is sent, and the message names the local folder. It comes after `name_taken` and `already_promoted` and before the other-branch `already_covered`. A repo with a local clone that no whole-account source covers is not refused: the add succeeds with the source suspended (`files` 0, an empty `commit`, `status` `active`, no tree or file read) and `skipped_repos` holds one `{repo, source, rel_path, path, offline}` naming the clone; `tephractl` then prints `Added "<name>": skipped, local copy at <path>`. A one-repo or repo-folder source whose repo gets a local clone later is suspended the same way (it stays registered, holds no files and sends no requests; waiting link fixes are tried once and closed as skipped), and fills itself again when the last stored clone is gone. When the provider cannot be reached the refusal has no `data.reason`: the message starts `could not reach`.

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "missing",
      "repo": "danrfletcher/missing"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "not_found"
      },
      "message": "danrfletcher/missing was not found: GitHub answers the same when the repository does not exist and when the token has no access to it"
    }
  },
  "sample": "source.add_github refused: not_found"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "everything",
      "repo": "danrfletcher"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "pick_one_repo"
      },
      "message": "\"danrfletcher\" is not one repository: give owner/repo (pick one repo: an owner alone, a wildcard, a URL or a path inside a repo is not one)"
    }
  },
  "sample": "source.add_github refused: pick_one_repo"
}
```

A call with no `repo` (GitHub) or no `folder` (Drive) is a whole-account add. For GitHub it lists the account (below). For Drive it is still refused after the name checks, with a plain message and no `data.reason`: nothing is stored, Google is not called, and `source list` shows nothing new. `branch` without `repo`, and a scope switch with a `repo` or a `folder`, are invalid params (-32602) naming the key.

A whole-account GitHub add checks the name, the token (`auth_required`, as for one repo) and who is signed in (`GET /user`), then pages `GET /user/repos` (100 a page; the one call that is not about one repo) and lists every repo it names on its default branch: owned, organisation, collaborator and forks. `include_orgs: false` keeps only the repos the signed-in login owns, so organisation and collaborator repos both drop; `include_forks: false` drops forks. Each repo's tree is read at the head sha taken for it, four repos at a time, and its files are listed under `<owner>/<repo>/<path>`; an empty repo is an empty folder, and an archived repo is listed with `archived` true and `can_push` false. The source is stored in ONE transaction: its `remote_sources` row (`target` `@account`, branch and head null), its items, its `remote_source_options` row (the login, both switches, no subpath) and one `remote_account_repos` row a repo (default branch, head sha, `pushed_at`, `can_push`, `archived`, `fork`). The call returns `{name, kind: "github", repo: "@account", branch, commit, files, status: "indexing", index_done, index_total, repos, skipped}` (`branch` and `commit` are empty). A repo that answers 403 (an organisation's SAML enforcement), 404 or 451, or whose tree GitHub cuts short and cannot be completed level by level, is skipped: it is in `skipped` as `{repo, status: "needs_attention", reason}` and in the log, it has no rows, and the add still succeeds with the others. A rate limit waits until GitHub's reset (at most a minute) and tries the call again; the third refusal fails the add with `rate_limited`, and a token GitHub rejects fails it with `auth_required`. A failed add stores nothing and sends no `sources_changed`. A second whole-account source for a login that already has one (compared without regard to case) is refused with `already_covered`, naming the covering source, before any repo is listed; after the signed-in login changes, a whole-account add is allowed again. A second whole-Drive source for one Google account is refused the same way, whatever its switches, before the start token or any listing is asked for. `source.unregister` of the source deletes every row it owns, the options and repo rows included. The add itself reads no file's bytes. The daemon then reads the repos in the background, and a poller keeps the source current (both below).

Adopting single sources (tephra-3 PR-12; `crates/tephrad/src/remote/adopt.rs`). A whole-account GitHub add and a whole-Drive add take in the single-repo and single-folder sources inside their scope instead of being blocked by them: each becomes a promoted child of the new source, written as a `remote_promoted_roots` row in the SAME transaction that stores the new source (a crash leaves both or neither). A whole-Drive source is registered before its listing, because the start token must be kept first; a daemon that dies in that gap finds the source cut off at the next start, lists it again, and writes the adoption in the transaction that stores that listing, so the source ends with every adoption and no file in two sources (the listing it stored is the one that leaves the roots out). Nothing else is touched: the child keeps its name, branch, clone, pins, items, units, cursor and links, no file is written, no link is rewritten and no fix-log entry or pending row is made, and no tarball or file is read. The new source stores none of the adopted repo's items or `remote_account_repos` row (a Drive folder's files are left out of the listing), and its later listings and polls leave that repo or folder out, so a file is in exactly one source. A source is adopted when the listing the add already took holds its root: a repo with a `remote_account_repos` row after `include_orgs` and `include_forks`, or on Drive a folder id the listing holds (a folder of My Drive or of a Shared Drive, a Shared Drive itself, a top item of Shared with me; found by id, so a folder renamed or moved is still found), after `include_shared_drives` and `include_shared_with_me`. A source whose repo or folder a switch leaves out is not adopted and stays a source of its own, still working. Two single sources on one repo (two branches) or one inside the other count as one root: the older by `created_at`, then by name, is adopted and the other stays standalone with the reason `overlaps_adopted`. The reply of the add gains `adopted: [{source, folder, branch?}]` (`folder` is the root's path in the new source, `branch` is GitHub's) and, when a source in scope stayed standalone, `not_adopted: [{source, reason, message}]`; both are left out when empty. A single source is adopted only by a whole source of its own account (F9): a single add records the signed-in GitHub login, or the Google permission id (else the email address), in the source's `remote_source_options` row (all switches on, no subpath), in the same transaction that stores the source, and a whole add adopts a single source only when that account is the same one (compared without regard to case). A single source with no recorded account (added before this was kept, or one whose GitHub login could not be read) is taken to be of the signed-in account, as the daemon holds one credential per provider. A single source of another account stays standalone and is not in `not_adopted`. A whole source removed with `source.unregister` drops its adopted rows and leaves the children as top-level sources, as for any promote.

The other direction: `source.add_github` of an `owner/repo` (or `source.add_drive` with a `folder`) that a whole-account source already covers is `source.promote` of it under the name given. Whether it is covered is decided from the cache before any request (a Drive folder given by id costs one read of that folder), after `name_taken`, and the parent-state rule of the promote applies (`parent_indexing`, `source_offline`). The reply is the add's own shape with `promoted` set to the promote's reply; nothing is stored twice. A GitHub repo is promoted on the branch the whole source lists it on, its default: a covered add that names another branch is refused with `already_covered`, changing nothing, because the parent holds no other branch to hand over and a source of its own would hold the repo twice. A repo or folder no whole source holds registers as a single source as before.

The first index of a whole-account GitHub source reads ONE tarball per repo, not one blob per file (a single-repo source keeps one blob read per file). For each repo in `remote_account_repos` that has a stored `head_sha` and at least one text file still to read, one at a time and in `owner/repo` order, the daemon sends `GET /repos/{owner}/{repo}/tarball/{head_sha}`: always the commit sha the listing stored (40 hex characters, checked before the request is made), never a branch name or `HEAD`, so one source never mixes commits. GitHub answers with a redirect to a signed URL on its download host. This is the only redirect the adapters follow: it is followed once, by hand, to an `https` URL on `codeload.github.com` with no user info and no port (when the adapter's base URL is a loopback address, a loopback `http` or `https` URL), and the second request carries no `Authorization` header and no cookie. Any other host, or a second redirect, fails that repo; the signed URL is never logged, never put in an error and never stored. The body is decoded as gzip and tar in memory, one entry at a time: at most one file is held (never more than `MAX_INDEXED_BYTES`, 20 MiB; a larger entry is skipped without being buffered), its text is parsed by the code a local file goes through (`write_remote_unit`, in one transaction per file) and the bytes are dropped. Nothing is written to disk. A path is read only if it is a listed item and its git blob sha (computed over the entry's bytes) equals the listed sha; a different sha leaves the item listed by name with the reason `changed_since_listing`. Symlinks, hard links, devices and other special entries are skipped (`not_a_regular_file`), binary extensions are never read, a Git LFS pointer is kept by name with `lfs_pointer`, an entry whose name is not UTF-8 or holds a NUL byte, a `..` part or a leading `/` is ignored and fails nothing, and a listed text file the archive does not hold gets `not_in_tarball`. When every repo has been read or has failed, the source is `active` and its first index is complete; `index_done` and `index_total` rise as repos finish. A repo with no commit is an empty folder and gets no request. A repo GitHub refuses (403, 404, 451), or whose archive is not a valid gzip and tar stream, fails alone: its unread files are `needs_attention` with the reason and the source still becomes `active`. A network that fails, a 5xx or an archive that ends early stops the pass with the source `offline` and the reason; a token GitHub rejects stops it with `auth_required`; a rate limit waits until GitHub's reset. A restart while the source is not complete reads again, from scratch and with a fresh request, every repo whose pass did not finish, and sends no request for a repo that did: a repo is finished when none of its text files is still to be read (each has parsed rows or a reason), and there is no column for it, so a content hash alone is never taken for "the repo is done".

A whole-account GitHub source is polled like a single repo, but from the account list (tephra-3 PR-5; `crates/tephrad/src/remote/poll/account.rs`; a single-repo source keeps its own branch poll and sends the same requests as before). Every 60 s the poller sends ONE request: page 1 of `GET /user/repos?sort=pushed&per_page=100` with `If-None-Match` set to the stored ETag. A 304 writes only `last_sync_at`: no item, unit or `remote_account_repos` row changes, nothing else is requested and no event goes out. A 200 is compared with `remote_account_repos`: a repo whose `pushed_at` or default branch differs is read again as a tree at its new head sha (nothing else is read: the other repos cause no request); a repo that is new is read by the tarball indexer of the first index at its listed head sha, gets its row and shows in `ls` and `search`; a repo whose `can_push`, `archived` or `fork` differs only has its row written. A repo read again is applied as a diff under `<owner>/<repo>/` in ONE transaction (the same plan and commit as the one-repo poll, with the plan limited to that repo's own rows), and its head sha moves only inside that transaction; a repo's tree that GitHub cuts short is finished level by level, one that still cannot be completed marks that repo's files `needs_attention` with the reason and nothing else, and a repo with no commit (409) stays an empty folder. A page-1 answer never removes a repo: removal needs a COMPLETE list. A full, paginated list (every page, following the `Link` header) runs on the first poll after the daemon starts (the time of the last full list is held in the poller, not in a column), every 600 s of the hub clock after that, and at once after any 403 or 404 from a repo read. It refreshes `can_push` and `archived` for every repo, drops the repos outside `include_orgs` and `include_forks`, and removes the items, units and row of every stored repo the list no longer holds, each in one transaction (a cached copy with an edit waiting follows the existing `keep` rule). A repo that answers 403 or 404 when it is read goes the same way. Another status (451, a tree that cannot be completed) marks only that repo `needs_attention`. A rename or a transfer of a REPO is one removal and one addition: no link is rewritten, no fix is logged and no rename event is sent (a link to the old name stays as it is). A file renamed inside a repo that is read again is the exception (see the next paragraph). A poll that changed anything sends exactly one `graph:changed`; one that changed nothing sends none. A rate limit at any step (the 60 s check, a repo read, a page of a full list or a tarball) shows `syncing` with `status_reason` naming the reset (`HH:MM UTC`) and no request is sent until then; repos already read stay committed, the waiting ones keep their old head sha and are read at the next poll, and a limit in the middle of a full list removes nothing (the pages read are not a complete list). After the reset the source is `active` again with no new index. A 401 shows `auth_required` and a connect error or 5xx shows `offline`; neither removes anything and the next good poll returns the source to `active`. The poll sends only GET requests, writes no file under `remote/<name>/` and puts no token or signed download URL in a log line, status, reply or cache row.

Reading and writing the files of a whole-account GitHub source (tephra-3 PR-6; `crates/tephrad/src/remote/write_guard.rs`). The repo of a file is the first two names of its path (`<owner>/<repo>/<path>`), checked against `remote_account_repos` before any request: a bare owner, a file at the owner level, a repo that is not stored, a `..`, an encoded or unicode lookalike or a name that differs only by letter case from two stored rows names no repo, and the call is refused with no request (a name that differs from one stored row only by letter case is that row, spelled as stored). `unit.fetch` and the downloads of `unit.pin` / `unit.unpin` (a repo, or a folder of one) read the blob of that repo by its listed sha, check size and sha, and write the file under `remote/<name>/clone/<owner>/<repo>/<path>` through the same path checks as a single repo, so one file name in two repos is two files; a pin of a repo or folder plans and downloads that repo's files only. No git clone is made (no `.git` anywhere), the clone pass skips the source, and the cache holds only files fetched on request. Browse, search, fetch and pin work on a repo the account cannot write to. `block.ensure_id` is ONE non-forced commit of that one file on the repo's default branch, pinned to the tip it read, and the index shows the ID at once. A file renamed inside a repo that is read again (a removal and an addition of one blob in that repo's diff) is a rename: the links to it in every repo of the account are fixed with ONE commit per repo, each holding only that repo's linking files, with the message every rename fix has (`Tephra: update links after rename <old> → <new>`, the paths as the source names them); a repo with no linking file gets no request. Every write first reads the repo live (one `GET /repos/{owner}/{repo}` per repo per call): `permissions.push` false (or missing) or `archived` true refuses the write with `read_only`, naming the repo, before any blob, tree, commit or ref request; the refusal of `block.ensure_id` carries `data.reason` `read_only`, and a link-fix row of that repo stays pending with a reason that starts `read_only` while the other repos' rows still commit, and is written at a sync after the repo is writable. The stored `can_push` and `archived` are never believed over the live answer, in either direction; a live read that fails is that failure (`permission_denied`, rate limit, offline), never `read_only`. A single-repo source's paths, writes and requests are unchanged.

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "account"
    }
  },
  "response": {
    "result": {
      "branch": "",
      "commit": "",
      "files": 4,
      "index_done": 0,
      "index_total": 3,
      "kind": "github",
      "name": "account",
      "repo": "@account",
      "repos": 1,
      "skipped": [],
      "status": "indexing"
    }
  },
  "sample": "source.add_github: whole account"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "include_forks": false,
      "name": "everything"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "already_covered"
      },
      "message": "the GitHub account \"fake-user\" is already covered by the source \"account\": nothing was added and no repository was listed (remove \"account\" first to add the account again)"
    }
  },
  "sample": "source.add_github refused: already_covered"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "account"
    }
  },
  "response": {
    "result": {
      "adopted": [
        {
          "branch": "main",
          "folder": "danrfletcher/atlas",
          "source": "atlas-one"
        }
      ],
      "branch": "",
      "commit": "",
      "files": 0,
      "index_done": 0,
      "index_total": 0,
      "kind": "github",
      "name": "account",
      "repo": "@account",
      "repos": 0,
      "skipped": [],
      "status": "indexing"
    }
  },
  "sample": "source.add_github: whole account adopting a single source"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "include_orgs": false,
      "name": "again"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "already_covered"
      },
      "message": "the GitHub account \"fake-user\" is already covered by the source \"account\": nothing was added and no repository was listed (remove \"account\" first to add the account again)"
    }
  },
  "sample": "source.add_github refused: already_covered, a second whole account"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "name": "all-drive"
    }
  },
  "response": {
    "result": {
      "adopted": [
        {
          "folder": "My Drive/Notes",
          "source": "notes-one"
        }
      ],
      "files": 0,
      "folder": "@drive",
      "folder_name": "the whole Drive (My Drive, Shared Drives, Shared with me)",
      "index_done": 0,
      "index_total": 0,
      "kind": "drive",
      "name": "all-drive",
      "status": "indexing"
    }
  },
  "sample": "source.add_drive: whole Drive adopting a single folder"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "include_shared_with_me": false,
      "name": "again"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "already_covered"
      },
      "message": "the Google Drive of \"perm-1\" is already covered by the source \"all-drive\": nothing was added and nothing was listed (remove \"all-drive\" first to add the Drive again)"
    }
  },
  "sample": "source.add_drive refused: already_covered, a second whole Drive"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "atlas-one",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "result": {
      "branch": "main",
      "commit": "",
      "files": 4,
      "index_done": 3,
      "index_total": 3,
      "kind": "github",
      "name": "atlas-one",
      "promoted": {
        "deferred": 0,
        "files_changed": 0,
        "folder": "danrfletcher/atlas",
        "kind": "github",
        "name": "atlas-one",
        "parent": "account",
        "skipped": [],
        "status": "applied",
        "target": "danrfletcher/atlas",
        "units_moved": 4
      },
      "repo": "danrfletcher/atlas",
      "status": "active"
    }
  },
  "sample": "source.add_github: a covered repo is promoted"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "branch": "main",
      "name": "everything"
    }
  },
  "response": {
    "error": {
      "code": -32602,
      "message": "\"branch\" needs \"repo\": a branch belongs to one repository"
    }
  },
  "sample": "source.add_github refused: branch without repo"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "include_shared_with_me": false,
      "name": "all-drive"
    }
  },
  "response": {
    "result": {
      "files": 5,
      "folder": "@drive",
      "folder_name": "the whole Drive (My Drive, Shared Drives)",
      "index_done": 0,
      "index_total": 3,
      "kind": "drive",
      "name": "all-drive",
      "status": "indexing"
    }
  },
  "sample": "source.add_drive: whole Drive"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "folder": "root",
      "name": "root-drive"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "whole_drive"
      },
      "message": "that names the whole Drive: to add it, omit the folder"
    }
  },
  "sample": "source.add_drive refused: whole root as a folder"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "folder": "Notes",
      "include_shared_drives": false,
      "name": "all-drive"
    }
  },
  "response": {
    "error": {
      "code": -32602,
      "message": "include_shared_drives only applies to the whole Drive: leave \"folder\" out"
    }
  },
  "sample": "source.add_drive refused: switch with folder"
}
```

A whole-account source that is stored shows in `source.list` with `branch` and `head_sha` null, `scope`, and `repo_count` (GitHub, the repos the account listing holds) or `folder_count` (Drive, the folders its files sit in); `repo` is `@account` or `@drive`. A single repo's or folder's row has none of `scope`, `head_sha`, `repo_count` and `folder_count`.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "head_sha": null,
    "index_done": 0,
    "index_total": 0,
    "kind": "github",
    "last_scanned_at": 1700000000,
    "name": "everything",
    "not_pushed": 0,
    "path": "github:@account",
    "repo": "@account",
    "repo_count": 3,
    "scope": "all repos · forks off · orgs off",
    "status": "active"
  },
  "sample": "source.list row: github, whole account"
}
```

A GitHub row also has `skipped_repos` when the source leaves a repo out for a local clone (see "Local clones" below): one entry per repo, sorted by `repo`, with `repo` in GitHub's spelling, the local `source` and the folder `rel_path` in it (empty for the source's root) of the primary clone, its absolute `path`, and `offline`, true while that source's root cannot be read. `repo_count` leaves those repos out. The key is left out when there are none, and local and Drive rows never have it.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "head_sha": null,
    "index_done": 0,
    "index_total": 0,
    "kind": "github",
    "last_scanned_at": 1700000000,
    "name": "gh",
    "not_pushed": 0,
    "path": "github:@account",
    "repo": "@account",
    "repo_count": 1,
    "scope": "all repos",
    "skipped_repos": [
      {
        "offline": true,
        "path": "/data/dev/atlas",
        "rel_path": "atlas",
        "repo": "danrfletcher/atlas",
        "source": "dev"
      }
    ],
    "status": "active"
  },
  "sample": "source.list row: github, skipped repo"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "folder_count": 2,
    "git_bytes": 0,
    "head_sha": null,
    "index_done": 0,
    "index_total": 3,
    "kind": "drive",
    "last_scanned_at": 1795132800,
    "name": "all-drive",
    "not_pushed": 0,
    "path": "drive:@drive",
    "repo": "@drive",
    "scope": "all of Drive · shared with me off",
    "status": "indexing"
  },
  "sample": "source.list row: drive, whole Drive"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "notes/work",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "invalid_name"
      },
      "message": "\"notes/work\" is not a usable source name: it must not contain any of / \\ @ : # ^ | [ ] *"
    }
  },
  "sample": "source.add_github refused: invalid_name"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "GitHub-Atlas",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "name_taken"
      },
      "message": "a source named \"GitHub-Atlas\" (or differing only in case) already exists"
    }
  },
  "sample": "source.add_github refused: name_taken"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "folder": "No Such Folder",
      "name": "nothing"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "not_found"
      },
      "message": "no folder named \"No Such Folder\" in My Drive"
    }
  },
  "sample": "source.add_drive refused: not_found"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "github-atlas",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "auth_required"
      },
      "message": "no GitHub token is stored: run `tephractl auth github` first"
    }
  },
  "sample": "source.add_github refused: auth_required"
}
```

```json
{
  "request": {
    "method": "source.add_drive",
    "params": {
      "folder": "Notes",
      "name": "gdrive"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "auth_required"
      },
      "message": "no Google sign-in is stored: run `tephractl auth google` first"
    }
  },
  "sample": "source.add_drive refused: auth_required"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "github-atlas",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "rate_limited"
      },
      "message": "GitHub is rate limiting this token: try again in a few minutes"
    }
  },
  "sample": "source.add_github refused: rate_limited"
}
```

```json
{
  "request": {
    "method": "source.add_github",
    "params": {
      "name": "github-atlas",
      "repo": "danrfletcher/atlas"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "message": "could not reach GitHub: unreachable: connection failed"
    }
  },
  "sample": "source.add_github refused: offline"
}
```

### Listing

`unit.list` (`{source, folder?, recursive?}`) never calls the remote. A remote file has `state` and `cache_bytes`; a folder has neither. A file that is not cached has **no path on disk and no path field in the answer**: nothing is written under `<data_dir>/remote/<source>/` until a file is fetched or pinned (`crates/tephrad/tests/remote_fence_no_path.rs` lists that directory after the listing and the index and finds it empty). `size` is the remote's size. `reason` is added when the state needs one, `pinned: true` when a pin covers the file, `not_pushed` and `behind` on the answer when a GitHub source has a clone, and `cache` (the source's cache flag) on every answer for a remote source.

```json
{
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "docs",
      "source": "github-atlas"
    }
  },
  "response": {
    "result": {
      "cache": true,
      "entries": [
        {
          "cache_bytes": 0,
          "id": "@github-atlas:docs/Guide.md",
          "kind": "prose",
          "mtime": null,
          "name": "Guide.md",
          "rel_path": "docs/Guide.md",
          "size": 29,
          "state": "remote",
          "title": "Guide"
        }
      ],
      "folder": "docs",
      "needs_rescan": false,
      "offline": false,
      "recursive": false,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list"
}
```

```json
{
  "entry": {
    "cache_bytes": 0,
    "id": "@github-atlas:README.md",
    "kind": "prose",
    "mtime": null,
    "name": "README.md",
    "rel_path": "README.md",
    "size": 54,
    "state": "remote",
    "title": "Atlas"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list entry: remote"
}
```

`source.list` has one row per source. A remote row carries `kind` (`github` or `drive`), `repo` (the Drive folder id for a Drive source), `branch` (`null` for Drive), `path` (`github:owner/repo` or `drive:<folder id>`), `status`, `last_scanned_at` (the last good sync, epoch seconds), `cache`, `cache_bytes`, `git_bytes`, `index_done`, `index_total`, `not_pushed` and `behind`. A GitHub row has no `git_bytes` when its source is a folder of a repo (no clone slot). A Drive row adds `pending_upload`, `needs_attention` and `attention` (the first 20 held files, each `{path, reason}`) when there are any, and a row adds `status_reason` when the status needs one.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132800,
    "name": "github-atlas",
    "not_pushed": 0,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "active"
  },
  "sample": "source.list row: github, active"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "drive",
    "last_scanned_at": 1795132800,
    "name": "gdrive",
    "not_pushed": 0,
    "path": "drive:fld",
    "repo": "fld",
    "status": "active"
  },
  "sample": "source.list row: drive, active"
}
```

### The five statuses of a source

A remote source is in one of these, and the status says nothing is lost: the index, `unit.list` and links keep answering in every one of them.

- `indexing`: the first read of the text files is going on, `index_done` of `index_total`.
- `active`: the source is in step with the remote as of `last_scanned_at`.
- `syncing`: the provider is rate limiting the token. `status_reason` says when polling resumes (`HH:MM UTC`); the retry time is the one the provider gave.
- `offline`: the provider cannot be reached. Nothing downloads; the next good poll returns the source to `active` with no new index.
- `auth_required`: the provider rejected the token. Run `tephractl auth github` or `tephractl auth google`; nothing is removed meanwhile.

A sixth, `needs_attention`, is a GitHub source whose history was rewritten on GitHub (a force-push) while Dan has a clone: Tephra never pulls it and says what to run.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 0,
    "index_total": 3,
    "kind": "drive",
    "last_scanned_at": 1795132800,
    "name": "gdrive",
    "not_pushed": 0,
    "path": "drive:fld",
    "repo": "fld",
    "status": "indexing"
  },
  "sample": "source.list row: drive, indexing"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132800,
    "name": "github-atlas",
    "not_pushed": 0,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "syncing",
    "status_reason": "rate limited by GitHub; polling resumes at 00:05 UTC"
  },
  "sample": "source.list row: github, syncing"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132800,
    "name": "github-atlas",
    "not_pushed": 0,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "offline",
    "status_reason": "cannot reach GitHub (connection failed)"
  },
  "sample": "source.list row: github, offline"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132800,
    "name": "github-atlas",
    "not_pushed": 0,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "auth_required",
    "status_reason": "GitHub rejected the token: run `tephractl auth github`"
  },
  "sample": "source.list row: github, auth_required"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 1,
    "branch": "main",
    "cache": true,
    "cache_bytes": 54,
    "git_bytes": 29025,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132983,
    "name": "github-atlas",
    "not_pushed": 1,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "needs_attention",
    "status_reason": "history rewritten on GitHub; nothing in the clone was changed, run `git pull --rebase` yourself to bring it to the new history"
  },
  "sample": "source.list row: github, needs_attention"
}
```

### The eight states of a file

`state` of a remote file is one of `remote`, `downloading`, `cached`, `pinned`, `pending_upload`, `not_pushed`, `needs_attention` and `missing`.

- `remote`: listed, not on disk, `cache_bytes` 0. The state after the listing, after the cache drops a file, and after a failed download (with `reason`).
- `downloading`: a pinned file is on its way.
- `cached`: the file is in Tephra's content cache.
- `pinned`: the file is cached and the cache never drops it.
- `pending_upload`: a Drive file with an edit saved in the cache that has not gone up yet.
- `not_pushed`: a file of Dan's own git clone that differs from the tip of the branch on GitHub.
- `needs_attention`: Tephra will not act without you, with `reason`: `changed on Drive`, `Drive refused the upload: ...`, `deleted on GitHub`, or `changed locally and on GitHub; ...`.
- `missing`: the file is gone from the remote and its row is kept. The cache index accepts the state and `unit.list` shows it, but nothing in the daemon sets it today: the sample below is a row written to the cache index by the test, not an answer to a change on the remote, and a client should treat the state as reserved.

When more than one applies the highest wins: `needs_attention`, then `pending_upload` and `not_pushed` (equal), then `downloading`, then `pinned`, then `cached`, then `remote`. `crates/tephrad/tests/state_precedence.rs` checks every pair. `missing` is outside the order.

```json
{
  "entry": {
    "cache_bytes": 54,
    "id": "@github-atlas:README.md",
    "kind": "prose",
    "mtime": null,
    "name": "README.md",
    "rel_path": "README.md",
    "size": 54,
    "state": "cached",
    "title": "Atlas"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list entry: cached"
}
```

```json
{
  "entry": {
    "cache_bytes": 29,
    "id": "@github-atlas:docs/Guide.md",
    "kind": "prose",
    "mtime": null,
    "name": "Guide.md",
    "pinned": true,
    "rel_path": "docs/Guide.md",
    "size": 29,
    "state": "pinned",
    "title": "Guide"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list entry: pinned"
}
```

```json
{
  "entry": {
    "cache_bytes": 0,
    "id": "@gdrive:Plan.md",
    "kind": "prose",
    "mtime": null,
    "name": "Plan.md",
    "pinned": true,
    "rel_path": "Plan.md",
    "size": 25,
    "state": "downloading",
    "title": "Plan"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "gdrive"
    }
  },
  "sample": "unit.list entry: downloading"
}
```

```json
{
  "entry": {
    "cache_bytes": 25,
    "id": "@gdrive:Plan.md",
    "kind": "prose",
    "mtime": null,
    "name": "Plan.md",
    "rel_path": "Plan.md",
    "size": 25,
    "state": "pending_upload",
    "title": "Plan"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "gdrive"
    }
  },
  "sample": "unit.list entry: pending_upload"
}
```

```json
{
  "entry": {
    "cache_bytes": 54,
    "id": "@github-atlas:README.md",
    "kind": "prose",
    "mtime": null,
    "name": "README.md",
    "rel_path": "README.md",
    "size": 54,
    "state": "not_pushed",
    "title": "Atlas"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list entry: not_pushed"
}
```

```json
{
  "entry": {
    "cache_bytes": 0,
    "id": "@gdrive:Roadmap.md",
    "kind": "prose",
    "mtime": null,
    "name": "Roadmap.md",
    "reason": "changed on Drive",
    "rel_path": "Roadmap.md",
    "size": 23,
    "state": "needs_attention",
    "title": "Roadmap"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "gdrive"
    }
  },
  "sample": "unit.list entry: needs_attention"
}
```

```json
{
  "entry": {
    "cache_bytes": 0,
    "id": "@github-atlas:assets/logo.png",
    "kind": "binary",
    "mtime": null,
    "name": "logo.png",
    "rel_path": "assets/logo.png",
    "size": 7,
    "state": "missing"
  },
  "request": {
    "method": "unit.list",
    "params": {
      "folder": "",
      "recursive": true,
      "source": "github-atlas"
    }
  },
  "sample": "unit.list entry: missing"
}
```

`source.list` shows the same states in sum: a Drive source's held files, and a GitHub source with a clone `not_pushed`.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 25,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "drive",
    "last_scanned_at": 1795132800,
    "name": "gdrive",
    "not_pushed": 0,
    "path": "drive:fld",
    "pending_upload": 1,
    "repo": "fld",
    "status": "active"
  },
  "sample": "source.list row: drive, pending_upload"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "attention": [
      {
        "path": "Roadmap.md",
        "reason": "changed on Drive"
      }
    ],
    "behind": 0,
    "branch": null,
    "cache": true,
    "cache_bytes": 0,
    "git_bytes": 0,
    "index_done": 3,
    "index_total": 3,
    "kind": "drive",
    "last_scanned_at": 1795132861,
    "name": "gdrive",
    "needs_attention": 1,
    "not_pushed": 0,
    "path": "drive:fld",
    "repo": "fld",
    "status": "active"
  },
  "sample": "source.list row: drive, needs_attention"
}
```

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 54,
    "git_bytes": 28448,
    "index_done": 3,
    "index_total": 3,
    "kind": "github",
    "last_scanned_at": 1795132922,
    "name": "github-atlas",
    "not_pushed": 1,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "active"
  },
  "sample": "source.list row: github, not_pushed"
}
```

### Fetching, pinning, settling

`unit.fetch` (`{unit}`) is the only call that downloads a file. It answers with the absolute `path` in Tephra's cache. A Google Doc, Sheet, Slides, Form or Drawing, a shortcut, a symlink, a submodule and a Git LFS pointer have no file: the refusal is `not_fetchable`, with `data.kind` (what it is) and `data.url` (where to open a Google file in the browser).

```json
{
  "request": {
    "method": "unit.fetch",
    "params": {
      "unit": "@github-atlas:README.md"
    }
  },
  "response": {
    "result": {
      "path": "/data/tephra/remote/github-atlas/clone/README.md",
      "size": 54,
      "state": "cached",
      "unit": "@github-atlas:README.md"
    }
  },
  "sample": "unit.fetch"
}
```

```json
{
  "request": {
    "method": "unit.fetch",
    "params": {
      "unit": "@gdrive:Budget"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "kind": "gsheet",
        "reason": "not_fetchable",
        "url": "https://docs.google.com/spreadsheets/d/s1/edit"
      },
      "message": "a Google Sheet has no file to download; open it at https://docs.google.com/spreadsheets/d/s1/edit"
    }
  },
  "sample": "unit.fetch refused: not_fetchable, Google Sheet"
}
```

```json
{
  "request": {
    "method": "unit.fetch",
    "params": {
      "unit": "@gdrive:Meeting.md"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "kind": "gdoc",
        "reason": "not_fetchable",
        "url": "https://docs.google.com/document/d/d1/edit"
      },
      "message": "a Google Doc has no file to download; open it at https://docs.google.com/document/d/d1/edit"
    }
  },
  "sample": "unit.fetch refused: not_fetchable, Google Doc"
}
```

```json
{
  "request": {
    "method": "unit.fetch",
    "params": {
      "unit": "@github-atlas:nothing.md"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "unknown_unit"
      },
      "message": "no such unit: @github-atlas:nothing.md"
    }
  },
  "sample": "unit.fetch refused: unknown_unit"
}
```

A download that fails refuses with `auth_required`, `permission_denied`, `remote_missing`, `server_error`, `rate_limited`, `offline`, `connection_dropped`, `corrupt_body`, `disk_full`, `disk_error`, `unsafe_path` or `in_the_way`; the file stays `remote`. `not_remote` is a file of a local source.

`unit.pin` plans from the index and, past a fifth of the cache limit, answers `needs_confirm` until it is called again with `confirm: true`. `unit.unpin` removes the pin and leaves the files cached.

```json
{
  "request": {
    "method": "unit.pin",
    "params": {
      "unit": "@github-atlas:docs/"
    }
  },
  "response": {
    "result": {
      "cap_bytes": 10000000000,
      "files": 1,
      "kind": "folder",
      "skipped": {},
      "status": "pinned",
      "total_bytes": 29,
      "unit": "@github-atlas:docs/"
    }
  },
  "sample": "unit.pin"
}
```

```json
{
  "request": {
    "method": "unit.unpin",
    "params": {
      "unit": "@github-atlas:docs/"
    }
  },
  "response": {
    "result": {
      "kind": "folder",
      "status": "unpinned",
      "unit": "@github-atlas:docs/"
    }
  },
  "sample": "unit.unpin"
}
```

`resolve` (`{unit, keep}`, `keep` is `mine` or `theirs`) settles a Drive file held as `changed on Drive`. Settling a file twice is refused with `nothing_to_resolve`.

```json
{
  "request": {
    "method": "resolve",
    "params": {
      "keep": "theirs",
      "unit": "@gdrive:Roadmap.md"
    }
  },
  "response": {
    "result": {
      "keep": "theirs",
      "mine_path": "/data/tephra/remote/gdrive/Roadmap.md.mine",
      "path": "/data/tephra/remote/gdrive/Roadmap.md",
      "state": "cached",
      "unit": "@gdrive:Roadmap.md"
    }
  },
  "sample": "resolve"
}
```

```json
{
  "request": {
    "method": "resolve",
    "params": {
      "keep": "theirs",
      "unit": "@gdrive:Roadmap.md"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "nothing_to_resolve"
      },
      "message": "@gdrive:Roadmap.md is not held for a change on Drive: there is nothing to resolve"
    }
  },
  "sample": "resolve refused: nothing_to_resolve"
}
```

### The cache

`cache.status` reads what the content cache of remote files takes. `cache_bytes` is measured against `limit_bytes`; `git_bytes` (the `.git` of a clone) is not. `cache.set_limit` changes the limit now, saves `cache_limit` to `config.toml` and runs a pass; a value that is not a number and a unit is refused with `bad_limit`. `source.set_cache` turns the per-source flag on or off; with it off a fetched file is dropped about ten minutes after its last use.

```json
{
  "request": {
    "method": "cache.status",
    "params": {}
  },
  "response": {
    "result": {
      "cache_bytes": 83,
      "git_bytes": 0,
      "idle_seconds": 600,
      "limit": "10 GB",
      "limit_bytes": 10000000000,
      "over_limit": false,
      "pinned_bytes": 0,
      "sources": [
        {
          "cache": true,
          "cache_bytes": 0,
          "git_bytes": 0,
          "name": "gdrive"
        },
        {
          "cache": true,
          "cache_bytes": 83,
          "git_bytes": 0,
          "name": "github-atlas"
        }
      ]
    }
  },
  "sample": "cache.status"
}
```

```json
{
  "request": {
    "method": "cache.set_limit",
    "params": {
      "limit": "5 GB"
    }
  },
  "response": {
    "result": {
      "cache_bytes": 83,
      "dropped": 0,
      "freed_bytes": 0,
      "git_bytes": 0,
      "idle_seconds": 600,
      "limit": "5 GB",
      "limit_bytes": 5000000000,
      "over_limit": false,
      "pinned_bytes": 0,
      "previous": "10 GB",
      "sources": [
        {
          "cache": true,
          "cache_bytes": 0,
          "git_bytes": 0,
          "name": "gdrive"
        },
        {
          "cache": true,
          "cache_bytes": 83,
          "git_bytes": 0,
          "name": "github-atlas"
        }
      ]
    }
  },
  "sample": "cache.set_limit"
}
```

```json
{
  "request": {
    "method": "cache.set_limit",
    "params": {
      "limit": "abc"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "bad_limit"
      },
      "message": "abc is not a usable cache limit: it does not start with a number; expected a number and a unit, such as \"10 GB\" (units: MB, GB, MiB, GiB); the limit stays 5 GB"
    }
  },
  "sample": "cache.set_limit refused: bad_limit"
}
```

```json
{
  "request": {
    "method": "source.set_cache",
    "params": {
      "cache": false,
      "name": "gdrive"
    }
  },
  "response": {
    "result": {
      "cache": false,
      "dropped": 0,
      "name": "gdrive",
      "was": true
    }
  },
  "sample": "source.set_cache"
}
```

### Writes the remote does not allow

`block.ensure_id` on a remote file writes through the remote (see [Remote files](#remote-files-atlas-27-pr-15)). It is refused with `-32013` and no request to the remote when the file is a Google document, or when an edit of it is waiting to go up.

```json
{
  "request": {
    "method": "block.ensure_id",
    "params": {
      "line": 1,
      "unit": "@gdrive:Budget"
    }
  },
  "response": {
    "error": {
      "code": -32013,
      "message": "@gdrive:Budget is a Google document, not a file: Tephra does not write into it, so no block ID can be added"
    }
  },
  "sample": "block.ensure_id refused: Google Sheet"
}
```

```json
{
  "request": {
    "method": "block.ensure_id",
    "params": {
      "line": 1,
      "unit": "@gdrive:Plan.md"
    }
  },
  "response": {
    "error": {
      "code": -32013,
      "message": "@gdrive:Plan.md has an edit that is not sent yet: try again when it has been uploaded"
    }
  },
  "sample": "block.ensure_id refused: an edit is waiting"
}
```

### Removing a source

`source.unregister` of a remote source deletes everything Tephra keeps for it and makes no request to the remote. Work the remote does not have (`not_pushed`, `pending_upload`, `needs_attention`) refuses it with `unsent_work` and the three counts, unless `force` is the boolean `true`.

```json
{
  "request": {
    "method": "source.unregister",
    "params": {
      "name": "gdrive"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "needs_attention": 0,
        "not_pushed": 0,
        "pending_upload": 1,
        "reason": "unsent_work"
      },
      "message": "\"gdrive\" holds work that has not reached the remote (1 pending upload); removing it with force discards your local edits and the cache and never touches the remote"
    }
  },
  "sample": "source.unregister refused: unsent_work"
}
```

```json
{
  "request": {
    "method": "source.unregister",
    "params": {
      "name": "gdrive"
    }
  },
  "response": {
    "result": null
  },
  "sample": "source.unregister"
}
```

### Promoting a repo or a Drive folder

`source.promote` with `{name, source, folder}` makes one repo of a whole-account GitHub source, or one folder of a whole-Drive source, a source of its own. `source` is the whole-account source and `folder` is `<owner>/<repo>` (GitHub) or the folder's Drive path (`My Drive/Notes/2026`, `Shared Drives/Team`, `Shared with me/Plans`) or its id. A GitHub repo becomes a whole-repo source (`target` is `owner/repo`, the branch is the repo's default branch, paths are relative to the repo's root, and it has its own clone directory, `remote/<name>/clone/`, which Tephra creates nothing in). A folder of a repo (`<owner>/<repo>/<folder>`, for example `danrfletcher/atlas/docs`) becomes a GitHub source of the whole repo that is limited to the folder: `target` is `owner/repo`, the branch is the repo's default branch, the folder is its `subpath` in `remote_source_options`, and its paths are relative to the folder (`docs/api/x.md` is `api/x.md`; only whole path segments match, so `docs-old/` is never taken). It has no clone slot: no `clone/` directory is made, its files are cached directly in `remote/<name>/`, and clone sync, the clone watcher and the clone checks of a write never look at it, whatever is in that directory. The repo stays in the parent's list, minus the folder. Any real Drive folder becomes a single-folder Drive source whose `target` is the folder's id: one under My Drive, a Shared Drive (its root too) or one under Shared with me.

The order is fixed. First the call is checked with no request to GitHub or Drive where the text is enough (the refusals below); a Drive folder's id is then found by reading only. Then ONE cache transaction moves the folder's file rows, units, pins, cached-copy stamps and revisions, and clone state to the new source (every row keeps its id, so no link, tag or block moves; paths lose the prefix), creates the new source's cursor, writes the `remote_promoted_roots` row (the folder id on Drive), and writes the fix-log entry (kind `promote`: `old` is the repo or folder as the parent named it, `new` is `@name:`) with the pending list of every link that has to change. A pin on the folder becomes the new source's root pin; a pin above it stays with the parent and the new source is pinned too, so what was kept stays kept. After it the cached files move to the new source's directory (a kill in between is finished at the next start), the parent's later listings and polls leave the root out, and the links are rewritten by the same write loop as any fix, in ONE entry: `[[@gdrive:My Drive/Notes/2026/x.md]]` becomes `[[@notes:x.md]]`, a link inside the root that was spelled with the parent's prefix loses it, and anchors, aliases, block IDs and the extension a link was spelled with stay; only link text changes. ONE `graph:changed` carries `sources_changed: [{kind: "promoted", name}]` and the entry in `fixes`.

The child of a folder of a repo reads the repo's tree at each new head and keeps only what is under the folder, so a push that changes nothing there moves its cursor and no item. A write maps the source's path to `<subpath>/<path>` (`block.ensure_id` on `api/x.md` edits `docs/api/x.md`, and so does a link fix); a path with `..`, a leading `/`, a NUL or a backslash is refused before it is joined, and the account's right to push to the repo is read live before a write, as for any promoted repo (`read_only`, nothing sent). The parent's polls leave out what is under the folder; a poll that was reading the repo when the promote committed is thrown away whole.

The parent never lists the root again: not at its next poll, not at its ten-minute full re-list and not after a restart (GitHub by the `<owner>/<repo>` prefix, Drive by the folder's id). A poll already running when the promote commits has the root's rows discarded, not written.

A linking file that may not be written is skipped, not forced: a file in a repo the account may not push to or an archived one (the live check of the write rules, `read_only`), a view-only Drive file (`read_only`) or a file of an offline source (`source_offline`). No request is made for it. The promote succeeds and the reply lists each one in `skipped: [{source, path, reason}]`; the fix engine keeps those rows pending and a later retry writes them once the file may be written. The reply is `{name, kind, target, parent, folder, units_moved, files_changed, deferred, status, skipped}`.

A promoted repo that is deleted or hidden from the token (GitHub answers 404 or 403 for the repo's ref), and a promoted Drive folder that is put in the bin or is gone from the account (deleted, or no longer shared: the changes feed says it was removed, or a re-list cannot find it), set the CHILD to `needs_attention` with a `status_reason` that names it and says nothing was removed. The child keeps its rows, units and cached files, and the Drive child applies none of that poll's changes (its feed position is not moved, so the folder coming back is read as one ordinary poll and the child returns to `active`); the parent is untouched: same status, same rows, and it goes on polling. A promoted Drive folder that is renamed, or moved under another folder, keeps working (it is followed by its id), is not listed again in the parent under either name and stays excluded after a restart.

A refusal changes nothing, makes no request and sends nothing. It is a `SOURCE_ERROR` whose `data.reason` is one of: `bare_owner` (an owner and no repo), `my_drive_root`, `shared_drives_root` or `shared_with_me_root` (the whole of it is not one folder), `not_a_folder` (a file), `parent_indexing` (the whole-account source is still reading its first index, or GitHub's copy of a repo just released from its local clone is still being read again, which the message says), `source_offline` (it is offline), `queued_uploads` (the root holds edits waiting to be uploaded), `invalid_name`, `name_taken` (compared without regard to case, against local and remote sources), `already_promoted` (the root is a source already, or inside one), `covers_promoted` (the folder holds a promoted source), `not_whole_account` (`source` is no whole-account source), `invalid_folder`, `not_found` (the repo or folder is not there) and `skipped_local_primary` (the repo has a local clone, which is the primary copy; the message names its local path, and a folder of the repo is refused the same way; it is checked once the repo is found in the account, and again in the promote's transaction). `tephractl source promote <name> @<parent>:<folder>` calls it and prints the counts and one line for each skipped link; `--json` prints the reply. Adopting a repo or folder when a whole source is added, and adding one a whole source covers, are in the remote reference (tephra-3 PR-12). Undoing a remote promote is `source.unpromote`, below.

`source.promote` of a folder of a repo, as the daemon answers it (the repo `danrfletcher/atlas` has `docs/`; the child is a GitHub source of the whole repo whose `subpath` is `docs`). The folder `doc` is only part of a name, and is refused:

```json
{
  "request": {
    "method": "source.promote",
    "params": {
      "folder": "danrfletcher/atlas/doc",
      "name": "atlas-docs",
      "source": "account"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "not_found"
      },
      "message": "\"danrfletcher/atlas\" has no folder \"doc\" in \"account\""
    }
  },
  "sample": "source.promote refused: not_found, a folder that is not in the repo"
}
```

The folder itself. `units_moved` counts what moved with the folder's paths; `files_changed` is the linking files that were rewritten (the README that links into the folder, and the page in the folder that links out of it):

```json
{
  "request": {
    "method": "source.promote",
    "params": {
      "folder": "danrfletcher/atlas/docs",
      "name": "atlas-docs",
      "source": "account"
    }
  },
  "response": {
    "result": {
      "deferred": 0,
      "files_changed": 2,
      "folder": "danrfletcher/atlas/docs",
      "kind": "github",
      "name": "atlas-docs",
      "parent": "account",
      "skipped": [],
      "status": "applied",
      "target": "danrfletcher/atlas",
      "units_moved": 1
    }
  },
  "sample": "source.promote: a folder of a repo"
}
```

The row of that child in `source.list`: it has no clone slot, so it has no `git_bytes` (every other GitHub row has it) and `tephractl source list` prints no `.git` figure for it. `not_pushed` and `behind` stay 0.

```json
{
  "request": {
    "method": "source.list",
    "params": {}
  },
  "row": {
    "behind": 0,
    "branch": "main",
    "cache": true,
    "cache_bytes": 0,
    "index_done": 1,
    "index_total": 1,
    "kind": "github",
    "last_scanned_at": 1795132800,
    "name": "atlas-docs",
    "not_pushed": 0,
    "path": "github:danrfletcher/atlas",
    "repo": "danrfletcher/atlas",
    "status": "active"
  },
  "sample": "source.list row: a folder of a repo"
}
```

### Folding a repo or a Drive folder back

`source.unpromote` with `{name}` is the reverse of `source.promote` for a source that a promote made out of a whole-account GitHub source or a whole-Drive source (a whole repo, a folder of a repo, or a Drive folder). The child's items, units, pins, cached files, copy stamps and revisions, and its clone state, fold back into the parent under the prefix they had (`<owner>/<repo>/` on GitHub, the folder's path on Drive), every row keeping its id, so no link, tag or block moves. A Drive folder goes back under its path NOW: a folder renamed or moved since the promote folds back where it is, not where it was. The child's `remote_sources`, `remote_promoted_roots` and cursor rows go, and the parent lists the repo or folder again at its next poll (the next poll is a full list). Links are rewritten by the same write loop as any fix, in ONE entry of kind `unpromote`: `[[@alpha-src:docs/setup.md]]` becomes `[[@gh:danrfletcher/alpha/docs/setup.md]]`, a link inside the child that was spelled from its root keeps that spelling, and anchors, aliases, block IDs and the extension a link was spelled with stay. A promote followed by an unpromote changes nothing but link spans. A linking file that may not be written is skipped as in a promote and listed in `skipped: [{source, path, reason}]`; its row stays pending. ONE `graph:changed` carries `sources_changed: [{kind: "unpromoted", name}]` and the entry in `fixes`.

The clone is the person's, so it is MOVED and nothing else: a rename of `remote/<child>/clone` to `remote/<parent>/kept-clones/<repo>`, with `-2`, `-3` and so on added to the name when it is taken, so nothing is overwritten. Tephra runs no git command in it, resets nothing, deletes nothing (a dirty clone, with edits that are not committed, commits that are not pushed, a stash or other branches, moves byte for byte and does not block the call), and from then on it does not manage it: no fetch, no watcher, no row. `kept_clone_path` is its absolute path, and `tephractl` prints it; it is `null` when the child had no clone (a Drive folder, a folder of a repo, or a repo that was never cloned), and then no `kept-clones` folder is made. `source.remove` of the parent, and the start-up sweep of directories no source owns, never delete `kept-clones` or any directory that holds a `.git`. A kill before the move changes nothing; a kill after the move and before the transaction is undone at the next start (the clone goes back); a kill after the transaction is finished at the next start; the clone is in exactly one place at every step, and a failure after the move moves it back.

If the child followed another branch than the parent's default branch, the parent's wins, the repo goes back on its default branch, and `notices` says so. The reply is `{name, parent, folder, units_moved, files_changed, deferred, status, kept_clone_path, notices, skipped}`: the fields of the local call and the three new ones, and a local source's reply is unchanged.

A refusal changes nothing, moves nothing, sends nothing and makes no request: it is a `SOURCE_ERROR` whose `data.reason` is one of, in the order they are checked: `not_promoted` (the parent is gone or was never one), `source_offline` (the parent is offline), `parent_indexing` (it is still reading its first index; also answered, after the checks below, while GitHub's copy of a repo just released from its local clone is still being read again, which the message says), `queued_uploads` (the child holds edits waiting to be uploaded; the message gives the count), `has_promoted_children` (a source was promoted out of the child; the message names each, and it must be folded back first) and `skipped_local_primary` (the child's repo has a local clone, so the child is suspended and has no units to work link rewrites out from: folding it back would leave the links to it dead; the message names the clone's local path, and the transaction checks it again; `source.unregister` of such a child is not refused, it removes the child as it removes any remote source, folding nothing back). `tephractl source unpromote <name>` calls it and prints the counts, the kept clone's path, each notice and one line for each skipped link; `--json` prints the reply. Adopting a repo or folder when a whole source is added, and adding one a whole source covers, are in the remote reference (tephra-3 PR-12).

`source.unpromote` of a folder of a repo:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-docs"
    }
  },
  "response": {
    "result": {
      "deferred": 0,
      "files_changed": 0,
      "folder": "danrfletcher/atlas/docs",
      "kept_clone_path": null,
      "name": "atlas-docs",
      "notices": [],
      "parent": "account",
      "skipped": [],
      "status": "applied",
      "units_moved": 1
    }
  },
  "sample": "source.unpromote: a folder of a repo"
}
```

A refusal, with edits waiting to be uploaded (the clone is not touched):

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-src"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "queued_uploads"
      },
      "message": "1 edit(s) in \"atlas-src\" are queued for upload: wait until they are sent"
    }
  },
  "sample": "source.unpromote refused: queued_uploads"
}
```

A refusal, with the parent offline:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-src"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "source_offline"
      },
      "message": "\"account\" is offline: fold \"atlas-src\" back when it is back"
    }
  },
  "sample": "source.unpromote refused: source_offline"
}
```

A refusal, with the parent still reading its first index:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-src"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "parent_indexing"
      },
      "message": "\"account\" is still reading its first index: fold \"atlas-src\" back when it is done"
    }
  },
  "sample": "source.unpromote refused: parent_indexing"
}
```

A refusal, with a source that was promoted out of the child:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-src"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "has_promoted_children"
      },
      "message": "\"atlas-src\" holds the promoted source(s) \"atlas-guide\": fold them back first"
    }
  },
  "sample": "source.unpromote refused: has_promoted_children"
}
```

A whole repo with a clone: the clone is where `kept_clone_path` says, and the repo is back in `account`:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "atlas-src"
    }
  },
  "response": {
    "result": {
      "deferred": 0,
      "files_changed": 0,
      "folder": "danrfletcher/atlas",
      "kept_clone_path": "/data/tephra/remote/account/kept-clones/atlas",
      "name": "atlas-src",
      "notices": [],
      "parent": "account",
      "skipped": [],
      "status": "applied",
      "units_moved": 4
    }
  },
  "sample": "source.unpromote: a repo with a clone"
}
```

A source that is not a child:

```json
{
  "request": {
    "method": "source.unpromote",
    "params": {
      "name": "account"
    }
  },
  "response": {
    "error": {
      "code": -32011,
      "data": {
        "reason": "not_promoted"
      },
      "message": "the source \"account\" was not promoted out of another"
    }
  },
  "sample": "source.unpromote refused: not_promoted"
}
```

### Pushes

`graph:changed` is sent to every connected WebSocket client. A sync that found a change in a remote source is ONE push with `source` and `paths`; `paths` is empty, which means the whole source: ask again. A change to the list of sources adds `sources_changed`, a list of `{kind, name}` with `kind` one of `added`, `removed`, `renamed` (also `old_name`), `promoted` or `unpromoted`. A client that ignores the new key asks again, as it did before. Nothing in a push is a credential, a path or file content.

```json
{
  "notification": {
    "method": "graph:changed",
    "params": {
      "paths": [],
      "source": "gdrive"
    }
  },
  "sample": "graph:changed: a remote change"
}
```

```json
{
  "notification": {
    "method": "graph:changed",
    "params": {
      "paths": [],
      "source": "gdrive",
      "sources_changed": [
        {
          "kind": "removed",
          "name": "gdrive"
        }
      ]
    }
  },
  "sample": "graph:changed: a source removed"
}
```

### What stays out

There is no File Provider extension, FUSE or other mount, `rclone` or Drive-for-desktop dependency or reference: a remote file is on disk only when it was fetched or pinned, and only in Tephra's own cache. `crates/tephrad/tests/fence_headless_no_gui_or_client_deps.rs` fences the dependency tree. Tephra is headless. The client that shows these sources to a person is Atlas, a separate app; this repository has no client code for it.

Three things are not in the first version of the whole-account sources (tephra-3): a link that follows a renamed or transferred repo (a rename shows as the old repo removed and a new one added, and links to the old name are not fixed by themselves), a changes feed for each Shared Drive (there is one feed for the user plus a re-list of the Shared Drives every ten minutes), and adopting a single source into a whole source of a different signed-in account.

## Running the daemon on macOS

`tephractl daemon install` copies `tephrad` to `~/Library/Application Support/tephra/bin/`, signs the copy with a local "Tephra Local" certificate (created in your login keychain the first time) and loads it as a launchd agent (`com.danrfletcher.tephrad`), so it starts at login and is restarted if it exits with a failure. `daemon status` shows whether the agent is installed and running, and `daemon uninstall` removes the agent and the installed copy but keeps the certificate, so a later install keeps its permissions.

macOS needs a one-time Full Disk Access grant for the installed `tephrad` before it can read folders such as `~/Documents`. Until it is granted, a read the system refuses is recorded as `permission_denied` in the daemon's `access.json`, and `daemon install` and `daemon status` print the one line that fixes it: open System Settings > Privacy & Security > Full Disk Access, add `~/Library/Application Support/tephra/bin/tephrad`, then run `tephractl daemon install` again. These commands need no token and no running daemon. Off macOS, start `tephrad` by hand.

## Not built yet

- **Rename detection.** `link.apply_refactor` fixes links when you ask it to, and `source.rename` rewrites `@old:` links itself; nothing else notices a rename on its own, and renaming a block ID never renames a file or rewrites links in other files.
- **Links to a code symbol by name**, for example `#parse_config` in a Python file (code is linked by block ID only).
- **OCR** for scanned documents: a PDF with no text layer has no readable text.
- **Clients** for Obsidian, VSCode and Chrome.
- A published benchmark.
