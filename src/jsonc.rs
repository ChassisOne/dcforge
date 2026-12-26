//! A fault-tolerant JSONC parser, ported from `jsonc-parser` (Copyright (c) Microsoft Corporation,
//! MIT), which upstream uses for devcontainer.json. Upstream ignores parse errors, so files with
//! mistakes have to give the same partial result here.

use crate::js::{normalize_keys, stringify, Obj};
use serde_json::{Number, Value};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Token {
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Comma,
    Colon,
    Null,
    True,
    False,
    String,
    Number,
    Trivia,
    Unknown,
    Eof,
}

struct Parser {
    // UTF-16 like in JavaScript, so that escaped surrogate pairs combine.
    text: Vec<u16>,
    pos: usize,
    token_start: usize,
    token: Token,
    value: Vec<u16>,
    errors: usize,
    /// Where the first error is, except for trailing commas.
    first_error: Option<usize>,
}

/// Parses like `jsonc.parse(text)`; `None` is `undefined`.
pub fn parse(text: &str) -> Option<Value> {
    parse_with_errors(text).0
}

/// Also returns the number of syntax errors.
pub fn parse_with_errors(text: &str) -> (Option<Value>, usize) {
    let (value, p) = parse_document(text);
    (value, p.errors)
}

/// The line and column of the first syntax error. Trailing commas are none.
pub fn first_error(text: &str) -> Option<(usize, usize)> {
    let position = parse_document(text).1.first_error?;
    let units: Vec<u16> = text.encode_utf16().take(position).collect();
    let before = String::from_utf16_lossy(&units);
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    Some((before.matches('\n').count() + 1, column))
}

fn parse_document(text: &str) -> (Option<Value>, Parser) {
    let mut p = Parser::new(&text.encode_utf16().collect::<Vec<_>>());
    p.next();
    let value = p.parse_value();
    if value.is_none() || p.token != Token::Eof {
        p.error();
    }
    (value, p)
}

fn is(c: Option<u16>, ch: char) -> bool {
    c == Some(ch as u16)
}

fn is_digit(c: Option<u16>) -> bool {
    c.is_some_and(|c| (b'0' as u16..=b'9' as u16).contains(&c))
}

fn is_space(c: u16) -> bool {
    c == b' ' as u16 || c == b'\t' as u16
}

fn is_line_break(c: u16) -> bool {
    c == b'\n' as u16 || c == b'\r' as u16
}

impl Parser {
    fn error(&mut self) {
        self.errors += 1;
        self.first_error.get_or_insert(self.token_start);
    }

    fn at(&self, pos: usize) -> Option<u16> {
        self.text.get(pos).copied()
    }

    /// Advances to the next token that is not trivia.
    fn next(&mut self) -> Token {
        loop {
            self.token = self.scan();
            match self.token {
                Token::Trivia => {}
                Token::Unknown => self.error(),
                token => return token,
            }
        }
    }

    fn scan(&mut self) -> Token {
        self.value.clear();
        self.token_start = self.pos;
        let Some(c) = self.at(self.pos) else {
            return Token::Eof;
        };
        if is_space(c) || is_line_break(c) {
            self.pos += 1;
            return Token::Trivia;
        }
        let simple = match u8::try_from(c).unwrap_or(0) {
            b'{' => Some(Token::OpenBrace),
            b'}' => Some(Token::CloseBrace),
            b'[' => Some(Token::OpenBracket),
            b']' => Some(Token::CloseBracket),
            b':' => Some(Token::Colon),
            b',' => Some(Token::Comma),
            _ => None,
        };
        if let Some(token) = simple {
            self.pos += 1;
            return token;
        }
        match u8::try_from(c).unwrap_or(0) {
            b'"' => {
                self.pos += 1;
                self.scan_string();
                Token::String
            }
            b'/' => self.scan_comment(),
            b'-' if !is_digit(self.at(self.pos + 1)) => {
                self.pos += 1;
                Token::Unknown
            }
            b'-' | b'0'..=b'9' => {
                self.scan_number();
                Token::Number
            }
            _ => {
                let start = self.pos;
                while self.at(self.pos).is_some_and(|c| {
                    !is_space(c) && !is_line_break(c) && !"}]{[\":,/".encode_utf16().any(|e| e == c)
                }) {
                    self.pos += 1;
                }
                match String::from_utf16_lossy(&self.text[start..self.pos]).as_str() {
                    "true" => Token::True,
                    "false" => Token::False,
                    "null" => Token::Null,
                    _ => Token::Unknown,
                }
            }
        }
    }

    fn scan_comment(&mut self) -> Token {
        if is(self.at(self.pos + 1), '/') {
            while self.at(self.pos).is_some_and(|c| !is_line_break(c)) {
                self.pos += 1;
            }
            return Token::Trivia;
        }
        if is(self.at(self.pos + 1), '*') {
            self.pos += 2;
            while self.pos < self.text.len() {
                if is(self.at(self.pos), '*') && is(self.at(self.pos + 1), '/') {
                    self.pos += 2;
                    return Token::Trivia;
                }
                self.pos += 1;
            }
            self.error();
            return Token::Trivia;
        }
        self.pos += 1;
        Token::Unknown
    }

    fn digits(&mut self) {
        while is_digit(self.at(self.pos)) {
            self.pos += 1;
        }
    }

    fn scan_number(&mut self) {
        let start = self.pos;
        if is(self.at(self.pos), '-') {
            self.pos += 1;
        }
        if is(self.at(self.pos), '0') {
            self.pos += 1;
        } else {
            self.digits();
        }
        if is(self.at(self.pos), '.') {
            self.pos += 1;
            if !is_digit(self.at(self.pos)) {
                self.error();
                self.value = self.text[start..self.pos].to_vec();
                return;
            }
            self.digits();
        }
        let mut end = self.pos;
        if is(self.at(self.pos), 'e') || is(self.at(self.pos), 'E') {
            self.pos += 1;
            if is(self.at(self.pos), '+') || is(self.at(self.pos), '-') {
                self.pos += 1;
            }
            if is_digit(self.at(self.pos)) {
                self.digits();
                end = self.pos;
            } else {
                self.error();
            }
        }
        self.value = self.text[start..end].to_vec();
    }

    fn scan_string(&mut self) {
        loop {
            let Some(c) = self.at(self.pos) else {
                self.error();
                return;
            };
            if is(Some(c), '"') {
                self.pos += 1;
                return;
            }
            if is(Some(c), '\\') {
                self.pos += 1;
                let Some(e) = self.at(self.pos) else {
                    self.error();
                    return;
                };
                self.pos += 1;
                match u8::try_from(e).unwrap_or(0) {
                    b'"' | b'\\' | b'/' => self.value.push(e),
                    b'b' => self.value.push(8),
                    b'f' => self.value.push(12),
                    b'n' => self.value.push(10),
                    b'r' => self.value.push(13),
                    b't' => self.value.push(9),
                    b'u' => match self.scan_hex() {
                        Some(unit) => self.value.push(unit),
                        None => self.error(),
                    },
                    _ => self.error(),
                }
                continue;
            }
            if is_line_break(c) {
                self.error();
                return;
            }
            if c <= 0x1f {
                self.error();
            }
            self.value.push(c);
            self.pos += 1;
        }
    }

    fn scan_hex(&mut self) -> Option<u16> {
        let mut unit = 0;
        for _ in 0..4 {
            let digit = self
                .at(self.pos)
                .and_then(|c| char::from_u32(c.into()))
                .and_then(|c| c.to_digit(16))?;
            unit = unit * 16 + digit as u16;
            self.pos += 1;
        }
        Some(unit)
    }

    /// Records an error and skips to one of the tokens (or the end).
    fn error_until(&mut self, until: &[Token]) {
        self.error();
        while self.token != Token::Eof && !until.contains(&self.token) {
            self.next();
        }
    }

    fn parse_value(&mut self) -> Option<Value> {
        let value = match self.token {
            Token::OpenBracket => return Some(self.parse_array()),
            Token::OpenBrace => return Some(self.parse_object()),
            Token::String => Value::String(String::from_utf16_lossy(&self.value)),
            Token::Number => {
                let text = String::from_utf16_lossy(&self.value);
                let f: f64 = text.trim_end_matches('.').parse().unwrap_or(0.0);
                if f.fract() == 0.0 && f.abs() <= 9007199254740991.0 {
                    Value::from(f as i64)
                } else {
                    Number::from_f64(f).map_or(Value::Null, Value::Number)
                }
            }
            Token::Null => Value::Null,
            Token::True => Value::Bool(true),
            Token::False => Value::Bool(false),
            _ => return None,
        };
        self.next();
        Some(value)
    }

    fn parse_array(&mut self) -> Value {
        let mut array = Vec::new();
        self.next();
        let mut needs_comma = false;
        while !matches!(self.token, Token::CloseBracket | Token::Eof) {
            if self.token == Token::Comma {
                if !needs_comma {
                    self.error();
                }
                self.next();
                // Upstream counts a trailing comma as an error, which nobody checks for arrays.
                if self.token == Token::CloseBracket {
                    self.errors += 1;
                    break;
                }
            } else if needs_comma {
                self.error();
            }
            match self.parse_value() {
                Some(value) => array.push(value),
                None => self.error_until(&[Token::CloseBracket, Token::Comma]),
            }
            needs_comma = true;
        }
        self.close(Token::CloseBracket);
        Value::Array(array)
    }

    fn parse_object(&mut self) -> Value {
        let mut object = Obj::new();
        self.next();
        let mut needs_comma = false;
        while !matches!(self.token, Token::CloseBrace | Token::Eof) {
            if self.token == Token::Comma {
                if !needs_comma {
                    self.error();
                }
                self.next();
                if self.token == Token::CloseBrace {
                    self.errors += 1;
                    break;
                }
            } else if needs_comma {
                self.error();
            }
            self.parse_property(&mut object);
            needs_comma = true;
        }
        self.close(Token::CloseBrace);
        Value::Object(normalize_keys(object))
    }

    fn parse_property(&mut self, object: &mut Obj) {
        const END: [Token; 2] = [Token::CloseBrace, Token::Comma];
        if self.token != Token::String {
            return self.error_until(&END);
        }
        let key = String::from_utf16_lossy(&self.value);
        if self.next() != Token::Colon {
            return self.error_until(&END);
        }
        self.next();
        match self.parse_value() {
            Some(value) => {
                object.insert(key, value);
            }
            None => self.error_until(&END),
        }
    }

    fn close(&mut self, token: Token) {
        if self.token == token {
            self.next();
        } else {
            self.error();
        }
    }
}

/// A value with its position, and the properties if it is an object.
struct Node {
    start: usize,
    end: usize,
    properties: Vec<(String, Node)>,
    is_object: bool,
}

impl Parser {
    fn new(text: &[u16]) -> Self {
        Parser {
            text: text.to_vec(),
            pos: 0,
            token_start: 0,
            token: Token::Unknown,
            value: Vec::new(),
            errors: 0,
            first_error: None,
        }
    }

    /// Where the current token starts, which has just been read.
    fn next_start(&mut self) -> usize {
        loop {
            let start = self.pos;
            self.token = self.scan();
            if !matches!(self.token, Token::Trivia | Token::Unknown) {
                return start;
            }
        }
    }

    /// The value that starts with the current token. Ends after its last token.
    fn node(&mut self, start: usize) -> Option<Node> {
        let mut properties = Vec::new();
        let is_object = self.token == Token::OpenBrace;
        match self.token {
            Token::OpenBrace => loop {
                self.next_start();
                match self.token {
                    Token::CloseBrace => break,
                    Token::Comma => continue,
                    Token::String => {}
                    _ => return None,
                }
                let key = String::from_utf16_lossy(&self.value);
                self.next_start();
                if self.token != Token::Colon {
                    return None;
                }
                let start = self.next_start();
                properties.push((key, self.node(start)?));
            },
            Token::OpenBracket => loop {
                let start = self.next_start();
                match self.token {
                    Token::CloseBracket => break,
                    Token::Comma => continue,
                    _ => self.node(start)?,
                };
            },
            Token::String | Token::Number | Token::Null | Token::True | Token::False => {}
            _ => return None,
        }
        Some(Node {
            start,
            end: self.pos,
            properties,
            is_object,
        })
    }
}

/// Sets the property at the path, adding it if it does not exist, and formats what changed, like
/// `jsonc.modify`. Everything else stays as it is. The parent has to exist.
pub fn set_property(text: &str, path: &[&str], value: &Value) -> Option<String> {
    let text: Vec<u16> = text.encode_utf16().collect();
    let mut parser = Parser::new(&text);
    let start = parser.next_start();
    let root = parser.node(start)?;
    let (name, parents) = path.split_last()?;
    let find = |node: &Node, name: &str| node.properties.iter().position(|p| p.0 == name);
    let mut parent = &root;
    for name in parents {
        parent = &parent.properties[find(parent, name)?].1;
    }
    if !parent.is_object {
        return None;
    }
    let value = stringify(value);
    let (offset, length, content) = match find(parent, name) {
        Some(index) => {
            let node = &parent.properties[index].1;
            (node.start, node.end - node.start, value)
        }
        None => {
            let property = format!("{}: {value}", stringify(&(*name).into()));
            match parent.properties.last() {
                Some(last) => (last.1.end, 0, format!(",{property}")),
                None => (parent.start + 1, 0, property),
            }
        }
    };
    let content: Vec<u16> = content.encode_utf16().collect();
    let mut result = text;
    result.splice(offset..offset + length, content.iter().copied());
    let (mut begin, mut end) = (offset, offset + content.len());
    if length == 0 {
        (begin, end) = line_around(&result, begin, end);
    }
    for (start, end, content) in format(&result, begin, end).into_iter().rev() {
        result.splice(start..end, content);
    }
    Some(String::from_utf16_lossy(&result))
}

/// Extends a range to whole lines.
fn line_around(text: &[u16], mut start: usize, mut end: usize) -> (usize, usize) {
    while start > 0 && !is_line_break(text[start - 1]) {
        start -= 1;
    }
    while end < text.len() && !is_line_break(text[end]) {
        end += 1;
    }
    (start, end)
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Token(Token),
    LineComment,
    BlockComment,
}

/// Scans the tokens and comments for `format`.
struct Scanner {
    parser: Parser,
    start: usize,
    line_break: bool,
    has_error: bool,
}

impl Scanner {
    fn next(&mut self) -> Part {
        let parser = &mut self.parser;
        self.line_break = false;
        loop {
            self.start = parser.pos;
            let (first, errors) = (parser.at(parser.pos), parser.errors);
            let token = parser.scan();
            self.has_error = token == Token::Unknown || parser.errors > errors;
            if token != Token::Trivia {
                return Part::Token(token);
            }
            if is(first, '/') {
                let is_line = is(parser.at(self.start + 1), '/');
                return if is_line {
                    Part::LineComment
                } else {
                    Part::BlockComment
                };
            }
            self.line_break |= first.is_some_and(is_line_break);
        }
    }
}

/// The edits that format a range, a port of `format` in jsonc-parser with its default options: tabs,
/// and four spaces count as one. Returns their start, end and new text.
fn format(document: &[u16], range_start: usize, range_end: usize) -> Vec<(usize, usize, Vec<u16>)> {
    use Part::{BlockComment, LineComment, Token as T};
    let (offset, end) = line_around(document, range_start, range_end);
    let text = &document[offset..end];
    let mut columns = 0;
    for &c in text {
        match u8::try_from(c) {
            Ok(b' ') => columns += 1,
            Ok(b'\t') => columns += 4,
            _ => break,
        }
    }
    let initial_level = columns / 4;
    let eol = match document.iter().position(|c| is_line_break(*c)) {
        Some(i) if is(Some(document[i]), '\r') => {
            if is(document.get(i + 1).copied(), '\n') {
                "\r\n"
            } else {
                "\r"
            }
        }
        _ => "\n",
    };
    let new_line =
        |level: i64| eol.to_owned() + &"\t".repeat((initial_level + level).max(0) as usize);
    let mut edits = Vec::new();
    let mut add = |content: &str, start: usize, end: usize, has_error: bool| {
        let content: Vec<u16> = content.encode_utf16().collect();
        let in_range = start < range_end && end > range_start;
        if !has_error && in_range && document[start..end] != content[..] {
            edits.push((start, end, content));
        }
    };
    let mut scanner = Scanner {
        parser: Parser::new(text),
        start: 0,
        line_break: false,
        has_error: false,
    };
    let mut level = 0;
    let mut first = scanner.next();
    if first != T(Token::Eof) {
        let indent = "\t".repeat(initial_level as usize);
        add(&indent, offset, scanner.start + offset, scanner.has_error);
    }
    while first != T(Token::Eof) {
        let mut first_end = scanner.parser.pos + offset;
        let mut second = scanner.next();
        let mut content = String::new();
        let mut needs_line_break = false;
        while !scanner.line_break && matches!(second, LineComment | BlockComment) {
            add(" ", first_end, scanner.start + offset, scanner.has_error);
            first_end = scanner.parser.pos + offset;
            needs_line_break = second == LineComment;
            content = if needs_line_break {
                new_line(level)
            } else {
                String::new()
            };
            second = scanner.next();
        }
        let is_comment = matches!(second, LineComment | BlockComment);
        let closes = match second {
            T(Token::CloseBrace) => Some(Token::OpenBrace),
            T(Token::CloseBracket) => Some(Token::OpenBracket),
            _ => None,
        };
        if let Some(open) = closes {
            if first != T(open) {
                level -= 1;
                content = new_line(level);
            }
        } else {
            match first {
                T(Token::OpenBracket | Token::OpenBrace) => {
                    level += 1;
                    content = new_line(level);
                }
                T(Token::Comma) | LineComment => content = new_line(level),
                BlockComment if scanner.line_break => content = new_line(level),
                BlockComment | T(Token::Colon) if !needs_line_break => content = " ".into(),
                T(Token::String) if second == T(Token::Colon) => {
                    if !needs_line_break {
                        content = String::new();
                    }
                }
                T(
                    Token::Null
                    | Token::True
                    | Token::False
                    | Token::Number
                    | Token::CloseBrace
                    | Token::CloseBracket,
                ) => {
                    if is_comment && !needs_line_break {
                        content = " ".into();
                    } else if !matches!(second, T(Token::Comma | Token::Eof)) {
                        scanner.has_error = true;
                    }
                }
                T(Token::Unknown) => scanner.has_error = true,
                _ => {}
            }
            if scanner.line_break && is_comment {
                content = new_line(level);
            }
        }
        if second == T(Token::Eof) {
            content = String::new();
        }
        add(
            &content,
            first_end,
            scanner.start + offset,
            scanner.has_error,
        );
        first = second;
    }
    edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn comments_and_trailing_commas() {
        let text = "\u{feff}// a\n{ /* b */ \"x\": [1, 2.5, -3e2,], \"u\": \"http://a//b\", }";
        assert_eq!(
            parse(text),
            Some(json!({"x": [1, 2.5, -300], "u": "http://a//b"}))
        );
    }

    #[test]
    fn strict_json_has_no_errors() {
        let (v, errors) = parse_with_errors(r#"{"a": {"b": [true, false, null, "\ud83d\ude00"]}}"#);
        assert_eq!(v, Some(json!({"a": {"b": [true, false, null, "😀"]}})));
        assert_eq!(errors, 0);
    }

    #[test]
    fn finds_the_first_error() {
        let at = first_error;
        assert_eq!(
            at("// c\n{\"a\": [1, 2,], /* b */ \"b\": {\"c\": 1,},}"),
            None
        );
        assert_eq!(at("{\n  \"a\": \"é😀\"\n  \"b\": 1\n}"), Some((3, 3)));
        assert_eq!(at("{\"a\": 1"), Some((1, 8)));
        assert_eq!(at("{a: 1}"), Some((1, 2)));
        assert_eq!(at("{\"a\": 1} x"), Some((1, 10)));
    }

    #[test]
    fn tolerates_errors() {
        assert_eq!(
            parse(r#"{"a": 1 "b": 2, c: 3, "d" 4, "e": }"#),
            Some(json!({"a": 1, "b": 2}))
        );
        assert_eq!(parse(r#"{"a": [1, 2"#), Some(json!({"a": [1, 2]})));
        assert_eq!(parse(""), None);
        assert_eq!(parse("// only"), None);
        assert!(parse_with_errors(r#"{"a" 1}"#).1 > 0);
    }

    #[test]
    fn last_duplicate_wins() {
        assert_eq!(
            parse(r#"{"a": 1, "b": 2, "a": 3}"#),
            Some(json!({"a": 3, "b": 2}))
        );
    }

    /// The results of jsonc-parser for adding Features to different files.
    #[test]
    fn edits_like_jsonc_parser() {
        let cases = parse(include_str!("testdata/jsonc-edits.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let (text, expected) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
            let mut result = text.to_owned();
            let has_features = parse(text).unwrap()["features"].is_object();
            let edits = [
                (vec!["features"], json!({})),
                (vec!["features", "ghcr.io/a/b:1"], json!({})),
                (vec!["features", "a:1"], json!({"v": "2", "w": true})),
                (vec!["features", "ghcr.io/a/b:1"], json!({"l": "x"})),
            ];
            for (path, value) in edits.into_iter().skip(usize::from(has_features)) {
                result = set_property(&result, &path, &value).unwrap();
            }
            assert_eq!(result, expected, "for {text}");
        }
    }
}
