//! Scripts that complete commands, options and their values in shells.

use crate::hint::program;
use crate::options::{self, CommandInfo};

/// The values for options that take one of several.
fn choices(command: &CommandInfo) -> impl Iterator<Item = (&'static str, String)> {
    let options = command.options().into_iter();
    options
        .filter(|o| !o.2.is_empty())
        .map(|(name, _, values)| (name, values.join(" ")))
}

fn names(prefix: &str) -> String {
    let names = options::commands().filter_map(|c| c.name.strip_prefix(prefix));
    let mut names: Vec<&str> = names.map(|n| n.split(' ').next().unwrap_or(n)).collect();
    names.dedup();
    names.join(" ")
}

/// Also used by zsh, which can run completions for bash.
fn bash() -> String {
    let (mut options, mut values) = (String::new(), String::new());
    for command in options::commands() {
        let flags = command.options().into_iter();
        let flags: Vec<String> = flags.map(|o| format!("--{}", o.0)).collect();
        options += &format!("    '{}') words='{}' ;;\n", command.name, flags.join(" "));
        for (name, choices) in choices(command) {
            let line = format!("    --{name}) words='{choices}' ;;\n");
            if !values.contains(&line) {
                values += &line;
            }
        }
    }
    let (program, name) = (program(), program().replace('-', "_"));
    let all = names("");
    let groups = options::GROUPS.join("|");
    let mut subcommands = String::new();
    for group in options::GROUPS {
        let names = names(&format!("{group} "));
        subcommands += &format!("      '{group} ') words='{names}' ;;\n");
    }
    format!(
        r#"_{name}() {{
  local current=${{COMP_WORDS[COMP_CWORD]}} previous=${{COMP_WORDS[COMP_CWORD-1]}}
  local command= group= words= word i
  for ((i = 1; i < COMP_CWORD; i++)); do
    word=${{COMP_WORDS[i]}}
    case $word in
    -*) continue ;;
    esac
    [ -n "$group" ] && command=$group$word && break
    case $word in
    {groups}) group="$word " ;;
    *) case " {all} " in
      *" $word "*) command=$word; break ;;
      esac ;;
    esac
  done
  case $previous in
{values}    --*folder|--config|--override-config|--*-file|--*-path)
      COMPREPLY=($(compgen -f -- "$current")); return ;;
  esac
  if [ -z "$words" ]; then
    case $command in
    '') case $group in
{subcommands}      *) words='{all} --help --version' ;;
      esac ;;
{options}    esac
  fi
  COMPREPLY=($(compgen -W "$words" -- "$current"))
}}
complete -o default -F _{name} {program}
"#
    )
}

fn fish() -> String {
    let program = program();
    let quote = |text: &str| text.replace('\\', "\\\\").replace('\'', "\\'");
    let mut script = format!("complete -c {program} -n __fish_use_subcommand -f\n");
    for command in options::commands() {
        let about = quote(command.about);
        let condition = match command.name.split_once(' ') {
            None => {
                script += &format!(
                    "complete -c {program} -n __fish_use_subcommand -a {} -d '{about}'\n",
                    command.name
                );
                format!(
                    "__fish_seen_subcommand_from {}; and not __fish_seen_subcommand_from {}",
                    command.name,
                    options::GROUPS.join(" ")
                )
            }
            Some((group, name)) => {
                let seen = format!("__fish_seen_subcommand_from {group}");
                script += &format!("complete -c {program} -n '{seen}; and test (count (commandline -opc)) -eq 2' -f -a {name} -d '{about}'\n");
                format!("{seen}; and __fish_seen_subcommand_from {name}")
            }
        };
        for (name, help, values) in command.options() {
            let values = if values.is_empty() {
                String::new()
            } else {
                format!(" -x -a '{}'", values.join(" "))
            };
            let help = quote(help.split(". ").next().unwrap_or(help));
            script +=
                &format!("complete -c {program} -n '{condition}' -l {name} -d '{help}'{values}\n");
        }
    }
    for group in options::GROUPS {
        script += &format!(
            "complete -c {program} -n __fish_use_subcommand -a {group} -d 'Commands for {group}'\n"
        );
    }
    script
}

pub fn script(shell: &str) -> Option<String> {
    match shell {
        "bash" => Some(bash()),
        "zsh" => Some(format!(
            "autoload -U +X bashcompinit && bashcompinit\n{}",
            bash()
        )),
        "fish" => Some(fish()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes the last word with the script for bash.
    fn complete(words: &[&str]) -> Vec<String> {
        let test = format!(
            "{}\nCOMP_WORDS=(\"$@\"); COMP_CWORD=$(($# - 1)); _devcontainer; printf '%s\\n' \"${{COMPREPLY[@]}}\"",
            bash()
        );
        let output = std::process::Command::new("bash")
            .args(["-c", &test, "bash", "devcontainer"])
            .args(words)
            .output()
            .unwrap();
        assert!(output.stderr.is_empty(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn completes_in_bash() {
        assert_eq!(complete(&["port"]), ["port-forward"]);
        assert_eq!(complete(&["templates", "ap"]), ["apply"]);
        assert_eq!(
            complete(&["templates", "apply", "--template-i"]),
            ["--template-id"]
        );
        assert_eq!(
            complete(&["up", "--workspace-folder", "/x", "--build-n"]),
            ["--build-no-cache"]
        );
        assert_eq!(complete(&["up", "--log-format", ""]), ["text", "json"]);
        assert_eq!(complete(&["tas"]), ["task"]);
        assert_eq!(complete(&["task", "res"]), ["resume"]);
        assert_eq!(complete(&["task", "gc", "--dry"]), ["--dry-run"]);
        assert_eq!(complete(&["integrate", "cl"]), ["claude"]);
        assert_eq!(complete(&["integrate", "claude", "--rem"]), ["--remove"]);
        assert_eq!(complete(&["down", "--build-n"]), [""]);
    }

    #[test]
    fn knows_three_shells() {
        assert!(script("zsh").unwrap().contains("bashcompinit"));
        assert!(script("fish").unwrap().contains("-l workspace-folder"));
        assert!(script("tcsh").is_none());
    }
}
