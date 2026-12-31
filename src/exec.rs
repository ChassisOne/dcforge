//! `devcontainer exec`.

use crate::cli::Found;
use crate::container::{self, Container, Target};
use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::js::{get_str, Obj};
use crate::metadata::{self, Metadata};
use crate::process::{stdin_is_terminal, Print};
use crate::subst::Context;
use std::io::IsTerminal;
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicI32, Ordering};

/// How to run commands in a container.
pub struct Prepared<'a> {
    pub target: Target<'a>,
    pub env: Obj,
    pub login_shell: String,
}

/// Finds out as whom and with which environment commands run.
pub fn prepare<'a>(
    found: Found,
    options: &'a container::Options,
    docker: &'a Docker,
) -> Result<Prepared<'a>> {
    let Found {
        config,
        workspace,
        container,
        id_labels,
    } = found;
    let details = container.ok_or_else(|| Error::new("Dev container not found."))?;
    let metadata = Metadata::from_container(&details, &config, &[], Some(&id_labels), &docker.log)?;
    let merged = metadata::merge(&config.config, &metadata.config);
    let mut container = Container::connect(
        docker,
        options,
        &details,
        workspace.as_ref().and_then(|w| w.folder_str()),
        get_str(&merged, "remoteUser"),
    )?;
    let context = Context {
        container_env: Some(container.env.clone()),
        ..config.context
    };
    let env = container.remote_env(&context.apply_obj(&merged)?)?;
    Ok(Prepared {
        target: container.target.clone(),
        login_shell: std::mem::take(&mut container.login_shell),
        env,
    })
}

/// Runs the command, or the user's shell, and returns its exit code.
pub fn exec(
    found: Found,
    options: &container::Options,
    docker: &Docker,
    command: &[String],
) -> Result<u8> {
    let Prepared {
        target,
        env,
        login_shell,
    } = prepare(found, options, docker)?;
    let shell = [login_shell];
    let command = if command.is_empty() { &shell } else { command };

    if docker.log.is_json() {
        return match target.run(&env, command, &docker.log, Print::Continuous) {
            Ok(_) => Ok(0),
            Err(Error {
                code: Some(code), ..
            }) => Ok(code as u8),
            Err(Error {
                signal: Some(signal),
                ..
            }) => Ok(128 + signal as u8),
            Err(e) => Err(e),
        };
    }
    let tty = stdin_is_terminal() && std::io::stdout().is_terminal();
    let mut command = target.command(&env, tty, command);
    let mut child = command.spawn()?;
    forward_signals(child.id() as i32);
    let status = child.wait()?;
    let signal = || 128 + status.signal().unwrap_or(0) as u8;
    Ok(status.code().map_or_else(signal, |code| code as u8))
}

static CLIENT: AtomicI32 = AtomicI32::new(0);

/// Ends Docker's client with us. We can't just let it take our place, because it exits with 0 when
/// it is terminated.
fn forward_signals(client: i32) {
    extern "C" fn forward(signal: i32) {
        // SAFETY: These functions can be used in signal handlers.
        unsafe {
            libc::kill(CLIENT.load(Ordering::SeqCst), signal);
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    CLIENT.store(client, Ordering::SeqCst);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: The handler only uses functions that are safe there.
        unsafe {
            let handler = forward as extern "C" fn(i32) as libc::sighandler_t;
            if libc::signal(signal, handler) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN); // For example with nohup.
            }
        }
    }
}
