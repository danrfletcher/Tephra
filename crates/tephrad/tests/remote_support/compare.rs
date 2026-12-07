//! Reading the "Remote sources" reference of `docs/ARCHITECTURE.md` and
//! comparing its sample blocks with what a daemon answered (atlas-27 PR-17).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::catalog::{Sample, VOLATILE};

pub const ARCHITECTURE: &str = include_str!("../../../../docs/ARCHITECTURE.md");

/// The heading the reference lives under.
pub const HEADING: &str = "## Remote sources";

/// The text between the `## Remote sources` heading and the next `## `.
pub fn reference_section(doc: &str) -> &str {
    let start = doc
        .lines()
        .scan(0usize, |at, line| {
            let here = *at;
            *at += line.len() + 1;
            Some((here, line))
        })
        .find(|(_, line)| line.trim_end() == HEADING)
        .map(|(at, _)| at)
        .unwrap_or_else(|| panic!("docs/ARCHITECTURE.md has no `{HEADING}` heading"));
    let rest = &doc[start + HEADING.len()..];
    let end = rest
        .match_indices("\n## ")
        .map(|(i, _)| i)
        .next()
        .unwrap_or(rest.len());
    &rest[..end]
}

/// Every fenced `json` block of the section, in order, as the text between
/// the fences.
pub fn json_blocks(section: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for line in section.lines() {
        match (&mut open, line.trim_end()) {
            (None, "```json") => open = Some(String::new()),
            (Some(text), "```") => {
                blocks.push(std::mem::take(text));
                open = None;
            }
            (Some(text), _) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, _) => {}
        }
    }
    assert!(
        open.is_none(),
        "a json block of the reference is not closed"
    );
    blocks
}

/// Each block parsed, by its `"sample"` name. A block that is not strict
/// JSON (a trailing comma, a comment) panics naming it.
pub fn samples_in(doc: &str) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (i, text) in json_blocks(reference_section(doc)).into_iter().enumerate() {
        let value: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!(
                "json block {} of the reference does not parse: {e}\n{text}",
                i + 1
            )
        });
        let name = value["sample"]
            .as_str()
            .unwrap_or_else(|| panic!("json block {} has no \"sample\" name\n{text}", i + 1))
            .to_string();
        assert!(
            out.insert(name.clone(), value).is_none(),
            "the sample `{name}` is in the reference twice"
        );
    }
    out
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `expected` (the doc) against `actual` (the daemon): the keys in `volatile`
/// match by type, everything else exactly. Every difference is pushed to
/// `diffs` with its path.
pub fn compare(
    path: &str,
    expected: &Value,
    actual: &Value,
    volatile: &[&str],
    diffs: &mut Vec<String>,
) {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for key in e.keys().chain(a.keys().filter(|k| !e.contains_key(*k))) {
                let here = format!("{path}.{key}");
                match (e.get(key), a.get(key)) {
                    (Some(x), Some(y)) if volatile.contains(&key.as_str()) => {
                        if kind(x) != kind(y) {
                            diffs.push(format!(
                                "{here}: the doc has a {}, the daemon a {}",
                                kind(x),
                                kind(y)
                            ));
                        }
                    }
                    (Some(x), Some(y)) => compare(&here, x, y, volatile, diffs),
                    (Some(_), None) => diffs.push(format!("{here}: in the doc, not in the answer")),
                    (None, Some(_)) => diffs.push(format!("{here}: in the answer, not in the doc")),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                diffs.push(format!(
                    "{path}: the doc has {} items, the answer {}",
                    e.len(),
                    a.len()
                ));
                return;
            }
            for (i, (x, y)) in e.iter().zip(a).enumerate() {
                compare(&format!("{path}[{i}]"), x, y, volatile, diffs);
            }
        }
        (e, a) if e == a => {}
        (e, a) => diffs.push(format!("{path}: the doc has {e}, the daemon {a}")),
    }
}

/// The doc block of `sample` against what the daemon captured.
pub fn differences(doc_block: &Value, sample: &Sample) -> Vec<String> {
    let mut expected = doc_block.clone();
    expected
        .as_object_mut()
        .expect("a block is an object")
        .remove("sample");
    let mut volatile: Vec<&str> = VOLATILE.to_vec();
    volatile.extend_from_slice(sample.volatile);
    let mut diffs = Vec::new();
    compare(&sample.name, &expected, &sample.body, &volatile, &mut diffs);
    diffs
}

/// The block as the doc shows it: the name, then the captured keys.
pub fn block_of(sample: &Sample) -> Value {
    let mut block = json!({ "sample": sample.name });
    for (k, v) in sample.body.as_object().expect("a body is an object") {
        block[k] = v.clone();
    }
    block
}

/// With `TEPHRA_WRITE_REFERENCE=<dir>` every capture is written there as
/// the block the doc should hold (`<dir>/NN-<slug>.json`), so a block is
/// pasted from a run and never typed. Nothing is written otherwise.
pub fn write_captures(samples: &[Sample]) {
    let Some(dir) = std::env::var_os("TEPHRA_WRITE_REFERENCE") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("the capture dir");
    for (i, sample) in samples.iter().enumerate() {
        let slug: String = sample
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let text = serde_json::to_string_pretty(&block_of(sample)).expect("json");
        std::fs::write(dir.join(format!("{i:02}-{slug}.json")), text + "\n").expect("a capture");
    }
}
