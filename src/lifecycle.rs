//! Lifecycle commands and dotfiles, ported from upstream's `injectHeadless.ts` and `dotfiles.ts`.

use crate::container::{create_file_command, Container};
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, normalize_keys, stringify_pretty, to_js_string, Obj};
use crate::log::{Level, Log};
use crate::metadata::Metadata;
use crate::process::{self, Print};
use serde_json::{json, Value};
use std::process::{Command, Stdio};

/// Command line options for the lifecycle commands.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub skip_non_blocking: bool,
    pub prebuild: bool,
    pub stop_for_personalization: bool,
    pub skip_post_attach: bool,
    pub dotfiles_repository: Option<String>,
    pub dotfiles_install_command: Option<String>,
    pub dotfiles_target_path: String,
    pub secrets: Obj,
}

/// The commands of a hook, with names when they run in parallel.
pub fn parse_command(command: &Value) -> Vec<(Option<String>, Vec<String>)> {
    let single = |v: &Value| match v {
        Value::String(s) if !s.trim().is_empty() => {
            Some(vec!["/bin/sh".into(), "-c".into(), s.clone()])
        }
        Value::Array(a) if !a.is_empty() => Some(a.iter().map(to_js_string).collect()),
        _ => None,
    };
    match command {
        Value::Object(o) => normalize_keys(o.clone())
            .iter()
            .filter_map(|(name, c)| Some((Some(name.clone()), single(c)?)))
            .collect(),
        c => single(c).map(|c| (None, c)).into_iter().collect(),
    }
}

/// Interrupting a command does not fail the hook.
fn is_interrupted(e: &Error) -> bool {
    e.code == Some(130) || e.signal == Some(2)
}

/// Runs commands in parallel, waits for all, and returns the first error in order.
fn run_all(
    commands: Vec<(Option<String>, Vec<String>)>,
    run: impl Fn(Option<&str>, &[String]) -> Result<()> + Sync,
) -> Result<()> {
    if let [(name, command)] = commands.as_slice() {
        return run(name.as_deref(), command);
    }
    std::thread::scope(|scope| {
        let threads: Vec<_> = commands
            .iter()
            .map(|(name, command)| scope.spawn(|| run(name.as_deref(), command)))
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join()).collect();
        results
            .into_iter()
            .try_for_each(|r| r.unwrap_or_else(|_| Err(Error::new("Command thread panicked."))))
    })
}

/// Runs the `initializeCommand` on the host. Returns whether there was one.
pub fn run_initialize_command(config: &Obj, cwd: &str, log: &Log) -> Result<bool> {
    let commands = config
        .get("initializeCommand")
        .map(parse_command)
        .unwrap_or_default();
    if commands.is_empty() {
        return Ok(false);
    }
    let log = log.lifecycle();
    let run = |name: Option<&str>, command: &[String]| {
        let title = match name {
            Some(name) => format!("Running '{name}' from initializeCommand..."),
            None => "Running the initializeCommand from devcontainer.json...".into(),
        };
        log.raw(&format!("\x1b[1m{title}\x1b[0m\r\n\r\n"));
        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..]).current_dir(cwd);
        let print = if name.is_some() {
            Print::Off
        } else {
            Print::Continuous
        };
        cmd.stdin(if name.is_some() {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
        let message = format!("Command failed: {}", command.join(" "));
        let result = process::stream(&mut cmd, &log, print, &message);
        if name.is_some() {
            log.raw(result.as_ref().unwrap_or_else(|e| &e.output));
        }
        log.raw("\r\n");
        result.map(drop)
    };
    match run_all(commands, run) {
        Err(e) if is_interrupted(&e) => {
            log.raw("\r\n\x1b[1minitializeCommand interrupted.\x1b[0m\r\n\r\n");
            Ok(true)
        }
        Err(e) => Err(e.describe("The initializeCommand in the devcontainer.json failed.")),
        Ok(()) => Ok(true),
    }
}

struct Hooks<'a, 'b> {
    container: &'a mut Container<'b>,
    metadata: &'a Metadata,
    merged: &'a Obj,
    options: &'a Options,
    log: Log,
    /// Environment including secrets, probed when first needed.
    env: Option<Obj>,
}

/// Runs the lifecycle commands that have not run yet. Returns why it stopped.
pub fn run_hooks(
    container: &mut Container,
    metadata: &Metadata,
    merged: &Obj,
    options: &Options,
) -> Result<&'static str> {
    let log = container.docker.log.lifecycle();
    let mut hooks = Hooks {
        container,
        metadata,
        merged,
        options,
        log,
        env: None,
    };
    if hooks
        .container
        .options
        .container_session_data_folder
        .is_some()
    {
        hooks.env()?; // Fills the cache.
    }
    hooks.run_until_done()
}

impl Hooks<'_, '_> {
    fn env(&mut self) -> Result<Obj> {
        if self.env.is_none() {
            let mut env = self.container.remote_env(self.merged)?;
            env.extend(self.options.secrets.clone());
            self.env = Some(env);
        }
        Ok(self.env.clone().unwrap())
    }

    fn log_commands(&self) {
        let commands = |hook: &str| -> Value {
            let entries = self.metadata.config.iter();
            let commands = entries.filter_map(|e| {
                let command = get_truthy(e, hook)?;
                let origin = e.get("id").cloned();
                let origin = origin.unwrap_or_else(|| "devcontainer.json".into());
                Some(json!({"origin": origin, "command": command}))
            });
            commands.collect()
        };
        let map = json!({
            "onCreateCommand": commands("onCreateCommand"),
            "updateContentCommand": commands("updateContentCommand"),
            "postCreateCommand": commands("postCreateCommand"),
            "postStartCommand": commands("postStartCommand"),
            "postAttachCommand": commands("postAttachCommand"),
            "initializeCommand": [],
        });
        let text = stringify_pretty(&map, 4);
        let text = format!("LifecycleCommandExecutionMap: {text}");
        self.container.docker.log.write(&text, Level::Trace);
    }

    fn run_until_done(&mut self) -> Result<&'static str> {
        const NON_BLOCKING: &str = "skipNonBlocking";
        let wait_for = get_str(self.merged, "waitFor").unwrap_or("updateContentCommand");
        let skip_non_blocking = self.options.skip_non_blocking;
        let stop_after = |hook| skip_non_blocking && wait_for == hook;
        let created = self.container.created_at.clone();
        let started = self.container.started_at.clone();
        if stop_after("initializeCommand") {
            return Ok(NON_BLOCKING);
        }
        self.log_commands();
        self.run_once("onCreateCommand", &created, false)?;
        if stop_after("onCreateCommand") {
            return Ok(NON_BLOCKING);
        }
        self.run_once("updateContentCommand", &created, self.options.prebuild)?;
        if stop_after("updateContentCommand") {
            return Ok(NON_BLOCKING);
        }
        if self.options.prebuild {
            return Ok("prebuild");
        }
        self.run_once("postCreateCommand", &created, false)?;
        if stop_after("postCreateCommand") {
            return Ok(NON_BLOCKING);
        }
        self.install_dotfiles()?;
        if self.options.stop_for_personalization {
            return Ok("stopForPersonalization");
        }
        self.run_once("postStartCommand", &started, false)?;
        if stop_after("postStartCommand") {
            return Ok(NON_BLOCKING);
        }
        if !self.options.skip_post_attach {
            self.run_hook("postAttachCommand")?;
        }
        Ok("done")
    }

    /// Runs a hook if it has not run since the given time.
    fn run_once(&mut self, hook: &str, time: &Option<String>, rerun: bool) -> Result<()> {
        let changed = time.as_ref().is_some_and(|time| {
            self.container
                .update_marker(&format!(".{hook}Marker"), time)
        });
        if changed || rerun {
            self.run_hook(hook)?;
        }
        Ok(())
    }

    fn run_hook(&mut self, hook: &str) -> Result<()> {
        // Like upstream, these are not substituted with the container's environment.
        for (origin, command) in self.metadata.commands(hook) {
            let commands = parse_command(&command);
            if commands.is_empty() {
                continue;
            }
            let env = self.env()?;
            let progress = format!("Running {hook}...");
            let (target, log) = (&self.container.target, &self.log);
            log.raw(&format!(
                "\x1b[1mRunning the {hook} from {origin}...\x1b[0m\r\n\r\n"
            ));
            let result = run_all(commands, |name, command| {
                log.progress(&progress, "running", Some(&display_command(command)));
                let title = name.map_or_else(|| hook.to_owned(), |n| format!("{n} of {hook}"));
                let print = if name.is_some() {
                    Print::Off
                } else {
                    Print::Continuous
                };
                let result = target.run(&env, command, log, print);
                if name.is_some() {
                    log.raw(&match &result {
                        Ok(output) => format!(
                            "\x1b[1mRunning {title} from {origin}...\x1b[0m\r\n{output}\r\n"
                        ),
                        Err(e) => format!("\r\n\x1b[1m{}\x1b[0m\r\n\r\n", e.output),
                    });
                }
                match result {
                    Ok(_) => Ok(()),
                    Err(e) if is_interrupted(&e) => {
                        log.raw(&format!(
                            "\r\n\x1b[1m{title} from {origin} interrupted.\x1b[0m\r\n\r\n"
                        ));
                        Ok(())
                    }
                    Err(e) => {
                        if let Some(code) = e.code {
                            let text = format!(
                                "{title} from {origin} failed with exit code {code}. Skipping any \
                                 further user-provided commands."
                            );
                            log.write(&text, Level::Info);
                        }
                        Err(e.describe(format!("{title} from {origin} failed.")))
                    }
                }
            });
            log.progress(
                &progress,
                if result.is_ok() {
                    "succeeded"
                } else {
                    "failed"
                },
                None,
            );
            result?;
        }
        Ok(())
    }

    fn install_dotfiles(&mut self) -> Result<()> {
        let Some(repository) = self
            .options
            .dotfiles_repository
            .as_deref()
            .filter(|r| !r.is_empty())
        else {
            return Ok(());
        };
        let is_path = ["/", "./", "../"].iter().any(|p| repository.starts_with(p));
        let repository = if repository.contains(':') || is_path {
            repository.to_owned()
        } else {
            format!("https://github.com/{repository}.git")
        };
        let env = self.env()?;
        let marker = format!("{}/.dotfilesMarker", self.container.user_data_folder);
        let script = dotfiles_script(
            &repository,
            self.options
                .dotfiles_install_command
                .as_deref()
                .filter(|c| !c.is_empty()),
            &self.options.dotfiles_target_path,
            &marker,
            &env,
        );
        let name = "Installing Dotfiles";
        let log = &self.container.docker.log;
        log.progress(name, "running", None);
        // Upstream does not fail when the dotfiles do.
        let result = self.container.shell.exec_logged(&script, Level::Info);
        let status = if result.is_ok() {
            "succeeded"
        } else {
            "failed"
        };
        self.container.docker.log.progress(name, status, None);
        Ok(())
    }
}

/// Shows a command without the shell running it.
fn display_command(command: &[String]) -> String {
    match command {
        [sh, c, script] if sh == "/bin/sh" && c == "-c" => script.clone(),
        _ => command.join(" "),
    }
}

/// `NAME='value' ` for each variable.
fn env_prefix(env: &Obj) -> String {
    env.iter()
        .filter(|(k, _)| !(k.starts_with("BASH_FUNC_") && k.ends_with("%%")))
        .map(|(k, v)| {
            let value = if v.is_null() {
                String::new()
            } else {
                to_js_string(v)
            };
            format!("{k}={} ", quote(&value))
        })
        .collect::<Vec<_>>()
        .concat()
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn dotfiles_script(
    repository: &str,
    install_command: Option<&str>,
    target: &str,
    marker: &str,
    env: &Obj,
) -> String {
    let env = env_prefix(env);
    let create_marker = create_file_command(marker);
    let clone = format!(
        "# Clone & install dotfiles
{create_marker} || (echo dotfiles marker found && exit 1) || exit 0
command -v git >/dev/null 2>&1 || (echo git not found && exit 1) || exit 0
[ -e {target} ] || {env}git clone --depth 1 {repository} {target} || exit $?
echo Setting current directory to '{target}'
cd {target}
"
    );
    let install = match install_command {
        Some(command) => format!(
            r#"
if [ -f "./{command}" ]
then
	if [ ! -x "./{command}" ]
	then
		echo Setting './{command}' as executable
		chmod +x "./{command}"
	fi
	echo Executing command './{command}'..
	{env}"./{command}"
elif [ -f "{command}" ]
then
	if [ ! -x "{command}" ]
	then
		echo Setting '{command}' as executable
		chmod +x "{command}"
	fi
	echo Executing command '{command}'...
	{env}"{command}"
else
	echo Could not locate '{command}'...
	exit 126
fi
"#
        ),
        None => format!(
            r#"
for f in install.sh install bootstrap.sh bootstrap script/bootstrap setup.sh setup script/setup
do
	if [ -e $f ]
	then
		installCommand=$f
		break
	fi
done
if [ -z "$installCommand" ]
then
	dotfiles=$(ls -d {target}/.* 2>/dev/null | grep -v -E '/(.|..|.git)$')
	if [ ! -z "$dotfiles" ]
	then
		echo Linking dotfiles: $dotfiles
		ln -sf $dotfiles ~ 2>/dev/null
	else
		echo No dotfiles found.
	fi
else
	if [ ! -x "$installCommand" ]
	then
		echo Setting '{target}'/"$installCommand" as executable
		chmod +x "$installCommand"
	fi

	echo Executing command '{target}'/"$installCommand"...
	{env}./"$installCommand"
fi
"#
        ),
    };
    clone + &install
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_commands() {
        let sh = |s: &str| vec!["/bin/sh".to_owned(), "-c".into(), s.into()];
        assert_eq!(parse_command(&json!("a b")), vec![(None, sh("a b"))]);
        assert_eq!(
            parse_command(&json!(["a", "b"])),
            vec![(None, vec!["a".into(), "b".into()])]
        );
        assert_eq!(
            parse_command(&json!({"x": "a", "y": ["b"], "z": ""})),
            vec![
                (Some("x".into()), sh("a")),
                (Some("y".into()), vec!["b".into()])
            ]
        );
        for empty in [json!(""), json!("  "), json!([]), json!({}), json!(null)] {
            assert!(parse_command(&empty).is_empty());
        }
    }

    #[test]
    fn quotes_for_shell() {
        let env = json!({"A": "it's", "BASH_FUNC_x%%": "() {}"});
        assert_eq!(env_prefix(env.as_object().unwrap()), "A='it'\"'\"'s' ");
    }

    #[test]
    fn waits_for_all_parallel_commands() {
        let done = std::sync::atomic::AtomicUsize::new(0);
        let commands = parse_command(&json!({"a": "1", "b": "2", "c": "3"}));
        let result = run_all(commands, |name, _| {
            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if name == Some("a") {
                Ok(())
            } else {
                Err(Error::new(name.unwrap()))
            }
        });
        assert_eq!(result.unwrap_err().message, "b");
        assert_eq!(done.into_inner(), 3);
    }
}
