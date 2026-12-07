//! The fake native Google Doc behind [`super::FakeDrive`]'s Docs routes
//! (atlas-27 PR-16): a small model of a Doc (headings, bullets, quotes,
//! tables, and runs with bold, italic, strikethrough, a hyperlink or a
//! monospace font), the
//! `documents.get` JSON it renders (UTF-16 indexes, runs split where the
//! style changes, the paragraph mark in the last run), the Markdown export
//! it renders, and the three requests of `documents:batchUpdate` Tephra
//! sends, applied the way Docs applies them: in order, each on the Doc the
//! one before left, all or nothing.
//!
//! Inserted text takes the style of the text before it, as Docs does, except
//! that a hyperlink is only taken when the text after it is the same link
//! (S4 measured a marker after linked text taking the bold and not the link).
//! A clear (`updateTextStyle` with an empty `textStyle`) unsets the fields it
//! names: bold, italic, strikethrough, a monospace font (`weightedFontFamily`)
//! and a link.

use serde_json::{json, Map, Value};

/// The style of one character.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunStyle {
    pub bold: bool,
    pub italic: bool,
    /// Struck through: the Markdown export wraps it in `~~`.
    pub strike: bool,
    /// Underlined: a style the Markdown export draws nothing for.
    pub underline: bool,
    /// A monospace font: code.
    pub mono: bool,
    pub link: Option<String>,
}

impl RunStyle {
    pub fn plain() -> Self {
        Self::default()
    }

    pub fn bold() -> Self {
        RunStyle {
            bold: true,
            ..Self::default()
        }
    }

    pub fn italic() -> Self {
        RunStyle {
            italic: true,
            ..Self::default()
        }
    }

    pub fn strike() -> Self {
        RunStyle {
            strike: true,
            ..Self::default()
        }
    }

    pub fn underline() -> Self {
        RunStyle {
            underline: true,
            ..Self::default()
        }
    }

    pub fn mono() -> Self {
        RunStyle {
            mono: true,
            ..Self::default()
        }
    }

    pub fn link(url: &str) -> Self {
        RunStyle {
            link: Some(url.to_string()),
            ..Self::default()
        }
    }

    fn to_json(&self) -> Value {
        let mut m = Map::new();
        if self.bold {
            m.insert("bold".into(), json!(true));
        }
        if self.italic {
            m.insert("italic".into(), json!(true));
        }
        if self.strike {
            m.insert("strikethrough".into(), json!(true));
        }
        if self.underline {
            m.insert("underline".into(), json!(true));
        }
        if self.mono {
            m.insert(
                "weightedFontFamily".into(),
                json!({ "fontFamily": "Courier New", "weight": 400 }),
            );
        }
        if let Some(url) = &self.link {
            m.insert("link".into(), json!({ "url": url }));
        }
        Value::Object(m)
    }
}

/// One paragraph: its text with a style for every character (the paragraph
/// mark is not in it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FakeParagraph {
    /// 0 for normal text, else the heading level.
    pub heading: u8,
    pub bullet: bool,
    /// Indented, not a list item: what the Markdown export shows as a quote.
    pub quote: bool,
    pub chars: Vec<(char, RunStyle)>,
}

impl FakeParagraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// A paragraph of plain text.
    pub fn plain(text: &str) -> Self {
        Self::new().run(text, RunStyle::plain())
    }

    /// Adds a run.
    pub fn run(mut self, text: &str, style: RunStyle) -> Self {
        self.chars.extend(text.chars().map(|c| (c, style.clone())));
        self
    }

    pub fn heading(mut self, level: u8) -> Self {
        self.heading = level;
        self
    }

    pub fn bullet(mut self) -> Self {
        self.bullet = true;
        self
    }

    pub fn quote(mut self) -> Self {
        self.quote = true;
        self
    }

    /// The text, without the paragraph mark.
    pub fn text(&self) -> String {
        self.chars.iter().map(|(c, _)| *c).collect()
    }

    /// Length in UTF-16 code units, without the paragraph mark.
    pub fn len16(&self) -> i64 {
        self.chars.iter().map(|(c, _)| c.len_utf16() as i64).sum()
    }

    /// The runs: adjacent characters of one style.
    pub fn runs(&self) -> Vec<(String, RunStyle)> {
        let mut out: Vec<(String, RunStyle)> = Vec::new();
        for (c, s) in &self.chars {
            match out.last_mut() {
                Some((text, style)) if style == s => text.push(*c),
                _ => out.push((c.to_string(), s.clone())),
            }
        }
        out
    }

    fn paragraph_json(&self, start: i64) -> Value {
        let mut elements: Vec<Value> = Vec::new();
        let mut at = start;
        let mut runs = self.runs();
        // The paragraph mark goes in the last run when that run is plain
        // text, else in a run of its own.
        match runs.last_mut() {
            Some((text, style)) if *style == RunStyle::plain() => text.push('\n'),
            _ => runs.push(("\n".to_string(), RunStyle::plain())),
        }
        for (text, style) in &runs {
            let len = text.encode_utf16().count() as i64;
            elements.push(json!({
                "startIndex": at,
                "endIndex": at + len,
                "textRun": { "content": text, "textStyle": style.to_json() },
            }));
            at += len;
        }
        let mut style = Map::new();
        style.insert(
            "namedStyleType".into(),
            json!(if self.heading > 0 {
                format!("HEADING_{}", self.heading)
            } else {
                "NORMAL_TEXT".to_string()
            }),
        );
        if self.quote {
            style.insert(
                "indentStart".into(),
                json!({ "magnitude": 36, "unit": "PT" }),
            );
        }
        let mut paragraph = json!({ "elements": elements, "paragraphStyle": style });
        if self.bullet {
            paragraph["bullet"] = json!({ "listId": "kix.list1", "nestingLevel": 0 });
        }
        json!({ "startIndex": start, "endIndex": at, "paragraph": paragraph })
    }

    fn markdown(&self) -> String {
        let mut out = String::new();
        if self.heading > 0 {
            out.push_str(&"#".repeat(self.heading as usize));
            out.push(' ');
        } else if self.bullet {
            out.push_str("- ");
        } else if self.quote {
            out.push_str("> ");
        }
        for (text, style) in self.runs() {
            let mut piece = text;
            if style.mono {
                piece = format!("`{piece}`");
            }
            if let Some(url) = &style.link {
                piece = format!("[{piece}]({url})");
            }
            if style.bold {
                piece = format!("**{piece}**");
            }
            if style.strike {
                piece = format!("~~{piece}~~");
            }
            if style.italic {
                piece = format!("*{piece}*");
            }
            out.push_str(&piece);
        }
        out
    }
}

/// A block of the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeBlock {
    Paragraph(FakeParagraph),
    /// Rows of cells of paragraphs.
    Table(Vec<Vec<Vec<FakeParagraph>>>),
}

/// A Doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeDoc {
    pub blocks: Vec<FakeBlock>,
    /// How many writes the Doc has taken: its `revisionId` is made of it.
    pub revision: u64,
}

impl Default for FakeDoc {
    fn default() -> Self {
        FakeDoc {
            blocks: Vec::new(),
            revision: 1,
        }
    }
}

impl FakeDoc {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn paragraph(mut self, p: FakeParagraph) -> Self {
        self.blocks.push(FakeBlock::Paragraph(p));
        self
    }

    pub fn table(mut self, rows: Vec<Vec<Vec<FakeParagraph>>>) -> Self {
        self.blocks.push(FakeBlock::Table(rows));
        self
    }

    /// The paragraphs in document order with the index each one starts at.
    fn walk(&mut self, mut f: impl FnMut(i64, &mut FakeParagraph)) {
        let mut at = 1i64;
        for block in &mut self.blocks {
            match block {
                FakeBlock::Paragraph(p) => {
                    f(at, p);
                    at += p.len16() + 1;
                }
                FakeBlock::Table(rows) => {
                    at += 1;
                    for row in rows {
                        at += 1;
                        for cell in row {
                            at += 1;
                            for p in cell {
                                f(at, p);
                                at += p.len16() + 1;
                            }
                        }
                    }
                }
            }
        }
    }

    /// The `revisionId` the Doc has now.
    pub fn revision_id(&self, id: &str) -> String {
        format!("docrev-{id}-{}", self.revision)
    }

    /// The answer of `documents.get`.
    pub fn to_json(&self, id: &str) -> Value {
        let mut content = vec![json!({ "endIndex": 1, "sectionBreak": {} })];
        let mut at = 1i64;
        for block in &self.blocks {
            match block {
                FakeBlock::Paragraph(p) => {
                    let v = p.paragraph_json(at);
                    at = v["endIndex"].as_i64().unwrap_or(at);
                    content.push(v);
                }
                FakeBlock::Table(rows) => {
                    let table_start = at;
                    at += 1;
                    let mut table_rows = Vec::new();
                    for row in rows {
                        let row_start = at;
                        at += 1;
                        let mut cells = Vec::new();
                        for cell in row {
                            let cell_start = at;
                            at += 1;
                            let mut paragraphs = Vec::new();
                            for p in cell {
                                let v = p.paragraph_json(at);
                                at = v["endIndex"].as_i64().unwrap_or(at);
                                paragraphs.push(v);
                            }
                            cells.push(json!({
                                "startIndex": cell_start,
                                "endIndex": at,
                                "content": paragraphs,
                            }));
                        }
                        table_rows.push(json!({
                            "startIndex": row_start,
                            "endIndex": at,
                            "tableCells": cells,
                        }));
                    }
                    content.push(json!({
                        "startIndex": table_start,
                        "endIndex": at,
                        "table": {
                            "rows": rows.len(),
                            "columns": rows.first().map_or(0, Vec::len),
                            "tableRows": table_rows,
                        },
                    }));
                }
            }
        }
        json!({
            "documentId": id,
            "revisionId": self.revision_id(id),
            "body": { "content": content },
        })
    }

    /// The Markdown export.
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        let mut prev_bullet = false;
        for block in &self.blocks {
            match block {
                FakeBlock::Paragraph(p) => {
                    if !out.is_empty() {
                        out.push_str(if p.bullet && prev_bullet {
                            "\n"
                        } else {
                            "\n\n"
                        });
                    }
                    out.push_str(&p.markdown());
                    prev_bullet = p.bullet;
                }
                FakeBlock::Table(rows) => {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    for (i, row) in rows.iter().enumerate() {
                        let cells: Vec<String> = row
                            .iter()
                            .map(|c| {
                                c.iter()
                                    .map(FakeParagraph::markdown)
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .collect();
                        out.push_str(&format!("| {} |", cells.join(" | ")));
                        out.push('\n');
                        if i == 0 {
                            out.push_str(&format!("|{}\n", " --- |".repeat(cells.len())));
                        }
                    }
                    out.pop();
                    prev_bullet = false;
                }
            }
        }
        out.push('\n');
        out
    }

    /// The text of the whole Doc, paragraph marks as line ends: what a
    /// before/after diff compares.
    pub fn full_text(&self) -> String {
        self.styled_paragraphs()
            .iter()
            .map(|p| format!("{}\n", p.text()))
            .collect()
    }

    /// Every paragraph, with the style of each character, in document order.
    pub fn styled_paragraphs(&self) -> Vec<FakeParagraph> {
        let mut me = self.clone();
        let mut out = Vec::new();
        me.walk(|_, p| out.push(p.clone()));
        out
    }

    /// Applies one request of a `batchUpdate`. `Err` is the Docs API's
    /// refusal; a request that names anything but the three kinds Tephra
    /// sends is refused too (and is what a test looks for in the log).
    pub fn apply(&mut self, request: &Value) -> Result<(), String> {
        let obj = request.as_object().ok_or("a request is an object")?;
        if obj.len() != 1 {
            return Err("a request names one kind".into());
        }
        let (kind, body) = obj.iter().next().ok_or("empty request")?;
        match kind.as_str() {
            "insertText" => {
                let index = body["location"]["index"]
                    .as_i64()
                    .ok_or("insertText has no location.index")?;
                if body["location"].get("segmentId").is_some() {
                    return Err("only the body is served".into());
                }
                let text = body["text"].as_str().ok_or("insertText has no text")?;
                self.edit(index, index, |start, p| insert(p, index - start, text))
            }
            "deleteContentRange" => {
                let (a, b) = range_of(body)?;
                if a >= b {
                    return Err("the range is empty".into());
                }
                self.edit(a, b, |start, p| {
                    let from = char_at(p, a - start)?;
                    let to = char_at(p, b - start)?;
                    p.chars.drain(from..to);
                    Ok(())
                })
            }
            "updateTextStyle" => {
                let (a, b) = range_of(body)?;
                // A clear: an empty `textStyle` and the fields to unset.
                let fields: Vec<&str> = body["fields"]
                    .as_str()
                    .unwrap_or_default()
                    .split(',')
                    .collect();
                const SERVED: [&str; 6] = [
                    "bold",
                    "italic",
                    "strikethrough",
                    "baselineOffset",
                    "weightedFontFamily",
                    "link",
                ];
                if body["textStyle"] != json!({}) || !fields.iter().all(|f| SERVED.contains(f)) {
                    return Err(format!("only a clear of {} is served", SERVED.join(", ")));
                }
                self.edit(a, b, |start, p| {
                    let from = char_at(p, a - start)?;
                    let to = char_at(p, b - start)?;
                    for (_, s) in &mut p.chars[from..to] {
                        for f in &fields {
                            match *f {
                                "bold" => s.bold = false,
                                "italic" => s.italic = false,
                                "strikethrough" => s.strike = false,
                                "weightedFontFamily" => s.mono = false,
                                "link" => s.link = None,
                                _ => {}
                            }
                        }
                    }
                    Ok(())
                })
            }
            other => Err(format!("{other} is not served")),
        }
    }

    /// Runs `f` on the paragraph whose text holds `[a, b]`, with the index
    /// that paragraph starts at.
    fn edit(
        &mut self,
        a: i64,
        b: i64,
        f: impl FnOnce(i64, &mut FakeParagraph) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut f = Some(f);
        let mut result = Err("the range is not inside one paragraph's text".to_string());
        self.walk(|start, p| {
            if start <= a && b <= start + p.len16() {
                if let Some(f) = f.take() {
                    result = f(start, p);
                }
            }
        });
        result
    }
}

fn insert(p: &mut FakeParagraph, off: i64, text: &str) -> Result<(), String> {
    let at = char_at(p, off)?;
    let mut style = match at {
        0 => p.chars.first().map(|(_, s)| s.clone()).unwrap_or_default(),
        n => p.chars[n - 1].1.clone(),
    };
    // A hyperlink is taken only from inside it.
    let inside = at > 0 && at < p.chars.len() && p.chars[at - 1].1.link == p.chars[at].1.link;
    if !inside {
        style.link = None;
    }
    let new: Vec<(char, RunStyle)> = text.chars().map(|c| (c, style.clone())).collect();
    p.chars.splice(at..at, new);
    Ok(())
}

fn range_of(body: &Value) -> Result<(i64, i64), String> {
    let a = body["range"]["startIndex"]
        .as_i64()
        .ok_or("the range has no startIndex")?;
    let b = body["range"]["endIndex"]
        .as_i64()
        .ok_or("the range has no endIndex")?;
    if body["range"].get("segmentId").is_some() {
        return Err("only the body is served".into());
    }
    Ok((a, b))
}

/// The position in `p.chars` of the UTF-16 offset `off`; `Err` when it is
/// inside a surrogate pair or past the text.
fn char_at(p: &FakeParagraph, off: i64) -> Result<usize, String> {
    let mut at = 0i64;
    for (i, (c, _)) in p.chars.iter().enumerate() {
        if at == off {
            return Ok(i);
        }
        at += c.len_utf16() as i64;
    }
    if at == off {
        Ok(p.chars.len())
    } else {
        Err("the index is inside a character or past the text".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> FakeDoc {
        FakeDoc::new()
            .paragraph(FakeParagraph::plain("Title").heading(1))
            .paragraph(
                FakeParagraph::new()
                    .run("a\u{1F600}b ", RunStyle::plain())
                    .run("[[@notes:Plan]]", RunStyle::bold()),
            )
            .table(vec![vec![vec![FakeParagraph::plain("cell")]]])
    }

    #[test]
    fn indexes_in_the_json_are_the_ones_the_edits_use() {
        let mut d = doc();
        let json = d.to_json("x");
        let mut starts = Vec::new();
        d.walk(|s, _| starts.push(s));
        let mut seen = Vec::new();
        fn collect(content: &Value, out: &mut Vec<i64>) {
            for el in content.as_array().unwrap() {
                if el.get("paragraph").is_some() {
                    out.push(el["startIndex"].as_i64().unwrap());
                }
                if let Some(rows) = el["table"]["tableRows"].as_array() {
                    for row in rows {
                        for cell in row["tableCells"].as_array().unwrap() {
                            collect(&cell["content"], out);
                        }
                    }
                }
            }
        }
        collect(&json["body"]["content"], &mut seen);
        assert_eq!(starts, seen);
    }

    #[test]
    fn an_insert_takes_the_style_before_it_and_a_link_only_from_inside() {
        let mut d = FakeDoc::new().paragraph(
            FakeParagraph::new()
                .run("see ", RunStyle::plain())
                .run("here", RunStyle::link("https://x.test"))
                .run("!", RunStyle::plain()),
        );
        // Inside the link: the link is taken.
        d.apply(&json!({"insertText": {"location": {"index": 7}, "text": "Z"}}))
            .unwrap();
        // After it: it is not.
        d.apply(&json!({"insertText": {"location": {"index": 10}, "text": "Q"}}))
            .unwrap();
        let p = &d.styled_paragraphs()[0];
        assert_eq!(p.text(), "see heZreQ!");
        assert_eq!(p.chars[6].1.link.as_deref(), Some("https://x.test"));
        assert_eq!(p.chars[9].1.link, None);
    }

    #[test]
    fn an_edit_across_the_paragraph_mark_or_a_global_replace_is_refused() {
        let mut d = FakeDoc::new().paragraph(FakeParagraph::plain("ab"));
        assert!(d
            .apply(&json!({"deleteContentRange": {"range": {"startIndex": 1, "endIndex": 4}}}))
            .is_err());
        assert!(d
            .apply(&json!({"replaceAllText": {"containsText": {"text": "a"}, "replaceText": "b"}}))
            .is_err());
    }
}
