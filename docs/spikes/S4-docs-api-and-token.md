# S4: Docs API range-targeted edit, paragraph marker, 7-day token

Run date: 2026-12-07 (live, Dan signed in). Tools: python3 3.9.6 with urllib, git 2.50.1
(Apple Git-155). Raw numbers: `numbers/live.txt` (`s4.*`). Google Cloud project
`tephra-517015`, OAuth client In production, token issued 2026-12-07 16:03:59 UTC.
Scratch Doc: https://docs.google.com/document/d/1fZ1EnLkmGwcnO-gVwrBmlele8FtT1bB05Cy7Z0YeUGE/edit

## Question

Can Tephra change one paragraph of a native Google Doc through
`documents.batchUpdate` on an index range alone, guarded by
`writeControl.requiredRevisionId`, without disturbing the formatting around it?
Does a stale revision id write nothing? Does a ` ^abc` marker at a paragraph end
inherit a link or bold? Is global `replaceAllText` usable? Does a refresh token
minted for an In-production client still work after 168 hours?

## Method

`spikes/s4/run.py run` (rerun command; Dan runs it after signing in with
`spikes/s4/mint-token.py`). It creates a scratch Doc (`documents.create`) with a
heading, bold, italic, a link, a bold linked phrase, a list, a table and
code-styled text, reads it with `documents.get`, finds one paragraph by its
`startIndex` and `endIndex`, then sends:

    documents:batchUpdate  [deleteContentRange, insertText] on that range only,
                           writeControl.requiredRevisionId = revision read before
    documents:batchUpdate  insertText at index 1 with the OLD revision id (must write nothing)
    documents:batchUpdate  insertText " ^abc" at the end of two paragraphs that end in
                           bold linked text, once plain and once with updateTextStyle
                           clearing bold and link
    documents:batchUpdate  replaceAllText (recorded on the scratch Doc only)

and compares a snapshot of every paragraph's runs and styles before and after.
`python3 spikes/s4/run.py recheck` after at least 168 hours uses the stored
token again. The token is read only from the Keychain item
`tephra-spike-google` (`security ... -w`) and never printed or written to a file.
`python3 spikes/s4/run.py selftest` checks the snapshot, locate and compare
functions offline.

## Measurements

Range edit, one paragraph (located range 58-111), `deleteContentRange` plus
`insertText` with `requiredRevisionId`: HTTP 200, text as expected,
`formatting_diffs_outside_edited_paragraph` = 0 (heading, bold, italic, link, bold
link, list, table and code all unchanged). The inserted text takes no bold and no
link: it is a plain run (`bold` false, `link` none).

Stale `requiredRevisionId`: HTTP 400 `INVALID_ARGUMENT`, nothing written. Tephra
treats that response as "changed since read": write nothing, needs_attention (E19).

Marker ` ^abc` after bold linked text: a plain `insertText` inherits BOLD, not the
link (`marker_plain_insert.marker_inherits_bold=yes`, `marker_inherits_link=no`).
An `insertText` plus `updateTextStyle` with `textStyle: {}` and `fields: "bold,link"`
over the marker range in the same `batchUpdate` leaves the marker plain: the
marker run is ` ^abc` with bold false and link none, verified by reading the
Doc's runs directly.

Measurement bug: the numbers line `marker_with_explicit_clear.marker_inherits_bold=yes`
is wrong. It is a bug in `spikes/s4/run.py` (`run_styles_for` also matched the
earlier marker run, which is bold). It is left as recorded; the line above is the
real result.

`replaceAllText`: HTTP 200 and it changed 2 occurrences, so it is global. Never
use it (F6).

Requests sent in the run: 7 `batchUpdate`, 7 `documents.get`, 1 `documents.create`.

168-hour token recheck: pending (token issued 2026-12-07 16:03:59 UTC, due after
2026-12-14 16:04 UTC, `python3 spikes/s4/run.py recheck`). It is about how long
Dan stays signed in, not about what PR-16 writes, so Dan accepted going ahead
without it.

## Verdict

Verdict: go-with-conditions

Dan accepted this on 2026-12-07 ("happy with your recommendation lets proceed").
Range edits keep every style outside the edited paragraph and a stale revision
writes nothing, so PR-16 may build. The conditions: every marker write sends the
style clear (`updateTextStyle`, `fields: "bold,link"`) in the same `batchUpdate`
as the insert; every write carries `requiredRevisionId`; no `replaceAllText`
anywhere; a 400 on a stale revision is "changed since read".

## What changes in the plan

PR-16 (Docs link fixes and paragraph block IDs) is no longer gated and builds with
the conditions above. The measured replacement of a whole paragraph gave a plain
inserted run (no bold, no link). PR-16 inserts the new link text next to the old
text, inside the same run, and then deletes the old range, so the new characters
should keep the old text's style; that exact order was not measured live, so Dan
checks it on a real Doc at Review (the formatting limit to accept). Markers get
the explicit style clear. The 168-hour recheck stays on the to-do list and does
not gate code.
