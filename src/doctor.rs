//! `dcforge doctor`: looks for what keeps task environments from working. It changes nothing.

use crate::bridge::{self, Channel};
use crate::cli::{exit_code, print_result};
use crate::config::Location;
use crate::docker::Docker;
use crate::error::Error;
use crate::integrate::repos::{self, Enabled, Repo};
use crate::integrate::{self, Trust};
use crate::js::Obj;
use crate::options::Args;
use crate::task::{approval, protect, Task};
use crate::{host_share, paths, worktree};
use serde_json::{json, Value};
use std::process::{Command, ExitCode, Stdio};

struct Check {
    name: &'static str,
    status: &'static str,
    message: String,
    /// What the user can do.
    fix: String,
}

impl Check {
    fn new(name: &'static str, status: &'static str, message: &str, fix: &str) -> Self {
        Check {
            name,
            status,
            message: message.to_owned(),
            fix: fix.to_owned(),
        }
    }

    fn ok(name: &'static str, message: &str) -> Self {
        Check::new(name, "ok", message, "")
    }

    /// Not necessary, or not possible because of another problem.
    fn skipped(name: &'static str, message: &str) -> Self {
        Check::new(name, "skipped", message, "")
    }

    fn warning(name: &'static str, message: &str, fix: &str) -> Self {
        Check::new(name, "warning", message, fix)
    }

    fn error(name: &'static str, message: &str, fix: &str) -> Self {
        Check::new(name, "error", message, fix)
    }

    fn to_json(&self) -> Value {
        json!({
            "check": self.name,
            "status": self.status,
            "message": self.message,
            "fix": self.fix,
        })
    }
}

fn is_good(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.status != "error")
}

fn to_text(checks: &[Check]) -> String {
    let width = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    let mut text = String::new();
    for check in checks {
        let start = format!("{:9}{:width$}  ", check.status, check.name);
        let indent = " ".repeat(start.len());
        let lines = check.message.lines().chain(check.fix.lines());
        for (index, line) in lines.enumerate() {
            let start = if index == 0 { &start } else { &indent };
            text += &format!("{start}{line}\n");
        }
    }
    text
}

pub fn run(args: &Args) -> ExitCode {
    let folder = args.path("workspace-folder").unwrap_or_else(paths::cwd);
    let checks = checks(&folder, args);
    let is_printed = if args.bool("json") {
        let checks: Vec<_> = checks.iter().map(Check::to_json).collect();
        print_result(&json!({"checks": checks}))
    } else {
        print!("{}", to_text(&checks));
        true
    };
    exit_code(is_printed && is_good(&checks))
}

fn checks(folder: &str, args: &Args) -> Vec<Check> {
    let folder = &std::fs::canonicalize(folder)
        .map_or_else(|_| folder.to_owned(), |f| f.to_string_lossy().into_owned());
    let enabled = repos::enabled(folder);
    let docker = match &enabled {
        Enabled::Yes(repo) if args.text("docker-path").is_none() => bridge::docker(repo),
        _ => args.docker(&Location::default(), &Obj::new()),
    };
    let base = bridge::configured_folder(folder);
    let task = Task::resolve(&base, None).ok();
    let (version, has_docker) = check_docker(&docker);
    let mut checks = vec![
        version,
        check_compose(&docker, has_docker, task.as_ref()),
        check_share(&docker, folder),
        check_enabled(&enabled),
        check_approval(&docker, task.as_ref()),
        check_helper(&docker, has_docker),
    ];
    checks.extend(check_tools(folder));
    checks.push(check_channel(folder, &enabled, has_docker));
    checks.push(check_git(folder));
    checks
}

fn check_docker(docker: &Docker) -> (Check, bool) {
    const NAME: &str = "docker";
    match docker.capture(&["version", "--format", "{{.Server.Version}}"]) {
        Ok(version) => {
            let text = format!("Version {}.", version.trim());
            (Check::ok(NAME, &text), true)
        }
        Err(e) => {
            let text = format!("'{}' does not work: {}", docker.path, reason(&e));
            let fix = "Install and start Docker, or set the program with --docker-path.";
            (Check::error(NAME, &text, fix), false)
        }
    }
}

/// The output of a program is more useful than its exit code.
fn reason(e: &Error) -> String {
    match e.output.trim() {
        "" => e.to_string(),
        output => output.to_owned(),
    }
}

fn check_compose(docker: &Docker, has_docker: bool, task: Option<&Task>) -> Check {
    const NAME: &str = "compose";
    if !has_docker {
        return Check::skipped(NAME, "It needs Docker.");
    }
    let Err(e) = docker.check_compose_for_tasks() else {
        return Check::ok(NAME, "Docker Compose can be used for tasks.");
    };
    let config = task.and_then(|task| task.location().load().ok()?);
    let is_used = config.is_some_and(|c| c.config.raw.contains_key("dockerComposeFile"));
    let text = if e.message.contains("2.24.4") {
        e.to_string()
    } else {
        format!("Docker Compose was not found: {}", reason(&e))
    };
    let fix = "Install the plugin of Docker for Compose, version 2.24.4 or later.";
    if is_used {
        return Check::error(NAME, &text, fix);
    }
    Check::warning(
        NAME,
        &format!("{text}\nThis configuration does not use it."),
        fix,
    )
}

fn check_share(docker: &Docker, folder: &str) -> Check {
    const NAME: &str = "workspace-shared";
    if !cfg!(target_os = "macos") {
        return Check::skipped(NAME, "Only for macOS.");
    }
    match host_share::check_workspace(folder, docker) {
        Ok(()) => Check::ok(NAME, "Containers can use the folder."),
        Err(e) => Check::error(NAME, &e.to_string(), "Move the folder, or share it."),
    }
}

fn check_enabled(enabled: &Enabled) -> Check {
    const NAME: &str = "enabled";
    match enabled {
        Enabled::No => Check::skipped(
            NAME,
            "No tool uses task environments in this repository. 'dcforge integrate' changes that.",
        ),
        Enabled::Yes(repo) => Check::ok(NAME, &format!("For {}.", repo.tools.join(" and "))),
        Enabled::Broken(text) => {
            let fix = "Run 'dcforge integrate' for each tool again, or with --remove.";
            Check::error(NAME, text, fix)
        }
    }
}

fn check_approval(docker: &Docker, task: Option<&Task>) -> Check {
    const NAME: &str = "approved";
    let Some(task) = task else {
        return Check::skipped(NAME, "There is no dev container configuration.");
    };
    match approval::hint(task, &approval::fingerprint(task, docker)) {
        None => Check::ok(NAME, "Agents can use the dev container configuration."),
        Some(hint) => Check::warning(
            NAME,
            &hint,
            "Until then new sessions don't create or change the environment.",
        ),
    }
}

fn check_helper(docker: &Docker, has_docker: bool) -> Check {
    const NAME: &str = "helper-image";
    if !has_docker {
        return Check::skipped(NAME, "It needs Docker.");
    }
    if protect::has_helper(docker) {
        return Check::ok(NAME, "The image that protects the files of Git is there.");
    }
    Check::warning(
        NAME,
        "The image that protects the files of Git is missing.",
        "'dcforge task up' pulls it. That needs a network connection.",
    )
}

/// The settings of the tools, and their sandboxes.
fn check_tools(folder: &str) -> Vec<Check> {
    let state = repos::state(folder).ok();
    let is_used = |tool: &str| {
        let tools = state.as_ref().map(|s| &s.tools);
        tools.is_some_and(|tools| tools.iter().any(|t| t == tool))
    };
    let mut checks = Vec::new();
    let mut blocked = Vec::new();
    let mut is_blocked = false;
    for tool in ["claude", "codex"] {
        let Some(state) = state.as_ref().filter(|_| is_used(tool)) else {
            checks.push(Check::skipped(tool, "Not integrated in this repository."));
            continue;
        };
        let fix = format!("Run 'dcforge integrate {tool}' again.");
        let health = match integrate::health(tool, state) {
            Ok(health) => health,
            Err(e) => {
                checks.push(Check::error(tool, &e.to_string(), &fix));
                continue;
            }
        };
        if let Some(text) = health.blocked {
            is_blocked = true;
            blocked.push((text, fix.clone()));
        }
        blocked.extend(
            health
                .sandbox_steps
                .into_iter()
                .map(|step| (step, "Change the settings of Codex.".to_owned())),
        );
        checks.push(match (&health.problems[..], health.trust) {
            ([], Trust::Yes) => Check::ok(tool, "The settings are complete."),
            ([], Trust::No(step)) => {
                Check::error(tool, "Codex does not run the hooks of dcforge.", &step)
            }
            ([], Trust::Unknown(step)) => {
                Check::warning(tool, "It is not known whether Codex runs the hooks.", &step)
            }
            (problems, _) => Check::error(tool, &problems.join("\n"), &fix),
        });
    }
    const NAME: &str = "sandbox";
    checks.push(if !["claude", "codex"].into_iter().any(is_used) {
        Check::skipped(NAME, "No tool is integrated in this repository.")
    } else if blocked.is_empty() {
        Check::ok(NAME, "Commands of agents can reach the environment.")
    } else {
        let (texts, mut fixes): (Vec<_>, Vec<_>) = blocked.into_iter().unzip();
        fixes.dedup();
        let status = if is_blocked { "error" } else { "warning" };
        Check::new(NAME, status, &texts.join("\n"), &fixes.join("\n"))
    });
    checks
}

fn check_channel(folder: &str, enabled: &Enabled, has_docker: bool) -> Check {
    const NAME: &str = "channel";
    let Enabled::Yes(repo) = enabled else {
        return Check::skipped(NAME, "The repository is not integrated.");
    };
    if !has_docker {
        return Check::skipped(NAME, "It needs Docker.");
    }
    match channel(folder, repo) {
        Ok(check) => check,
        Err(e) => {
            let fix = "Run 'dcforge task up' in a terminal.";
            Check::error(NAME, &e.to_string(), fix)
        }
    }
}

fn channel(folder: &str, repo: &Repo) -> crate::error::Result<Check> {
    const NAME: &str = "channel";
    Ok(match bridge::check_channel(folder, repo)? {
        Channel::NotCreated => {
            Check::skipped(NAME, "The environment of this folder has not been created.")
        }
        Channel::NotRunning => Check::skipped(NAME, "The environment is not running."),
        Channel::Works(time) => {
            Check::ok(NAME, &format!("A command takes {} ms.", time.as_millis()))
        }
    })
}

fn check_git(folder: &str) -> Check {
    const NAME: &str = "git";
    let Some((root, _)) = worktree::repository(folder) else {
        return Check::warning(
            NAME,
            "The folder is not in a Git repository.",
            "Task environments of agents need one.",
        );
    };
    let mut command = Command::new("git");
    command.args([
        "-C",
        &root,
        "config",
        "--type=bool",
        "--get",
        "commit.gpgSign",
    ]);
    let output = command.stdin(Stdio::null()).stderr(Stdio::null()).output();
    let mut problems = Vec::new();
    if output.is_ok_and(|o| o.stdout.starts_with(b"true")) {
        problems.push((
            "You sign your commits, but those in containers are not signed.",
            "Sign them afterwards, for example with 'git rebase --force-rebase' on this computer.",
        ));
    }
    if std::path::Path::new(&root).join(".git").is_dir() {
        problems.push((
            "This is the main checkout. If Git on this computer changes its configuration, containers can write to that for a moment, until it is protected again.",
            "Use a linked worktree for tasks ('git worktree add').",
        ));
    }
    if problems.is_empty() {
        return Check::ok(NAME, "This is a linked worktree.");
    }
    let (texts, fixes): (Vec<_>, Vec<_>) = problems.into_iter().unzip();
    Check::warning(NAME, &texts.join("\n"), &fixes.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_checks_for_people() {
        let checks = [
            Check::ok("docker", "Version 27."),
            Check::error("codex", "No hook.", "Run it."),
            Check::skipped("channel", "No environment."),
            Check::warning("git", "It signs.", "Don't."),
        ];
        let expected = "ok       docker   Version 27.\n\
            error    codex    No hook.\n                  Run it.\n\
            skipped  channel  No environment.\n\
            warning  git      It signs.\n                  Don't.\n";
        assert_eq!(to_text(&checks), expected);
        assert!(!is_good(&checks) && is_good(&checks[2..]));
        let value = checks[1].to_json();
        assert_eq!(
            value.to_string(),
            r#"{"check":"codex","status":"error","message":"No hook.","fix":"Run it."}"#
        );
    }
}
