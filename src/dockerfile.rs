//! Just enough Dockerfile parsing to find the base image, ported from upstream's
//! `dockerfileUtils.ts`.

use crate::error::{Error, Result};
use crate::js::{to_js_string, Obj};
use regex::{Captures, Regex};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct Dockerfile {
    /// The value of the `# syntax=` directive.
    pub syntax: Option<String>,
    preamble: Vec<Instruction>,
    stages: Vec<Stage>,
    labels: HashMap<String, usize>,
}

#[derive(Debug)]
struct Stage {
    image: String,
    label: Option<String>,
    instructions: Vec<Instruction>,
}

#[derive(Debug)]
struct Instruction {
    kind: String,
    name: String,
    value: Option<String>,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

const FROM: &str =
    r#"FROM\s+(?P<platform>--platform=\S+\s+)?(?P<image>"?[^\s]+"?)(\s+AS\s+(?P<label>[^\s]+))?"#;

fn unquote(s: &str) -> &str {
    let s = s.strip_prefix(['"', '\'']).unwrap_or(s);
    s.strip_suffix(['"', '\'']).unwrap_or(s)
}

fn instructions(text: &str) -> Vec<Instruction> {
    regex(
        r#"(?mi)^\s*(?P<kind>ARG|ENV|USER)\s+(?P<name>[^\s=]+)([ =]+("(?P<v1>\S+)"|(?P<v2>\S+)))?"#,
    )
    .captures_iter(text)
    .map(|c| Instruction {
        kind: c["kind"].to_uppercase(),
        name: c["name"].to_owned(),
        value: c.name("v1").or(c.name("v2")).map(|m| m.as_str().to_owned()),
    })
    .collect()
}

fn syntax(preamble: &str) -> Option<String> {
    let directive = regex(r"^\s*#\s*(?P<name>\S+)\s*=\s*(?P<value>.+)");
    preamble
        .lines()
        .map_while(|line| directive.captures(line))
        .find(|c| &c["name"] == "syntax")
        .map(|c| c["value"].to_owned())
}

/// What variables can refer to besides the instructions.
pub struct Variables<'a> {
    pub build_args: &'a Obj,
    /// `BUILDPLATFORM`, `TARGETARCH` etc.
    pub platform: &'a HashMap<&'static str, String>,
    /// The environment of the base image, once it is known.
    pub env: &'a Obj,
}

/// The scope a variable is looked up in: a stage or the preamble.
type Scope = Option<usize>;

impl Dockerfile {
    pub fn parse(text: &str) -> Self {
        let mut starts: Vec<_> = regex(r"(?mi)^[\t ]*FROM")
            .find_iter(text)
            .map(|m| m.start())
            .collect();
        let preamble = &text[..starts.first().copied().unwrap_or(text.len())];
        starts.push(text.len());
        let from = regex(&format!(r"(?mi)^\s*{FROM}"));
        let stages: Vec<_> = starts
            .windows(2)
            .map(|w| {
                let text = &text[w[0]..w[1]];
                let captures = from.captures(text);
                let group = |name| {
                    captures
                        .as_ref()
                        .and_then(|c| c.name(name))
                        .map(|m| m.as_str())
                };
                Stage {
                    image: group("image").map_or("unknown", unquote).to_owned(),
                    label: group("label").map(str::to_owned),
                    instructions: instructions(text),
                }
            })
            .collect();
        let labels = stages
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((s.label.clone()?, i)))
            .collect();
        Dockerfile {
            syntax: syntax(preamble),
            preamble: instructions(preamble),
            stages,
            labels,
        }
    }

    /// The image the target stage (by default the last one) is ultimately based on.
    pub fn base_image(&self, vars: &Variables, target: Option<&str>) -> Option<String> {
        let mut stage = self.target(target);
        let mut seen = Vec::new();
        while let Some(i) = stage {
            if seen.contains(&i) {
                return None;
            }
            seen.push(i);
            let image = self.image(vars, i);
            match self.labels.get(&image) {
                Some(&next) => stage = Some(next),
                None => return Some(image),
            }
        }
        None
    }

    fn target(&self, target: Option<&str>) -> Scope {
        match target {
            Some(target) => self.labels.get(target).copied(),
            None => self.stages.len().checked_sub(1),
        }
    }

    /// The last user that the target stage, or a stage it is based on, sets.
    pub fn user(&self, vars: &Variables, target: Option<&str>) -> Option<String> {
        let mut stage = self.target(target);
        let mut seen = Vec::new();
        while let Some(i) = stage.filter(|i| !seen.contains(i)) {
            seen.push(i);
            let instructions = &self.stages[i].instructions;
            if let Some(index) = instructions.iter().rposition(|i| i.kind == "USER") {
                let user = self.replace(vars, &instructions[index].name, stage, index, 0);
                return Some(user).filter(|u| !u.is_empty());
            }
            stage = self.labels.get(&self.image(vars, i)).copied();
        }
        None
    }

    /// Whether the Dockerfile frontend it asks for has BuildKit's build contexts, or may have.
    pub fn supports_build_contexts(&self) -> bool {
        let Some(syntax) = &self.syntax else {
            return false;
        };
        let version = regex(r"(?i)^(?:docker.io/)?docker/dockerfile(?::(\S+))?");
        let Some(captures) = version.captures(syntax) else {
            return true;
        };
        let version = captures.get(1).map_or("latest", |m| m.as_str());
        let Some(number) = regex(r"^(\d+)(?:\.(\d+))?").captures(version) else {
            return true; // latest or labs.
        };
        let number = |i| {
            number
                .get(i)
                .map(|m| m.as_str().parse().unwrap_or(u32::MAX))
        };
        (number(1), number(2).unwrap_or(u32::MAX)) >= (Some(1), 4)
    }

    fn image(&self, vars: &Variables, stage: usize) -> String {
        self.replace(
            vars,
            &self.stages[stage].image,
            None,
            self.preamble.len(),
            0,
        )
    }

    fn instructions(&self, scope: Scope) -> &[Instruction] {
        scope.map_or(&self.preamble, |i| &self.stages[i].instructions)
    }

    /// Replaces the variables using the instructions before the given one.
    fn replace(
        &self,
        vars: &Variables,
        text: &str,
        scope: Scope,
        before: usize,
        depth: u8,
    ) -> String {
        if depth > 50 {
            return String::new(); // Circular reference.
        }
        regex(r"\$\{?(?P<variable>[a-zA-Z0-9_]+)(?P<expression>:(?P<option>-|\+)(?P<word>[^\}]+))?\}?")
            .replace_all(text, |c: &Captures| {
                let value =
                    self.value(vars, &c["variable"], scope, before, depth + 1).unwrap_or_default();
                let Some(option) = c.name("option") else {
                    return value;
                };
                let use_word = (option.as_str() == "+") != value.is_empty();
                unquote(if use_word { &c["word"] } else { &value }).to_owned()
            })
            .into_owned()
    }

    fn value(
        &self,
        vars: &Variables,
        variable: &str,
        mut scope: Scope,
        mut before: usize,
        depth: u8,
    ) -> Option<String> {
        let mut consider_arg = true;
        let mut seen = Vec::new();
        loop {
            if seen.contains(&scope) {
                return None;
            }
            seen.push(scope);
            let arg = |i: &Instruction| {
                vars.build_args
                    .get(&i.name)
                    .map(to_js_string)
                    .or_else(|| i.value.clone())
            };
            let found = self.instructions(scope)[..before]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, i)| {
                    i.name == variable && (i.kind == "ENV" || (consider_arg && arg(i).is_some()))
                });
            if let Some((index, i)) = found.filter(|(_, i)| i.kind != "USER") {
                let value = if i.kind == "ENV" {
                    i.value.clone()
                } else {
                    arg(i)
                };
                return Some(self.replace(vars, &value.unwrap_or_default(), scope, index, depth));
            }
            let Some(stage) = scope else {
                let env = vars.env.get(variable).map(to_js_string);
                return env.or_else(|| vars.platform.get(variable).cloned());
            };
            scope = self.labels.get(&self.image(vars, stage)).copied();
            before = self.instructions(scope).len();
            consider_arg = scope.is_none();
        }
    }
}

/// Returns the name of the last stage, and the Dockerfile with that stage named if it was not.
pub fn ensure_final_stage_name(text: &str, default: &str) -> Result<(String, Option<String>)> {
    let fail = |m: &str| Error::new(format!("Error parsing Dockerfile: {m}"));
    let last = regex(r"(?mi)^\s*FROM.*")
        .find_iter(text)
        .last()
        .ok_or_else(|| fail("Dockerfile contains no FROM instructions"))?;
    let from = regex(&format!("(?i){FROM}"));
    let captures = from
        .captures(last.as_str())
        .ok_or_else(|| fail("failed to parse final FROM line"))?;
    if let Some(label) = captures.name("label") {
        return Ok((label.as_str().to_owned(), None));
    }
    let end = last.start() + captures.get(0).unwrap().end();
    Ok((
        default.to_owned(),
        Some(format!("{} AS {default}{}", &text[..end], &text[end..])),
    ))
}

/// Removes a leading `# syntax=` line.
pub fn strip_syntax(text: &str) -> &str {
    regex(r"^\s*#\s*syntax\s*=.*[\r\n]")
        .find(text)
        .map_or(text, |m| &text[m.end()..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base(text: &str, args: serde_json::Value, target: Option<&str>) -> Option<String> {
        let platform = HashMap::from([("TARGETARCH", "arm64".to_owned())]);
        let vars = Variables {
            build_args: args.as_object().unwrap(),
            platform: &platform,
            env: &Obj::new(),
        };
        Dockerfile::parse(text).base_image(&vars, target)
    }

    // Cases from upstream's dockerfileUtils.test.ts.
    #[test]
    fn finds_user() {
        let user = |text: &str, args: serde_json::Value, target| {
            let env = json!({"USERNAME": "env-user"});
            let vars = Variables {
                build_args: args.as_object().unwrap(),
                platform: &HashMap::from([("TARGETARCH", "arm64".to_owned())]),
                env: env.as_object().unwrap(),
            };
            Dockerfile::parse(text).user(&vars, target)
        };
        let u = |text: &str| user(text, json!({}), None);
        assert_eq!(u("FROM a\nUSER u1\nUSER u2\n").as_deref(), Some("u2"));
        assert_eq!(u("FROM a\n"), None);
        assert_eq!(
            u("FROM a AS x\nUSER u1\nFROM b AS y\nUSER u2\nFROM x\n").as_deref(),
            Some("u1")
        );
        assert_eq!(
            u("FROM a\nARG U=u1\nUSER $U\nARG U=u2\n").as_deref(),
            Some("u1")
        );
        let text = "ARG I=x\nFROM a\nARG U=u1\nUSER ${U}\n";
        assert_eq!(user(text, json!({"U": "u3"}), None).as_deref(), Some("u3"));
        assert_eq!(
            u("FROM a\nENV U1=u1\nENV U2=A${U1}B\nUSER ${U2}\n").as_deref(),
            Some("Au1B")
        );
        assert_eq!(u("FROM a\nUSER ${USERNAME}\n").as_deref(), Some("env-user"));
        assert_eq!(u("FROM a\nUSER $NOPE\n"), None);
        assert_eq!(
            u("FROM a AS arm64\nUSER arm\nFROM a AS amd64\nUSER amd\nFROM $TARGETARCH").as_deref(),
            Some("arm")
        );
        assert_eq!(
            user("FROM a AS x\nUSER u1\nFROM b\n", json!({}), Some("x")).as_deref(),
            Some("u1")
        );
    }

    #[test]
    fn build_contexts() {
        for (syntax, expected) in [
            ("docker/dockerfile", true),
            ("docker.io/docker/dockerfile:latest", true),
            ("docker/dockerfile:1.4", true),
            ("docker/dockerfile:1.4.1", true),
            ("docker/dockerfile:1", true),
            ("docker/dockerfile:2.0-labs", true),
            ("docker/dockerfile:labs", true),
            ("docker/dockerfile:1.3", false),
            ("docker/dockerfile:0.9", false),
            ("other", true),
        ] {
            let dockerfile = Dockerfile::parse(&format!("# syntax={syntax}\nFROM a"));
            assert_eq!(dockerfile.supports_build_contexts(), expected, "{syntax}");
        }
        assert!(!Dockerfile::parse("FROM a").supports_build_contexts());
    }

    // Cases from upstream's dockerfileUtils.test.ts.
    #[test]
    fn finds_base_image() {
        let b = |t: &str| base(t, json!({}), None).unwrap();
        assert_eq!(b("FROM image1\nUSER user1\n"), "image1");
        assert_eq!(b("FROM \"image1\"\n"), "image1");
        assert_eq!(
            b("FROM --platform=linux/arm64 image1 AS x\nFROM x as y\nFROM y"),
            "image1"
        );
        assert_eq!(
            b("ARG BASE=image2\nFROM ${BASE}\nARG BASE=image1\n"),
            "image2"
        );
        assert_eq!(b("ARG A=x\nARG B=${A}y\nFROM $B:1\n"), "xy:1");
        assert_eq!(
            b("ARG cloud\nFROM ${cloud:+\"mcr.example.com/\"}azure-cli:latest"),
            "azure-cli:latest"
        );
        assert_eq!(
            b("ARG cloud\nFROM ${cloud:-\"mcr.example.com/\"}azure-cli:latest"),
            "mcr.example.com/azure-cli:latest"
        );
        assert_eq!(b("FROM image-$TARGETARCH"), "image-arm64");
        assert_eq!(
            base("ARG B=a\nFROM $B", json!({"B": "b"}), None).unwrap(),
            "b"
        );
        assert_eq!(
            base("FROM a AS s1\nFROM b AS s2", json!({}), Some("s1")).unwrap(),
            "a"
        );
        assert_eq!(base("FROM a AS a", json!({}), None), None);
    }

    #[test]
    fn names_final_stage() {
        let e = |t: &str| ensure_final_stage_name(t, "dflt").unwrap();
        assert_eq!(e("FROM a AS base\nRUN x\n"), ("base".into(), None));
        assert_eq!(
            e("FROM a as base\n\n  FROM --platform=x b  # c\nRUN y\n"),
            (
                "dflt".into(),
                Some("FROM a as base\n\n  FROM --platform=x b AS dflt  # c\nRUN y\n".into())
            )
        );
        assert!(ensure_final_stage_name("RUN x", "d").is_err());
    }

    #[test]
    fn syntax_directive() {
        let text = "# syntax=docker/dockerfile:1.4\nFROM a\n";
        assert_eq!(
            Dockerfile::parse(text).syntax.as_deref(),
            Some("docker/dockerfile:1.4")
        );
        assert_eq!(strip_syntax(text), "FROM a\n");
        assert_eq!(Dockerfile::parse("# hi\n# syntax=x\nFROM a").syntax, None);
        assert_eq!(strip_syntax("FROM a\n"), "FROM a\n");
    }
}
