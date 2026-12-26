//! Splits a command line like upstream's `shell-quote`, without an environment.

use crate::error::{Error, Result};
use crate::js::Obj;
use regex::Regex;
use serde_json::Value;

/// Without the lookahead of `<<` that `<<(` needs, as the regex crate has none.
const CONTROL: &str = r"\|\||&(?:&|>>?)|;;&?|[;|]&|<\(|<<<|<<-|<<|>>|>[&|(]|<[&>]|[&;()|<>]";

fn operator(text: &str) -> Value {
    let entries = [("op".to_owned(), Value::from(text))];
    Value::Object(entries.into_iter().collect())
}

/// The position after the variable whose `$` is at `start`. All of them are empty.
fn skip_variable(chars: &[char], start: usize) -> Result<(usize, bool)> {
    let bad = || Error::new("Bad substitution");
    let is_name = |c: &char| c.is_ascii_alphanumeric() || *c == '_';
    match chars.get(start + 1) {
        Some('{') => {
            let mut depth = 1;
            let mut i = start + 2;
            if chars.get(i) == Some(&'}') {
                return Err(bad());
            }
            while depth > 0 {
                match chars.get(i).ok_or_else(bad)? {
                    '{' if chars[i - 1] == '$' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            Ok((i, true))
        }
        Some('*' | '@' | '#' | '?' | '$' | '!' | '-') => Ok((start + 2, true)),
        _ => {
            let name = chars[start + 1..].iter().take_while(|c| is_name(c)).count();
            // A `$` without a name stays.
            Ok((start + 1 + name, name > 0))
        }
    }
}

enum Token {
    Word(Value),
    /// The rest of the line is a comment.
    Comment(Option<String>, usize),
}

fn unquote(text: &str) -> Result<Token> {
    let chars: Vec<_> = text.chars().collect();
    let mut out = String::new();
    let mut quote = None;
    let mut is_glob = false;
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        is_glob |= quote.is_none() && matches!(c, '*' | '?');
        i += 1;
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some('"'), '\\') => {
                let next = chars.get(i).copied();
                if !matches!(next, Some('"' | '\\' | '$')) {
                    out.push('\\');
                }
                out.extend(next);
                i += 1;
            }
            (None | Some('"'), '$') => {
                let (end, found) = skip_variable(&chars, i - 1)?;
                if !found {
                    out.push('$');
                }
                i = end;
            }
            (Some(_), _) => out.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => {
                if let Some(&next) = chars.get(i) {
                    is_glob |= matches!(next, '*' | '?');
                    out.push(next);
                }
                i += 1;
            }
            (None, '#') => {
                let offset = chars[..i].iter().map(|c| c.len_utf8()).sum();
                return Ok(Token::Comment(Some(out).filter(|o| !o.is_empty()), offset));
            }
            (None, _) => out.push(c),
        }
    }
    Ok(Token::Word(if is_glob {
        let mut glob = Obj::new();
        glob.insert("op".into(), "glob".into());
        glob.insert("pattern".into(), out.into());
        glob.into()
    } else {
        out.into()
    }))
}

/// The arguments; operators, patterns and comments are objects.
pub fn parse(text: &str) -> Result<Vec<Value>> {
    let word = r#"(?:\\['"$\\|&;()<> \t]|\$|[^\s'"$|&;()<>])+|"(?:\\(?s:.)|[^"\\])*"|'[^']*?'"#;
    let regex = Regex::new(&format!("(?P<op>{CONTROL})|(?:{word})+")).expect("valid pattern");
    let mut result = Vec::new();
    for m in regex.captures_iter(text) {
        let token = m.get(0).expect("the match");
        if m.name("op").is_some() {
            result.push(operator(token.as_str()));
            continue;
        }
        match unquote(token.as_str())? {
            Token::Word(value) => result.push(value),
            Token::Comment(before, offset) => {
                result.extend(before.map(Value::from));
                let comment = &text[token.start() + offset..];
                let entries = [("comment".to_owned(), Value::from(comment))];
                result.push(Value::Object(entries.into_iter().collect()));
                break;
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::stringify;

    // The results are those of shell-quote 1.12.
    #[test]
    fn like_shell_quote() {
        for (text, expected) in [
            ("sleep infinity", r#"["sleep","infinity"]"#),
            (
                r#"sh -c "echo \"a\" \x $B c; d" 'e $f'"#,
                r#"["sh","-c","echo \"a\" \\x  c; d","e $f"]"#,
            ),
            (r"a\ b c$$ $ ''", r#"["a b","c","$",""]"#),
            ("a && b > c", r#"["a",{"op":"&&"},"b",{"op":">"},"c"]"#),
            ("ls *.x", r#"["ls",{"op":"glob","pattern":"*.x"}]"#),
            ("a b#c d", r#"["a","b",{"comment":"c d"}]"#),
            ("${A} x${B:-c}y", r#"["","xy"]"#),
        ] {
            let value = parse(text).unwrap();
            assert_eq!(stringify(&value.into()), expected, "{text}");
        }
        assert!(parse("${}").is_err());
    }
}
