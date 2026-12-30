//! What is needed to run commands in a container, ported from upstream's `injectHeadless.ts`.

use crate::docker::{self, Docker};
use crate::error::Result;
use crate::js::{get_str, stringify, to_js_string, Obj};
use crate::log::{Level, Log};
use crate::paths;
use crate::process::{self, Print};
use crate::shell::{passwd_command, Shell};
use serde_json::Value;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

/// Command line options for running commands in the container.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub container_data_folder: Option<String>,
    pub container_system_data_folder: Option<String>,
    pub container_session_data_folder: Option<String>,
    pub default_user_env_probe: String,
    pub remote_env: Obj,
}

/// Where and as whom commands are run.
#[derive(Clone)]
pub struct Target<'a> {
    docker: &'a Docker,
    id: String,
    /// The user (and group) for `docker exec`.
    user: String,
    cwd: String,
}

pub struct Container<'a> {
    pub docker: &'a Docker,
    pub options: &'a Options,
    pub target: Target<'a>,
    pub created_at: Option<String>,
    pub started_at: Option<String>,
    pub env: Obj,
    /// The user's name.
    pub user: String,
    /// Whether the user has the ID 0, with any name.
    pub is_root: bool,
    pub login_shell: String,
    pub user_data_folder: String,
    pub workspace_folder: Option<String>,
    pub shell: Shell,
    root_shell: Option<Shell>,
}

/// `docker exec` arguments up to the command.
struct ExecArgs<'a> {
    user: &'a str,
    env: &'a Obj,
    cwd: Option<&'a str>,
    tty: bool,
}

/// Whether the Docker or Podman client could use the variable itself.
fn is_for_client(name: &str) -> bool {
    const NAMES: [&str; 12] = [
        "PATH",
        "HOME",
        "USER",
        "TERM",
        "TMPDIR",
        "TMP",
        "TEMP",
        "ENV",
        "SHELLOPTS",
        "PWD",
        "NOTIFY_SOCKET",
        "IFS",
    ];
    const PREFIXES: [&str; 22] = [
        "DOCKER_",
        "BUILDKIT_",
        "BUILDX_",
        "COMPOSE_",
        "CONTAINER_",
        "CONTAINERS_",
        "_CONTAINERS_",
        "PODMAN_",
        "STORAGE_",
        "REGISTRY_",
        "XDG_",
        "DBUS_",
        "SSH_",
        "SSL_",
        "LD_",
        "DYLD_",
        "GO",
        "BASH",
        "PYTHON",
        "PERL",
        "NODE_",
        "OTEL_",
    ];
    NAMES.contains(&name)
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || name.to_ascii_lowercase().ends_with("_proxy")
        || name.contains('*') // A pattern for Podman.
}

/// Passes the environment to `docker exec` by name where possible, because everybody on this
/// computer can see the arguments of processes.
fn set_exec_env(command: &mut Command, env: &Obj) {
    for (key, value) in env {
        if !is_for_client(key) {
            command.env(key, to_js_string(value));
        }
    }
}

fn exec_args(container: &str, args: &ExecArgs, cmd: &[String]) -> Vec<String> {
    let mut result = vec!["exec".to_owned(), "-i".into()];
    if args.tty {
        result.push("-t".into());
    }
    result.extend(["-u".to_owned(), args.user.to_owned()]);
    for (key, value) in args.env {
        let value = is_for_client(key).then(|| format!("={}", to_js_string(value)));
        result.extend(["-e".to_owned(), key.clone() + &value.unwrap_or_default()]);
    }
    if let Some(cwd) = args.cwd {
        result.extend(["-w".to_owned(), cwd.to_owned()]);
    }
    result.push(container.to_owned());
    result.extend_from_slice(cmd);
    result
}

fn launch_shell(docker: &Docker, container: &str, user: &str) -> Result<Shell> {
    let args = ExecArgs {
        user,
        env: &Obj::new(),
        cwd: None,
        tty: false,
    };
    let args = exec_args(container, &args, &["/bin/sh".into()]);
    Shell::launch(docker.command().args(args), &docker.log)
}

/// An entry of the user database.
struct Passwd {
    uid: String,
    home: String,
    shell: String,
}

fn find_passwd(shell: &mut Shell, user: &str) -> Result<Option<Passwd>> {
    let stdout = shell.exec(&passwd_command(user))?;
    let Some(line) = stdout.lines().find(|l| !l.trim().is_empty()) else {
        return Ok(None);
    };
    let fields: Vec<_> = line.split(':').collect();
    let field = |i: usize| fields.get(i).copied().unwrap_or("").to_owned();
    Ok(Some(Passwd {
        uid: field(2),
        home: field(5),
        shell: field(6),
    }))
}

fn find_home(shell: &mut Shell, env: &Obj, passwd: Option<&Passwd>) -> String {
    let passwd_home = passwd.map(|p| p.home.as_str()).filter(|h| !h.is_empty());
    if let Some(home) = get_str(env, "HOME") {
        if Some(home) == passwd_home
            || passwd.is_some_and(|p| p.uid == "0")
            || shell.succeeds(&format!("[ ! -e '{home}' ] || [ -w '{home}' ]"))
        {
            return home.to_owned();
        }
    }
    passwd_home.unwrap_or("/root").to_owned()
}

impl Target<'_> {
    /// A `docker exec` as the remote user in the workspace folder.
    pub fn command(&self, env: &Obj, tty: bool, cmd: &[String]) -> Command {
        let args = ExecArgs {
            user: &self.user,
            env,
            cwd: Some(&self.cwd),
            tty,
        };
        let mut command = self.docker.command();
        command.args(exec_args(&self.id, &args, cmd));
        set_exec_env(&mut command, env);
        command
    }

    /// Runs a user command. Only one with `Print::Continuous` gets our stdin.
    pub fn run(&self, env: &Obj, cmd: &[String], log: &Log, print: Print) -> Result<String> {
        let interactive = print == Print::Continuous;
        let tty = interactive && !log.is_json() && process::stdin_is_terminal();
        let mut command = self.command(env, tty, cmd);
        command.stdin(if interactive {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
        process::stream(
            &mut command,
            log,
            print,
            &format!("Command failed: {}", cmd.join(" ")),
        )
    }
}

impl<'a> Container<'a> {
    /// Connects to the running container, given its `docker inspect` details.
    pub fn connect(
        docker: &'a Docker,
        options: &'a Options,
        details: &Value,
        workspace_folder: Option<&str>,
        remote_user: Option<&str>,
    ) -> Result<Self> {
        let id = docker::id(details);
        let exec_user = remote_user.unwrap_or_else(|| docker::user(details));
        let mut shell = launch_shell(docker, id, exec_user)?;
        let user = match exec_user.split(':').next().unwrap_or("") {
            "0" => "root".to_owned(),
            "" => shell.exec("id -un")?.trim().to_owned(),
            user => user.to_owned(),
        };
        let mut env = docker::env(details);
        if details["Config"]["Env"].is_null() {
            let path = shell.exec("echo $PATH")?.trim().to_owned();
            env = [("PATH".to_owned(), Value::from(path))]
                .into_iter()
                .collect();
        }
        let passwd = find_passwd(&mut shell, &user)?;
        if passwd.is_none() {
            docker
                .log
                .debug(&format!("User {user} not found with 'getent passwd'."));
        }
        let login_shell = get_str(&env, "SHELL")
            .or(passwd
                .as_ref()
                .map(|p| p.shell.as_str())
                .filter(|s| !s.is_empty()))
            .unwrap_or("/bin/sh")
            .to_owned();
        let is_root = user == "root" || passwd.as_ref().is_some_and(|p| p.uid == "0");
        let home = find_home(&mut shell, &env, passwd.as_ref());
        let data_folder = options
            .container_data_folder
            .as_deref()
            .unwrap_or(".devcontainer");
        let time = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        Ok(Container {
            docker,
            options,
            created_at: time(&details["Created"]),
            started_at: time(&details["State"]["StartedAt"]),
            env,
            user,
            is_root,
            login_shell,
            user_data_folder: paths::resolve(&home, data_folder),
            target: Target {
                docker,
                id: id.to_owned(),
                user: exec_user.to_owned(),
                cwd: workspace_folder.unwrap_or(&home).to_owned(),
            },
            workspace_folder: workspace_folder.map(str::to_owned),
            shell,
            root_shell: None,
        })
    }

    fn log(&self) -> &Log {
        &self.docker.log
    }

    fn root_shell(&mut self) -> Result<&mut Shell> {
        if self.user == "root" {
            return Ok(&mut self.shell);
        }
        if self.root_shell.is_none() {
            self.root_shell = Some(launch_shell(self.docker, &self.target.id, "root")?);
        }
        Ok(self.root_shell.as_mut().unwrap())
    }

    /// Creates the marker file as root, returns whether it is new.
    fn mark_system(&mut self, name: &str) -> Result<bool> {
        let folder = self.options.container_system_data_folder.as_deref();
        let file = paths::resolve(
            "/",
            &format!("{}/{name}", folder.unwrap_or("/var/devcontainer")),
        );
        if self.shell.succeeds(&format!("test -f '{file}'")) {
            return Ok(false);
        }
        Ok(self.root_shell()?.succeeds(&create_file_command(&file)))
    }

    /// Makes the container's environment available to login shells.
    pub fn patch_system(&mut self) -> Result<()> {
        if self.mark_system(".patchEtcEnvironmentMarker")? {
            let lines: Vec<_> = self
                .env
                .iter()
                .map(|(k, v)| format!("\n{k}=\"{}\"", to_js_string(v)))
                .collect();
            self.root_shell()?.exec(&format!(
                "cat >> /etc/environment <<'etcEnvironmentEOF'\n{}\netcEnvironmentEOF\n",
                lines.concat()
            ))?;
        }
        if self.mark_system(".patchEtcProfileMarker")? {
            self.root_shell()?.exec(
                r"sed -i -E 's/((^|\s)PATH=)([^\$]*)$/\1${PATH:-\3}/g' /etc/profile || true",
            )?;
        }
        Ok(())
    }

    /// Updates the marker file, returns whether the content has changed.
    pub fn update_marker(&mut self, name: &str, content: &str) -> bool {
        let file = format!("{}/{name}", self.user_data_folder);
        let folder = &self.user_data_folder;
        self.shell.succeeds(&format!(
            "mkdir -p '{folder}' && CONTENT=\"$(cat '{file}' 2>/dev/null || echo ENOENT)\" && \
             [ \"${{CONTENT:-{content}}}\" != '{content}' ] && echo '{content}' > '{file}'"
        ))
    }

    /// The environment for user commands: the one of the user's shell, then the command line's and
    /// the configuration's `remoteEnv`.
    pub fn remote_env(&mut self, merged: &Obj) -> Result<Obj> {
        let mut env = self.probe_user_env(get_str(merged, "userEnvProbe"))?;
        env.extend(self.options.remote_env.clone());
        if let Some(Value::Object(remote_env)) = merged.get("remoteEnv") {
            env.extend(remote_env.clone());
        }
        Ok(env)
    }

    fn probe_user_env(&mut self, configured: Option<&str>) -> Result<Obj> {
        let probe = configured
            .unwrap_or(&self.options.default_user_env_probe)
            .to_owned();
        self.log().debug(&format!("userEnvProbe: {probe}"));
        if probe == "none" {
            return Ok(Obj::new());
        }
        let cache = self
            .options
            .container_session_data_folder
            .as_ref()
            .map(|folder| (folder.clone(), format!("{folder}/env-{probe}.json")));
        if let Some((_, file)) = &cache {
            let cached = self
                .shell
                .exec(&format!("test -f '{file}' && cat '{file}'"));
            if let Some(Value::Object(env)) =
                cached.ok().and_then(|c| serde_json::from_str(&c).ok())
            {
                return Ok(env);
            }
        }
        let env = match self.run_probe(&probe, "cat /proc/self/environ", '\0') {
            None => self.run_probe(&probe, "printenv", '\n'),
            env => env,
        };
        if let (Some((folder, file)), Some(env)) = (&cache, &env) {
            let json = stringify(&Value::Object(env.clone()));
            let cmd =
                format!("mkdir -p '{folder}' && cat > '{file}' << 'envJSON'\n{json}\nenvJSON\n");
            if let Err(e) = self.shell.exec(&cmd) {
                self.log().error(&format!("Failed to cache user env: {e}"));
            }
        }
        Ok(env.unwrap_or_default())
    }

    /// Runs the user's shell to print its environment; `None` if that did not work.
    fn run_probe(&self, probe: &str, print: &str, separator: char) -> Option<Obj> {
        let mark = random_mark();
        let shell = &self.login_shell;
        let is_pwsh = matches!(paths::basename(shell), "pwsh" | "pwsh-preview");
        let flags: &[&str] = match (is_pwsh, probe) {
            (true, "loginInteractiveShell" | "loginShell") => &["-Login", "-Command"],
            (true, _) => &["-Command"],
            (false, "loginInteractiveShell") => &["-lic"],
            (false, "loginShell") => &["-lc"],
            (false, "interactiveShell") => &["-ic"],
            (false, _) => &["-c"],
        };
        let mut cmd = vec![shell.clone()];
        cmd.extend(flags.iter().map(|f| f.to_string()));
        cmd.push(format!("echo -n {mark}; {print}; echo -n {mark}"));

        let args = ExecArgs {
            user: &self.target.user,
            env: &Obj::new(),
            cwd: None,
            tty: false,
        };
        let mut child = self
            .docker
            .command()
            .args(exec_args(&self.target.id, &args, &cmd))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let (sender, receiver) = channel();
        let mut stdout = child.stdout.take()?;
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut buffer);
            let _ = sender.send(String::from_utf8_lossy(&buffer).into_owned());
        });
        let mut result = receiver.recv_timeout(Duration::from_secs(2));
        if result == Err(RecvTimeoutError::Timeout) {
            self.log()
                .debug("userEnvProbe is taking longer than 2 seconds.");
            result = receiver.recv_timeout(Duration::from_secs(8));
        }
        let Ok(output) = result else {
            self.log().debug(
                "userEnvProbe is taking longer than 10 seconds. Avoid waiting for user input in \
                 your shell's startup scripts. Continuing.",
            );
            let _ = child.kill();
            let _ = child.wait();
            return Some(Obj::new());
        };
        if !child.wait().is_ok_and(|s| s.success()) {
            self.log().debug("Error reading shell environment.");
            return Some(Obj::new());
        }
        let start = output.find(&mark)? + mark.len();
        let end = output.rfind(&mark).filter(|&end| end > start)?;
        let mut env = crate::subst::env_list_to_obj(output[start..end].split(separator));
        env.shift_remove("PWD");
        self.log().write(
            &format!("userEnvProbe parsed: {}", stringify(&env.clone().into())),
            Level::Trace,
        );
        Some(env)
    }
}

/// Something that does not appear in the output of shell startup scripts.
fn random_mark() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

/// Fails if the file already exists.
pub fn create_file_command(file: &str) -> String {
    let folder = paths::dirname(file);
    format!(
        "test ! -f '{file}' && set -o noclobber && mkdir -p '{folder}' && {{ > '{file}' ; }} 2> /dev/null"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subst::env_list_to_obj;

    #[test]
    fn docker_exec_arguments() {
        let mut env = env_list_to_obj(["A=1", "B=", "PATH=/x", "https_proxy=y", "GOPATH=z"]);
        env.insert("N".into(), Value::Null);
        let args = ExecArgs {
            user: "me",
            env: &env,
            cwd: Some("/w"),
            tty: true,
        };
        let cmd = ["ls".to_owned(), "-l".to_owned()];
        assert_eq!(
            exec_args("c1", &args, &cmd).join(" "),
            "exec -i -t -u me -e A -e B -e PATH=/x -e https_proxy=y -e GOPATH=z -e N -w /w c1 ls -l"
        );
        let mut command = Command::new("docker");
        set_exec_env(&mut command, &env);
        let set: Vec<_> = command.get_envs().map(|(k, v)| (k, v.unwrap())).collect();
        assert_eq!(set.len(), 3);
        assert!(set.contains(&("A".as_ref(), "1".as_ref())));
        assert!(set.contains(&("N".as_ref(), "null".as_ref())));
    }
}
