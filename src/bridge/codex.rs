//! The commands of Codex. Its hook changes each one to `dcforge bridge codex <command>`, or refuses
//! it. Codex does not check the user's rules for a changed command, so the hook does that.

use super::place::{self, place, Place, Side};
use super::protocol::{quote, Request};
use super::{client, refuse, session};
use crate::error::{Error, Result};
use crate::integrate::repos::Enabled;
use crate::paths;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const TOOL: &str = "codex";
const BLOCKED: &str = "Codex's read-only sandbox blocks the task environment. The command did not run. If the sandbox is not read-only, 'dcforge doctor' shows what is missing.";

/// What the user's rules say about a command, from the least to the most strict.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    Allow,
    Prompt(String),
    Forbidden(String),
}

/// What the hook does with a command.
#[derive(Debug)]
pub enum HookResult {
    /// Codex goes on as without us.
    Nothing,
    /// The new input of the tool.
    Rewrite(Value),
    Deny(String),
}

/// What the hook needs to know.
struct Hook<'a> {
    dcforge: &'a str,
    /// The user's shell, which Codex uses.
    shell: &'a str,
    codex: &'a str,
    rules: &'a [String],
    /// The commands that run on the host.
    host: &'a dyn Fn() -> Result<Vec<String>>,
    /// Why `dcforge task up` needs the user.
    hint: &'a dyn Fn() -> Option<String>,
}

impl Hook<'_> {
    fn output(&self, input: &Value) -> HookResult {
        if input["tool_name"] != "Bash" {
            return HookResult::Nothing;
        }
        self.decide(&input["tool_input"])
            .unwrap_or_else(|e| HookResult::Deny(with_result(&e.to_string())))
    }

    fn decide(&self, input: &Value) -> Result<HookResult> {
        let deny = |reason: &str| Ok(HookResult::Deny(with_result(reason)));
        let Some(command) = input["command"].as_str() else {
            return deny("This version of Codex describes commands in a way that dcforge does not know. Update dcforge.");
        };
        if let Some(inner) = wrapped(command) {
            // Another hook of us was first, or the model did it to avoid the rules.
            return Ok(match self.denied_by_rules(&inner)? {
                Some(reason) => HookResult::Deny(with_result(&reason)),
                None => HookResult::Nothing,
            });
        }
        // Commands of dcforge itself also have to work without an environment.
        if matches!(place(command, &[]), Place::One(Side::Host)) {
            let hint = is_task_up(command).then(self.hint).flatten();
            return hint.map_or(Ok(HookResult::Nothing), |hint| deny(&hint));
        }
        match place(command, &(self.host)()?) {
            // Codex checks the rules, and asks the user if necessary.
            Place::One(Side::Host) => Ok(HookResult::Nothing),
            Place::One(Side::Container) => {
                if let Some(reason) = self.denied_by_rules(command)? {
                    return deny(&reason);
                }
                let mut input = input.clone();
                let ours = format!("{} bridge codex {}", quote(self.dcforge), quote(command));
                input["command"] = ours.into();
                Ok(HookResult::Rewrite(input))
            }
            Place::Parts(parts) => {
                let steps = parts.iter().enumerate().map(|(index, part)| {
                    let side = match part.side {
                        Side::Host => "On the user's computer",
                        Side::Container => "In the container",
                    };
                    format!("\n{}. {side}: {}", index + 1, part.text)
                });
                let steps: String = steps.collect();
                deny(&format!("These commands run in different places, and Codex may have to ask the user about those on their computer. The command did not run. Run them as separate commands:{steps}"))
            }
            Place::Refuse(text) => deny(&text),
        }
    }

    fn denied_by_rules(&self, command: &str) -> Result<Option<String>> {
        Ok(match check_rules(command, self.rules, self.codex, self.shell)? {
            Rule::Allow => None,
            Rule::Prompt(why) => Some(format!("Your rules want an approval for this command{why}, but Codex can't ask for it with a task environment. Ask the user to run it, or to change the rule.")),
            Rule::Forbidden(why) => Some(format!("Your rules forbid this command{why}.")),
        })
    }
}

fn with_result(reason: &str) -> String {
    let reason = reason.trim_start_matches("dcforge: ");
    if reason.contains("The command did not run.") {
        return format!("dcforge: {reason}");
    }
    format!("dcforge: {reason}\nThe command did not run.")
}

/// The command in one that we changed.
fn wrapped(command: &str) -> Option<String> {
    let mut commands = place::simple_commands(command)?;
    let words = commands.pop().filter(|_| commands.is_empty())?;
    match &words[..] {
        [program, bridge, codex, command] if bridge == "bridge" && codex == TOOL => {
            (paths::basename(program) == "dcforge").then(|| command.clone())
        }
        _ => None,
    }
}

fn is_task_up(command: &str) -> bool {
    let commands = place::simple_commands(command);
    let is_up = |words: &Vec<String>| words.iter().skip(1).take(2).eq(["task", "up"]);
    commands.map_or_else(
        || command.contains("up"),
        |commands| commands.iter().any(is_up),
    )
}

/// The strictest rule for one of the commands. Splits them like Codex does.
pub fn check_rules(command: &str, files: &[String], codex: &str, shell: &str) -> Result<Rule> {
    let is_strict = |file: &&String| {
        let text = std::fs::read_to_string(file);
        text.map_or(true, |t| t.contains("forbidden") || t.contains("prompt"))
    };
    let files: Vec<_> = files.iter().filter(is_strict).collect();
    if files.is_empty() {
        return Ok(Rule::Allow);
    }
    let whole = || vec![vec![shell.to_owned(), "-lc".into(), command.into()]];
    let commands = place::simple_commands(command).unwrap_or_else(whole);
    let mut strictest = Rule::Allow;
    for words in commands {
        let mut check = Command::new(codex);
        check.args(["execpolicy", "check"]);
        for file in &files {
            check.args(["--rules", file]);
        }
        check.arg("--").args(words);
        let output = check.stdin(Stdio::null()).output();
        let error = |why: String| {
            Error::described(format!(
                "The user's rules for Codex can't be checked: {why}"
            ))
        };
        let output = output.map_err(|e| error(format!("'{codex}' can't be started: {e}")))?;
        if !output.status.success() {
            let text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(error(text));
        }
        let answer = serde_json::from_slice(&output.stdout).map_err(|e| error(e.to_string()))?;
        let rule = parse_rule(&answer);
        strictest = strictest.max(rule.ok_or_else(|| error("The answer is not known.".into()))?);
    }
    Ok(strictest)
}

fn parse_rule(answer: &Value) -> Option<Rule> {
    let Some(decision) = answer.get("decision") else {
        return answer["matchedRules"]
            .as_array()
            .filter(|rules| rules.is_empty())
            .map(|_| Rule::Allow);
    };
    let rules = answer["matchedRules"].as_array();
    let why = rules.into_iter().flatten().find_map(|rule| {
        let rule = &rule["prefixRuleMatch"];
        let text = rule["justification"].as_str();
        text.filter(|_| rule["decision"] == *decision)
    });
    let why = why.map(|why| format!(" ({why})")).unwrap_or_default();
    match decision.as_str()? {
        "allow" => Some(Rule::Allow),
        "prompt" => Some(Rule::Prompt(why)),
        "forbidden" => Some(Rule::Forbidden(why)),
        _ => None,
    }
}

/// The files with rules that Codex could use for the folder.
fn rule_files(cwd: &str, root: &str) -> Vec<String> {
    let variable = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let home = || Some(format!("{}/.codex", variable("HOME")?));
    let own = variable("CODEX_HOME").or_else(home);
    let folders = Path::new(cwd).ancestors();
    let folders = folders.take_while(|f| f.starts_with(root));
    let projects = folders.map(|f| format!("{}/.codex", f.display()));
    let all = own.into_iter().chain(projects).chain(["/etc/codex".into()]);
    let mut files = Vec::new();
    for folder in all {
        let entries = std::fs::read_dir(format!("{folder}/rules"));
        for entry in entries.into_iter().flatten().flatten() {
            let path = entry.path().to_string_lossy().into_owned();
            if path.ends_with(".rules") && !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn shell() -> String {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    shell.unwrap_or_else(|| "/bin/sh".into())
}

/// `dcforge hook codex` before a command.
pub fn before_command(input: &Value) -> Option<Value> {
    let folder = input["cwd"].as_str().map_or_else(paths::cwd, str::to_owned);
    let folder = match input["tool_input"]["workdir"].as_str() {
        Some(own) => paths::resolve(&folder, own),
        None => folder,
    };
    let folder = std::fs::canonicalize(&folder)
        .map_or(folder, |folder| folder.to_string_lossy().into_owned());
    let result = match session::enabled(&folder, TOOL) {
        Enabled::Yes(repo) => {
            // What follows can wait for Docker.
            deny_in_time();
            let program = std::env::current_exe();
            let program = program.map_or("dcforge".into(), |p| p.to_string_lossy().into_owned());
            let hook = Hook {
                dcforge: &program,
                shell: &shell(),
                codex: "codex",
                rules: &rule_files(&folder, &repo.root),
                host: &|| client::host_commands(&folder),
                hint: &|| session::hint(&folder, &repo),
            };
            hook.output(input)
        }
        Enabled::Broken(text) if input["tool_name"] == "Bash" => {
            HookResult::Deny(with_result(&text))
        }
        Enabled::No if input["tool_name"] == "Bash" => {
            let command = input["tool_input"]["command"].as_str().unwrap_or_default();
            would_leave(input, &folder, command).map_or(HookResult::Nothing, HookResult::Deny)
        }
        _ => HookResult::Nothing,
    };
    // If the time was up, the other thread has answered and ends the process.
    if HAS_ANSWER.swap(true, Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
    output(&result)
}

/// The answer to Codex. None if it should go on as without us.
fn output(result: &HookResult) -> Option<Value> {
    let decision = match result {
        HookResult::Nothing => return None,
        HookResult::Rewrite(input) => json!({
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": input,
        }),
        HookResult::Deny(reason) => json!({
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }),
    };
    Some(json!({"hookSpecificOutput": decision}))
}

static HAS_ANSWER: AtomicBool = AtomicBool::new(false);

/// Codex runs the command on the host if the hook takes longer than its time limit of 60 seconds.
fn deny_in_time() {
    let wait = std::env::var("DCFORGE_WAIT")
        .ok()
        .and_then(|w| w.parse().ok());
    let wait = Duration::from_secs(wait.unwrap_or(45).min(45));
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        if HAS_ANSWER.swap(true, Ordering::SeqCst) {
            return;
        }
        let text = "dcforge: The task environment does not answer, or is still starting. The command did not run. Try again in a minute. If that doesn't help, the user can run 'dcforge doctor'.";
        println!(
            "{}",
            output(&HookResult::Deny(text.into())).unwrap_or_default()
        );
        std::process::exit(0);
    });
}

/// Why a command that would run on the host doesn't, although the folder is not enabled.
fn would_leave(input: &Value, folder: &str, command: &str) -> Option<String> {
    if let Some(entered) = session::entered(command, folder, TOOL) {
        return Some(format!("dcforge: {entered} is in a repository with a task environment, but this command would run on the user's computer. The command did not run. Set workdir to that folder instead of using 'cd'."));
    }
    let cwd = std::fs::canonicalize(input["cwd"].as_str()?).ok()?;
    let repo = match session::enabled(&cwd.to_string_lossy(), TOOL) {
        Enabled::Yes(repo) => repo,
        _ => return None,
    };
    let is_in_other = crate::worktree::repository(folder).is_some();
    (!is_in_other).then(|| format!("dcforge: {folder} is outside of the repository of this session, {}. The command did not run. Use a workdir in it. With 'cd', the command can use other folders of the container.", repo.root))
}

/// `dcforge bridge codex`, in the sandbox of Codex.
pub fn run(command: &str) -> ExitCode {
    let cwd = paths::cwd();
    match session::enabled(&cwd, TOOL) {
        Enabled::Yes(_) => {}
        Enabled::Broken(text) => return refuse(text),
        // The hook only starts this for folders that are enabled.
        Enabled::No => {
            return refuse(format!(
                "{cwd} is not in a repository that uses task environments."
            ))
        }
    }
    let request = Request {
        version: client::VERSION.into(),
        cwd,
        command: command.to_owned(),
        tty: client::has_terminal(),
        agent: true,
    };
    match client::run(&request) {
        Ok(finished) if finished.host.is_some() => {
            refuse("A part of this command runs on the user's computer. The command did not run. Run it without 'dcforge bridge'.")
        }
        Ok(finished) => finished.code.into(),
        Err(e) if e.message == client::BLOCKED => refuse(BLOCKED),
        Err(e) => refuse(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    /// With a program that answers like `codex execpolicy check`.
    struct Fake {
        folder: BuildFolder,
        rules: Vec<String>,
        host: Vec<String>,
        hint: Option<String>,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                folder: BuildFolder::create().unwrap(),
                rules: Vec::new(),
                host: vec!["git push".into(), "gh".into()],
                hint: None,
            }
        }

        fn path(&self, name: &str) -> String {
            self.folder.0.join(name).to_str().unwrap().to_owned()
        }

        /// The answer depends on the last word.
        fn with_rules(mut self, script: &str) -> Self {
            let file = self.path("default.rules");
            let text = "prefix_rule(pattern=[\"x\"], decision=\"forbidden\")\n";
            std::fs::write(&file, text).unwrap();
            self.rules = vec![file];
            let program = self.path("codex");
            std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&program, mode).unwrap();
            self
        }

        fn output(&self, tool: &str, input: Value) -> HookResult {
            let codex = self.path("codex");
            let hook = Hook {
                dcforge: "/opt/a b/dcforge",
                shell: "/bin/zsh",
                codex: &codex,
                rules: &self.rules,
                host: &|| Ok(self.host.clone()),
                hint: &|| self.hint.clone(),
            };
            hook.output(&json!({"tool_name": tool, "tool_input": input}))
        }

        fn bash(&self, command: &str) -> HookResult {
            self.output("Bash", json!({"command": command}))
        }

        fn denied(&self, command: &str) -> String {
            match self.bash(command) {
                HookResult::Deny(reason) => reason,
                other => panic!("{command}: {other:?}"),
            }
        }
    }

    const ANSWERS: &str = r#"
for last; do :; done
case $last in
no) echo '{"matchedRules":[{"prefixRuleMatch":{"matchedPrefix":["x"],"decision":"prompt"}},{"prefixRuleMatch":{"matchedPrefix":["x","no"],"decision":"forbidden","justification":"not that"}}],"decision":"forbidden"}' ;;
ask) echo '{"matchedRules":[{"prefixRuleMatch":{"matchedPrefix":["x"],"decision":"prompt"}}],"decision":"prompt"}' ;;
yes) echo '{"matchedRules":[{"prefixRuleMatch":{"matchedPrefix":["x"],"decision":"allow"}}],"decision":"allow"}' ;;
fail) exit 1 ;;
odd) echo odd ;;
new) echo '{"decision":"new"}' ;;
*) echo '{"matchedRules":[]}' ;;
esac"#;

    #[test]
    fn rewrites() {
        let input = json!({"command": "echo 'a  b' && make", "workdir": "/w/sub", "timeout_ms": 5});
        let HookResult::Rewrite(new) = Fake::new().output("Bash", input) else {
            panic!("not changed");
        };
        let command = r"'/opt/a b/dcforge' bridge codex 'echo '\''a  b'\'' && make'";
        let expected = json!({"command": command, "workdir": "/w/sub", "timeout_ms": 5});
        assert_eq!(new, expected);
    }

    #[test]
    fn leaves_apply_patch() {
        let result = Fake::new().output("apply_patch", json!({"command": "*** Begin Patch"}));
        assert!(matches!(result, HookResult::Nothing), "{result:?}");
        // It is not known what this would run.
        let result = Fake::new().output("Bash", json!({"command": ["make"]}));
        assert!(matches!(result, HookResult::Deny(_)), "{result:?}");
    }

    #[test]
    fn host_command_is_not_rewritten() {
        for command in [
            "git push origin x",
            "gh pr list | head",
            "dcforge task list",
        ] {
            let result = Fake::new().bash(command);
            assert!(
                matches!(result, HookResult::Nothing),
                "{command}: {result:?}"
            );
        }
    }

    #[test]
    fn mixed_is_denied_with_steps() {
        let reason = Fake::new().denied("make x && git push; ls");
        for step in [
            "1. In the container: make x",
            "2. On the user's computer: git push",
            "3. In the container: ls",
        ] {
            assert!(reason.contains(step), "{reason}");
        }
        let reason = Fake::new().denied("make $(gh pr list)");
        assert!(reason.contains("separate commands"), "{reason}");
    }

    #[test]
    fn rules_are_strictest() {
        let fake = Fake::new().with_rules(ANSWERS);
        assert!(matches!(fake.bash("x yes && make"), HookResult::Rewrite(_)));
        let reason = fake.denied("x yes; x ask | x no");
        assert!(reason.contains("not that"), "{reason}");
        assert!(fake.denied("x ask").contains("approv"));
        // Also what runs on the host is only for Codex to ask about, but not what is wrapped.
        assert!(matches!(fake.bash("git push ask"), HookResult::Nothing));
        assert!(fake
            .denied("'/opt/a b/dcforge' bridge codex 'x no'")
            .contains("not that"));
        // Like Codex, it asks about the whole text if it can't be split.
        let script = r#"for last; do :; done; [ "$5,$6,$7" = "--,/bin/zsh,-lc" ] && [ "$last" = 'for i in 1; do x; done' ] && echo '{"decision":"forbidden"}'"#;
        let fake = Fake::new().with_rules(script);
        assert!(fake.denied("for i in 1; do x; done").contains("forbid"));
    }

    #[test]
    fn rule_check_failure_denies() {
        let fake = Fake::new().with_rules(ANSWERS);
        for command in ["x fail", "x odd", "x new"] {
            assert!(
                fake.denied(command).contains("can't be checked"),
                "{command}"
            );
        }
        std::fs::remove_file(fake.path("codex")).unwrap();
        assert!(fake.denied("make").contains("can't be checked"));
        // Without such rules there is nothing to check.
        std::fs::write(&fake.rules[0], "prefix_rule(pattern=[\"x\"])\n").unwrap();
        assert!(matches!(fake.bash("make"), HookResult::Rewrite(_)));
    }

    #[test]
    fn dcforge_task_up_needs_approval() {
        let mut fake = Fake::new();
        assert!(matches!(fake.bash("dcforge task up"), HookResult::Nothing));
        fake.hint = Some("Review it.".into());
        assert!(fake.denied("dcforge task up").contains("Review it."));
        assert!(fake
            .denied("cd sub && dcforge task up")
            .contains("Review it."));
        assert!(matches!(
            fake.bash("dcforge task list"),
            HookResult::Nothing
        ));
    }

    #[test]
    fn dcforge_task_rm_is_denied() {
        for command in [
            "dcforge task rm",
            "make; dcforge task gc",
            "/x/dcforge task pause",
        ] {
            assert!(
                Fake::new().denied(command).contains("affect other tasks"),
                "{command}"
            );
        }
    }

    #[test]
    fn does_not_wrap_twice() {
        let fake = Fake::new();
        let HookResult::Rewrite(new) = fake.bash("echo 'a'; make") else {
            panic!("not changed");
        };
        let result = fake.output("Bash", new);
        assert!(matches!(result, HookResult::Nothing), "{result:?}");
        // With something else it is not ours.
        assert!(!matches!(
            fake.bash("dcforge bridge codex x; make"),
            HookResult::Nothing
        ));
    }
}
