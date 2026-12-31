use std::{collections::BTreeSet, ops::Range};

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) struct Fence {
    pub range: Range<usize>,
    pub language: String,
    pub text: String,
}

pub(crate) fn fences(source: &str) -> Vec<Fence> {
    let mut result = Vec::new();
    let mut current = None;
    for (event, range) in Parser::new(source).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                current = Some(Fence {
                    range,
                    language: match kind {
                        CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().to_owned(),
                        CodeBlockKind::Indented => String::new(),
                    },
                    text: String::new(),
                });
            }
            Event::Text(text) => {
                if let Some(fence) = &mut current {
                    fence.text.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(mut fence) = current.take() {
                    fence.range.end = range.end;
                    result.push(fence);
                }
            }
            _ => {}
        }
    }
    result
}

pub(crate) fn placeholders(source: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for (start, _) in source.match_indices('<') {
        let tail = &source[start + 1..];
        let Some((name, remainder)) = tail.split_once('>') else {
            continue;
        };
        if !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            && !remainder.contains(&format!("</{name}>"))
        {
            names.insert(name.to_owned());
        }
    }
    names.into_iter().collect()
}

pub(crate) fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) fn step_placeholders(source: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut cursor = 0;
    for fence in fences(source) {
        for paragraph in source[cursor..fence.range.start].split("\n\n") {
            names.extend(placeholders(paragraph));
        }
        names.extend(placeholders(&fence.text));
        cursor = fence.range.end;
    }
    for paragraph in source[cursor..].split("\n\n") {
        names.extend(placeholders(paragraph));
    }
    names.into_iter().collect()
}

pub(crate) fn fingerprint(spec: &impl Serialize) -> String {
    // Sorting recursively also works when another consumer enables serde_json's
    // preserve_order feature through Cargo feature unification.
    fn sort(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for child in map.values_mut() {
                    sort(child);
                }
                map.sort_keys();
            }
            Value::Array(items) => items.iter_mut().for_each(sort),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(spec).expect("specs contain only JSON values");
    sort(&mut value);
    sha256(&value.to_string())
}
