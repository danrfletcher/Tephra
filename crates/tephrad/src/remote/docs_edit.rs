//! Where in a native Google Doc a link or a block ID goes (atlas-27 PR-16,
//! G16, G17), decided from the Doc's structure alone: the pure half of the
//! two writes `remote::docs_fix` and `remote::block_id` make through the
//! Docs API. No IO, so it is tested against saved `documents.get` JSON.
//!
//! The index holds a Doc as its Markdown export, so a link or a block comes
//! to this module as a line (or a table cell) of the export. The structure
//! is the authority on where it is: the paragraph whose text is that line's
//! text, once the Markdown around it is taken off, and the ONE such
//! paragraph. Anything else is a refusal that writes nothing (E19):
//!
//! - no paragraph, or two or more (two identical paragraphs): no unique
//!   match;
//! - a link whose characters have more than one style, or that has
//!   something that is not text inside it (an image, a footnote mark): the
//!   edit would cross a style boundary;
//! - the end of a paragraph that ends in something that is not text.
//!
//! Text in monospace (code) and in a quote is never touched. Every index is
//! a count of UTF-16 code units of the Doc's body, as the Docs API counts.
//!
//! A link's characters are changed in place: the characters both texts share
//! at the start and the end stay, and the new characters go INSIDE the old
//! ones (after the first old character) before the old ones are deleted, so
//! they take the old text's style, a hyperlink included (S4: text put at the
//! end of linked text takes the bold and not the link, text put inside it
//! takes both). A marker goes at the end of the paragraph with an explicit
//! clear over it of every style the Markdown export wraps text in (bold,
//! italic, strikethrough, a monospace font, a link: S4's condition, plain text
//! there inherits the style before it), so the export ends in ` ^id` and not
//! in a closing mark after it.

use serde_json::Value;
use tephra_remote::docs::DocsRequest;

/// What stands for a thing in a paragraph that is not text.
const OPAQUE: char = '\u{FFFC}';

/// One character of a paragraph.
#[derive(Debug, Clone)]
pub struct Ch {
    pub ch: char,
    /// The index of its first UTF-16 unit.
    pub at: i64,
    /// Into [`DocMap::styles`].
    pub style: usize,
    /// Not text (an image, a footnote mark, ...): one placeholder per index.
    pub opaque: bool,
}

impl Ch {
    fn len16(&self) -> i64 {
        self.ch.len_utf16() as i64
    }
}

/// One paragraph of the body, a table cell or a list.
#[derive(Debug, Clone)]
pub struct Para {
    /// The text, without the paragraph mark.
    pub chars: Vec<Ch>,
    /// The index right after the last character: where the paragraph mark
    /// is.
    pub end: i64,
    /// Indented and not a list item, or with a rule on its left: a quote.
    pub quote: bool,
    pub list: bool,
    pub in_table: bool,
}

impl Para {
    pub fn text(&self) -> String {
        self.chars.iter().map(|c| c.ch).collect()
    }
}

/// A Doc as the locator reads it.
#[derive(Debug, Clone)]
pub struct DocMap {
    pub revision_id: String,
    /// The distinct `textStyle`s, by first use.
    pub styles: Vec<Value>,
    /// In document order.
    pub paras: Vec<Para>,
}

/// Why nothing is written (E19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Zero paragraphs, or two or more, for what the index says.
    NoMatch(String),
    /// A style boundary, code, a quote or something that is not text is in
    /// the way.
    Formatting(String),
}

impl Refusal {
    pub fn reason(&self) -> &str {
        match self {
            Refusal::NoMatch(r) | Refusal::Formatting(r) => r,
        }
    }
}

fn no_match(why: impl Into<String>) -> Refusal {
    Refusal::NoMatch(format!("no unique match: {}", why.into()))
}

fn formatting(why: impl Into<String>) -> Refusal {
    Refusal::Formatting(format!("formatting: {}", why.into()))
}

impl DocMap {
    /// Reads the structure of a `documents.get` answer.
    pub fn parse(revision_id: &str, document: &Value) -> Result<DocMap, String> {
        let content = document
            .pointer("/body/content")
            .ok_or("the Doc has no body")?;
        let mut map = DocMap {
            revision_id: revision_id.to_string(),
            styles: Vec::new(),
            paras: Vec::new(),
        };
        map.walk(content, false)?;
        Ok(map)
    }

    fn walk(&mut self, content: &Value, in_table: bool) -> Result<(), String> {
        let elements = content.as_array().ok_or("the body is not a list")?;
        for el in elements {
            if let Some(p) = el.get("paragraph") {
                self.push_paragraph(p, in_table)?;
            } else if let Some(table) = el.get("table") {
                for row in table["tableRows"].as_array().into_iter().flatten() {
                    for cell in row["tableCells"].as_array().into_iter().flatten() {
                        self.walk(&cell["content"], true)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn style_id(&mut self, style: &Value) -> usize {
        if let Some(at) = self.styles.iter().position(|s| s == style) {
            return at;
        }
        self.styles.push(style.clone());
        self.styles.len() - 1
    }

    fn push_paragraph(&mut self, p: &Value, in_table: bool) -> Result<(), String> {
        let mut chars: Vec<Ch> = Vec::new();
        for e in p["elements"].as_array().into_iter().flatten() {
            let start = e["startIndex"].as_i64().ok_or("an element has no index")?;
            let end = e["endIndex"].as_i64().ok_or("an element has no index")?;
            if let Some(run) = e.get("textRun") {
                let style = run.get("textStyle").cloned().unwrap_or(Value::Null);
                let style = self.style_id(&style);
                let mut at = start;
                for ch in run["content"].as_str().unwrap_or_default().chars() {
                    chars.push(Ch {
                        ch,
                        at,
                        style,
                        opaque: false,
                    });
                    at += ch.len_utf16() as i64;
                }
                if at != end {
                    return Err("a text run's length is not its index range".into());
                }
            } else {
                for at in start..end {
                    chars.push(Ch {
                        ch: OPAQUE,
                        at,
                        style: 0,
                        opaque: true,
                    });
                }
            }
        }
        // The paragraph mark is the last character of the last run.
        let end = match chars.last() {
            Some(c) if c.ch == '\n' && !c.opaque => {
                let at = c.at;
                chars.pop();
                at
            }
            Some(c) => c.at + c.len16(),
            None => p
                .pointer("/elements/0/startIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        };
        let style = &p["paragraphStyle"];
        let list = p.get("bullet").is_some();
        let indent = style
            .pointer("/indentStart/magnitude")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let rule = style
            .pointer("/borderLeft/width/magnitude")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        self.paras.push(Para {
            chars,
            end,
            quote: !list && (indent > 0.0 || rule > 0.0),
            list,
            in_table,
        });
        Ok(())
    }

    /// Whether the text of `style` is in a monospace font: code.
    pub fn is_mono(&self, style: usize) -> bool {
        let family = self.styles[style]
            .pointer("/weightedFontFamily/fontFamily")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        ["courier", "consolas", "mono", "menlo", "monaco", "code"]
            .iter()
            .any(|m| family.contains(m))
    }

    fn all_mono(&self, p: &Para) -> bool {
        !p.chars.is_empty() && p.chars.iter().all(|c| !c.opaque && self.is_mono(c.style))
    }

    /// The paragraphs whose text is `key` once the Markdown is off both.
    /// Code paragraphs and quotes are not candidates for a link.
    fn candidates(&self, key: &str, for_link: bool) -> Vec<&Para> {
        if key.is_empty() {
            return Vec::new();
        }
        self.paras
            .iter()
            .filter(|p| squash(&p.text()) == key)
            .filter(|p| !for_link || (!p.quote && !self.all_mono(p)))
            .collect()
    }
}

// ---------------------------------------------------------------------
// From the Markdown export to a key
// ---------------------------------------------------------------------

/// Takes the Markdown off a text so a line of the export and a paragraph of
/// the Doc can be compared: inline links keep their text, and escapes,
/// emphasis marks, code ticks and white space go. Both sides go through it,
/// so what it drops can never make two different paragraphs equal on one
/// side only.
pub fn squash(s: &str) -> String {
    let mut plain = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            // `[text](target)`: the text is what the Doc shows.
            if let Some(j) = chars[i + 1..]
                .iter()
                .position(|c| *c == ']')
                .map(|j| i + 1 + j)
            {
                if chars.get(j + 1) == Some(&'(') {
                    if let Some(k) = chars[j + 2..]
                        .iter()
                        .position(|c| *c == ')')
                        .map(|k| j + 2 + k)
                    {
                        plain.extend(&chars[i + 1..j]);
                        i = k + 1;
                        continue;
                    }
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    plain
        .chars()
        .filter(|c| {
            !c.is_whitespace() && !matches!(*c, '\\' | '*' | '_' | '`' | '~' | OPAQUE | '\u{200B}')
        })
        .collect()
}

/// A line of the export without what its block adds in front: heading
/// marks, list marks and quote marks.
pub fn strip_marker(line: &str) -> &str {
    let mut s = line.trim_start();
    loop {
        let before = s;
        if let Some(rest) = s.strip_prefix('>') {
            s = rest.trim_start();
        }
        let hashes = s.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes) && s[hashes..].starts_with(' ') {
            s = s[hashes..].trim_start();
        }
        if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| s.strip_prefix(m)) {
            s = rest.trim_start();
        }
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && (s[digits..].starts_with(". ") || s[digits..].starts_with(") ")) {
            s = s[digits + 2..].trim_start();
        }
        if s == before {
            return s;
        }
    }
}

/// The key of the text of line `line` (1-based) of the export: for a table
/// row, of the cell that holds byte `col` of it.
pub fn line_key(export: &str, line: usize, col: usize) -> Option<String> {
    let text = export.split('\n').nth(line.checked_sub(1)?)?;
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.trim_start().starts_with('|') {
        return cell_at(text, col).map(squash);
    }
    Some(squash(strip_marker(text)))
}

/// The key of lines `first..=last` (1-based) of the export: one paragraph
/// that the export breaks over lines.
pub fn block_key(export: &str, first: usize, last: usize) -> Option<String> {
    let mut all = String::new();
    for n in first..=last {
        let text = export.split('\n').nth(n.checked_sub(1)?)?;
        let text = text.strip_suffix('\r').unwrap_or(text);
        if text.trim_start().starts_with('|') {
            return None;
        }
        all.push_str(if n == first { strip_marker(text) } else { text });
        all.push(' ');
    }
    Some(squash(&all))
}

/// The cell of a table row of the export that holds byte `col` of the row.
fn cell_at(row: &str, col: usize) -> Option<&str> {
    let bytes = row.as_bytes();
    let mut start = 0;
    let mut bar_seen = false;
    let mut i = 0;
    while i <= bytes.len() {
        let at_bar = i < bytes.len() && bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\');
        if at_bar || i == bytes.len() {
            if bar_seen && col >= start && col < i {
                return Some(row[start..i].trim());
            }
            start = i + 1;
            bar_seen = true;
        }
        i += 1;
    }
    None
}

/// Whether a line of the export is a footnote's text.
pub fn is_footnote_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("[^") && t.contains("]:")
}

// ---------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------

/// What the index says about one link text: the paragraph's key, the text
/// before and after, and how many times it stands in that paragraph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub key: String,
    pub before: String,
    pub after: String,
    pub expected: usize,
}

/// One change of characters in the Doc, as a range and the text that
/// replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// Index of the first character that changes.
    pub start: i64,
    /// How many UTF-16 units go.
    pub old_len: i64,
    /// How many of them the first old character takes (1, or 2 for an
    /// emoji); 0 when none go.
    pub first: i64,
    /// What comes in their place.
    pub new: String,
}

fn len16(s: &str) -> i64 {
    s.encode_utf16().count() as i64
}

/// The characters `before` and `after` do not share at their ends, as the
/// number of characters they share at the start and at the end.
fn shared(before: &[char], after: &[char]) -> (usize, usize) {
    let max = before.len().min(after.len());
    let p = (0..max).take_while(|i| before[*i] == after[*i]).count();
    let s = (0..max - p)
        .take_while(|i| before[before.len() - 1 - i] == after[after.len() - 1 - i])
        .count();
    (p, s)
}

/// Where `needle` stands in `chars` (as indexes into it), not overlapping.
fn occurrences(chars: &[Ch], needle: &[char]) -> Vec<usize> {
    let mut found = Vec::new();
    if needle.is_empty() {
        return found;
    }
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()]
            .iter()
            .zip(needle)
            .all(|(c, n)| !c.opaque && c.ch == *n)
        {
            found.push(i);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    found
}

/// The edits for `wants`, for the one paragraph each names, ordered from the
/// highest index down. A refusal writes nothing at all.
pub fn plan_edits(map: &DocMap, wants: &[Want]) -> Result<Vec<Edit>, Refusal> {
    let mut edits: Vec<Edit> = Vec::new();
    for want in wants {
        let found = map.candidates(&want.key, true);
        let para = match found.as_slice() {
            [one] => *one,
            [] => return Err(no_match("the Doc has no paragraph with this text")),
            many => {
                return Err(no_match(format!(
                    "the Doc has {} paragraphs with this text",
                    many.len()
                )))
            }
        };
        let before: Vec<char> = want.before.chars().collect();
        let after: Vec<char> = want.after.chars().collect();
        // Link text in code is never touched: it is not one of the links
        // the index counted.
        let sites: Vec<usize> = occurrences(&para.chars, &before)
            .into_iter()
            .filter(|at| {
                !para.chars[*at..*at + before.len()]
                    .iter()
                    .all(|c| map.is_mono(c.style))
            })
            .collect();
        if sites.len() != want.expected {
            return Err(no_match(format!(
                "the paragraph holds the link {} time(s), the index says {}",
                sites.len(),
                want.expected
            )));
        }
        let (p, s) = shared(&before, &after);
        for at in sites {
            let site = &para.chars[at..at + before.len()];
            // One style all through, and nothing but text.
            let first = site[0].style;
            if site.iter().any(|c| c.opaque) {
                return Err(formatting("something that is not text is inside the link"));
            }
            if site
                .iter()
                .any(|c| map.styles[c.style] != map.styles[first])
            {
                return Err(formatting("the link has more than one style"));
            }
            let mut at_index = site[0].at;
            for c in site {
                if c.at != at_index {
                    return Err(formatting("the link is not one run of text"));
                }
                at_index += c.len16();
            }
            let old_mid = &site[p..before.len() - s];
            let new_mid: String = after[p..after.len() - s].iter().collect();
            if old_mid.is_empty() && new_mid.is_empty() {
                continue;
            }
            let start = match old_mid.first() {
                Some(c) => c.at,
                None => site[p].at,
            };
            edits.push(Edit {
                start,
                old_len: old_mid.iter().map(Ch::len16).sum(),
                first: old_mid.first().map_or(0, Ch::len16),
                new: new_mid,
            });
        }
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.start));
    for pair in edits.windows(2) {
        if pair[1].start + pair[1].old_len > pair[0].start {
            return Err(no_match("two changes meet in the same characters"));
        }
    }
    Ok(edits)
}

/// The requests for `edits` (highest index first, as [`plan_edits`] gives
/// them). The new text goes in after the first old character and before the
/// rest of the old text, which is then deleted, so what goes in has the old
/// text's style; every request of an edit is at or above the edit's start,
/// so the edits below it keep their indexes.
pub fn link_requests(edits: &[Edit]) -> Vec<DocsRequest> {
    let mut out = Vec::new();
    for e in edits {
        let new_len = len16(&e.new);
        if e.old_len == 0 {
            out.push(DocsRequest::InsertText {
                index: e.start,
                text: e.new.clone(),
            });
        } else if new_len == 0 {
            out.push(DocsRequest::DeleteContentRange {
                start: e.start,
                end: e.start + e.old_len,
            });
        } else {
            // Insert after the first old character: for a character that
            // takes two units (an emoji) that is two units in.
            let first = e.first;
            out.push(DocsRequest::InsertText {
                index: e.start + first,
                text: e.new.clone(),
            });
            if e.old_len > first {
                out.push(DocsRequest::DeleteContentRange {
                    start: e.start + first + new_len,
                    end: e.start + e.old_len + new_len,
                });
            }
            out.push(DocsRequest::DeleteContentRange {
                start: e.start,
                end: e.start + first,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------
// Block IDs
// ---------------------------------------------------------------------

/// The requests that put `marker` (` ^id`) at the end of the one paragraph
/// that has `key` as its text, as plain text.
pub fn marker_requests(map: &DocMap, key: &str, marker: &str) -> Result<Vec<DocsRequest>, Refusal> {
    let found = map.candidates(key, false);
    let para = match found.as_slice() {
        [one] => *one,
        [] => return Err(no_match("the Doc has no paragraph with this text")),
        many => {
            return Err(no_match(format!(
                "the Doc has {} paragraphs with this text",
                many.len()
            )))
        }
    };
    if para.quote {
        return Err(formatting("the paragraph is a quote"));
    }
    if map.all_mono(para) {
        return Err(formatting("the paragraph is code"));
    }
    if para.chars.last().is_none_or(|c| c.opaque) {
        return Err(formatting("the paragraph does not end in text"));
    }
    let end = para.end;
    Ok(vec![
        DocsRequest::InsertText {
            index: end,
            text: marker.to_string(),
        },
        // S4: text put here inherits the bold of the text before it.
        DocsRequest::ClearTextStyle {
            start: end,
            end: end + len16(marker),
        },
    ])
}
