//! Reads YAML 1.2 with merge keys, with the same values as upstream's `js-yaml`.

use crate::error::{Error, Result};
use crate::js::{to_js_string, Obj};
use serde_json::Value;
use std::collections::HashMap;
use yaml_rust2::parser::{Event, EventReceiver, Parser, Tag};
use yaml_rust2::scanner::TScalarStyle;

const CORE_TAG: &str = "tag:yaml.org,2002:";

enum Key {
    Name(String),
    Merge,
}

enum Frame {
    Sequence(Vec<Value>),
    Mapping {
        entries: Obj,
        /// Keys that come from a merge, which others can replace.
        merged: Vec<String>,
        key: Option<Key>,
    },
}

#[derive(Default)]
struct Loader {
    /// The open collections with the IDs of their anchors.
    stack: Vec<(Frame, usize)>,
    anchors: HashMap<usize, Value>,
    documents: Vec<Value>,
    error: Option<&'static str>,
}

fn is_core(tag: &Tag, name: &str) -> bool {
    format!("{}{}", tag.handle, tag.suffix) == format!("{CORE_TAG}{name}")
}

fn integer(text: &str) -> Option<Value> {
    let radix = |prefix, radix| {
        let digits = text.strip_prefix(prefix)?;
        let digits = Some(digits).filter(|d| !d.starts_with(['+', '-']))?;
        i64::from_str_radix(digits, radix).ok()
    };
    let number = radix("0o", 8).or_else(|| radix("0x", 16));
    number.or_else(|| text.parse().ok()).map(Value::from)
}

fn float(text: &str) -> Option<Value> {
    // This also excludes the names of special numbers, which JSON does not have.
    let valid = |c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E');
    let number: f64 = Some(text).filter(|t| t.chars().all(valid))?.parse().ok()?;
    Some(number.into())
}

/// The value of an unquoted scalar.
fn plain(text: &str) -> Value {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        "true" | "True" | "TRUE" => true.into(),
        "false" | "False" | "FALSE" => false.into(),
        _ => integer(text)
            .or_else(|| float(text))
            .unwrap_or_else(|| text.into()),
    }
}

impl Loader {
    fn fail(&mut self, message: &'static str) {
        self.error.get_or_insert(message);
    }

    fn scalar(&mut self, text: String, style: TScalarStyle, tag: Option<Tag>) -> Value {
        match tag {
            Some(tag) if is_core(&tag, "str") || tag.handle.is_empty() && tag.suffix == "!" => {
                text.into()
            }
            Some(tag)
                if ["int", "float", "bool", "null"]
                    .iter()
                    .any(|t| is_core(&tag, t)) =>
            {
                plain(&text)
            }
            Some(_) => {
                self.fail("unknown scalar tag");
                Value::Null
            }
            None if style == TScalarStyle::Plain => plain(&text),
            None => text.into(),
        }
    }

    fn open(&mut self, frame: Frame, anchor: usize, tag: Option<Tag>, core: &str) {
        if tag.is_some_and(|t| !is_core(&t, core)) {
            self.fail("unknown tag of a collection");
        }
        self.stack.push((frame, anchor));
    }

    fn close(&mut self) {
        let Some((frame, anchor)) = self.stack.pop() else {
            return;
        };
        let value = match frame {
            Frame::Sequence(values) => values.into(),
            Frame::Mapping { entries, .. } => entries.into(),
        };
        self.add(value, anchor, false);
    }

    fn add(&mut self, value: Value, anchor: usize, is_merge: bool) {
        if anchor > 0 {
            self.anchors.insert(anchor, value.clone());
        }
        let error = match self.stack.last_mut() {
            None => {
                self.documents.push(value);
                None
            }
            Some((Frame::Sequence(values), _)) => {
                values.push(value);
                None
            }
            Some((
                Frame::Mapping {
                    entries,
                    merged,
                    key,
                },
                _,
            )) => match key.take() {
                None if is_merge => {
                    *key = Some(Key::Merge);
                    None
                }
                None if value.is_array() || value.is_object() => {
                    *key = Some(Key::Merge);
                    Some("complex keys are not supported")
                }
                None => {
                    *key = Some(Key::Name(to_js_string(&value)));
                    None
                }
                Some(Key::Merge) => merge(entries, merged, value),
                Some(Key::Name(name)) => {
                    let replaces = merged.iter().position(|m| *m == name);
                    if let Some(i) = replaces {
                        merged.remove(i);
                    }
                    let is_duplicate = entries.insert(name, value).is_some() && replaces.is_none();
                    is_duplicate.then_some("duplicated mapping key")
                }
            },
        };
        if let Some(error) = error {
            self.fail(error);
        }
    }
}

/// Adds the entries of one or more mappings that are not there yet.
fn merge(entries: &mut Obj, merged: &mut Vec<String>, value: Value) -> Option<&'static str> {
    let sources = match value {
        Value::Array(sources) => sources,
        source => vec![source],
    };
    for source in sources {
        let Value::Object(source) = source else {
            return Some("cannot merge mappings");
        };
        for (name, value) in source {
            if !entries.contains_key(&name) {
                merged.push(name.clone());
                entries.insert(name, value);
            }
        }
    }
    None
}

impl EventReceiver for Loader {
    fn on_event(&mut self, event: Event) {
        match event {
            Event::Scalar(text, style, anchor, tag) => {
                let is_plain = style == TScalarStyle::Plain && tag.is_none();
                let is_merge = text == "<<" && is_plain;
                let value = self.scalar(text, style, tag);
                self.add(value, anchor, is_merge);
            }
            Event::SequenceStart(anchor, tag) => {
                self.open(Frame::Sequence(Vec::new()), anchor, tag, "seq");
            }
            Event::MappingStart(anchor, tag) => {
                let frame = Frame::Mapping {
                    entries: Obj::new(),
                    merged: Vec::new(),
                    key: None,
                };
                self.open(frame, anchor, tag, "map");
            }
            Event::SequenceEnd | Event::MappingEnd => self.close(),
            Event::Alias(anchor) => match self.anchors.get(&anchor).cloned() {
                Some(value) => self.add(value, 0, false),
                None => self.fail("unidentified alias"),
            },
            _ => {}
        }
    }
}

pub fn parse(text: &str) -> Result<Value> {
    let mut loader = Loader::default();
    Parser::new_from_str(text)
        .load(&mut loader, true)
        .map_err(|e| Error::new(e.to_string()))?;
    if let Some(error) = loader.error {
        return Err(Error::new(error));
    }
    match (loader.documents.pop(), loader.documents.is_empty()) {
        (Some(value), true) => Ok(value),
        (None, _) => Err(Error::new("expected a document, but the input is empty")),
        _ => Err(Error::new("expected a single document in the stream")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::stringify;

    // The results are those of js-yaml 5.5 with the schema upstream uses.
    #[test]
    fn like_js_yaml() {
        for (text, expected) in [
            ("a: 0b11", r#"{"a":"0b11"}"#),
            ("a: 0o17", r#"{"a":15}"#),
            ("a: 017", r#"{"a":17}"#),
            ("a: 0x1F", r#"{"a":31}"#),
            ("a: 0x", r#"{"a":"0x"}"#),
            ("a: +12", r#"{"a":12}"#),
            ("a: 1_000", r#"{"a":"1_000"}"#),
            ("a: 1.50", r#"{"a":1.5}"#),
            ("a: .5", r#"{"a":0.5}"#),
            ("a: 1.", r#"{"a":1}"#),
            ("a: 1e3", r#"{"a":1000}"#),
            ("a: 1e3.5", r#"{"a":"1e3.5"}"#),
            ("a: 12345678901234567890", r#"{"a":12345678901234567000}"#),
            ("a: yes", r#"{"a":"yes"}"#),
            ("a: TRUE", r#"{"a":true}"#),
            ("a: tRue", r#"{"a":"tRue"}"#),
            ("a: ~", r#"{"a":null}"#),
            ("a:", r#"{"a":null}"#),
            ("a: 2020-01-01", r#"{"a":"2020-01-01"}"#),
            ("a: 1.2.3", r#"{"a":"1.2.3"}"#),
            ("a: !!str 12", r#"{"a":"12"}"#),
            ("a: !!int \"12\"", r#"{"a":12}"#),
            ("a: \"12\"\nb: ''", r#"{"a":"12","b":""}"#),
            ("1: b\nnull: c", r#"{"1":"b","null":"c"}"#),
            ("- a", r#"["a"]"#),
            (
                "a: &x {b: 1}\nc: {<<: *x, d: 2}\ne: *x",
                r#"{"a":{"b":1},"c":{"b":1,"d":2},"e":{"b":1}}"#,
            ),
            ("<<: [{a: 1},{a: 2,b: 3}]\nb: 0", r#"{"a":1,"b":0}"#),
            ("\"<<\": {b: 1}", r#"{"<<":{"b":1}}"#),
        ] {
            let value = parse(text).map(|v| stringify(&v));
            assert_eq!(value.as_deref().ok(), Some(expected), "{text}");
        }
        for text in [
            "a: !reset []",
            "a: !foo b",
            "a: !!binary aGk=",
            "a: !!set {b}",
            "a: [1,2\n",
            "",
            "a: b\n---\nc: d",
            "a: 1\na: 2",
            "<<: 3",
            "? {a: 1}\n: b",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
