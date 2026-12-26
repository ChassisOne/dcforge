//! Helpers to reproduce JavaScript's JSON semantics (key order, number formatting, truthiness), so
//! that our output is textually identical to the upstream CLI's `JSON.stringify`.

use serde_json::Value;
use std::cmp::Ordering;

pub type Obj = serde_json::Map<String, Value>;

/// JavaScript truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub fn get_truthy<'a>(o: &'a Obj, key: &str) -> Option<&'a Value> {
    o.get(key).filter(|v| truthy(v))
}

/// A non-empty string property.
pub fn get_str<'a>(o: &'a Obj, key: &str) -> Option<&'a str> {
    o.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// An array of strings; non-string scalars are converted like a template literal would.
pub fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a.iter().map(to_js_string).collect(),
        _ => Vec::new(),
    }
}

/// `${value}`.
pub fn to_js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(to_js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => stringify(other),
    }
}

/// Array index keys are enumerated first and in ascending order in JavaScript.
fn array_index(key: &str) -> Option<u32> {
    let n: u32 = key.parse().ok()?;
    (n != u32::MAX && n.to_string() == key).then_some(n)
}

/// Reorders the keys to JavaScript's enumeration order.
pub fn normalize_keys(o: Obj) -> Obj {
    if !o.keys().any(|k| array_index(k).is_some()) {
        return o;
    }
    let (mut indexed, named): (Vec<_>, Vec<_>) =
        o.into_iter().partition(|(k, _)| array_index(k).is_some());
    indexed.sort_by_key(|(k, _)| array_index(k));
    indexed.into_iter().chain(named).collect()
}

/// Formats a number like JavaScript's `Number.prototype.toString`.
fn number(f: f64) -> String {
    if !f.is_finite() {
        return "null".into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exp.parse::<i32>().unwrap() + 1; // Position of the decimal point.
    let len = digits.len() as i32;
    let body = if len <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - len) as usize))
    } else if 0 < point && point <= 21 {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat(-point as usize))
    } else {
        let e = point - 1;
        let sign = if e < 0 { '-' } else { '+' };
        let rest = if len > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        format!("{}{rest}e{sign}{}", &digits[..1], e.abs())
    };
    if f < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

/// `JSON.stringify(value)`.
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v, None);
    out
}

/// `JSON.stringify(value, undefined, indent)`.
pub fn stringify_pretty(v: &Value, indent: usize) -> String {
    let mut out = String::new();
    write_value(&mut out, v, Some((indent, indent)));
    out
}

/// With the step and current size of the indentation, if any.
fn write_value(out: &mut String, v: &Value, indent: Option<(usize, usize)>) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number(n.as_f64().unwrap_or(f64::NAN))),
        Value::String(s) => write_string(out, s),
        Value::Array(a) => write_items(out, "[]", indent, a, |out, e, indent| {
            write_value(out, e, indent);
        }),
        Value::Object(o) => {
            let mut entries: Vec<_> = o.iter().collect();
            // Stable: named keys keep their insertion order after the indices.
            entries.sort_by_key(|(k, _)| array_index(k).map_or(u64::MAX, u64::from));
            write_items(out, "{}", indent, entries, |out, (k, e), indent| {
                write_string(out, k);
                out.push_str(if indent.is_some() { ": " } else { ":" });
                write_value(out, e, indent);
            });
        }
    }
}

fn write_items<T>(
    out: &mut String,
    brackets: &str,
    indent: Option<(usize, usize)>,
    items: impl IntoIterator<Item = T>,
    write: impl Fn(&mut String, T, Option<(usize, usize)>),
) {
    let line = |out: &mut String, size: usize| {
        out.push('\n');
        out.push_str(&" ".repeat(size));
    };
    out.push_str(&brackets[..1]);
    let mut empty = true;
    for item in items {
        if !empty {
            out.push(',');
        }
        empty = false;
        if let Some((_, size)) = indent {
            line(out, size);
        }
        write(out, item, indent.map(|(step, size)| (step, size + step)));
    }
    if let (false, Some((step, size))) = (empty, indent) {
        line(out, size - step);
    }
    out.push_str(&brackets[1..]);
}

/// `a.localeCompare(b)`, which orders ASCII text by the Unicode collation algorithm. Other
/// characters are ordered by code point, after the letters.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    const PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    let weight = |c: char| match PUNCTUATION.find(c) {
        Some(i) => i as u32,
        None if c.is_ascii() => 0x80 + c.to_ascii_lowercase() as u32,
        None => 0x100 + c as u32,
    };
    let by_weight = a.chars().map(weight).cmp(b.chars().map(weight));
    // Lower case comes first if there is no other difference.
    let is_upper = |c: char| c.is_ascii_uppercase();
    by_weight.then_with(|| a.chars().map(is_upper).cmp(b.chars().map(is_upper)))
}

fn write_string(out: &mut String, s: &str) {
    // serde_json escapes exactly like JSON.stringify for valid Unicode.
    out.push_str(&serde_json::to_string(s).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_like_javascript() {
        for (f, s) in [
            (1.0, "1"),
            (-1.5, "-1.5"),
            (4294967296.0, "4294967296"),
            (1e21, "1e+21"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1.5e-7, "1.5e-7"),
            (0.25, "0.25"),
        ] {
            assert_eq!(number(f), s);
        }
    }

    #[test]
    fn index_keys_first() {
        let v = json!({"8080": 1, "b": 2, "3000": 3, "a": 4, "01": 5});
        assert_eq!(stringify(&v), r#"{"3000":3,"8080":1,"b":2,"a":4,"01":5}"#);
    }

    #[test]
    fn string_escapes() {
        assert_eq!(
            stringify(&json!("a\"\\\n\u{8}\u{1}é")),
            "\"a\\\"\\\\\\n\\b\\u0001é\""
        );
    }

    #[test]
    fn pretty() {
        let v = json!({"a": [], "b": {}, "c": [1, {"d": null}]});
        let expected = "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    {\n      \"d\": null\n    }\n  ]\n}";
        assert_eq!(stringify_pretty(&v, 2), expected);
    }

    #[test]
    fn compares_like_javascript() {
        // Sorted by Node.js.
        let sorted = [
            "", "1.10", "1.9", "3", "a-b", "a:1", "a.b", "a@1", "a/b", "ab", "aB", "Ab", "abc",
            "B", "latest",
        ];
        let mut actual = sorted.to_vec();
        actual.reverse();
        actual.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(actual, sorted);
    }
}
