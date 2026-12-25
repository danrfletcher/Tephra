//! Human-readable rendering of JSON-RPC results (G8): every function
//! here takes the already-decoded `result`/`error` [`Value`]
//! PR-6's server returned and turns it into the text a terminal
//! user reads, or (the `--json` path, handled by `commands.rs`
//! simply skipping these functions) the raw structured value
//! untouched. No RPC call, no business logic, and no on-disk
//! mutation happens anywhere in this module — it only formats data
//! this crate's `transport` module already received.

use serde_json::Value;

use crate::transport::RpcCallError;

/// How many outgoing edges `render_resolve_result` prints by
/// default before truncating (edge case: a response with over
/// 10,000 edges must be truncated with a "use --json" notice). Kept
/// well under that threshold so the common case stays readable in a
/// terminal, while the truncation path itself is exercised by any
/// response exceeding it — including the >10,000 case the spec names
/// explicitly.
const MAX_EDGES_DISPLAYED: usize = 100;

fn str_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or("")
}

fn bool_field(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_bool).unwrap_or(false)
}

// ---- unit.list ------------------------------------------------------

/// `ls`'s output (G1). The offline banner, when the response says
/// `offline: true`, comes first; then one row per entry:
///
/// ```text
/// KIND             SIZE MODIFIED         NAME
/// ```
///
/// (no header is printed; the columns are `kind` padded to 10, `size`
/// right-aligned to 10, local `YYYY-MM-DD HH:MM`, then the name).
/// Recursive output indents each name by two spaces per level below
/// the listed folder. A `prose` entry's `title`, when the response has
/// one, follows the name as `  # <title>`; entries without one print
/// nothing there. An unknown size or mtime prints `-`. An empty list
/// prints `(empty)`.
///
/// Names and titles come from the filesystem and from file contents, so
/// control characters in them (an ESC would let a file name drive the
/// terminal) are shown as `?`.
pub fn render_unit_list(result: &Value) -> String {
    render_unit_list_with(result, &local_time)
}

/// [`render_unit_list`] with the time formatter supplied, so tests don't
/// depend on the machine's time zone.
pub fn render_unit_list_with(result: &Value, format_time: &dyn Fn(i64) -> String) -> String {
    let mut out = String::new();
    if bool_field(result, "offline") {
        out.push_str(&format!(
            "source {} is offline (cached listing)\n",
            printable(str_field(result, "source"))
        ));
    }
    let entries = result
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if entries.is_empty() {
        out.push_str("(empty)\n");
        return out;
    }

    let base_depth = path_depth(str_field(result, "folder"));
    let recursive = bool_field(result, "recursive");
    // A remote source's entries carry `state` and `cache_bytes`; a local
    // listing has neither and keeps its layout byte for byte.
    let remote = entries.iter().any(|e| e.get("state").is_some());
    for entry in entries {
        let kind = str_field(entry, "kind");
        let size = entry
            .get("size")
            .and_then(Value::as_i64)
            .map_or_else(|| "-".to_string(), |n| n.to_string());
        let modified = entry
            .get("mtime")
            .and_then(Value::as_i64)
            .map_or_else(|| "-".to_string(), format_time);
        let depth = if recursive {
            path_depth(str_field(entry, "rel_path")).saturating_sub(base_depth + 1)
        } else {
            0
        };
        let name = printable(str_field(entry, "name"));
        let title = match entry.get("title").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => format!("  # {}", printable(t)),
            _ => String::new(),
        };
        if remote {
            let state = entry.get("state").and_then(Value::as_str).unwrap_or("-");
            let cached = entry
                .get("cache_bytes")
                .and_then(Value::as_u64)
                .map_or_else(|| "-".to_string(), |n| n.to_string());
            let reason = match entry.get("reason").and_then(Value::as_str) {
                Some(r) => format!("  [{}]", printable(r)),
                None => String::new(),
            };
            out.push_str(&format!(
                "{kind:<10} {size:>10} {state:<8} {cached:>10} {modified:<16} {indent}{name}{title}{reason}\n",
                state = printable(state),
                indent = "  ".repeat(depth),
            ));
            continue;
        }
        out.push_str(&format!(
            "{kind:<10} {size:>10} {modified:<16} {indent}{name}{title}\n",
            indent = "  ".repeat(depth),
        ));
    }
    out
}

// ---- unit.search ----------------------------------------------------

/// `search`'s output (G8): one row per result, in the daemon's rank order,
///
/// ```text
/// <id>  <kind>  <title>
/// ```
///
/// with `  (offline)` after the title when the result's source is offline.
/// No results prints the plain line `no matches`. Titles and ids come from
/// file names and file contents, so control characters in them are shown
/// as `?`, as in [`render_unit_list`].
pub fn render_search_results(result: &Value) -> String {
    let hits = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if hits.is_empty() {
        return "no matches\n".to_string();
    }
    let mut out = String::new();
    for hit in hits {
        out.push_str(&format!(
            "{}  {}  {}{}\n",
            printable(str_field(hit, "id")),
            printable(str_field(hit, "kind")),
            printable(str_field(hit, "title")),
            if bool_field(hit, "offline") {
                "  (offline)"
            } else {
                ""
            },
        ));
    }
    out
}

/// The longest paragraph text [`render_in_file_results`] shows, in
/// characters; a longer one is cut with `...`. `--json` is never cut.
const MAX_SHOWN_TEXT_CHARS: usize = 120;

/// `search --in`'s output (G9): one row per result, in the daemon's
/// order, as `<what>  <where>  <text>`:
///
/// ```text
/// heading h2  line 9  Second café
/// symbol enum  line 73  ConflictReason  ^abc
/// paragraph  line 7  A paragraph about alpha.  ^dup
/// document paragraph  page 2 #3  Some text
/// ```
///
/// `<where>` is `line N`, or `page N`, `slide N` or `paragraph N` for a
/// document, with `#<index>` for a paragraph's place on its page or
/// slide. A `^id` the block already has follows the text; a row has no
/// trailing spaces (a paragraph with no text is just its place). Runs of
/// whitespace (a paragraph over several lines) become one space, and
/// control characters are shown as `?`, as in [`render_search_results`].
/// A leading note says when the file's source is offline or when the
/// paragraph text could not be read. No results prints `no matches`.
pub fn render_in_file_results(result: &Value) -> String {
    let mut out = String::new();
    if bool_field(result, "offline") {
        out.push_str(&format!(
            "{} is offline (cached results)\n",
            printable(str_field(result, "unit"))
        ));
    }
    if bool_field(result, "text_unavailable") {
        out.push_str("paragraph text could not be read; only an empty query lists paragraphs\n");
    }
    let hits = result
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if hits.is_empty() {
        out.push_str("no matches\n");
        return out;
    }
    for hit in hits {
        let kind = str_field(hit, "kind");
        let what = match kind {
            "heading" => match hit.get("level").and_then(Value::as_i64) {
                Some(level) => format!("heading h{level}"),
                None => "heading".to_string(),
            },
            "symbol" => match str_field(hit, "symbol_kind") {
                "" => "symbol".to_string(),
                symbol_kind => format!("symbol {}", printable(symbol_kind)),
            },
            other => printable(other),
        };
        let place = ["line", "page", "slide", "paragraph"]
            .into_iter()
            .find_map(|key| {
                hit.get(key)
                    .and_then(Value::as_i64)
                    .map(|n| format!("{key} {n}"))
            })
            .unwrap_or_else(|| "-".to_string());
        // The index within a page or slide; a docx paragraph's equals
        // its number, so it is left out there.
        let place = match (
            hit.get("index").and_then(Value::as_i64),
            hit.get("paragraph"),
        ) {
            (Some(index), None) => format!("{place} #{index}"),
            _ => place,
        };
        let text = hit
            .get("text")
            .or_else(|| hit.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let id = match hit.get("block_id").and_then(Value::as_str) {
            Some(id) => format!("  ^{}", printable(id)),
            None => String::new(),
        };
        let row = format!("{what}  {place}  {}{id}", shown_text(text));
        out.push_str(row.trim_end());
        out.push('\n');
    }
    out
}

/// `search "^^q"`'s output (G10): one row per result, in the daemon's
/// rank order. A hit with a line is `<id>:<line>  <what>  <text>`, a
/// location a terminal or editor can jump to; a document hit has no line,
/// so it is `<id>  <what>  <where>  <text>`:
///
/// ```text
/// @repo:src/lib.rs:73  symbol  enum ConflictReason
/// @repo:notes/a.md:7  paragraph  ...text around the match...  ^abc
/// @repo:deck.pptx  document paragraph  slide 2 #1  Some text
/// @old:b.md:3  comment  a note  (offline)
/// ```
///
/// `<where>` is `page N`, `slide N #i` or `paragraph N`, as in
/// [`render_in_file_results`]. A `^id` the block
/// already has follows the text, then `  (offline)` for a source that is
/// offline. A row has no trailing spaces. No results prints `no
/// matches`. Ids and text come from file names and contents, so control
/// characters are shown as `?`, and a long text is cut as in
/// [`render_in_file_results`]. A part with nothing in it (a heading with
/// no text) is left out, so a row has no double gaps.
pub fn render_all_blocks_results(result: &Value) -> String {
    let hits = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if hits.is_empty() {
        return "no matches\n".to_string();
    }
    let mut out = String::new();
    for hit in hits {
        let mut unit = printable(str_field(hit, "unit"));
        let place = match hit.get("line").and_then(Value::as_i64) {
            Some(line) => {
                unit = format!("{unit}:{line}");
                String::new()
            }
            None => {
                let place = ["page", "slide", "paragraph"]
                    .into_iter()
                    .find_map(|key| {
                        hit.get(key)
                            .and_then(Value::as_i64)
                            .map(|n| format!("{key} {n}"))
                    })
                    .unwrap_or_else(|| "-".to_string());
                match (
                    hit.get("index").and_then(Value::as_i64),
                    hit.get("paragraph"),
                ) {
                    (Some(index), None) => format!("{place} #{index}"),
                    _ => place,
                }
            }
        };
        // A part with nothing in it (a heading with no text) leaves no
        // gap: the parts are joined by two spaces.
        let mut parts = vec![
            unit,
            printable(str_field(hit, "kind")),
            place,
            shown_text(str_field(hit, "snippet")),
        ];
        if let Some(id) = hit.get("block_id").and_then(Value::as_str) {
            parts.push(format!("^{}", printable(id)));
        }
        if bool_field(hit, "offline") {
            parts.push("(offline)".to_string());
        }
        parts.retain(|part| !part.is_empty());
        out.push_str(&parts.join("  "));
        out.push('\n');
    }
    out
}

/// `text` on one line: whitespace runs are one space, control
/// characters are `?`, and a long text is cut at
/// [`MAX_SHOWN_TEXT_CHARS`] characters.
fn shown_text(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let one_line = printable(&one_line);
    if one_line.chars().count() > MAX_SHOWN_TEXT_CHARS {
        let cut: String = one_line.chars().take(MAX_SHOWN_TEXT_CHARS).collect();
        format!("{}...", cut.trim_end())
    } else {
        one_line
    }
}

/// Number of components in a source-relative path (`""` is 0).
fn path_depth(rel: &str) -> usize {
    rel.split('/').filter(|s| !s.is_empty()).count()
}

/// `text` with every control character replaced by `?`.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_bidi_format(c) {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// Unicode direction controls (embeddings, overrides, isolates, marks): a
/// file name holding one can make the line around it read in a different
/// order than it is (a hostile name in a remote repo), so they are shown as
/// `?` like control characters.
fn is_bidi_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// A Unix timestamp as local `YYYY-MM-DD HH:MM`. Falls back to the UTC
/// reading if the C library can't convert it.
pub fn local_time(secs: i64) -> String {
    let t = secs as libc::time_t;
    // SAFETY: `tm` is plain data that `localtime_r` fully initializes
    // when it returns non-null; both pointers are valid for the call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return format!("{secs}");
        }
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year as i64 + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

// ---- source.* -------------------------------------------------------

/// `Registered source "<name>" at <path>`: the first words of every local
/// `source add` answer (no newline).
pub fn registered_line(name: &str, path: &str) -> String {
    format!("Registered source \"{name}\" at {path}")
}

/// `source add --no-wait` (and a piped stdout), PR-4 G2: the source is
/// registered, the daemon indexes it in the background, and the command
/// returns at once.
pub fn render_source_added_no_wait(name: &str, path: &str) -> String {
    format!(
        "{} — indexing in background (run tephractl source list)\n",
        registered_line(name, path)
    )
}

/// The line that ends a watched `source add` once the index is done.
/// `total` is the number of files the bar counted (0 when the source was
/// done before the first look, or had none).
pub fn render_source_indexed(name: &str, total: u64) -> String {
    match total {
        0 => format!("Indexed source \"{name}\"\n"),
        1 => format!("Indexed source \"{name}\": 1 file\n"),
        n => format!("Indexed source \"{name}\": {n} files\n"),
    }
}

/// [`printable`] for text the daemon or the user gave, shown in a progress
/// or notice line (control characters and bidi marks never reach the
/// terminal).
pub fn printable_text(text: &str) -> String {
    printable(text)
}

/// `source add` success (G8): names the registered source and path,
/// plus the scan stats the daemon returned.
pub fn render_source_added(name: &str, path: &str, stats: &Value) -> String {
    let mut out = format!("{}\n", registered_line(name, path));
    out.push_str(&format!(
        "  files seen: {}, files ignored: {}, units written: {}, links written: {}\n",
        stats.get("files_seen").and_then(Value::as_u64).unwrap_or(0),
        stats
            .get("files_ignored")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        stats
            .get("units_written")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        stats
            .get("links_written")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    ));
    out
}

/// `source promote` success (G11): the new source, where it came from,
/// and what it took. A line is added only when some linking file is
/// still waiting for a retry or a person.
pub fn render_source_promoted(result: &Value) -> String {
    let name = str_field(result, "name");
    let root = str_field(result, "root");
    let parent = str_field(result, "parent");
    let folder = str_field(result, "folder");
    let count = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut out =
        format!("Promoted {root} to the source \"{name}\" (it was \"{folder}\" in \"{parent}\")\n");
    out.push_str(&format!(
        "  files moved: {}, files with links rewritten: {}\n",
        count("units_moved"),
        count("files_changed"),
    ));
    let deferred = count("deferred");
    if deferred > 0 {
        out.push_str(&format!(
            "  {deferred} file(s) still need a link fix; see `tephractl fixes`\n"
        ));
    }
    out
}

/// `source promote @<parent>:<folder>` success (PR-9): the new source, what
/// it was, what moved, and one line for each link that was not rewritten
/// (`skipped`: a read-only repo, a view-only file or an offline source). Those
/// links stay pending and a later retry writes them.
pub fn render_source_promoted_remote(result: &Value) -> String {
    let name = str_field(result, "name");
    let parent = str_field(result, "parent");
    let folder = str_field(result, "folder");
    let kind = str_field(result, "kind");
    let count = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut out =
        format!("Promoted \"{folder}\" of \"{parent}\" to the {kind} source \"{name}\"\n");
    out.push_str(&format!(
        "  files moved: {}, files with links rewritten: {}\n",
        count("units_moved"),
        count("files_changed"),
    ));
    let skipped = result
        .get("skipped")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !skipped.is_empty() {
        out.push_str(&format!(
            "  {} link file(s) not rewritten; they stay pending and are written when they can be:\n",
            skipped.len()
        ));
        for s in &skipped {
            out.push_str(&format!(
                "    @{}:{} - {}\n",
                str_field(s, "source"),
                str_field(s, "path"),
                str_field(s, "reason"),
            ));
        }
    }
    let waiting = count("deferred") - skipped.len() as i64;
    if waiting > 0 {
        out.push_str(&format!(
            "  {waiting} file(s) still need a link fix; see `tephractl fixes`\n"
        ));
    }
    out
}

/// `source unpromote` success (G12, PR-11): the source folded back, where it
/// went and what it took. A promoted repo or Drive folder adds the three
/// fields of its reply: the path of the clone that was kept (`kept_clone_path`,
/// only when there was one), each notice (`notices`: the parent's branch won)
/// and one line for each link file not rewritten (`skipped`, as in a
/// promote). A line for waiting link fixes is added only when some linking
/// file is still waiting for a retry or a person and is not one of those.
/// A local source's reply has none of the three and renders as before.
pub fn render_source_unpromoted(result: &Value) -> String {
    let name = str_field(result, "name");
    let parent = str_field(result, "parent");
    let folder = str_field(result, "folder");
    let count = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut out = format!(
        "Unpromoted the source \"{name}\" (its files are \"{folder}\" in \"{parent}\" again)\n"
    );
    out.push_str(&format!(
        "  files moved: {}, files with links rewritten: {}\n",
        count("units_moved"),
        count("files_changed"),
    ));
    if let Some(path) = result.get("kept_clone_path").and_then(Value::as_str) {
        out.push_str(&format!(
            "  clone kept at {path} (moved as it was; Tephra no longer manages it)\n"
        ));
    }
    if let Some(notices) = result.get("notices").and_then(Value::as_array) {
        for notice in notices.iter().filter_map(Value::as_str) {
            out.push_str(&format!("  note: {notice}\n"));
        }
    }
    let skipped = result
        .get("skipped")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !skipped.is_empty() {
        out.push_str(&format!(
            "  {} link file(s) not rewritten; they stay pending and are written when they can be:\n",
            skipped.len()
        ));
        for s in &skipped {
            out.push_str(&format!(
                "    @{}:{} - {}\n",
                str_field(s, "source"),
                str_field(s, "path"),
                str_field(s, "reason"),
            ));
        }
    }
    let waiting = count("deferred") - skipped.len() as i64;
    if waiting > 0 {
        out.push_str(&format!(
            "  {waiting} file(s) still need a link fix; see `tephractl fixes`\n"
        ));
    }
    out
}

/// `source rename` success (G13): what was renamed and what it took. The
/// same name twice says nothing was done. A line is added only when some
/// linking file is still waiting for a retry or a person.
pub fn render_source_renamed(result: &Value) -> String {
    let name = str_field(result, "name");
    let new_name = str_field(result, "new_name");
    if name == new_name {
        return format!("The source \"{name}\" already has that name; nothing changed\n");
    }
    let count = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut out = format!("Renamed the source \"{name}\" to \"{new_name}\"\n");
    out.push_str(&format!(
        "  files with links rewritten: {}\n",
        count("files_changed")
    ));
    let deferred = count("deferred");
    if deferred > 0 {
        out.push_str(&format!(
            "  {deferred} file(s) still need a link fix; see `tephractl fixes`\n"
        ));
    }
    out
}

pub fn render_source_removed(name: &str) -> String {
    format!("Removed source \"{name}\"\n")
}

/// The counts of a refused `source remove`, from the `data` of the
/// daemon's `unsent_work` error: `(label, count)` for every kind that
/// holds something, in the order `source list` shows them.
fn unsent_counts(data: &Value) -> Vec<(&'static str, u64)> {
    [
        ("not_pushed", "not pushed"),
        ("pending_upload", "pending upload"),
        ("needs_attention", "needs attention"),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        let n = data.get(key).and_then(Value::as_u64).unwrap_or(0);
        (n > 0).then_some((label, n))
    })
    .collect()
}

/// What `source remove` prints (to stderr) when the daemon refuses
/// because the source holds work the remote does not have.
pub fn render_source_remove_refused(name: &str, data: &Value) -> String {
    let mut out = format!(
        "tephractl: \"{name}\" holds work that has not reached the remote; nothing was removed\n"
    );
    for (label, n) in unsent_counts(data) {
        out.push_str(&format!("  {n} {label}\n"));
    }
    out.push_str(
        "Run it again with --force to discard your local edits and the cache. \
         The remote is never touched.\n",
    );
    out
}

/// `--json` of the same refusal: one object on stdout, exit 1.
pub fn render_source_remove_refused_json(name: &str, data: &Value) -> String {
    let count = |key: &str| data.get(key).and_then(Value::as_u64).unwrap_or(0);
    let value = serde_json::json!({
        "removed": false,
        "name": name,
        "reason": "unsent_work",
        "not_pushed": count("not_pushed"),
        "pending_upload": count("pending_upload"),
        "needs_attention": count("needs_attention"),
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
    )
}

pub fn render_source_not_found(name: &str) -> String {
    format!("source \"{name}\" not found\n")
}

/// Whether a `source.unregister`/`rescan` error message names a
/// missing source — `tephrad::registry::RegistryError::NotFound`'s
/// `Display` text is `no source named "<name>"`, matched here so the
/// CLI can tell "not found" apart from every other registry error
/// without this crate owning (or re-implementing) the registry's own
/// error type. T1: the real daemon's `source.unregister` is
/// idempotent and never actually sends this, so `commands::source_remove`
/// checks client-side via `source.list` before calling unregister at
/// all; this function (and the `RpcCallError::Rpc` arm that calls it)
/// remains only as a defensive fallback for a server that does error.
pub fn error_means_not_found(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("no source named") || lower.contains("not found")
}

/// `source list` / `status`'s shared table renderer. Rows are
/// `SourceRowWire`-shaped JSON (`name`, `path`, `status`,
/// `last_scanned_at`). `status` is `active`, `stale`, `offline` or
/// `permission_denied` (macOS Full Disk Access not granted, E13). A local
/// row that is still being scanned is `active` on the wire with
/// `index_done`/`index_total`, and shows `indexing done/total` here.
/// Zero rows renders the "no sources registered"
/// line the spec requires instead of an empty table.
pub fn render_source_table(rows: &[Value]) -> String {
    render_source_table_with(rows, &local_time)
}

/// The `behind` line of a clone that is `behind` commits behind its branch,
/// `fixes` of them link fixes Tephra made (E26: Dan's next push is refused
/// until `git pull --rebase`, and the line says so whenever a fix is among
/// the commits, so it is never a bare `behind`):
///
/// - none of them Tephra's: `<name>: behind by N`
/// - all of them: `<name>: behind by N (Tephra fix)`
/// - some: `<name>: behind by N (F Tephra fix)`
pub fn behind_line(name: &str, behind: u64, fixes: u64) -> String {
    let note = match fixes {
        0 => String::new(),
        f if f >= behind => " (Tephra fix)".to_string(),
        f => format!(" ({f} Tephra fix)"),
    };
    format!("{name}: behind by {behind}{note}\n")
}

/// [`render_source_table`] with the time formatter supplied (a GitHub
/// source's last sync), so tests don't depend on the machine's time zone.
///
/// A list of local sources only is the table above, byte for byte (a local
/// source still being scanned shows `indexing done/total`: see
/// [`local_status`]). A source
/// with a `kind` (GitHub) shows `indexing done/total` as its status, its
/// `github:owner/repo` as the path and one detail line under it (a whole
/// account or whole Drive source, which carries a `scope`, shows
/// `github (all repos)` as the path and its count, cache and last sync on
/// the detail line, with no branch and no `.git`). A GitHub row with
/// `skipped_repos` says `N skipped (local copy)` after the repo count of a
/// whole account, and starts the detail line of a suspended source (any
/// other) with `skipped (local copy)`; its status is shown as sent. Then (when
/// the source has a git clone) `<name>: N changes not pushed` and
/// `<name>: behind by N` (`behind by N (Tephra fix)` when every one of the
/// N commits is a link fix Tephra made, `behind by N (F Tephra fix)` when F
/// of them are: see [`behind_line`]), each only when it is not 0, then (a Drive source's
/// unsent work) `<name>: N pending upload` and one
/// `<name>: <path>: needs attention: <reason>` line per held file, then the
/// status note.
pub fn render_source_table_with(rows: &[Value], format_time: &dyn Fn(i64) -> String) -> String {
    if rows.is_empty() {
        return "no sources registered\n".to_string();
    }
    if rows.iter().any(|row| row.get("kind").is_some()) {
        return render_source_table_remote(rows, format_time);
    }

    // `permission_denied` (E13) is longer than the other statuses;
    // widen the column for it instead of breaking the alignment.
    let status_width = rows
        .iter()
        .map(|row| local_status(row).chars().count())
        .fold(9, usize::max);
    let mut out = format!("{:<20} {:<status_width$} PATH\n", "NAME", "STATUS");
    for row in rows {
        let name = str_field(row, "name");
        let path = str_field(row, "path");
        let status = local_status(row);
        let offline_marker = if status == "offline" {
            " (offline)"
        } else {
            ""
        };
        out.push_str(&format!(
            "{name:<20} {status:<status_width$} {path}{offline_marker}\n"
        ));
    }
    out
}

/// A local row's status column. The wire `status` of a local source stays
/// `active` while its initial scan runs, with `index_done`/`index_total`
/// beside it (PR-3 G6): that is shown as `indexing done/total`, as a remote
/// row's `indexing` is. A row that is not being scanned (no `index_total`),
/// or whose status is anything but `active`, shows its status as it is.
fn local_status(row: &Value) -> String {
    let status = str_field(row, "status");
    if status == "active" {
        if let Some(total) = row.get("index_total").and_then(Value::as_u64) {
            let done = row.get("index_done").and_then(Value::as_u64).unwrap_or(0);
            return format!("indexing {done}/{total}");
        }
    }
    status.to_string()
}

fn remote_status(row: &Value) -> String {
    let status = str_field(row, "status");
    if status == "indexing" {
        let done = row.get("index_done").and_then(Value::as_u64).unwrap_or(0);
        let total = row.get("index_total").and_then(Value::as_u64).unwrap_or(0);
        return format!("indexing {done}/{total}");
    }
    printable(status)
}

fn render_source_table_remote(rows: &[Value], format_time: &dyn Fn(i64) -> String) -> String {
    let status_width = rows
        .iter()
        .map(|row| {
            if row.get("kind").is_some() {
                remote_status(row).chars().count()
            } else {
                local_status(row).chars().count()
            }
        })
        .fold(9, usize::max);
    let mut out = format!("{:<20} {:<status_width$} PATH\n", "NAME", "STATUS");
    for row in rows {
        let name = printable(str_field(row, "name"));
        let path = printable(str_field(row, "path"));
        if row.get("kind").is_none() {
            let status = local_status(row);
            let marker = if status == "offline" {
                " (offline)"
            } else {
                ""
            };
            out.push_str(&format!(
                "{name:<20} {status:<status_width$} {path}{marker}\n"
            ));
            continue;
        }
        let status = remote_status(row);
        // A whole-account source row (it carries `scope`) shows its scope
        // where a single source shows `<kind>:<target>`, and has no branch
        // and no clone to describe.
        let scope = row.get("scope").and_then(Value::as_str);
        let path = match scope {
            Some(scope) => format!(
                "{} ({})",
                printable(str_field(row, "kind")),
                printable(scope)
            ),
            None => path,
        };
        out.push_str(&format!("{name:<20} {status:<status_width$} {path}\n"));
        let drive = str_field(row, "kind") == "drive";
        let branch = row
            .get("branch")
            .and_then(Value::as_str)
            .map_or_else(|| "-".to_string(), printable);
        let cache = if bool_field(row, "cache") {
            "on"
        } else {
            "off"
        };
        let bytes = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(0);
        let synced = row
            .get("last_scanned_at")
            .and_then(Value::as_i64)
            .map_or_else(|| "never".to_string(), format_time);
        let skipped = skipped_repos(row).len();
        // A one-repo or repo-folder source has skipped repos only when it
        // is suspended for its own.
        let suspended = if scope.is_none() && skipped > 0 {
            "skipped (local copy), "
        } else {
            ""
        };
        if scope.is_some() {
            // A whole source has its count (repos or folders), and no branch
            // and no `.git`: it has no clone.
            let (count, noun) = if drive {
                (bytes("folder_count"), "folder")
            } else {
                (bytes("repo_count"), "repo")
            };
            let plural = if count == 1 { "" } else { "s" };
            let skipped = match skipped {
                0 => String::new(),
                n => format!(", {n} skipped (local copy)"),
            };
            out.push_str(&format!(
                "{:<20} {count} {noun}{plural}{skipped}, cache {cache}, cached {} bytes, last sync {synced}\n",
                "",
                bytes("cache_bytes"),
            ));
        } else if drive {
            // A Drive folder has no branch and no clone.
            out.push_str(&format!(
                "{:<20} cache {cache}, cached {} bytes, last sync {synced}\n",
                "",
                bytes("cache_bytes"),
            ));
        } else if let Some(git) = row.get("git_bytes").and_then(Value::as_u64) {
            out.push_str(&format!(
                "{:<20} {suspended}branch {branch}, cache {cache}, cached {} bytes, .git {git} bytes, last sync {synced}\n",
                "",
                bytes("cache_bytes"),
            ));
        } else {
            // A folder of a repo has no clone slot: the daemon sends no
            // `git_bytes`, so no `.git` figure is shown.
            out.push_str(&format!(
                "{:<20} {suspended}branch {branch}, cache {cache}, cached {} bytes, last sync {synced}\n",
                "",
                bytes("cache_bytes"),
            ));
        }
        // The clone's own work (G13, G15): nothing is printed for 0.
        let changes = row.get("not_pushed").and_then(Value::as_u64).unwrap_or(0);
        if changes > 0 {
            let noun = if changes == 1 { "change" } else { "changes" };
            out.push_str(&format!("{name}: {changes} {noun} not pushed\n"));
        }
        let behind = row.get("behind").and_then(Value::as_u64).unwrap_or(0);
        if behind > 0 {
            let fixes = row.get("fix_behind").and_then(Value::as_u64).unwrap_or(0);
            out.push_str(&behind_line(&name, behind, fixes));
        }
        // A Drive source's unsent work (PR-11, G14): nothing is printed for 0.
        let pending = row
            .get("pending_upload")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if pending > 0 {
            out.push_str(&format!("{name}: {pending} pending upload\n"));
        }
        let held = row
            .get("needs_attention")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let listed = row.get("attention").and_then(Value::as_array);
        for item in listed.into_iter().flatten() {
            out.push_str(&format!(
                "{name}: {}: needs attention: {}\n",
                printable(str_field(item, "path")),
                printable(str_field(item, "reason"))
            ));
        }
        let shown = listed.map_or(0, |l| l.len() as u64);
        if held > shown {
            out.push_str(&format!(
                "{name}: and {} more need attention\n",
                held - shown
            ));
        }
        if let Some(reason) = row.get("status_reason").and_then(Value::as_str) {
            out.push_str(&format!("{:<20} note: {}\n", "", printable(reason)));
        }
    }
    out
}

/// What a whole-account or whole-Drive add did with the single sources it
/// covers (PR-12): one line for each source it took in as a promoted child,
/// and one for each that stayed standalone, with why.
fn render_adoption(result: &Value) -> String {
    let mut out = String::new();
    if let Some(adopted) = result.get("adopted").and_then(Value::as_array) {
        if !adopted.is_empty() {
            out.push_str(&format!(
                "  {} existing {} adopted as promoted {} (nothing moved, no link rewritten):\n",
                adopted.len(),
                if adopted.len() == 1 {
                    "source"
                } else {
                    "sources"
                },
                if adopted.len() == 1 {
                    "child"
                } else {
                    "children"
                },
            ));
            for one in adopted {
                let branch = one
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(|b| format!(" @ {}", printable(b)))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "    {}: {}{}\n",
                    printable(str_field(one, "source")),
                    printable(str_field(one, "folder")),
                    branch
                ));
            }
        }
    }
    if let Some(left) = result.get("not_adopted").and_then(Value::as_array) {
        for one in left {
            out.push_str(&format!(
                "  left standalone: {} ({}: {})\n",
                printable(str_field(one, "source")),
                printable(str_field(one, "reason")),
                printable(str_field(one, "message"))
            ));
        }
    }
    out
}

/// `source add github` success: what was listed, at which commit, and that
/// the text index carries on in the background. An add of a repo a whole
/// source already covers is the promote of it, and says so.
pub fn render_github_source_added(result: &Value) -> String {
    if let Some(promoted) = result.get("promoted").filter(|p| p.is_object()) {
        return render_source_promoted_remote(promoted);
    }
    if let Some(line) = render_github_source_skipped(result) {
        return line;
    }
    let name = printable(str_field(result, "name"));
    let repo = printable(str_field(result, "repo"));
    let branch = printable(str_field(result, "branch"));
    let commit: String = str_field(result, "commit").chars().take(7).collect();
    let files = result.get("files").and_then(Value::as_u64).unwrap_or(0);
    let total = result
        .get("index_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let at = if commit.is_empty() {
        "no commits yet".to_string()
    } else {
        format!("commit {commit}")
    };
    // A whole-account source is on no one branch or commit: it names how
    // many repos it listed, and which ones it had to skip.
    let mut out = match result.get("repos").and_then(Value::as_u64) {
        Some(repos) => format!(
            "Registered GitHub source \"{name}\": {repos} {}\n",
            if repos == 1 { "repo" } else { "repos" }
        ),
        None => format!("Registered GitHub source \"{name}\": {repo} @ {branch} ({at})\n"),
    };
    out.push_str(&format!(
        "  {files} files listed, all remote, 0 bytes cached; nothing is written to disk\n"
    ));
    if let Some(skipped) = result.get("skipped").and_then(Value::as_array) {
        if !skipped.is_empty() {
            out.push_str(&format!(
                "  {} {} skipped (needs_attention):\n",
                skipped.len(),
                if skipped.len() == 1 { "repo" } else { "repos" }
            ));
            for one in skipped {
                out.push_str(&format!(
                    "    {}: {}\n",
                    printable(str_field(one, "repo")),
                    printable(str_field(one, "reason"))
                ));
            }
        }
    }
    out.push_str(&render_adoption(result));
    if total == 0 {
        out.push_str("  no text files to index\n");
    } else {
        out.push_str(&format!(
            "  indexing {total} text files in the background: see `tephractl source list`\n"
        ));
    }
    out
}

/// `source add github` of one repo that has a local clone: the source is
/// registered and left empty, so the one line says where the copy is.
/// `None` for every other answer (a whole-account one has `repos`).
pub fn render_github_source_skipped(result: &Value) -> Option<String> {
    if result.get("repos").is_some() {
        return None;
    }
    let primary = result.get("skipped_repos")?.as_array()?.first()?;
    Some(format!(
        "Added \"{}\": skipped, local copy at {}\n",
        printable(str_field(result, "name")),
        printable(str_field(primary, "path")),
    ))
}

/// `source add drive` success: the folder, what was listed, and that the
/// text index carries on in the background.
pub fn render_drive_source_added(result: &Value) -> String {
    if let Some(promoted) = result.get("promoted").filter(|p| p.is_object()) {
        return render_source_promoted_remote(promoted);
    }
    let name = printable(str_field(result, "name"));
    let folder = printable(str_field(result, "folder_name"));
    let files = result.get("files").and_then(Value::as_u64).unwrap_or(0);
    let total = result
        .get("index_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut out = format!("Registered Google Drive source \"{name}\": {folder}\n");
    out.push_str(&format!(
        "  {files} files listed, all remote, 0 bytes cached; nothing is written to disk\n"
    ));
    out.push_str(&render_adoption(result));
    if total == 0 {
        out.push_str("  no text files to index\n");
    } else {
        out.push_str(&format!(
            "  indexing {total} text files in the background: see `tephractl source list`\n"
        ));
    }
    out
}

/// The `skipped_repos` of a `source.list` row (left out when empty).
fn skipped_repos(row: &Value) -> &[Value] {
    row.get("skipped_repos")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// `status` (G8): bound address (known client-side — this crate
/// always dials the address it was told to, so there is nothing to
/// ask the daemon for here) plus per-source scan state from
/// `source.list`. Daemon uptime is deliberately *not* fabricated:
/// PR-6's RPC surface exposes no verb that reports it (see this
/// crate's top-level doc comment / the coder's summary for this PR),
/// so that line says so plainly instead of inventing a number.
/// After the whole table comes one line for each skipped repo of each
/// source, `<source>: <owner/repo> skipped: local copy at <path>`, with
/// ` (offline)` when the copy cannot be read, in row order and then
/// `skipped_repos` order.
pub fn render_status(addr: &str, rows: &[Value]) -> String {
    let mut out = format!("Daemon address: {addr}\n");
    out.push_str("Daemon uptime: unavailable (tephrad does not expose an uptime RPC method)\n");
    out.push_str(&render_source_table(rows));
    for row in rows {
        let name = printable(str_field(row, "name"));
        for skipped in skipped_repos(row) {
            let offline = if bool_field(skipped, "offline") {
                " (offline)"
            } else {
                ""
            };
            out.push_str(&format!(
                "{name}: {} skipped: local copy at {}{offline}\n",
                printable(str_field(skipped, "repo")),
                printable(str_field(skipped, "path")),
            ));
        }
    }
    out
}

// ---- block.ensure_id ------------------------------------------------

/// `block-id`'s output: the link, alone on one line, so a script can
/// take the whole of stdout. Nothing else is printed, whether the ID was
/// just written or was already there (`--json` says which).
pub fn render_block_id(result: &Value) -> String {
    format!("{}\n", result["link"].as_str().unwrap_or_default())
}

// ---- unit.resolve_link ------------------------------------------------

fn render_edge(edge: &Value) -> String {
    let kind = str_field(edge, "kind");
    let to_raw = str_field(edge, "to_raw");
    let offline = bool_field(edge, "offline");
    let target = match edge.get("to") {
        Some(Value::Object(map)) => map
            .get("resolved")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "dangling".to_string()),
        Some(Value::String(s)) if s == "dangling" => "dangling".to_string(),
        _ => "dangling".to_string(),
    };
    let offline_marker = if offline { " (offline)" } else { "" };
    format!("  [{kind}] {to_raw} -> {target}{offline_marker}\n")
}

/// `link resolve`'s success rendering (GP5): visibly distinguishes
/// the source the lookup was resolved *from* (`requested_default_source`,
/// when given) from the source the link actually resolved *to*
/// (`unit.source`), so cross-source federation is legible rather than
/// just another field in an undifferentiated dump.
pub fn render_resolve_result(result: &Value, requested_default_source: Option<&str>) -> String {
    let unit = result.get("unit").cloned().unwrap_or(Value::Null);
    let edges = result
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let target_source = str_field(&unit, "source");
    let resolving_from = requested_default_source
        .map(str::to_string)
        .unwrap_or_else(|| "(none — the link was already fully-qualified)".to_string());

    let mut out = String::new();
    out.push_str(&format!("Resolving from source: {resolving_from}\n"));
    out.push_str(&format!("Target source:         {target_source}\n"));
    out.push_str(&format!("Resolved unit: {}\n", str_field(&unit, "id")));
    out.push_str(&format!("  path: {}\n", str_field(&unit, "rel_path")));

    if let Some(frontmatter) = unit.get("frontmatter_json").and_then(Value::as_str) {
        out.push_str(&format!("  frontmatter: {frontmatter}\n"));
    }

    let tags: Vec<String> = unit
        .get("tags")
        .and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    out.push_str(&format!(
        "  tags: {}\n",
        if tags.is_empty() {
            "(none)".to_string()
        } else {
            tags.join(", ")
        }
    ));

    out.push_str(&format!(
        "  offline: {}\n",
        if bool_field(&unit, "offline") {
            "yes"
        } else {
            "no"
        }
    ));

    // A block link (G13): the block it points at. A link to a file, a
    // heading or a symbol name has `block: null` and prints nothing.
    if let Some(block) = result.get("block").filter(|b| b.is_object()) {
        let moved = if bool_field(block, "moved") {
            " (moved: found in another file of the source)"
        } else {
            ""
        };
        out.push_str(&format!(
            "Block: ^{} at line {}{moved}\n",
            printable(str_field(block, "id")),
            block.get("line").and_then(Value::as_i64).unwrap_or(0),
        ));
    }

    out.push_str(&format!("Outgoing edges ({}):\n", edges.len()));
    let shown = edges.iter().take(MAX_EDGES_DISPLAYED);
    for edge in shown {
        out.push_str(&render_edge(edge));
    }
    if edges.len() > MAX_EDGES_DISPLAYED {
        out.push_str(&format!(
            "  ... and {} more, use --json for full output\n",
            edges.len() - MAX_EDGES_DISPLAYED
        ));
    }
    out
}

/// Renders a failed `link resolve` call. An ambiguous target (E4)
/// renders the daemon's tied-candidate list as a numbered, readable
/// list rather than the raw error blob; every other failure mode
/// (unresolved, unknown source, missing/empty target, auth, transport)
/// prints its own already-human-readable message.
pub fn render_resolve_error(err: &RpcCallError) -> String {
    if let RpcCallError::Rpc {
        data: Some(data),
        message,
        ..
    } = err
    {
        if let Some(inner) = data.get("data") {
            if data.get("error").and_then(Value::as_str) == Some("ambiguous") {
                let source = str_field(inner, "source");
                let target = str_field(inner, "target");
                let candidates: Vec<&str> = inner
                    .get("candidates")
                    .and_then(Value::as_array)
                    .map(|v| v.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let mut out =
                    format!("\"{target}\" is ambiguous in source \"{source}\"; candidates:\n");
                for (i, candidate) in candidates.iter().enumerate() {
                    out.push_str(&format!("  {}. {candidate}\n", i + 1));
                }
                // A block ID found in more than one place (E7/E8) also
                // lists every occurrence, one unit:line each.
                let lines = inner
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if !lines.is_empty() {
                    out.push_str("found at:\n");
                    for place in lines {
                        out.push_str(&format!(
                            "  {}:{}\n",
                            printable(str_field(place, "unit")),
                            place.get("line").and_then(Value::as_i64).unwrap_or(0)
                        ));
                    }
                }
                return out;
            }
        }
        return format!("{message}\n");
    }
    format!("{err}\n")
}

// ---- graph.get_backlinks ----------------------------------------------

/// `backlinks`' output (G16): one row per link occurrence, in the
/// daemon's order: `from:line  [kind] to_raw`, with `(offline)` after
/// a link of an offline source. A link with no line (one in a document)
/// shows the unit alone. An empty list prints `no backlinks`.
///
/// Unit ids and link text come from file names and file contents, so
/// control characters in them are shown as `?`.
pub fn render_backlinks(result: &Value) -> String {
    let edges = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if edges.is_empty() {
        return "no backlinks\n".to_string();
    }
    let mut out = String::new();
    for edge in edges {
        let mut place = printable(str_field(edge, "from"));
        if let Some(line) = edge.get("line").and_then(Value::as_i64) {
            place = format!("{place}:{line}");
        }
        let mut row = format!(
            "{place}  [{}] {}",
            printable(str_field(edge, "kind")),
            printable(str_field(edge, "to_raw"))
        );
        if bool_field(edge, "offline") {
            row.push_str("  (offline)");
        }
        out.push_str(&row);
        out.push('\n');
    }
    out
}

// ---- fix.list ---------------------------------------------------------

/// `fixes`' output (G18): one line per entry, in the daemon's order
/// (newest first): `time kind old -> new (n files) status`, where `time`
/// is local `YYYY-MM-DD HH:MM`. An `uncertain` entry has no new name:
/// its line is `time kind old (no pair) (n files) status`, followed by
/// ` - message` when the entry carries one (why it has no fix). An entry that
/// touched files of two sources names them as `@source:path`. An empty
/// log prints `no fixes`. A `source_rename` entry already names both
/// sources in full (`@old:` and `@new:`), so it is printed as it is; a
/// `promote` entry's new name and an `unpromote` entry's old name are
/// `@name:` already and are printed as they are too. An entry fixed by a
/// commit on GitHub carries `commit_message`: it is printed under the
/// entry as `    commit message: <exact message>`.
///
/// Paths come from file names, so control characters in them are shown
/// as `?`.
pub fn render_fixes(result: &Value) -> String {
    let entries = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if entries.is_empty() {
        return "no fixes\n".to_string();
    }
    let mut out = String::new();
    for entry in entries {
        let time = entry
            .get("time")
            .and_then(Value::as_i64)
            .map(local_time)
            .unwrap_or_default();
        let sources: Vec<&str> = entry
            .get("sources")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        // A name that is already an `@source:` form is printed as it is:
        // both names of a source rename, the new name of a promote
        // (`@name:`) and the old name of an unpromote (`@name:`). Adding
        // the source again would print `@name:@name:`.
        let kind = str_field(entry, "kind");
        let old_whole = matches!(kind, "source_rename" | "unpromote");
        let new_whole = matches!(kind, "source_rename" | "promote");
        let name = |field: &str, whole: bool, source: Option<&&str>| {
            entry
                .get(field)
                .and_then(Value::as_str)
                .map(|path| match source {
                    Some(source) if sources.len() > 1 && !whole => {
                        printable(&format!("@{source}:{path}"))
                    }
                    _ => printable(path),
                })
        };
        let old = name("old", old_whole, sources.first()).unwrap_or_else(|| "?".to_string());
        let pair = match name("new", new_whole, sources.last()) {
            Some(new) => format!("{old} -> {new}"),
            None => format!("{old} (no pair)"),
        };
        let files = entry
            .get("files_changed")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let why = match entry.get("message").and_then(Value::as_str) {
            Some(message) if !message.is_empty() => format!(" - {}", printable(message)),
            _ => String::new(),
        };
        out.push_str(&format!(
            "{time} {} {pair} ({files} {}) {}{why}\n",
            printable(str_field(entry, "kind")),
            if files == 1 { "file" } else { "files" },
            printable(str_field(entry, "status")),
        ));
        // A fix made on GitHub: the exact message of the commit, on its own
        // line under the entry.
        if let Some(message) = entry.get("commit_message").and_then(Value::as_str) {
            out.push_str(&format!("    commit message: {}\n", printable(message)));
        }
    }
    out
}

// ---- link.preview_refactor / link.apply_refactor ----------------------

/// `link refactor` preview rendering: a diff-style list of every
/// file and line that would be rewritten, followed (R10 review
/// finding) by any referring file the preview could not read or
/// stat at all — named explicitly rather than just missing from the
/// list above with no indication anything was left out. The exact
/// response shape here (`changes: [{file, line, before, after}]`,
/// `skipped: [{file, error}]`) is a judgement call pinned by this
/// PR's tests/fixtures, since PR-8 (which owns the real on-disk
/// refactor algorithm) had not yet frozen a wire contract for these
/// two methods at the time this PR was written — only the *request*
/// shape (`{source, old_path, new_path}`) was settled (ticket
/// round-3 delta, impl °). Falls back to a pretty JSON dump if the
/// response doesn't have the expected shape, so an eventual contract
/// mismatch degrades to "ugly but visible", never to silently
/// showing nothing.
pub fn render_refactor_preview(result: &Value) -> String {
    let changes = match result.get("changes").and_then(Value::as_array) {
        Some(c) => c,
        None => return format!("{}\n", pretty(result)),
    };

    let mut out = if changes.is_empty() {
        "no incoming links would be affected\n".to_string()
    } else {
        let mut out = format!("{} affected link(s):\n", changes.len());
        for change in changes {
            let file = str_field(change, "file");
            let line = change.get("line").and_then(Value::as_u64).unwrap_or(0);
            let before = str_field(change, "before");
            let after = str_field(change, "after");
            out.push_str(&format!("  {file}:{line}  - {before}\n"));
            out.push_str(&format!("  {file}:{line}  + {after}\n"));
        }
        out
    };

    if let Some(skipped) = result.get("skipped").and_then(Value::as_array) {
        if !skipped.is_empty() {
            out.push_str(&format!(
                "{} file(s) skipped (could not be read or checked):\n",
                skipped.len()
            ));
            for s in skipped {
                let file = str_field(s, "file");
                let error = str_field(s, "error");
                out.push_str(&format!("  {file}: {error}\n"));
            }
        }
    }

    out
}

/// `link refactor --apply`'s result rendering: prints the daemon's
/// success/abort result. See [`render_refactor_preview`]'s doc
/// comment on the response-shape judgement call this also relies on.
pub fn render_refactor_apply(result: &Value) -> String {
    match result.get("status").and_then(Value::as_str) {
        Some("applied") => {
            let files_changed = result
                .get("files_changed")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("Refactor applied: {files_changed} file(s) changed\n")
        }
        Some("aborted") => {
            let reason = str_field(result, "reason");
            format!("Refactor aborted: {reason}\n")
        }
        // R5 review finding: this PR introduced "partial" (some files
        // rewritten, a later one failed) and owns the end-to-end CLI
        // wiring for it, so it must be rendered explicitly — falling
        // through to the raw-JSON-dump fallback arm below would print
        // an unreadable blob instead of naming exactly which files
        // succeeded and which failed.
        Some("partial") => {
            let files_changed = result
                .get("files_changed")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut out = format!(
                "Refactor partially applied: {files_changed} file(s) changed before a failure\n"
            );
            let succeeded = result
                .get("succeeded")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !succeeded.is_empty() {
                out.push_str("  succeeded:\n");
                for file in &succeeded {
                    out.push_str(&format!("    {}\n", file.as_str().unwrap_or("")));
                }
            }
            let failed = result
                .get("failed")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !failed.is_empty() {
                out.push_str("  failed:\n");
                for failure in &failed {
                    let file = str_field(failure, "file");
                    let error = str_field(failure, "error");
                    out.push_str(&format!("    {file}: {error}\n"));
                }
            }
            out
        }
        _ => format!("{}\n", pretty(result)),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// `fetch`: the path of the fetched file on a line of its own, nothing else.
pub fn render_fetched(result: &Value) -> String {
    format!("{}\n", result["path"].as_str().unwrap_or_default())
}

/// The size line of a pin, before anything is downloaded: how many files,
/// how many bytes (exact, and in 1000-based units), the cache limit, and
/// what is skipped because it is never downloaded.
pub fn render_pin_size(result: &Value) -> String {
    let n = |key: &str| result.get(key).and_then(Value::as_u64).unwrap_or(0);
    let files = n("files");
    let total = n("total_bytes");
    let mut out = format!(
        "{} {}: {files} {}, {total} bytes ({})",
        if result.get("kind").and_then(Value::as_str) == Some("folder") {
            "folder"
        } else {
            "file"
        },
        printable(str_field(result, "unit")),
        if files == 1 { "file" } else { "files" },
        human_bytes(total),
    );
    let cap = n("cap_bytes");
    if cap > 0 {
        out.push_str(&format!("; cache limit {cap} bytes ({})", human_bytes(cap)));
    }
    if let Some(skipped) = result.get("skipped").and_then(Value::as_object) {
        let parts: Vec<String> = skipped
            .iter()
            .filter_map(|(kind, count)| Some(format!("{} {}", count.as_u64()?, printable(kind))))
            .collect();
        if !parts.is_empty() {
            out.push_str(&format!(
                "\nskipped, not fetchable (not counted): {}",
                parts.join(", ")
            ));
        }
    }
    out
}

/// `pin`: what was stored and how much will come down, or that it already
/// was. The files download in the background, so this says where to look.
pub fn render_pinned(result: &Value) -> String {
    let unit = printable(str_field(result, "unit"));
    let size = render_pin_size(result);
    let mut out = if str_field(result, "status") == "already_pinned" {
        format!("{unit} is already pinned; nothing changed\n{size}\n")
    } else {
        format!(
            "pinned {unit}\n{size}\nthe files download in the background; `tephractl ls` shows \
             them as downloading, then pinned\n"
        )
    };
    if let Some(warning) = result.get("warning").and_then(Value::as_str) {
        out.push_str(&format!("warning: {}\n", printable(warning)));
    }
    out
}

/// `unpin`: that the pin is gone and the files stay cached, or that there
/// was nothing to remove (and which folder pin still keeps the file).
pub fn render_unpinned(result: &Value) -> String {
    let unit = printable(str_field(result, "unit"));
    if str_field(result, "status") == "unpinned" {
        return format!(
            "unpinned {unit}\nthe files stay cached and may be dropped again when the cache \
             needs room\n"
        );
    }
    match result.get("covered_by").and_then(Value::as_str) {
        Some(folder) => format!(
            "{unit} is not pinned itself; the pin on the folder {} still keeps it; nothing changed\n",
            printable(folder)
        ),
        None => format!("{unit} is not pinned; nothing changed\n"),
    }
}

/// `resolve`: what was done and where the item is now, in plain lines.
pub fn render_resolved(result: &Value) -> String {
    let text = |key: &str| result.get(key).and_then(Value::as_str);
    let unit = text("unit").unwrap_or_default();
    let state = text("state").unwrap_or_default();
    let mut out = String::new();
    if text("keep") == Some("theirs") {
        if let Some(mine) = text("mine_path") {
            out.push_str(&format!("kept your edits of {unit} as {mine}\n"));
        } else {
            out.push_str(&format!("{unit} had no edited copy on disk to keep\n"));
        }
        match (text("path"), text("fetch_failed")) {
            (Some(path), _) => out.push_str(&format!("refreshed from Drive: {path}\n")),
            (None, Some(why)) => out.push_str(&format!(
                "not refreshed yet ({why}); `tephractl fetch {unit}` gets it\n"
            )),
            (None, None) => {}
        }
    } else {
        match state {
            "cached" => out.push_str(&format!(
                "sent your version of {unit} to Drive as a new revision\n"
            )),
            "needs_attention" => out.push_str(&format!(
                "{unit} is held again: {}\n",
                text("reason").unwrap_or("needs attention")
            )),
            _ => out.push_str(&format!(
                "your version of {unit} is queued and goes to Drive as a new revision\n"
            )),
        }
    }
    out
}

/// A size for people: 1000-based, one decimal, the unit the limit is
/// written in (`3.0 MB`). Exact bytes are always printed next to it.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("GB", 1_000_000_000), ("MB", 1_000_000), ("KB", 1_000)];
    for (unit, size) in UNITS {
        let tenths = (bytes as u128 * 10 + size as u128 / 2) / size as u128;
        // A value that rounds to 1.0 of a unit is shown in it, so 999 975
        // bytes read `1.0 MB`, not `1000.0 KB`.
        if tenths >= 10 && (bytes >= 1_000 || unit != "KB") {
            return format!("{}.{} {unit}", tenths / 10, tenths % 10);
        }
    }
    format!("{bytes} bytes")
}

/// `cache status`: what the content cache takes against its limit.
///
/// `over limit` appears only while it is true; the `.git` bytes are on a
/// line of their own because they are not counted and never dropped; a
/// warning follows when pinned files alone are over the limit.
pub fn render_cache_status(result: &Value) -> String {
    let n = |key: &str| result.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cached = n("cache_bytes");
    let limit_bytes = n("limit_bytes");
    let idle = result
        .get("idle_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(600);
    let mut out = format!("cached      {cached} bytes ({})\n", human_bytes(cached));
    out.push_str(&format!(
        "limit       {} ({limit_bytes} bytes)\n",
        printable(str_field(result, "limit"))
    ));
    if bool_field(result, "over_limit") {
        out.push_str(&format!(
            "over limit  by {} bytes: files used in the last {idle} s, pinned files and edits not yet sent are kept; the rest go back to remote once idle\n",
            cached.saturating_sub(limit_bytes)
        ));
    }
    out.push_str(&format!(
        "pinned      {} bytes (never dropped)\n",
        n("pinned_bytes")
    ));
    out.push_str(&format!(
        ".git        {} bytes (not counted toward the limit, never dropped)\n",
        n("git_bytes")
    ));
    if let Some(warning) = result.get("warning").and_then(Value::as_str) {
        out.push_str(&format!("warning: {}\n", printable(warning)));
    }
    let sources = result
        .get("sources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !sources.is_empty() {
        out.push_str(&format!(
            "\n{:<20} {:<5} {:>12} {:>12}\n",
            "SOURCE", "CACHE", "CACHED BYTES", ".GIT BYTES"
        ));
        for row in sources {
            let flag = if bool_field(row, "cache") {
                "on"
            } else {
                "off"
            };
            let bytes = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(0);
            out.push_str(&format!(
                "{:<20} {flag:<5} {:>12} {:>12}\n",
                printable(str_field(row, "name")),
                bytes("cache_bytes"),
                bytes("git_bytes"),
            ));
        }
    }
    out
}

/// `cache set-limit` success: the change, what the pass did, and the
/// status after it.
pub fn render_cache_limit_set(result: &Value) -> String {
    let dropped = result.get("dropped").and_then(Value::as_u64).unwrap_or(0);
    let freed = result
        .get("freed_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut out = format!(
        "Cache limit set to {} (was {}); saved to config.toml.\n",
        printable(str_field(result, "limit")),
        printable(str_field(result, "previous")),
    );
    if dropped == 0 {
        out.push_str("No files dropped.\n");
    } else {
        out.push_str(&format!(
            "Dropped {dropped} file(s), {freed} bytes, back to remote.\n"
        ));
    }
    out.push('\n');
    out.push_str(&render_cache_status(result));
    out
}

/// `cache on|off`: the flag after the call.
pub fn render_cache_flag(result: &Value) -> String {
    let name = printable(str_field(result, "name"));
    let on = bool_field(result, "cache");
    let was = bool_field(result, "was");
    if on == was {
        return format!(
            "Cache for \"{name}\" is already {}.\n",
            if on { "on" } else { "off" }
        );
    }
    if on {
        format!("Cache for \"{name}\" is on: fetched files stay until the limit needs the room.\n")
    } else {
        format!(
            "Cache for \"{name}\" is off: a fetched file is dropped about 10 minutes after its last use. Pinned files stay.\n"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_account_add_names_its_repos_and_each_one_it_skipped_with_its_reason() {
        let reply = json!({
            "name": "gh", "kind": "github", "repo": "@account", "branch": "", "commit": "",
            "files": 204, "status": "indexing", "index_done": 0, "index_total": 0,
            "repos": 205,
            "skipped": [
                {"repo": "org/a", "status": "needs_attention", "reason": "GitHub answered 403"},
                {"repo": "org/b\u{1b}[31m", "status": "needs_attention", "reason": "GitHub answered 404"}
            ]
        });
        let shown = render_github_source_added(&reply);
        assert_eq!(
            shown,
            "Registered GitHub source \"gh\": 205 repos\n  \
             204 files listed, all remote, 0 bytes cached; nothing is written to disk\n  \
             2 repos skipped (needs_attention):\n    \
             org/a: GitHub answered 403\n    \
             org/b?[31m: GitHub answered 404\n  \
             no text files to index\n"
        );
        // One repo's reply has no `repos` and is unchanged.
        let one = render_github_source_added(&json!({
            "name": "g", "repo": "o/r", "branch": "main", "commit": "abcdef0123",
            "files": 1, "index_total": 1
        }));
        assert!(one.starts_with("Registered GitHub source \"g\": o/r @ main (commit abcdef0)\n"));
    }

    #[test]
    fn the_behind_line_names_a_tephra_fix_whenever_one_is_among_the_commits() {
        assert_eq!(behind_line("g", 2, 0), "g: behind by 2\n");
        assert_eq!(behind_line("g", 1, 1), "g: behind by 1 (Tephra fix)\n");
        assert_eq!(behind_line("g", 3, 3), "g: behind by 3 (Tephra fix)\n");
        // Dan's rename and the fix: the push is refused because of the fix, so
        // the line says so (E26), never a bare `behind by 2`.
        assert_eq!(behind_line("g", 2, 1), "g: behind by 2 (1 Tephra fix)\n");
        assert_eq!(behind_line("g", 5, 2), "g: behind by 5 (2 Tephra fix)\n");
    }

    #[test]
    fn source_list_prints_the_tephra_fix_note_for_every_row_with_a_fix_behind() {
        let row = |name: &str, behind: u64, fix_behind: u64| {
            json!({
                "name": name, "path": "github:o/r", "status": "active", "kind": "github",
                "branch": "main", "behind": behind, "fix_behind": fix_behind,
                "last_scanned_at": 1,
            })
        };
        let rows = vec![
            row("all", 1, 1),
            row("some", 2, 1),
            row("none", 2, 0),
            row("clean", 0, 0),
        ];
        let text = render_source_table_with(&rows, &|_| "t".to_string());
        assert!(text.contains("all: behind by 1 (Tephra fix)\n"), "{text}");
        assert!(
            text.contains("some: behind by 2 (1 Tephra fix)\n"),
            "{text}"
        );
        assert!(text.contains("none: behind by 2\n"), "{text}");
        assert!(!text.contains("clean: behind"), "{text}");
    }

    #[test]
    fn source_table_renders_rows_with_offline_marker() {
        let rows = vec![
            json!({"name": "notes", "path": "/vault/notes", "status": "active", "last_scanned_at": 1}),
            json!({"name": "old", "path": "/vault/old", "status": "offline", "last_scanned_at": null}),
        ];
        let rendered = render_source_table(&rows);
        assert!(rendered.contains("notes"));
        assert!(rendered.contains("active"));
        assert!(rendered.contains("old"));
        assert!(rendered.contains("(offline)"));
    }

    #[test]
    fn source_table_shows_permission_denied_and_keeps_the_columns_aligned() {
        let rows = vec![
            json!({"name": "notes", "path": "/Users/dan/Documents/Notes", "status": "permission_denied", "last_scanned_at": 1}),
            json!({"name": "work", "path": "/vault/work", "status": "active", "last_scanned_at": 1}),
        ];
        let rendered = render_source_table(&rows);
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(lines[0].starts_with("NAME                 STATUS            PATH"));
        assert!(lines[1].contains("permission_denied /Users/dan/Documents/Notes"));
        assert!(!lines[1].contains("(offline)"), "never reported as offline");
        let path_col = |l: &str| l.find('/').unwrap();
        assert_eq!(path_col(lines[1]), path_col(lines[2]));
    }

    #[test]
    fn source_table_empty_prints_no_sources_registered() {
        assert_eq!(render_source_table(&[]), "no sources registered\n");
    }

    #[test]
    fn error_means_not_found_matches_registry_not_found_text() {
        assert!(error_means_not_found("no source named \"old\""));
        assert!(!error_means_not_found("duplicate source"));
    }

    #[test]
    fn resolve_result_distinguishes_resolving_and_target_source() {
        let result = json!({
            "unit": {
                "id": "@atlas-repo:README.md",
                "source": "atlas-repo",
                "rel_path": "README.md",
                "frontmatter_json": null,
                "tags": [],
                "blocks": [],
                "offline": false
            },
            "edges": []
        });
        let rendered = render_resolve_result(&result, Some("notes"));
        let resolving_line = rendered
            .lines()
            .find(|l| l.contains("Resolving from"))
            .unwrap();
        let target_line = rendered
            .lines()
            .find(|l| l.contains("Target source"))
            .unwrap();
        assert!(resolving_line.contains("notes"));
        assert!(target_line.contains("atlas-repo"));
        assert!(!resolving_line.contains("atlas-repo"));
    }

    #[test]
    fn resolve_result_truncates_large_edge_lists() {
        let edges: Vec<Value> = (0..10_050)
            .map(|i| {
                json!({
                    "from": "@vault:a.md",
                    "to": {"resolved": format!("@vault:{i}.md")},
                    "to_raw": format!("[[{i}]]"),
                    "kind": "wikilink",
                    "offline": false
                })
            })
            .collect();
        let result = json!({
            "unit": {
                "id": "@vault:a.md", "source": "vault", "rel_path": "a.md",
                "frontmatter_json": null, "tags": [], "blocks": [], "offline": false
            },
            "edges": edges
        });
        let rendered = render_resolve_result(&result, None);
        assert!(rendered.contains("use --json for full output"));
        assert!(rendered.contains("9950 more"));
    }

    #[test]
    fn ambiguous_resolve_error_renders_numbered_candidates() {
        let err = RpcCallError::Rpc {
            code: -32010,
            message: "ambiguous".to_string(),
            data: Some(json!({
                "error": "ambiguous",
                "data": {
                    "source": "vault",
                    "target": "guide",
                    "candidates": ["@vault:lib/guide.md", "@vault:api/guide.md"]
                }
            })),
        };
        let rendered = render_resolve_error(&err);
        assert!(rendered.contains("1. @vault:lib/guide.md"));
        assert!(rendered.contains("2. @vault:api/guide.md"));
        assert!(
            !rendered.contains("{\"error\""),
            "must not dump the raw error blob"
        );
    }

    #[test]
    fn unresolved_resolve_error_prints_plain_message() {
        let err = RpcCallError::Rpc {
            code: -32010,
            message: "no unit in source \"vault\" matches \"missing\"".to_string(),
            data: Some(
                json!({"error": "unresolved", "data": {"source": "vault", "target": "missing"}}),
            ),
        };
        let rendered = render_resolve_error(&err);
        assert!(rendered.contains("no unit in source \"vault\" matches \"missing\""));
    }

    #[test]
    fn refactor_preview_renders_diff_style_changes() {
        let result = json!({
            "changes": [
                {"file": "@notes:Journal.md", "line": 12, "before": "[[OldDoc]]", "after": "[[NewDoc]]"}
            ]
        });
        let rendered = render_refactor_preview(&result);
        assert!(rendered.contains("@notes:Journal.md:12"));
        assert!(rendered.contains("- [[OldDoc]]"));
        assert!(rendered.contains("+ [[NewDoc]]"));
    }

    /// R10 review finding: a file the daemon couldn't read or stat
    /// must be named, with its error, in the rendered human-readable
    /// preview — never silently missing with no trace at all.
    #[test]
    fn refactor_preview_renders_skipped_files() {
        let result = json!({
            "changes": [
                {"file": "@notes:Journal.md", "line": 1, "before": "[[OldDoc]]", "after": "[[NewDoc]]"}
            ],
            "skipped": [
                {"file": "@notes:Secret.md", "error": "Permission denied (os error 13)"}
            ]
        });
        let rendered = render_refactor_preview(&result);
        assert!(rendered.contains("1 file(s) skipped"));
        assert!(rendered.contains("@notes:Secret.md: Permission denied (os error 13)"));
    }

    /// An empty `skipped` list must add nothing to the rendered
    /// output — the common case stays exactly as before.
    #[test]
    fn refactor_preview_with_empty_skipped_list_renders_nothing_extra() {
        let result = json!({"changes": [], "skipped": []});
        assert_eq!(
            render_refactor_preview(&result),
            "no incoming links would be affected\n"
        );
    }

    #[test]
    fn refactor_apply_renders_success() {
        let result = json!({"status": "applied", "files_changed": 3});
        assert_eq!(
            render_refactor_apply(&result),
            "Refactor applied: 3 file(s) changed\n"
        );
    }

    #[test]
    fn refactor_apply_renders_abort_reason() {
        let result = json!({"status": "aborted", "reason": "file modified since preview"});
        assert_eq!(
            render_refactor_apply(&result),
            "Refactor aborted: file modified since preview\n"
        );
    }

    fn fixed_time(secs: i64) -> String {
        format!("T{secs}")
    }

    #[test]
    fn fixes_prints_the_exact_commit_message_under_an_entry_made_on_github() {
        let message = "Tephra: update links after rename docs/setup.md \u{2192} docs/install.md";
        let rendered = render_fixes(&json!([
            {"id": 2, "time": 1_700_000_000, "kind": "rename", "sources": ["github-atlas"],
             "old": "docs/setup.md", "new": "docs/install.md", "files_changed": 1,
             "status": "applied", "commit_message": message},
            {"id": 1, "time": 1_700_000_000, "kind": "rename", "sources": ["notes"],
             "old": "a.md", "new": "b.md", "files_changed": 1, "status": "applied"},
        ]));
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 3, "{rendered}");
        assert!(
            lines[0].ends_with("rename docs/setup.md -> docs/install.md (1 file) applied"),
            "{rendered}"
        );
        assert_eq!(lines[1], format!("    commit message: {message}"));
        assert!(!lines[2].contains("commit message"), "a local fix has none");
    }

    #[test]
    fn fixes_shows_a_hostile_commit_message_without_control_characters() {
        let rendered = render_fixes(&json!([
            {"id": 1, "time": 0, "kind": "rename", "sources": ["g"], "old": "a", "new": "b",
             "files_changed": 1, "status": "applied", "commit_message": "x\ny\u{1b}[2J"},
        ]));
        assert_eq!(rendered.lines().count(), 2, "{rendered}");
        assert!(!rendered.contains('\u{1b}'));
    }

    fn sample_list(offline: bool, recursive: bool) -> Value {
        json!({
            "source": "notes", "folder": "docs", "recursive": recursive,
            "offline": offline, "needs_rescan": false,
            "entries": [
                {"id": "@notes:docs/img", "name": "img", "rel_path": "docs/img",
                 "kind": "folder", "size": 2, "mtime": 100},
                {"id": "@notes:docs/img/logo.png", "name": "logo.png",
                 "rel_path": "docs/img/logo.png", "kind": "binary", "size": 12345, "mtime": 200},
                {"id": "@notes:docs/img/deep", "name": "deep", "rel_path": "docs/img/deep",
                 "kind": "folder", "size": 1, "mtime": 300},
                {"id": "@notes:docs/img/deep/x.rs", "name": "x.rs",
                 "rel_path": "docs/img/deep/x.rs", "kind": "code", "size": 7, "mtime": 400},
                {"id": "@notes:docs/guide.md", "name": "guide.md", "rel_path": "docs/guide.md",
                 "kind": "prose", "size": 99, "mtime": 500, "title": "The Guide"},
            ]
        })
    }

    #[test]
    fn unit_list_columns_are_kind_size_modified_name() {
        let rendered = render_unit_list_with(&sample_list(false, false), &fixed_time);
        let expected = "\
folder              2 T100             img
binary          12345 T200             logo.png
folder              1 T300             deep
code                7 T400             x.rs
prose              99 T500             guide.md  # The Guide
";
        // Non-recursive: no indentation, whatever the paths look like.
        assert_eq!(rendered, expected);
    }

    #[test]
    fn unit_list_recursive_indents_two_spaces_per_level_below_the_listed_folder() {
        let rendered = render_unit_list_with(&sample_list(false, true), &fixed_time);
        let expected = "\
folder              2 T100             img
binary          12345 T200               logo.png
folder              1 T300               deep
code                7 T400                 x.rs
prose              99 T500             guide.md  # The Guide
";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn unit_list_at_the_source_root_indents_by_absolute_depth() {
        let list = json!({
            "source": "s", "folder": "", "recursive": true, "offline": false,
            "entries": [
                {"name": "a", "rel_path": "a", "kind": "folder", "size": 1, "mtime": 1},
                {"name": "b.txt", "rel_path": "a/b.txt", "kind": "text-other", "size": 2, "mtime": 2},
            ]
        });
        let expected = "\
folder              1 T1               a
text-other          2 T2                 b.txt
";
        assert_eq!(render_unit_list_with(&list, &fixed_time), expected);
    }

    #[test]
    fn unit_list_offline_banner_comes_first_and_only_when_offline() {
        let offline = render_unit_list_with(&sample_list(true, false), &fixed_time);
        assert!(
            offline.starts_with("source notes is offline (cached listing)\nfolder "),
            "{offline}"
        );
        let online = render_unit_list_with(&sample_list(false, false), &fixed_time);
        assert!(!online.contains("offline"), "{online}");
    }

    #[test]
    fn unit_list_title_shows_only_on_entries_that_have_one() {
        let rendered = render_unit_list_with(&sample_list(false, false), &fixed_time);
        assert_eq!(rendered.matches('#').count(), 1);
        let blank = json!({"source": "s", "folder": "", "recursive": false, "entries": [
            {"name": "a.md", "rel_path": "a.md", "kind": "prose", "size": 1, "mtime": 1, "title": ""},
            {"name": "b.md", "rel_path": "b.md", "kind": "prose", "size": 1, "mtime": 1},
        ]});
        assert!(!render_unit_list_with(&blank, &fixed_time).contains('#'));
    }

    #[test]
    fn unit_list_empty_folder_prints_empty_and_keeps_the_offline_banner() {
        let empty = json!({"source": "s", "folder": "x", "recursive": false,
                           "offline": false, "entries": []});
        assert_eq!(render_unit_list_with(&empty, &fixed_time), "(empty)\n");
        let offline = json!({"source": "s", "folder": "x", "recursive": false,
                             "offline": true, "entries": []});
        assert_eq!(
            render_unit_list_with(&offline, &fixed_time),
            "source s is offline (cached listing)\n(empty)\n"
        );
    }

    #[test]
    fn unit_list_unknown_size_and_mtime_print_a_dash() {
        let list = json!({"source": "s", "folder": "", "recursive": false, "offline": true,
            "entries": [{"name": "d", "rel_path": "d", "kind": "folder", "size": 1, "mtime": null},
                        {"name": "f", "rel_path": "f", "kind": "text-other", "size": null, "mtime": 5}]});
        let rendered = render_unit_list_with(&list, &fixed_time);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[1], "folder              1 -                d");
        assert_eq!(lines[2], "text-other          - T5               f");
    }

    #[test]
    fn unit_list_control_characters_in_names_never_reach_the_terminal() {
        let list = json!({"source": "s", "folder": "", "recursive": false, "entries": [
            {"name": "evil\u{1b}[2Jname\n", "rel_path": "x", "kind": "prose", "size": 1,
             "mtime": 1, "title": "t\u{7}itle"}]});
        let rendered = render_unit_list_with(&list, &fixed_time);
        assert!(!rendered.contains('\u{1b}') && !rendered.contains('\u{7}'));
        assert!(rendered.contains("evil?[2Jname?  # t?itle"), "{rendered:?}");
        assert_eq!(rendered.matches('\n').count(), 1);
    }

    #[test]
    fn local_time_has_the_documented_shape_and_round_trips() {
        let secs = 1_700_000_040;
        let text = local_time(secs);
        assert_eq!(text.len(), 16, "{text}");
        let b = text.as_bytes();
        assert!(
            b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':',
            "{text}"
        );
        // Turn the local reading back into an instant: it must be the
        // original, to the minute.
        let num = |r: std::ops::Range<usize>| text[r].parse::<i32>().unwrap();
        let back = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = num(0..4) - 1900;
            tm.tm_mon = num(5..7) - 1;
            tm.tm_mday = num(8..10);
            tm.tm_hour = num(11..13);
            tm.tm_min = num(14..16);
            tm.tm_isdst = -1;
            libc::mktime(&mut tm) as i64
        };
        assert_eq!(back, secs - secs % 60);
    }
}
