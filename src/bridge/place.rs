//! Where the commands of agents run. Most belong in the container, but a few need the credentials
//! of the host or change files of Git that containers can't write.

use crate::js::{str_list, Obj};
use serde_json::Value;

/// Set for what agents run on the host.
pub const AGENT_VARIABLE: &str = "DCFORGE_AGENT";
/// Of dev containers, with the list as JSON.
pub const HOST_COMMANDS_LABEL: &str = "dev.dcforge.hostCommands";
pub const DEFAULT_HOST_COMMANDS: &[&str] = &[
    "gh",
    "git push",
    "git fetch",
    "git pull",
    "git ls-remote",
    "git remote",
    "git config",
    "git worktree",
    "git submodule",
    "git gc",
    "git maintenance",
];
/// They do the same on both sides.
const NEUTRAL: &[&str] = &[
    "cd", "echo", "printf", "true", "false", ":", "test", "[", "pwd", "cat", "sleep", "exit",
];
/// They may work on the output of commands of the host.
const FILTERS: &[&str] = &[
    "head", "tail", "grep", "egrep", "sed", "awk", "jq", "wc", "sort", "uniq", "tee", "cut", "tr",
];
/// They may give arguments to commands of the host, besides the ones above.
const HELPERS: &[&str] = &["date", "basename", "dirname"];
/// The same for Git. It only reads here.
const GIT_HELPERS: &[&str] = &[
    "branch",
    "describe",
    "diff",
    "log",
    "ls-files",
    "merge-base",
    "rev-list",
    "rev-parse",
    "show",
    "status",
    "symbolic-ref",
];
/// Commands that only make sense together with others.
const STRUCTURE: &[&str] = &[
    "if", "then", "elif", "else", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "select", "function", "coproc", "{", "}", "!", "[[", "eval", "source", ".", "export", "set",
    "trap", "alias", "exec", "declare", "local", "typeset", "readonly", "unset", "setopt", "shopt",
    "builtin",
];
/// The subcommands of dcforge that can't harm other tasks.
const DCFORGE_COMMANDS: &[&str] = &["task up", "task ports", "task list", "doctor"];
const MAX_DEPTH: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Host,
    Container,
}

#[derive(Debug)]
pub enum Place {
    One(Side),
    Parts(Vec<Part>),
    /// For the user.
    Refuse(String),
}

#[derive(Debug)]
pub struct Part {
    pub side: Side,
    /// How it is joined to the part before: `&&`, `||` or `;`.
    pub joint: &'static str,
    pub text: String,
}

/// `customizations.dcforge.hostCommands`, where `...` stands for the default.
pub fn host_commands(config: &Obj) -> Vec<String> {
    let default = || DEFAULT_HOST_COMMANDS.iter().map(|&c| c.to_owned());
    let own = config
        .get("customizations")
        .map(|c| &c["dcforge"]["hostCommands"]);
    let Some(own) = own.filter(|c| c.is_array()) else {
        return default().collect();
    };
    let mut commands = Vec::new();
    for command in str_list(Some(own)) {
        match command.trim() {
            "..." => commands.extend(default()),
            "" => {}
            command => commands.push(command.to_owned()),
        }
    }
    commands
}

/// From the label of the dev container.
pub fn host_commands_of(container: &Value) -> Vec<String> {
    let label = container["Config"]["Labels"][HOST_COMMANDS_LABEL].as_str();
    let list = label.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok());
    list.unwrap_or_else(|| host_commands(&Obj::new()))
}

pub fn place(command: &str, host: &[String]) -> Place {
    let rules = Rules { host };
    rules.place(command).unwrap_or_else(Place::Refuse)
}

/// The simple commands of a flat chain, as words. None if it has other structure.
pub fn simple_commands(command: &str) -> Option<Vec<Vec<String>>> {
    let list = parse(command).ok()?;
    let mut commands = Vec::new();
    for segment in list.segments {
        if segment.background || !segment.nested.is_empty() {
            return None;
        }
        for command in segment.commands {
            let words = command.words;
            let is_plain = !command.redirects && words.iter().all(|w| !w.expands);
            let first = words.first().map(|w| w.text.as_str())?;
            if !is_plain || STRUCTURE.contains(&first) || is_assignment(first) {
                return None;
            }
            commands.push(words.into_iter().map(|w| w.text).collect());
        }
    }
    Some(commands).filter(|c: &Vec<_>| !c.is_empty())
}

/// The folders that a command changes to, if it also has other commands.
pub fn entered_folders(command: &str) -> Vec<String> {
    fn add<'a>(list: &'a List, commands: &mut Vec<&'a Command>) {
        for segment in &list.segments {
            commands.extend(&segment.commands);
            segment.nested.iter().for_each(|list| add(list, commands));
        }
    }
    // The parser does not know subshells.
    let inner = command.trim().strip_prefix('(');
    let inner = inner.and_then(|text| text.strip_suffix(')'));
    let Ok(list) = parse(inner.unwrap_or(command)) else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    add(&list, &mut commands);
    if commands.len() < 2 {
        return Vec::new();
    }
    let folder = |command: &&Command| match command.words()[..] {
        ["cd" | "pushd", folder, ..] => Some(folder.to_owned()),
        _ => None,
    };
    commands.iter().filter_map(folder).collect()
}

struct Rules<'a> {
    host: &'a [String],
}

/// What a command is.
enum Kind {
    /// With its name for people.
    Host(String),
    Neutral,
    Filter,
    Helper,
    Structure,
    Other,
}

/// Where a list has to run. None if that doesn't matter. `Err` has the text for the user.
type Need = Result<Option<Side>, String>;

impl Rules<'_> {
    fn place(&self, command: &str) -> Result<Place, String> {
        let container = Ok(Place::One(Side::Container));
        let Ok(list) = parse(command) else {
            return match self.mentioned(command) {
                Some(host) => Err(refusal(&host)),
                None => container,
            };
        };
        if list.has_structure() {
            return match self.hidden(&list) {
                Some(host) => Err(refusal(&host)),
                None => container,
            };
        }
        let mut sides = Vec::new();
        for segment in &list.segments {
            sides.push(self.segment_side(segment)?);
        }
        let Some(first) = sides.iter().find_map(|s| *s) else {
            return container;
        };
        let mut last = first;
        let sides: Vec<Side> = sides
            .into_iter()
            .map(|side| {
                last = side.unwrap_or(last);
                last
            })
            .collect();
        if sides.iter().all(|s| *s == first) {
            return Ok(Place::One(first));
        }
        // Another shell doesn't know variables, and `exit` would only end one part.
        let is_local = |command: &Command| {
            let words = command.words();
            words.iter().all(|w| is_assignment(w)) || matches!(words[0], "exit" | "return")
        };
        let mut commands = list.segments.iter().flat_map(|s| &s.commands);
        if list.is_tangled || commands.any(is_local) {
            let host = self.hidden(&list).unwrap_or_default();
            return Err(refusal(&host));
        }
        Ok(Place::Parts(join(command, &list.segments, &sides)))
    }

    fn segment_side(&self, segment: &Segment) -> Need {
        let kinds = segment.commands.iter().map(|c| self.kind(&c.words()));
        let kinds = kinds.collect::<Result<Vec<_>, _>>()?;
        let mut host = kinds.iter().find_map(|kind| match kind {
            Kind::Host(name) => Some(name.clone()),
            _ => None,
        });
        let mut other = kinds
            .iter()
            .any(|kind| matches!(kind, Kind::Other | Kind::Helper));
        for list in &segment.nested {
            match self.nested_side(list)? {
                Some(Side::Host) => host = host.or_else(|| self.hidden(list)),
                Some(Side::Container) => other = true,
                None => {}
            }
        }
        let filters = kinds.iter().any(|kind| matches!(kind, Kind::Filter));
        match host {
            Some(host) if other => Err(refusal(&host)),
            Some(_) => Ok(Some(Side::Host)),
            None if other || filters => Ok(Some(Side::Container)),
            None => Ok(None),
        }
    }

    /// Where the list of a substitution has to run.
    fn nested_side(&self, list: &List) -> Need {
        let host = self.hidden(list);
        if list.has_structure() {
            return match host {
                Some(host) => Err(refusal(&host)),
                None => Ok(Some(Side::Container)),
            };
        }
        let mut other = false;
        for segment in &list.segments {
            for command in &segment.commands {
                other |= matches!(self.kind(&command.words())?, Kind::Other);
            }
            for list in &segment.nested {
                other |= self.nested_side(list)? == Some(Side::Container);
            }
        }
        match host {
            Some(host) if other => Err(refusal(&host)),
            Some(_) => Ok(Some(Side::Host)),
            None => Ok(other.then_some(Side::Container)),
        }
    }

    /// An error if agents must not run it.
    fn kind(&self, words: &[&str]) -> Result<Kind, String> {
        let command = without_prefix(words);
        let Some(&name) = command.first() else {
            // Only variables, or only redirections.
            let is_empty = words.is_empty();
            return Ok(if is_empty { Kind::Other } else { Kind::Neutral });
        };
        if is_dcforge(name) {
            // Variables could remove what tells dcforge that this is an agent.
            let prefix = &words[..words.len() - command.len()];
            let is_plain = matches!(prefix, [] | ["time"] | ["time", "-p"]);
            if name != "dcforge" || !is_plain || !is_allowed(&command[1..]) {
                return Err(agent_refusal(command));
            }
            return Ok(Kind::Host(dcforge_name(command)));
        }
        if let Some(host) = self.host_command(command) {
            return Ok(Kind::Host(host));
        }
        let git = without_git_options(command);
        let is_git_helper = name == "git" && git.get(1).is_some_and(|c| GIT_HELPERS.contains(c));
        Ok(if NEUTRAL.contains(&name) {
            Kind::Neutral
        } else if FILTERS.contains(&name) {
            Kind::Filter
        } else if HELPERS.contains(&name) || is_git_helper {
            Kind::Helper
        } else if STRUCTURE.contains(&name) {
            Kind::Structure
        } else {
            Kind::Other
        })
    }

    /// The entry of the list for a command without prefix.
    fn host_command(&self, command: &[&str]) -> Option<String> {
        let command = without_git_options(command);
        let is_start = |entry: &&String| {
            let mut words = entry.split_whitespace();
            let mut command = command.iter();
            words.all(|w| command.next() == Some(&w))
        };
        let found = self.host.iter().find(is_start)?;
        // It runs a command of the workspace.
        let is_foreach = command.starts_with(&["git", "submodule"]) && command.contains(&"foreach");
        (!is_foreach || found.contains("foreach")).then(|| found.clone())
    }

    /// A command of the host anywhere in the list.
    fn hidden(&self, list: &List) -> Option<String> {
        let command = |command: &Command| {
            let words = command.words();
            let mut rest = &words[..];
            while let Some((_, after)) = rest
                .split_first()
                .filter(|(first, _)| STRUCTURE.contains(first))
            {
                rest = after;
            }
            if let Some(host) = self.in_words(without_prefix(rest)) {
                return Some(host);
            }
            // The text could be a command too.
            let prefix = &words[..words.len() - rest.len()];
            let is_eval = prefix.iter().any(|w| ["eval", "trap", "alias"].contains(w));
            let mut words = words.iter().filter(|_| is_eval);
            words.find_map(|w| self.mentioned(w))
        };
        list.segments.iter().find_map(|segment| {
            let own = segment.commands.iter().find_map(command);
            own.or_else(|| segment.nested.iter().find_map(|l| self.hidden(l)))
        })
    }

    /// A command of the host anywhere in a text that can't be parsed.
    fn mentioned(&self, text: &str) -> Option<String> {
        let is_end = |c: char| c.is_whitespace() || "'\"`;|&()<>{}$\\".contains(c);
        let words: Vec<&str> = text.split(is_end).filter(|w| !w.is_empty()).collect();
        (0..words.len()).find_map(|i| self.in_words(&words[i..]))
    }

    fn in_words(&self, words: &[&str]) -> Option<String> {
        if words.first().is_some_and(|w| is_dcforge(w)) {
            return Some(dcforge_name(words));
        }
        self.host_command(words)
    }
}

/// Neighbours of the same side become one part if that doesn't change which of them run.
fn join(text: &str, segments: &[Segment], sides: &[Side]) -> Vec<Part> {
    let mut parts: Vec<(Side, &'static str, usize, usize)> = Vec::new();
    for (segment, &side) in segments.iter().zip(sides) {
        match parts.last_mut() {
            Some((last, joint, _, end))
                if *last == side && (["", ";"].contains(joint) || *joint == segment.joint) =>
            {
                *end = segment.end;
            }
            _ => parts.push((side, segment.joint, segment.start, segment.end)),
        }
    }
    let parts = parts.into_iter().map(|(side, joint, start, end)| Part {
        side,
        joint,
        text: text.get(start..end).unwrap_or_default().to_owned(),
    });
    parts.collect()
}

fn refusal(host: &str) -> String {
    if host.starts_with("dcforge") {
        return format!(
            "dcforge: Agents can only run '{host}' as a separate command. The command did not run."
        );
    }
    format!("dcforge: '{host}' runs on this computer and the rest in the container, and this command can't be split. The command did not run. Run them as separate commands.")
}

pub fn agent_refusal(command: &[&str]) -> String {
    let name = dcforge_name(command);
    if DCFORGE_COMMANDS.contains(&name.trim_start_matches("dcforge ")) {
        return format!("dcforge: Agents can only run '{name}' without other options and variables. The command did not run. Ask the user to run it in a terminal.");
    }
    format!("dcforge: Agents can't run '{name}', because it can affect other tasks. The command did not run. Ask the user to run it in a terminal.")
}

/// With a relative path, it is a program of the workspace.
fn is_dcforge(name: &str) -> bool {
    name == "dcforge" || (name.starts_with('/') && name.ends_with("/dcforge"))
}

/// `dcforge` and its subcommand.
fn dcforge_name(command: &[&str]) -> String {
    let words = command.iter().skip(1);
    let words = words.take_while(|w| w.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-'));
    let words = words.take_while(|w| !w.starts_with('-'));
    let mut name = "dcforge".to_owned();
    for word in words {
        name += &format!(" {word}");
        if *word != "task" {
            break;
        }
    }
    name
}

fn is_allowed(args: &[&str]) -> bool {
    if let Some(("--help" | "-h", names)) = args.split_last().map(|(l, n)| (*l, n)) {
        let known = [
            "task",
            "up",
            "ports",
            "list",
            "rm",
            "gc",
            "pause",
            "doctor",
            "integrate",
        ];
        return names.iter().all(|n| known.contains(n));
    }
    if matches!(args, ["--version" | "-V"]) {
        return true;
    }
    let is_command = |command: &&&str| {
        let mut args = args.iter();
        command.split(' ').all(|w| args.next() == Some(&w))
    };
    let Some(command) = DCFORGE_COMMANDS.iter().find(is_command) else {
        return false;
    };
    let is_value = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric());
    let mut options = args[command.split(' ').count()..].iter();
    while let Some(&option) = options.next() {
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        let is_known = match name {
            "--json" | "--if-approved" => value.is_none(),
            "--log-level" | "--log-format" => value
                .or_else(|| options.next().copied())
                .is_some_and(is_value),
            _ => false,
        };
        if !is_known {
            return false;
        }
    }
    true
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        name.bytes().all(is_name) && name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
    })
}

/// Without variables, `time`, `command` and `env`.
fn without_prefix<'a, 'b>(mut words: &'b [&'a str]) -> &'b [&'a str] {
    while let Some((&first, rest)) = words.split_first() {
        if is_assignment(first) {
            words = rest;
            continue;
        }
        let mut after = rest;
        match first {
            "time" | "command" if rest.first() == Some(&"-p") => after = &rest[1..],
            "time" => {}
            "command" if !rest.first().is_some_and(|w| w.starts_with('-')) => {}
            "env" => {
                while let Some(option) = after.first().filter(|w| w.starts_with('-')) {
                    let count = if ["-u", "-C"].contains(option) { 2 } else { 1 };
                    after = after.get(count..).unwrap_or_default();
                }
            }
            _ => break,
        }
        if after.is_empty() {
            break;
        }
        words = after;
    }
    words
}

/// `git -C a push` as `git push`.
fn without_git_options<'a>(command: &[&'a str]) -> Vec<&'a str> {
    let mut rest = command;
    if command.first() == Some(&"git") {
        rest = &command[1..];
        while let Some(option) = rest.first().filter(|w| w.starts_with('-')) {
            let with_value = ["-C", "-c", "--git-dir", "--work-tree", "--namespace"];
            let count = if with_value.contains(option) { 2 } else { 1 };
            rest = rest.get(count..).unwrap_or_default();
        }
        return [&["git"], rest].concat();
    }
    rest.to_vec()
}

/// The shell syntax that is too much for this module.
struct Unknown;

#[derive(Default)]
struct List {
    segments: Vec<Segment>,
    /// A here-document starts after the end of its command.
    is_tangled: bool,
}

/// A pipeline.
#[derive(Default)]
struct Segment {
    joint: &'static str,
    start: usize,
    end: usize,
    commands: Vec<Command>,
    /// The lists of its substitutions.
    nested: Vec<List>,
    background: bool,
}

#[derive(Default)]
struct Command {
    words: Vec<Word>,
    redirects: bool,
}

#[derive(Default)]
struct Word {
    /// Without quotes.
    text: String,
    /// Whether the shell replaces something in it.
    expands: bool,
}

struct HereDocument {
    end: Vec<u8>,
    expands: bool,
}

impl List {
    fn has_structure(&self) -> bool {
        let is_structure = |command: &Command| {
            let words = command.words();
            let first = without_prefix(&words).first();
            first.is_some_and(|w| STRUCTURE.contains(w))
        };
        let mut segments = self.segments.iter();
        segments.any(|s| s.background || s.commands.iter().any(is_structure))
    }
}

impl Command {
    fn words(&self) -> Vec<&str> {
        self.words.iter().map(|w| w.text.as_str()).collect()
    }
}

fn parse(text: &str) -> Result<List, Unknown> {
    Parser::new(text.as_bytes(), 0).list(false)
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
    depth: usize,
    documents: Vec<HereDocument>,
    /// The substitutions of the current pipeline.
    nested: Vec<List>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a [u8], depth: usize) -> Self {
        Parser {
            text,
            at: 0,
            depth,
            documents: Vec::new(),
            nested: Vec::new(),
        }
    }

    fn rest(&self) -> &'a [u8] {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<u8> {
        self.rest().first().copied()
    }

    fn skip(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text.as_bytes());
        if found {
            self.at += text.len();
        }
        found
    }

    /// Until the end of the text, or until `)` if it is in a substitution.
    fn list(&mut self, in_substitution: bool) -> Result<List, Unknown> {
        let mut list = List::default();
        let mut segment = Segment::default();
        let mut command = Command::default();
        let mut wants_target = false;
        loop {
            while self.skip(" ") || self.skip("\t") || self.skip("\r") || self.skip("\\\n") {}
            let start = self.at;
            let Some(byte) = self.peek() else {
                if in_substitution {
                    return Err(Unknown);
                }
                break;
            };
            if byte == b'#' {
                while self.peek().is_some_and(|b| b != b'\n') {
                    self.at += 1;
                }
                continue;
            }
            if self.is_redirect() {
                if wants_target {
                    return Err(Unknown);
                }
                command.redirects = true;
                if command.words.is_empty() && segment.commands.is_empty() {
                    segment.start = start;
                }
                wants_target = !self.redirect()?;
                segment.end = self.at;
                continue;
            }
            let operators = [";;", "&&", "||", "|&", "|", ";", "&", "\n", ")", "("];
            let Some(operator) = operators.into_iter().find(|o| self.skip(o)) else {
                let is_first = command.words.is_empty() && !command.redirects;
                if is_first && segment.commands.is_empty() {
                    segment.start = start;
                }
                let word = self.word()?;
                if !std::mem::take(&mut wants_target) {
                    command.words.push(word);
                }
                segment.end = self.at;
                continue;
            };
            let is_empty = command.words.is_empty() && !command.redirects;
            if wants_target || [";;", "("].contains(&operator) {
                return Err(Unknown);
            }
            if operator == "\n" {
                let had_documents = !self.documents.is_empty();
                self.here_documents()?;
                if had_documents {
                    segment.end = self.at;
                    self.skip("\n");
                }
                // A line can end after an operator.
                if is_empty {
                    continue;
                }
            } else if is_empty && operator != ")" {
                return Err(Unknown);
            }
            if !is_empty {
                segment.commands.push(std::mem::take(&mut command));
            }
            if ["|", "|&"].contains(&operator) {
                continue;
            }
            list.is_tangled |= !self.documents.is_empty();
            segment.background = operator == "&";
            let joint = match operator {
                "&&" | "||" => operator,
                _ => ";",
            };
            self.finish(&mut list, &mut segment, joint);
            if operator == ")" {
                if !in_substitution || !self.documents.is_empty() {
                    return Err(Unknown);
                }
                return Ok(list);
            }
        }
        if wants_target {
            return Err(Unknown);
        }
        if !command.words.is_empty() || command.redirects {
            segment.commands.push(command);
        }
        self.finish(&mut list, &mut segment, ";");
        Ok(list)
    }

    /// `joint` is for the next one.
    fn finish(&mut self, list: &mut List, segment: &mut Segment, joint: &'static str) {
        if segment.commands.is_empty() {
            return;
        }
        segment.nested = std::mem::take(&mut self.nested);
        let next = Segment {
            joint,
            ..Default::default()
        };
        list.segments.push(std::mem::replace(segment, next));
    }

    /// Such as `>` and `2>&1`.
    fn is_redirect(&self) -> bool {
        let rest = self.rest();
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        matches!(rest.get(digits), Some(b'<' | b'>')) || rest.starts_with(b"&>")
    }

    /// Returns whether it doesn't need a file.
    fn redirect(&mut self) -> Result<bool, Unknown> {
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        let operators = [
            "<<<", "<<-", "<<", "&>>", "&>", ">>", ">|", ">&", "<&", "<>", "<", ">",
        ];
        let operator = operators.into_iter().find(|o| self.skip(o));
        let is_document = matches!(operator, Some("<<-" | "<<"));
        if is_document {
            while self.skip(" ") || self.skip("\t") {}
            let start = self.at;
            let end = self.word()?;
            let raw = &self.text[start..self.at];
            if raw.is_empty() {
                return Err(Unknown);
            }
            self.documents.push(HereDocument {
                end: end.text.into_bytes(),
                expands: !raw.iter().any(|b| b"'\"\\".contains(b)),
            });
        }
        Ok(is_document)
    }

    /// Reads the texts that start here. The end is before the newline.
    fn here_documents(&mut self) -> Result<(), Unknown> {
        let documents = std::mem::take(&mut self.documents);
        let count = documents.len();
        for (i, document) in documents.into_iter().enumerate() {
            let start = self.at;
            let mut end = self.text.len();
            while self.peek().is_some() {
                let line = self
                    .rest()
                    .split(|b| *b == b'\n')
                    .next()
                    .unwrap_or_default();
                let tabs = line.iter().take_while(|b| **b == b'\t').count();
                let own = line[tabs..].strip_prefix(&document.end[..]);
                // Shells also accept the end of the substitution instead of a newline.
                let is_end = own.is_some_and(|o| {
                    o.is_empty() || (self.depth > 0 && o.trim_ascii_start().starts_with(b")"))
                });
                if is_end {
                    end = self.at;
                    self.at += tabs + document.end.len();
                    break;
                }
                self.at += line.len();
                self.skip("\n");
            }
            if document.expands {
                self.expansions(&self.text[start..end])?;
            }
            if i + 1 < count {
                self.skip("\n");
            }
        }
        Ok(())
    }

    /// Finds the substitutions in a here-document.
    fn expansions(&mut self, text: &'a [u8]) -> Result<(), Unknown> {
        let mut inner = Parser::new(text, self.depth);
        while let Some(byte) = inner.peek() {
            match byte {
                b'\\' => inner.at += 2,
                b'$' => drop(inner.dollar()?),
                b'`' => inner.backquote()?,
                _ => inner.at += 1,
            }
        }
        self.nested.append(&mut inner.nested);
        Ok(())
    }

    fn word(&mut self) -> Result<Word, Unknown> {
        let mut text = Vec::new();
        let mut expands = false;
        while let Some(byte) = self.peek() {
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => {
                    break;
                }
                b'\\' => {
                    let next = self.rest().get(1).copied();
                    self.at += 2;
                    text.extend(next.filter(|b| *b != b'\n'));
                }
                b'\'' => {
                    self.at += 1;
                    let rest = self.rest();
                    let end = rest.iter().position(|b| *b == b'\'').ok_or(Unknown)?;
                    text.extend(&rest[..end]);
                    self.at += end + 1;
                }
                b'"' => {
                    self.at += 1;
                    expands |= self.quoted(&mut text)?;
                }
                b'$' => {
                    expands = true;
                    text.extend(self.dollar()?);
                    if self.peek() == Some(b'\'') {
                        self.at += 1;
                        while self.peek().ok_or(Unknown)? != b'\'' {
                            self.at += if self.peek() == Some(b'\\') { 2 } else { 1 };
                        }
                        self.at += 1;
                    }
                }
                b'`' => {
                    expands = true;
                    self.backquote()?;
                    text.extend(b"$()");
                }
                _ => {
                    expands |= b"*?[{~".contains(&byte);
                    text.push(byte);
                    self.at += 1;
                }
            }
        }
        self.at = self.at.min(self.text.len());
        Ok(Word {
            text: String::from_utf8_lossy(&text).into_owned(),
            expands,
        })
    }

    /// The rest of a text in double quotes. Returns whether the shell replaces something in it.
    fn quoted(&mut self, text: &mut Vec<u8>) -> Result<bool, Unknown> {
        let mut expands = false;
        loop {
            match self.peek().ok_or(Unknown)? {
                b'"' => {
                    self.at += 1;
                    return Ok(expands);
                }
                b'\\' => {
                    let next = self.rest().get(1).copied().ok_or(Unknown)?;
                    if !b"\\\"$`\n".contains(&next) {
                        text.push(b'\\');
                    }
                    text.extend(Some(next).filter(|b| *b != b'\n'));
                    self.at += 2;
                }
                b'$' => {
                    expands = true;
                    text.extend(self.dollar()?);
                }
                b'`' => {
                    expands = true;
                    self.backquote()?;
                    text.extend(b"$()");
                }
                byte => {
                    text.push(byte);
                    self.at += 1;
                }
            }
        }
    }

    /// Something that starts with `$`. Returns a text for it.
    fn dollar(&mut self) -> Result<&'static [u8], Unknown> {
        if self.skip("$((") {
            self.balanced(b'(', b')', 2)?;
            return Ok(b"$()");
        }
        if self.skip("${") {
            self.balanced(b'{', b'}', 1)?;
            return Ok(b"$()");
        }
        if self.skip("$(") {
            let mut inner = Parser::new(self.text, self.deeper()?);
            inner.at = self.at;
            let list = inner.list(true)?;
            self.at = inner.at;
            self.nested.push(list);
            return Ok(b"$()");
        }
        self.at += 1;
        Ok(b"$")
    }

    fn deeper(&self) -> Result<usize, Unknown> {
        let depth = self.depth + 1;
        Some(depth).filter(|d| *d <= MAX_DEPTH).ok_or(Unknown)
    }

    /// Skips an arithmetic expression or a parameter. Commands in them are too much.
    fn balanced(&mut self, open: u8, close: u8, mut depth: usize) -> Result<(), Unknown> {
        while depth > 0 {
            let byte = self.peek().ok_or(Unknown)?;
            if b"`'\"\\".contains(&byte) || self.rest().starts_with(b"$(") {
                return Err(Unknown);
            }
            if byte == open {
                depth += 1;
            } else if byte == close {
                depth -= 1;
            }
            self.at += 1;
        }
        Ok(())
    }

    fn backquote(&mut self) -> Result<(), Unknown> {
        self.at += 1;
        let mut text = Vec::new();
        loop {
            match self.peek().ok_or(Unknown)? {
                b'`' => break,
                b'\\' => {
                    let next = self.rest().get(1).copied().ok_or(Unknown)?;
                    if !b"`\\$".contains(&next) {
                        text.push(b'\\');
                    }
                    text.push(next);
                    self.at += 2;
                }
                byte => {
                    text.push(byte);
                    self.at += 1;
                }
            }
        }
        self.at += 1;
        let list = Parser::new(&text, self.deeper()?).list(false)?;
        self.nested.push(list);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TEXT: &str =
        "git add -A && git commit -m \"$(cat <<'EOF'\nfix: git push isn't run (yet)\nEOF\n)\"";
    const PR: &str =
        "gh pr create --title x --body \"$(cat <<'EOF'\nRun `npm test` && enjoy\nEOF\n)\"";
    const CASES: [(&str, &str); 76] = [
        ("cargo test", "container"),
        ("git commit -am x", "container"),
        ("git push -u origin HEAD", "host"),
        ("cd sub && git push", "host"),
        ("git push 2>&1 | tail -5", "host"),
        ("gh pr view 3 --json title | jq .title", "host"),
        ("cargo test && git push", "container host"),
        (
            "git fetch origin && git rebase origin/main",
            "host container",
        ),
        (TEXT, "container"),
        (PR, "host"),
        (
            "git add . && git commit -m 'gh push' && git push && gh pr create --fill",
            "container host",
        ),
        ("git -C ../x --no-pager fetch", "host"),
        ("git -c a.b=c push", "host"),
        ("echo 'git push'", "container"),
        ("grep -r 'gh ' .", "container"),
        ("for r in a b; do git push $r; done", "refuse"),
        ("V=$(gh api x) && npm test $V", "refuse"),
        ("npm run release | gh release create -F -", "refuse"),
        ("gh auth token | docker login --password-stdin", "refuse"),
        ("(cd a; git push)", "refuse"),
        ("git push &", "refuse"),
        ("GH_TOKEN=x gh api y", "host"),
        ("sh -c 'git push'", "container"),
        ("git commit -m \"push\" ; echo done", "container"),
        ("ls\ngit fetch\nnpm ci", "container host container"),
        ("TAG=v1; cargo build; git push origin $TAG", "refuse"),
        ("git log --oneline | head -3", "container"),
        ("./gh-tool run", "container"),
        ("git remote -v && git status", "host container"),
        ("time git push", "host"),
        // Other structure without a command of the host.
        ("for f in *; do echo $f; done", "container"),
        ("(cd a && make) & wait", "container"),
        ("if [ -f x ]; then git commit -m 'like gh'; fi", "container"),
        ("echo \"unbalanced", "container"),
        ("git push \"unbalanced", "refuse"),
        ("if true; then git push; fi", "refuse"),
        ("eval 'git push'", "refuse"),
        ("if true; then eval 'git push'; fi", "refuse"),
        ("cargo run & git push", "refuse"),
        ("export A=1 && git push", "refuse"),
        ("cat <(git fetch)", "refuse"),
        // Here-documents are only text.
        ("cat > a.md <<'EOF'\ngit push && (gh\nEOF", "container"),
        ("cat > a.md <<-E\n\tgit push\n\tE\nls", "container"),
        ("gh issue create -F - <<'EOF'\nit's `npm test`\nEOF", "host"),
        ("cat <<EOF\n$(gh api x)\nEOF", "host"),
        ("cat <<'EOF' && npm ci && git push\na\nEOF", "refuse"),
        ("cat <<'EOF'", "container"),
        ("grep x <<<'git push'", "container"),
        // What a command of the host contains runs there too.
        ("git push origin \"$(git branch --show-current)\"", "host"),
        ("B=$(git rev-parse HEAD); gh api x/$B", "host"),
        ("gh pr create --body \"$(npm test)\"", "refuse"),
        ("gh pr create --body \"`npm test`\"", "refuse"),
        ("gh pr create -F - <<EOF\n$(npm test)\nEOF", "refuse"),
        ("npm test $(gh api x)", "refuse"),
        ("echo \"$(gh api x)\" && npm test", "host container"),
        ("sleep $((2 * 3)); gh run view ${ID:-a b}", "host"),
        // Splitting would change what these do.
        ("git push || exit 1; cargo test", "refuse"),
        ("FOO=1 cargo test && git push", "container host"),
        ("git push # and npm test", "host"),
        ("git push &> log; cat log", "host"),
        ("env -u A B=c gh api x", "host"),
        ("env npm test", "container"),
        ("git", "container"),
        ("", "container"),
        ("git push 2>/dev/null || true", "host"),
        ("cd /tmp && ls", "container"),
        ("git push &&\n npm ci", "host container"),
        ("git push \\\n  origin", "host"),
        ("> git", "container"),
        ("git push > npm", "host"),
        ("dcforge task up && cargo test", "host container"),
        ("dcforge task ports --json | jq .", "host"),
        ("target/debug/dcforge task gc", "container"),
        // It runs a command of the workspace.
        ("git submodule foreach 'npm ci'", "container"),
        ("git submodule --quiet foreach npm ci", "container"),
        ("git submodule update", "host"),
    ];

    fn defaults() -> Vec<String> {
        host_commands(&Obj::new())
    }

    fn shown(place: &Place) -> String {
        let side = |side: &Side| match side {
            Side::Host => "host",
            Side::Container => "container",
        };
        match place {
            Place::One(s) => side(s).to_owned(),
            Place::Parts(parts) => {
                let sides: Vec<_> = parts.iter().map(|p| side(&p.side)).collect();
                sides.join(" ")
            }
            Place::Refuse(_) => "refuse".into(),
        }
    }

    #[test]
    fn places_commands() {
        for (command, expected) in CASES {
            assert_eq!(shown(&place(command, &defaults())), expected, "{command}");
        }
    }

    fn parts(command: &str) -> Vec<(&'static str, String)> {
        let Place::Parts(parts) = place(command, &defaults()) else {
            panic!("{command}");
        };
        parts.into_iter().map(|p| (p.joint, p.text)).collect()
    }

    #[test]
    fn parts_keep_their_text() {
        let expected = [
            ("", "cargo test".to_owned()),
            ("&&", "git push -u origin 'a b'".to_owned()),
            (";", "ls".to_owned()),
        ];
        assert_eq!(
            parts("cargo test && git push -u origin 'a b'; ls"),
            expected
        );
        let expected = [
            ("", "make > ü <<E\nx\nE".to_owned()),
            (";", "git push".to_owned()),
        ];
        assert_eq!(parts("make > ü <<E\nx\nE\ngit push"), expected);
    }

    /// In `a && b || c`, `c` also runs if `a` fails.
    #[test]
    fn parts_keep_their_order() {
        let joints = |command| -> Vec<_> { parts(command) };
        let texts = |list: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
            list.iter().map(|(j, t)| (*j, (*t).to_owned())).collect()
        };
        assert_eq!(
            joints("git push && make a || make b"),
            texts(&[("", "git push"), ("&&", "make a"), ("||", "make b")])
        );
        assert_eq!(
            joints("git push && make a; make b"),
            texts(&[("", "git push"), ("&&", "make a"), (";", "make b")])
        );
        assert_eq!(
            joints("git push && make a && make b"),
            texts(&[("", "git push"), ("&&", "make a && make b")])
        );
        assert_eq!(
            joints("git push; make a || make b"),
            texts(&[("", "git push"), (";", "make a || make b")])
        );
    }

    #[test]
    fn list_can_be_changed() {
        let list = |commands: serde_json::Value| {
            let config = json!({"customizations": {"dcforge": {"hostCommands": commands}}});
            host_commands(config.as_object().unwrap())
        };
        let shown = |command, commands| shown(&place(command, &list(commands)));
        assert_eq!(shown("aws s3 ls", json!(["...", "aws"])), "host");
        assert_eq!(shown("git push", json!(["...", "aws"])), "host");
        assert_eq!(shown("git push", json!(["gh"])), "container");
        assert_eq!(shown("gh api x", json!([])), "container");
        assert_eq!(defaults(), DEFAULT_HOST_COMMANDS);
    }

    #[test]
    fn dcforge_commands() {
        for ok in [
            "dcforge task up",
            "dcforge task ports",
            "dcforge task list --json",
            "dcforge doctor",
            "dcforge --version",
            "time dcforge task up",
            "time -p dcforge task up",
            "dcforge task gc --help",
            "dcforge task up --log-level debug --log-format=json",
        ] {
            let is_host = |list: &[String]| matches!(place(ok, list), Place::One(Side::Host));
            assert!(is_host(&defaults()) && is_host(&[]), "{ok}");
        }
        for no in [
            "dcforge task rm",
            "dcforge task rm --task 0123456789ab",
            "dcforge task gc",
            "dcforge task pause",
            "dcforge integrate claude --remove",
            "dcforge task up --workspace-folder ../b",
            "dcforge up",
            "/opt/bin/dcforge task gc",
            "DCFORGE_AGENT= dcforge task up",
            "env -u CLAUDECODE dcforge task up",
            "true && dcforge task gc",
            "dcforge task gc | tail",
            "dcforge task up $X",
            "dcforge task up --log-level $X",
            "dcforge exec sh --help",
            "(dcforge task gc)",
            "if true; then dcforge task gc; fi",
            "git push $(dcforge task gc)",
            "git push `dcforge task gc`",
            "\"dcforge\" task gc",
            "dcf\\orge task gc",
            "command dcforge task gc",
            "time DCFORGE_AGENT= dcforge task up",
            "time env -u DCFORGE_AGENT dcforge task up",
            "time -p A=b dcforge task up",
        ] {
            for list in [defaults(), vec!["dcforge".into()], Vec::new()] {
                assert!(matches!(place(no, &list), Place::Refuse(_)), "{no}");
            }
        }
        let Place::Refuse(text) = place("dcforge task rm --task x", &defaults()) else {
            panic!();
        };
        assert_eq!(text, "dcforge: Agents can't run 'dcforge task rm', because it can affect other tasks. The command did not run. Ask the user to run it in a terminal.");
    }

    #[test]
    fn explains_refusals() {
        let Place::Refuse(text) = place("npm x | git -C a push", &defaults()) else {
            panic!();
        };
        assert_eq!(text, "dcforge: 'git push' runs on this computer and the rest in the container, and this command can't be split. The command did not run. Run them as separate commands.");
    }

    #[test]
    fn simple() {
        let words = |command| -> Option<Vec<Vec<String>>> { simple_commands(command) };
        let expected = vec![vec!["ls".to_owned()], vec!["touch".into(), "x y".into()]];
        assert_eq!(words("ls && touch 'x y'"), Some(expected.clone()));
        assert_eq!(words("ls | touch \"x y\"\n"), Some(expected));
        for other in [
            "echo $(touch x)",
            "echo $HOME",
            "ls > a",
            "A=1 ls",
            "ls &",
            "(ls)",
            "if true; then ls; fi",
            "cat <<E\nE",
            "'",
            "",
        ] {
            assert_eq!(words(other), None, "{other}");
        }
    }

    #[test]
    fn never_panics() {
        let deep = ["$(", "\"$(", "`", "${", "$((", "<<E\n$("].map(|s| s.repeat(20_000));
        let others = [
            "ü'",
            "\\",
            "<<",
            "a <<'",
            "&>",
            "2>",
            "ü\"ü$(ü",
            "$'\\'",
            "|",
            "&& a",
        ];
        let cases = CASES.iter().map(|(c, _)| *c).chain(others);
        for command in cases.chain(deep.iter().map(String::as_str)) {
            let ends = command.char_indices().map(|(i, _)| i).take(300);
            for end in ends.chain([command.len()]) {
                place(&command[..end], &defaults());
                simple_commands(&command[..end]);
            }
        }
    }

    /// The daemon uses it, and a panic would end that.
    #[test]
    fn takes_any_text() {
        const PIECES: &[&str] = &[
            "git push",
            "gh",
            "dcforge task rm",
            "make",
            "cd ü",
            " ",
            "\n",
            "'",
            "\"",
            "\\",
            "`",
            "$(",
            "${",
            ")",
            "}",
            "(",
            "{",
            "&&",
            "||",
            "|",
            ";",
            "&",
            "<<E",
            "<<-'E'",
            "E",
            "<(",
            ">",
            ">&",
            "#",
            "=",
            "[[",
            "]]",
            "if",
            "fi",
            "case x in",
            "esac",
            "$((",
            "))",
            "é",
            "\0",
            "for i in",
            "do",
            "done",
            "eval",
        ];
        let host = host_commands(&Obj::new());
        let mut state: u64 = 1;
        let mut random = |max: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % max
        };
        for _ in 0..50_000 {
            let text: String = (0..random(12))
                .map(|_| PIECES[random(PIECES.len())])
                .collect();
            let _ = (place(&text, &host), simple_commands(&text));
        }
        for piece in PIECES {
            let _ = place(&piece.repeat(20_000), &host);
        }
    }
}
